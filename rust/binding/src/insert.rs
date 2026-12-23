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

use crate::namespace::LookupError;
use crate::subscript::Subscript;
use std::cell::RefCell;

use parser::{InsertSource, Node, NodeKind};

use crate::{namespace::QueryScope, update::AssignmentInput};
use crate::{
    AssignmentValue, BindingCatalog, BoundAssignment, RangeTableEntry, Column, Var,
    ColumnScope, ColumnVisibility, Expr, Namespace, OperandInput, BindingContext, RelationIndex,
    RelationLookup, ScopedTable, ColumnRef, bind_catalog_write_target, bind_write_target,
    ordinary_identifier, qualified_name, source_names, table_name_matches, unicode_identifier,
};

pub struct BoundInsert<'sql> {
    pub relation: RangeTableEntry<'sql>,
    pub explicit_columns: bool,
    pub columns: Vec<WriteColumn>,
    pub source: Option<BoundInsertSource>,
    pub duplicate_update: Option<InsertAssignments>,
}

pub enum BoundInsertSource {
    Rows(InsertRows),
    Assignments(InsertAssignments),
}

pub struct InsertAssignments {
    pub assignments: Vec<BoundAssignment>,
    pub error: Option<error::Error>,
}

pub(crate) struct DuplicateKeyScope<'a, 'sql> {
    alias: Option<ValuesAlias<'a>>,
    select: Option<&'a SelectScope<'a, 'sql>>,
}

struct SelectScope<'a, 'sql> {
    namespace: &'a Namespace<'a, 'sql>,
    columns: RefCell<Vec<Var>>,
}

pub(crate) struct InsertSelect<'sql> {
    pub syntax: &'sql Node,
    pub target: Option<RelationLookup>,
    pub update: Option<InsertSelectUpdate>,
}

pub(crate) struct InsertSelectUpdate {
    pub assignments: InsertAssignments,
    pub columns: Vec<Var>,
}

struct ValuesAlias<'a> {
    name: &'a [u8],
    aliases: &'a [Node],
    target_columns: &'a [&'a Column],
}

const VALUES_ALIAS_RELATION: RelationIndex = RelationIndex(1);

impl DuplicateKeyScope<'_, '_> {
    pub(crate) fn bind_column(
        &self,
        path: &[Node],
        scope: &Namespace<'_, '_>,
        context: BindingContext<'_>,
        inserted_value: bool,
        catalog: &impl BindingCatalog,
    ) -> error::Result<Option<Expr>> {
        let value = match self.bind_target_column(path, scope, context, inserted_value, catalog) {
            Ok(value) => value,
            Err(LookupError::UnknownColumn(..)) if self.select.is_some() =>
                return self.bind_select_column(path, context, inserted_value, catalog, |_| true),
            Err(error) => return Err(error.into()),
        };
        Ok(if inserted_value {
            match value {
                ColumnRef::Column(column) => Some(Expr::InsertedValue(column)),
                ColumnRef::Coalesced { .. } => None,
            }
        } else {
            Some(Expr::Column(value))
        })
    }

    pub(crate) fn bind_select_column(
        &self,
        path: &[Node],
        context: BindingContext<'_>,
        inserted_value: bool,
        catalog: &impl BindingCatalog,
        accepts: impl FnOnce(&Var) -> bool,
    ) -> error::Result<Option<Expr>> {
        let Some(select) = self.select else { return Ok(None) };
        let ColumnRef::Column(column) = crate::namespace::bind_catalog_column(
            path, select.namespace, context, ColumnScope::FieldList, catalog,
        )? else {
            return Ok(None);
        };
        if !accepts(&column) {
            return Ok(None);
        }
        let mut columns = select.columns.borrow_mut();
        let index = columns
            .iter()
            .position(|prior| *prior == column)
            .unwrap_or_else(|| {
                let index = columns.len();
                columns.push(column);
                index
            });
        let source = &columns[index];
        Ok(Some(Expr::InsertSelectColumn {
            index,
            nullable: inserted_value || source.column_type.nullable,
            display_width: catalog_types::ColumnWidth::Default,
            return_type: (!inserted_value).then(|| source.column_type.sql_type.clone()),
            inserted_value,
        }))
    }

    pub(crate) fn bind_target_column(
        &self,
        path: &[Node],
        scope: &Namespace<'_, '_>,
        context: BindingContext<'_>,
        inserted_value: bool,
        catalog: &impl BindingCatalog,
    ) -> Result<ColumnRef, LookupError> {
        let target_scope =
            || crate::namespace::bind_catalog_column(path, scope, context, ColumnScope::FieldList, catalog);
        let Some(alias) = &self.alias else {
            return target_scope();
        };
        let [qualifier @ .., name] = path else {
            unreachable!("nonempty column path")
        };
        let name = name.as_text();
        let missing = || {
            LookupError::UnknownColumn(
                qualified_name(
                    path,
                    if context.lowercase_table_names {
                        qualifier.len()
                    } else {
                        0
                    },
                    context,
                ),
                ColumnScope::FieldList,
                Some(path[0].span().start),
            )
        };
        let alias_column = || {
            alias
                .target_columns
                .iter()
                .enumerate()
                .find_map(|(index, column)| {
                    let output_name = alias
                        .aliases
                        .get(index)
                        .map_or(column.name.as_slice(), Node::as_text);
                    catalog.identifier_names_equal(output_name, name)
                        .then_some(ColumnRef::Column(Var {
                            relation: VALUES_ALIAS_RELATION,
                            identity: crate::ColumnIdentity::Output(crate::OutputOrdinal(index)),
                            column_type: column.column_type.clone(),
                            width: catalog_types::ColumnWidth::Default,
                            generated: false,
                        }))
                })
        };
        if matches!(qualifier, [table] if table_name_matches(table.as_text(), alias.name, context)) {
            return if inserted_value {
                Err(missing())
            } else {
                alias_column().ok_or_else(missing)
            };
        }
        if !qualifier.is_empty() {
            return target_scope();
        }

        let written = alias
            .target_columns
            .iter()
            .any(|column| catalog.identifier_names_equal(&column.name, name));
        if inserted_value {
            return if written {
                target_scope()
            } else {
                Err(missing())
            };
        }
        let source_column = alias_column();
        if written && source_column.is_some() {
            return Err(LookupError::AmbiguousColumn(
                name.to_vec(),
                ColumnScope::FieldList,
                Some(path[0].span().start),
            ));
        }
        match target_scope() {
            Err(error @ LookupError::UnknownColumn(..)) => source_column.ok_or(error),
            result => result,
        }
    }
}

impl<'sql> InsertSelect<'sql> {
    pub fn bind(
        &mut self,
        namespace: &Namespace<'_, 'sql>,
        frame: QueryScope<'_, 'sql>,
        context: BindingContext<'_>,
        catalog: &impl BindingCatalog,
    ) -> Option<()> {
        let input = self.syntax.insert_duplicate_assignments()?;
        let context = BindingContext { unicode_column_names: true, ..context };
        let (target, _) = self.syntax.simple_insert_target()?;
        let target = bind_catalog_write_target(
            source_names(target, context)?, Ok(self.target.take()?),
            frame.original_sql, frame.view, context, crate::view::WriteTargetMode::AssignColumns, catalog,
        ).ok()??;
        let select = SelectScope { namespace, columns: RefCell::new(Vec::new()) };
        let duplicate = DuplicateKeyScope { alias: None, select: Some(&select) };
        let mut scope = Namespace::from_tables(std::slice::from_ref(&target));
        scope.duplicate_key = Some(&duplicate);
        let assignments = bind_assignments(
            input,
            &scope,
            BindingContext { allow_inserted_values: true, ..context },
            catalog,
            true,
        )?;
        self.update = Some(InsertSelectUpdate {
            assignments,
            columns: select.columns.into_inner(),
        });
        Some(())
    }
}

pub struct WriteColumn {
    pub id: u64,
    pub column_type: ::sql_types::ColumnDesc,
}

pub struct InsertRows {
    /// Positions in the user-supplied target order, with generated columns last.
    pub column_order: Vec<usize>,
    pub rows: Vec<InsertRow>,
}

pub enum InsertRow {
    Defaults,
    Values(Vec<AssignmentValue>),
    /// Materialize the preceding values before reporting the first row error.
    Error {
        prefix: Vec<AssignmentValue>,
        error: error::Error,
    },
}

pub(crate) fn bind_insert<'sql, C: BindingCatalog>(
    syntax: &'sql Node,
    original_sql: &'sql [u8],
    context: BindingContext<'sql>,
    resolved: Option<&catalog_types::Table>,
    catalog: &C,
) -> error::Result<Option<BoundInsert<'sql>>> {
    let Some((target, columns)) = syntax.simple_insert_target() else {
        return Ok(None);
    };
    let context = BindingContext { unicode_column_names: true, ..context };
    let Some(explicit_columns) = columns
        .iter()
        .map(|column| {
            let (column, subscript) = Subscript::split(column, context.catalog_types);
            let path = column.column_path()?;
            if path.len() != 1 && subscript.is_none() { return None; }
            let name = path.first()?;
            let valid = context.catalog_types || ordinary_identifier(name.as_text()) || unicode_identifier(name.as_text());
            (valid && !name.as_text().starts_with(b"__")).then_some((name, subscript))
        })
        .collect::<Option<Vec<_>>>()
    else {
        return Ok(None);
    };
    let Some(table) = bind_write_target(
        target, original_sql, context, crate::view::WriteTargetMode::AssignColumns, resolved, catalog,
    )? else {
        return Ok(None);
    };

    if let Some(input) = syntax.insert_set_assignments() {
        let scope = Namespace::from_tables(std::slice::from_ref(&table));
        let source = bind_assignments(input, &scope, context, catalog, false)
            .map(BoundInsertSource::Assignments);
        let duplicate_update = bind_duplicate_update(syntax, &table, &[], context, catalog);
        return Ok(Some(BoundInsert {
            relation: table.relation,
            explicit_columns: false,
            columns: Vec::new(),
            source,
            duplicate_update,
        }));
    }

    let explicit = !explicit_columns.is_empty();
    let mut columns = if explicit {
        let mut seen = std::collections::HashMap::with_capacity(explicit_columns.len());
        explicit_columns
            .iter()
            .map(|&(node, subscript)| {
                let name = node.as_text();
                let column = table.columns.iter()
                    .find(|column| catalog.identifier_names_equal(&column.name, name))
                    .ok_or_else(|| -> error::Error {
                        if context.catalog_types {
                            return crate::diagnostic::missing_target(table.relation.visible_name(), node);
                        }
                        LookupError::UnknownColumn(name.to_vec(), ColumnScope::FieldList, None).into()
                    })?;
                // Only partial assignments may repeat a target column.
                let partial = subscript.is_some();
                if let Some(previous) = seen.insert(column.id, partial) {
                    if !previous || !partial {
                        let report = crate::diagnostic::duplicate_column(&column.name);
                        if context.catalog_types {
                            return Err(match report.downcast::<sql_error::Diagnostic>() {
                                Ok(d) => d.at_offset(node.span().start).into(),
                                Err(other) => other,
                            });
                        }
                        return Err(report);
                    }
                }
                Ok(column)
            })
            .collect::<Result<Vec<_>, _>>()?
    } else {
        table
            .columns
            .iter()
            .filter(|column| column.visibility == ColumnVisibility::Visible)
            .collect()
    };
    // Without a target list PostgreSQL assigns the supplied prefix and
    // leaves any trailing columns to their default or generation programs.
    if context.catalog_types && !explicit {
        if let Some(first) = syntax.insert_value_rows().and_then(|mut rows| rows.next()) {
            columns.truncate(first.len());
        }
    }
    let source = syntax
        .insert_value_rows()
        .and_then(|rows| bind_rows(rows, &table, &columns, &explicit_columns, context, catalog))
        .map(BoundInsertSource::Rows);
    let duplicate_update = bind_duplicate_update(syntax, &table, &columns, context, catalog);
    let columns = columns
        .into_iter()
        .map(|column| WriteColumn {
            id: column.id,
            column_type: column.column_type.clone(),
        })
        .collect();
    Ok(Some(BoundInsert {
        relation: table.relation,
        explicit_columns: explicit,
        columns,
        source,
        duplicate_update,
    }))
}

fn bind_duplicate_update<'sql, C: BindingCatalog>(
    syntax: &'sql Node,
    table: &ScopedTable<'sql>,
    columns: &[&Column],
    context: BindingContext<'_>,
    catalog: &C,
) -> Option<InsertAssignments> {
    let input = syntax.insert_duplicate_assignments()?;
    let source = syntax.insert_source_kind();
    let alias = if source == InsertSource::AliasedRows {
        let derived = syntax.insert_values_alias()?;
        let name = derived.alias?.as_text();
        if !ordinary_identifier(name)
            || (!derived.columns.is_empty() && derived.columns.len() != columns.len())
            || !derived
                .columns
                .iter()
                .all(|column| ordinary_identifier(column.as_text()) || unicode_identifier(column.as_text()))
        {
            return None;
        }
        Some(ValuesAlias {
            name,
            aliases: derived.columns,
            target_columns: columns,
        })
    } else {
        None
    };
    let duplicate = DuplicateKeyScope { alias, select: None };
    let mut scope = Namespace::from_tables(std::slice::from_ref(table));
    scope.duplicate_key = Some(&duplicate);
    bind_assignments(
        input,
        &scope,
        BindingContext {
            allow_inserted_values: true,
            ..context
        },
        catalog,
        source == InsertSource::Query,
    )
}

fn bind_assignments<'sql, C: BindingCatalog>(
    input: impl ExactSizeIterator<Item = (&'sql Node, &'sql Node)>,
    scope: &Namespace<'_, 'sql>,
    context: BindingContext<'_>,
    catalog: &C,
    unresolved_source_columns: bool,
) -> Option<InsertAssignments> {
    let mut assignments = Vec::with_capacity(input.len());
    for (target, value) in input {
        let input = AssignmentInput::read(target, value, context)?;
        if input
            .value
            .as_ref()
            .is_some_and(|value| !is_insert_scalar(value, false))
        {
            return None;
        }
        match input.bind(scope, context, catalog) {
            Ok(Some(assignment)) => assignments.push(assignment),
            Ok(None) => return None,
            Err(error) if unresolved_source_columns && LookupError::missing(&error).is_some() => return None,
            Err(error) => {
                return Some(InsertAssignments {
                    assignments,
                    error: Some(error),
                });
            }
        }
    }
    Some(InsertAssignments {
        assignments,
        error: None,
    })
}

// A domain over an array is a scalar at the next array level.
// Bare multidimensional input has one element type at every depth.
fn validate_nested_array(
    catalog: &dyn crate::catalog::Builtins, target: &sql_types::SqlType,
    expression: &query::Expr, column: &[u8], offset: usize,
) -> error::Result<()> {
    let Some(element) = target.base_type().record_element() else { return Ok(()) };
    let Some(source) = expression.sql_type() else { return Ok(()) };
    if source.base_type() == target.base_type()
        || !(source.base_type().oid().is_true_array() || source.base_type().record_element().is_some())
    {
        return Ok(());
    }
    let Some(domain) = catalog.domain_type(element)? else { return Ok(()) };
    if domain.base_type().record_element().is_some() || domain.base_type().oid().is_true_array() {
        let mut report = sql_error::Diagnostic::error(sql_error::SqlState::DATATYPE_MISMATCH, format!(
            r#"column "{}" is of type {} but expression is of type {}"#,
            String::from_utf8_lossy(column), catalog.type_label(target.oid())?, catalog.type_label(source.oid())?,
        ));
        report.hint = Some("You will need to rewrite or cast the expression.".into());
        return Err(report.at_offset(offset).into());
    }
    Ok(())
}

fn bind_rows<'sql, C: BindingCatalog>(
    input: impl ExactSizeIterator<Item = &'sql [Node]>,
    table: &ScopedTable<'sql>,
    columns: &[&Column],
    targets: &[(&Node, Option<Subscript<'sql>>)],
    context: BindingContext<'_>,
    catalog: &C,
) -> Option<InsertRows> {
    let target = match &table.relation {
        RangeTableEntry::Table(table) | RangeTableEntry::View { table, .. } => table,
        _ => unreachable!("a named INSERT target resolves to a table or view"),
    };
    let multirow = input.len() > 1;
    // A PG VALUES expression has no old tuple. Neither its subscript
    // nor the value expression can read the target table.
    let scope = if context.catalog_types {
        Namespace::from_tables(&[])
    } else {
        Namespace::from_tables(std::slice::from_ref(table))
    };
    let column_order: Vec<_> = [false, true]
        .into_iter()
        .flat_map(|generated| {
            columns
                .iter()
                .enumerate()
                .filter(move |(_, column)| column.generated == generated)
                .map(|(index, _)| index)
        })
        .collect();
    let mut rows = Vec::with_capacity(input.len());
    let mut first_empty = false;
    for (index, values) in input.enumerate() {
        let empty = values.is_empty();
        if index == 0 {
            first_empty = empty;
        }

        let row = if empty {
            if !targets.is_empty() || !first_empty {
                InsertRow::Error {
                    prefix: Vec::new(),
                    error: crate::diagnostic::values_width(),
                }
            } else {
                InsertRow::Defaults
            }
        } else if values.len() != columns.len() {
            InsertRow::Error {
                prefix: Vec::new(),
                error: {
                    let report = crate::diagnostic::insert_width(columns.len(), values.len());
                    let unmatched = values.get(columns.len())
                        .or_else(|| targets.get(values.len()).map(|(field, _)| *field));
                    match unmatched {
                        Some(node) if context.catalog_types => report.at_offset(node.span().start).into(),
                        _ => report.into(),
                    }
                },
            }
        } else {
            let mut prefix = Vec::with_capacity(columns.len());
            let mut error = None;
            for &position in &column_order {
                let value = &values[position];
                let column = columns[position];
                let subscript = targets.get(position).and_then(|(_, subscript)| *subscript);
                let assignment = if value.kind() == NodeKind::Default {
                    AssignmentValue::Default
                } else {
                    let operand = OperandInput::read(value, context)?;
                    if !is_insert_scalar(&operand, context.catalog_types) {
                        return None;
                    }
                    match operand.bind(&scope, context, ColumnScope::FieldList, catalog) {
                        Ok(Some(_)) if column.generated => {
                            error = Some(crate::diagnostic::generated_insert(&target.name, &column.name, context.catalog_types));
                            break;
                        }
                        Ok(Some(mut expr)) => {
                            if multirow && context.catalog_types && expr.contains_set_returning_call() {
                                error = Some(sql_error::Diagnostic::error(sql_error::SqlState::FEATURE_NOT_SUPPORTED,
                                    "set-returning functions are not allowed in VALUES")
                                    .at_offset(value.span().start).into());
                                break;
                            }
                            if context.catalog_types && subscript.is_none() {
                                if let Some(builtins) = catalog.builtins() {
                                    let base = column.column_type.sql_type.base_type();
                                    if (base.record_element().is_some() || base.is_composite())
                                        && matches!(&expr, query::Expr::Literal(lit) if lit.form == query::LiteralForm::Text)
                                    {
                                        match crate::overload::container_input(
                                            builtins, expr, base.clone(),
                                            sql_types::postgres::routines::Coercion::Assignment, value.span().start,
                                        ) {
                                            Ok(input) => expr = input,
                                            Err(diagnostic) => {
                                                error = Some(diagnostic);
                                                break;
                                            }
                                        }
                                    }
                                    if let Err(diagnostic) = validate_nested_array(
                                        builtins, &column.column_type.sql_type, &expr,
                                        &column.name, value.span().start,
                                    ) {
                                        error = Some(diagnostic);
                                        break;
                                    }
                                }
                                if let Err(diagnostic) = crate::overload::validate_literal(
                                    &expr, column.column_type.sql_type.base_type().oid(),
                                    column.column_type.sql_type.base_type().typmod(), Some(crate::boolean::offset(value)), context.temporal_converter,
                                ) {
                                    error = Some(diagnostic);
                                    break;
                                }
                            }
                            AssignmentValue::Scalar(expr)
                        }
                        Ok(None) => return None,
                        Err(diagnostic) => {
                            error = Some(inaccessible_column(diagnostic, table, catalog));
                            break;
                        }
                    }
                };
                if let Some(subscript) = subscript {
                    match subscript.bind(
                        &scope, context, catalog,
                        &column.column_type.sql_type, assignment, value.span().start,
                    ) {
                        Ok(value) => prefix.push(value),
                        Err(diagnostic) => {
                            error = Some(inaccessible_column(diagnostic, table, catalog));
                            break;
                        }
                    }
                } else {
                    prefix.push(assignment);
                }
            }
            if first_empty {
                error = error.or_else(|| Some(crate::diagnostic::values_width()));
            }
            match error {
                Some(error) => InsertRow::Error { prefix, error },
                None => InsertRow::Values(prefix),
            }
        };
        let has_error = matches!(row, InsertRow::Error { .. });
        rows.push(row);
        if has_error {
            break;
        }
    }
    Some(InsertRows { column_order, rows })
}

fn inaccessible_column(error: error::Error, table: &ScopedTable<'_>, catalog: &impl BindingCatalog) -> error::Error {
    let Some(LookupError::UnknownColumn(name, _, position)) = error.downcast_ref::<LookupError>() else {
        return error;
    };
    if !table.columns.iter().any(|column| catalog.identifier_names_equal(&column.name, name)) {
        return error;
    }
    let mut report = crate::diagnostic::unknown_column(name);
    report.detail = Some(format!(
        r#"There is a column named "{}" in table "{}", but it cannot be referenced from this part of the query."#,
        String::from_utf8_lossy(name), String::from_utf8_lossy(table.relation.visible_name()),
    ));
    match position {
        Some(offset) => report.at_offset(*offset).into(),
        None => report.into(),
    }
}

fn is_insert_scalar(operand: &OperandInput<'_>, allow_predicate: bool) -> bool {
    use crate::predicate::PredicateInput;
    match operand {
        OperandInput::Constant(_) | OperandInput::BitString(..)
        | OperandInput::Temporal(..) | OperandInput::StatementTimestamp { .. }
        | OperandInput::Parameter(_)
        | OperandInput::ParameterCandidate { .. }
        | OperandInput::Column(_)
        | OperandInput::InsertedColumn(_) => true,
        OperandInput::BinaryOperator { operands, .. } => operands
            .iter()
            .all(|operand| is_insert_scalar(operand, allow_predicate)),
        OperandInput::Call(call) => call.scalar_arguments()
            .is_some_and(|args| args.iter().all(|value| is_insert_scalar(value, allow_predicate))),
        OperandInput::MinMax(_, operands) | OperandInput::Record(operands) | OperandInput::Array(_, _, operands) | OperandInput::ArrayComparison(_, _, _, operands) | OperandInput::Subscript(_, _, operands) | OperandInput::Coalesce(operands, _) | OperandInput::NullIf(operands) => operands
            .iter()
            .all(|operand| is_insert_scalar(operand, allow_predicate)),
        OperandInput::Field(value, ..)
        | OperandInput::NamedCast(value, ..)
        | OperandInput::UnaryOperator(_, value)
        | OperandInput::ConvertCharset { value, .. }
        | OperandInput::Collate { value, .. } => is_insert_scalar(value, allow_predicate),
        OperandInput::Case(case) => case.operands().all(|operand| is_insert_scalar(operand, true)),
        OperandInput::Predicate(predicate) if allow_predicate => {
            !matches!(predicate.as_ref(), PredicateInput::Exists(_) | PredicateInput::QueryComparison(..))
                && !predicate.any_operand(|operand| !is_insert_scalar(operand, true))
        }
        _ => false,
    }
}
