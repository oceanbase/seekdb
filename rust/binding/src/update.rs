// Copyright (c) 2026 OceanBase.
//
// Licensed under the Apache License, Version 2.0 (the "License");
// you may not use this file except in compliance with the License.
// You may obtain a copy of the License at
//
//     http://www.apache.org/licenses/LICENSE-2.0
//
// Unless required by applicable law or agreed to in writing, software
// distributed under the License is distributed on an "AS IS" BASIS,
// WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
// See the License for the specific language governing permissions and
// limitations under the License.

use parser::{Node, NodeKind};

use crate::namespace::{bind_catalog_column, bind_column};
use crate::subscript::Subscript;
use crate::tail::{BoundTail, TailInput, TailScope};
use crate::{
    BoundWriteFrom, CatalogSnapshot, Var, ColumnScope, Conditions,
    Namespace, OperandInput, ParameterFacts, Predicate, BindingContext, ColumnRef, ParseState,
    bind_write_from, bound_write_target, ordinary_column_path, unicode_column_path,
};

pub struct BoundUpdate<'sql> {
    pub from: BoundWriteFrom<'sql>,
    pub assignments: Vec<BoundAssignment>,
    /// Conditions are consumed after checking assignments and write constraints.
    pub filter: error::Result<Option<Vec<Predicate>>>,
    /// Ordering and limits are applied after resolving the WHERE condition.
    pub tail: error::Result<Option<BoundTail>>,
}

pub struct BoundAssignment {
    pub target: Var,
    pub value: AssignmentValue,
}

impl BoundAssignment {
    pub fn rejects_generated_write(&self) -> bool {
        self.target.generated && !matches!(self.value, AssignmentValue::Default)
    }
}

pub use query::AssignmentValue;

pub(crate) struct AssignmentInput<'sql> {
    target: &'sql [Node],
    subscript: Option<Subscript<'sql>>,
    value_offset: usize,
    pub(crate) value: Option<OperandInput<'sql>>,
}

impl<'sql> AssignmentInput<'sql> {
    pub(crate) fn read(
        target: &'sql Node,
        value: &'sql Node,
        context: BindingContext<'_>,
    ) -> Option<Self> {
        let (target, subscript) = Subscript::split(target);
        Some(Self {
            subscript,
            value_offset: value.span().start,
            target: if context.catalog_types {
                target.column_path().filter(|path| (1..=3).contains(&path.len()))
            } else { ordinary_column_path(target, false) }
                .or_else(|| context.unicode_column_names.then(|| unicode_column_path(target, false)).flatten())?,
            value: if value.kind() == NodeKind::Default {
                None
            } else {
                Some(OperandInput::read(value, context)?)
            },
        })
    }

    pub(crate) fn bind<C: CatalogSnapshot + ParameterFacts>(
        &self,
        scope: &Namespace<'_, 'sql>,
        context: BindingContext<'_>,
        catalog: &C,
    ) -> error::Result<Option<BoundAssignment>> {
        let target = if context.unicode_column_names {
            bind_catalog_column(self.target, scope, context, ColumnScope::FieldList, catalog)
        } else {
            bind_column(self.target, scope, context, ColumnScope::FieldList)
        };
        if context.catalog_types && matches!(target, Err(crate::namespace::LookupError::UnknownColumn(..))) {
            if let ([field], [table]) = (self.target, scope.tables) {
                return Err(crate::diagnostic::missing_target(table.relation.visible_name(), field));
            }
        }
        let ColumnRef::Column(target) = target? else {
            return Ok(None);
        };
        let value = if let Some(value) = &self.value {
            let Some(expression) = value.bind(scope, context, ColumnScope::FieldList, catalog)?
            else {
                return Ok(None);
            };
            AssignmentValue::Scalar(expression)
        } else {
            AssignmentValue::Default
        };
        let value = if let Some(subscript) = self.subscript {
            subscript.bind(scope, context, catalog, target.column_type.sql_type.oid(), value, self.value_offset)?
        } else {
            value
        };
        let assignment = BoundAssignment { target, value };
        if context.catalog_types && assignment.rejects_generated_write() {
            let name = self.target.last().ok_or_else(sql_error::invalid_row)?.as_text();
            return Err(sql_error::generated_column(name, false).into());
        }
        if context.catalog_types && self.subscript.is_none() {
            if let AssignmentValue::Scalar(expr) = &assignment.value {
                crate::overload::validate_literal(expr, assignment.target.column_type.sql_type.base_type().oid(),
                    assignment.target.column_type.sql_type.base_type().typmod(), Some(self.value_offset), context.temporal_converter)?;
            }
        }
        Ok(Some(assignment))
    }
}

pub(crate) fn bind_update<'sql, C: CatalogSnapshot + ParameterFacts>(
    syntax: &'sql Node,
    original_sql: &'sql [u8],
    context: BindingContext<'sql>,
    resolved: Option<&catalog_types::Table>,
    catalog: &C,
) -> error::Result<Option<BoundUpdate<'sql>>> {
    let Some(update) = syntax.as_update() else {
        return Ok(None);
    };
    let context = BindingContext { unicode_column_names: true, ..context };
    let Some(inputs) = update
        .assignments()
        .map(|(target, value)| AssignmentInput::read(target, value, context))
        .collect::<Option<Vec<_>>>()
    else {
        return Ok(None);
    };
    let state = ParseState::default();
    let mut frame = state.frame(original_sql, crate::ViewScope::root(context.view_definitions));
    let Some(common_tables) = state.common_tables(syntax, frame, context, catalog)? else {
        return Ok(None);
    };
    let ctes = crate::cte::CteScope::definitions(&common_tables, None);
    if !common_tables.is_empty() {
        frame.ctes = Some(&ctes);
    }
    let mode = crate::view::WriteTargetMode::AssignColumns;
    let Some(from) = bind_write_from(update.sources(), frame, context, mode, resolved, catalog)? else {
        return Ok(None);
    };
    if let [table] = &from.scope[..] {
        if matches!(table.relation, crate::RangeTableEntry::CommonTable { .. }) {
            return Err(crate::diagnostic::unsupported_relation(table.relation.visible_name(), "cannot update this relation"));
        }
    }
    let scope = from.source_namespace(frame);
    let mut assignments: Vec<BoundAssignment> = Vec::with_capacity(inputs.len());
    let mut records = Vec::<(Var, Vec<query::Expr>, Vec<bool>)>::new();
    for input in inputs {
        // All field RHS expressions see the old tuple. Merge the assignments
        // into one record constructor before building the write projection.
        if let ([_, field], Some(types), None) = (input.target, catalog.builtins(), input.subscript) {
            if let Ok(ColumnRef::Column(parent)) = bind_catalog_column(
                &input.target[..1],
                &scope,
                context,
                ColumnScope::FieldList,
                catalog,
            ) {
                if let Some(ty) = Some(parent.column_type.sql_type.clone()).filter(|ty| ty.builtin().is_none()) {
                    let fields = types.composite_fields(ty.oid())?;
                    let slot = fields
                        .iter()
                        .position(|(name, _)| name.as_bytes() == field.as_text())
                        .ok_or_else(|| {
                            sql_error::Diagnostic::error(
                                sql_error::SqlState::UNDEFINED_COLUMN,
                                "unknown composite field",
                            )
                        })?;
                    let index = records
                        .iter()
                        .position(|(v, _, _)| v.catalog_id() == parent.catalog_id());
                    let index = match index {
                        Some(i) => i,
                        None => {
                            let values = fields
                                .iter()
                                .enumerate()
                                .map(|(slot, (_, ty))| {
                                    crate::overload::call(
                                        query::Function::Field(slot),
                                        vec![query::Expr::Column(ColumnRef::Column(parent.clone()))],
                                        ty.clone(),
                                    )
                                })
                                .collect::<error::Result<_>>()?;
                            records.push((parent, values, vec![false; fields.len()]));
                            records.len() - 1
                        }
                    };
                    let (_, values, assigned) = &mut records[index];
                    if std::mem::replace(&mut assigned[slot], true) {
                        return Err(sql_error::syntax());
                    }
                    values[slot] = match input.value {
                        Some(v) => v
                            .bind(&scope, context, ColumnScope::FieldList, catalog)?
                            .ok_or_else(sql_error::unsupported)?,
                        None => query::Expr::Null,
                    };
                    continue;
                }
            }
        }
        let assignment = input.bind(&scope, context, catalog);
        if state.deferred_child_checks.get()
            || (state.deferred_fulltext_checks.get() && assignment.is_err())
        {
            return Ok(None);
        }
        let Some(assignment) = assignment? else {
            return Ok(None);
        };
        if !bound_write_target(&from.scope[assignment.target.relation.0].relation, mode) {
            return Ok(None);
        }
        assignments.push(assignment);
    }
    for (target, fields, _) in records {
        if assignments
            .iter()
            .any(|a| a.target.catalog_id() == target.catalog_id())
        {
            return Err(sql_error::syntax());
        }
        let value = crate::overload::call(
            query::Function::Record,
            fields,
            sql_types::postgres::Oid::TEXT.sql_type(),
        )?;
        assignments.push(BoundAssignment {
            target,
            value: AssignmentValue::Scalar(value),
        });
    }
    let filter = match Conditions::read(update.filter().map(parser::AstExpr::as_node), context) {
        Some(filter) => filter.bind(&scope, context, ColumnScope::Where, catalog),
        None => Ok(None),
    };
    let tail = match TailInput::read(update.order(), update.limit(), context, TailScope::Write) {
        Some(tail) => tail.bind(&scope, context, catalog),
        None => Ok(None),
    };
    if state.deferred_child_checks.get()
        || (state.deferred_fulltext_checks.get() && (filter.is_err() || tail.is_err()))
    {
        return Ok(None);
    }
    if !common_tables.is_empty() && (matches!(filter, Ok(None)) || matches!(tail, Ok(None))) {
        return Ok(None);
    }
    Ok(Some(BoundUpdate {
        from: from.into_write_from(common_tables, state.subqueries.into_inner()),
        assignments,
        filter,
        tail,
    }))
}
