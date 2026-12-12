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
use crate::tail::{BoundTail, TailInput, TailScope};
use crate::{
    BindError, BoundWriteFrom, CatalogSnapshot, ColumnRef, ColumnScope, Conditions,
    Namespace, OperandInput, ParameterFacts, BoundPredicate, BindingContext, BoundColumnRef, WriteScope,
    bind_write_from, bound_write_target, ordinary_column_path, unicode_column_path,
};

pub struct BoundUpdate<'sql, E> {
    pub from: BoundWriteFrom<'sql>,
    pub assignments: Vec<BoundAssignment>,
    /// Conditions are consumed after checking assignments and write constraints.
    pub filter: Result<Option<Vec<BoundPredicate>>, BindError<E>>,
    /// Ordering and limits are applied after resolving the WHERE condition.
    pub tail: Result<Option<BoundTail>, BindError<E>>,
}

pub struct BoundAssignment {
    pub target: ColumnRef,
    pub value: AssignmentValue,
}

impl BoundAssignment {
    pub fn rejects_generated_write(&self) -> bool {
        self.target.generated && !matches!(self.value, AssignmentValue::Default)
    }
}

pub use bound_statement::AssignmentValue;

pub(crate) struct AssignmentInput<'sql> {
    target: &'sql [Node],
    pub(crate) value: Option<OperandInput<'sql>>,
}

impl<'sql> AssignmentInput<'sql> {
    pub(crate) fn read(
        target: &'sql Node,
        value: &'sql Node,
        context: BindingContext<'_>,
    ) -> Option<Self> {
        Some(Self {
            target: ordinary_column_path(target, false)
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
    ) -> Result<Option<BoundAssignment>, BindError<C::Error>> {
        // On a single-table UPDATE, a composite column can qualify a field target.
        let field = match (scope.tables, self.target) {
            ([table], [parent, field]) => table.columns.iter().find_map(|column| {
                let catalog_metadata::ColumnVisibility::RecordField(id) = column.visibility else { return None };
                (column.name == field.as_text() && table.columns.iter().any(|c| c.id == id && c.name == parent.as_text()))
                    .then(|| BoundColumnRef::Column(table.column_ref(column)))
            }),
            _ => None,
        };
        let target = if let Some(field) = field {
            Ok(field)
        } else if context.unicode_column_names {
            bind_catalog_column(self.target, scope, context, ColumnScope::FieldList, catalog)
        } else {
            bind_column(self.target, scope, context, ColumnScope::FieldList)
        };
        let BoundColumnRef::Column(target) = target? else {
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
        Ok(Some(BoundAssignment { target, value }))
    }
}

pub(crate) fn bind_update<'sql, C: CatalogSnapshot + ParameterFacts>(
    syntax: &'sql Node,
    original_sql: &'sql [u8],
    context: BindingContext<'sql>,
    catalog: &C,
) -> Result<Option<BoundUpdate<'sql, C::Error>>, BindError<C::Error>> {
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
    let state = WriteScope::default();
    let mut frame = state.frame(original_sql, context);
    let Some(common_tables) = state.common_tables(syntax, frame, context, catalog)? else {
        return Ok(None);
    };
    let ctes = crate::cte::CteScope::definitions(&common_tables, None);
    if !common_tables.is_empty() {
        frame.ctes = Some(&ctes);
    }
    let mode = crate::view::WriteTargetMode::AssignColumns;
    let Some(from) = bind_write_from(update.sources(), frame, context, mode, catalog)? else {
        return Ok(None);
    };
    if let [table] = from.scope.as_slice() {
        if matches!(table.relation, crate::BoundRelation::CommonTable { .. }) {
            return Err(BindError::NonUpdatableUpdateTarget(table.relation.visible_name().to_vec()));
        }
    }
    let scope = from.write_namespace(frame);
    let mut assignments = Vec::with_capacity(inputs.len());
    for input in inputs {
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
