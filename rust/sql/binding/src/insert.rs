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

use std::cell::RefCell;

use parser::{InsertSource, Node, NodeKind};

use crate::{namespace::QueryScope, update::AssignmentInput};
use crate::{
    AssignmentValue, BindError, BindingCatalog, BoundAssignment, BoundRelation, Column,
    ColumnRef, ColumnScope, ColumnType, ColumnVisibility, BoundExpr, Namespace, OperandInput, BindingContext,
    RelationId, RelationLookup, ScopedTable, BoundColumnRef, bind_catalog_write_target, bind_write_target,
    ordinary_identifier, qualified_name, source_names, table_name_matches, unicode_identifier,
};

pub struct BoundInsert<'sql, E> {
    pub relation: BoundRelation<'sql>,
    pub explicit_columns: bool,
    pub columns: Vec<WriteColumn>,
    pub source: Option<BoundInsertSource<E>>,
    pub duplicate_update: Option<InsertAssignments<E>>,
}

pub enum BoundInsertSource<E> {
    Rows(InsertRows<E>),
    Assignments(InsertAssignments<E>),
}

pub struct InsertAssignments<E> {
    pub assignments: Vec<BoundAssignment>,
    pub error: Option<BindError<E>>,
}

pub(crate) struct DuplicateKeyScope<'a, 'sql> {
    alias: Option<ValuesAlias<'a>>,
    select: Option<&'a SelectScope<'a, 'sql>>,
}

struct SelectScope<'a, 'sql> {
    namespace: &'a Namespace<'a, 'sql>,
    columns: RefCell<Vec<ColumnRef>>,
}

pub(crate) struct InsertSelect<'sql, E> {
    pub syntax: &'sql Node,
    pub target: Option<RelationLookup>,
    pub update: Option<InsertSelectUpdate<E>>,
}

pub(crate) struct InsertSelectUpdate<E> {
    pub assignments: InsertAssignments<E>,
    pub columns: Vec<ColumnRef>,
}

struct ValuesAlias<'a> {
    name: &'a [u8],
    aliases: &'a [Node],
    target_columns: &'a [&'a Column],
}

const VALUES_ALIAS_RELATION: RelationId = RelationId(1);

impl DuplicateKeyScope<'_, '_> {
    pub(crate) fn is_row_alias_column(&self, column: ColumnRef) -> bool {
        column.relation == VALUES_ALIAS_RELATION
            && self.alias.as_ref().is_some_and(|alias| matches!(
                column.identity, crate::ColumnIdentity::Output(crate::OutputOrdinal(index))
                    if index < alias.target_columns.len()
            ))
    }

    pub(crate) fn bind_column<E>(
        &self,
        path: &[Node],
        scope: &Namespace<'_, '_>,
        context: BindingContext<'_>,
        inserted_value: bool,
        catalog: &impl BindingCatalog<Error = E>,
    ) -> Result<Option<BoundExpr>, BindError<E>> {
        let value = match self.bind_target_column(path, scope, context, inserted_value, catalog) {
            Ok(value) => value,
            Err(BindError::UnknownColumn(..)) if self.select.is_some() =>
                return self.bind_select_column(path, context, inserted_value, catalog, |_| true),
            Err(error) => return Err(error),
        };
        Ok(if inserted_value {
            match value {
                BoundColumnRef::Column(column) => Some(BoundExpr::InsertedValue(column)),
                BoundColumnRef::Coalesced { .. } => None,
            }
        } else {
            Some(BoundExpr::Column(value))
        })
    }

    pub(crate) fn bind_select_column<E>(
        &self,
        path: &[Node],
        context: BindingContext<'_>,
        inserted_value: bool,
        catalog: &impl BindingCatalog<Error = E>,
        accepts: impl FnOnce(ColumnRef) -> bool,
    ) -> Result<Option<BoundExpr>, BindError<E>> {
        let Some(select) = self.select else { return Ok(None) };
        let BoundColumnRef::Column(column) = crate::namespace::bind_catalog_column(
            path, select.namespace, context, ColumnScope::FieldList, catalog,
        )? else {
            return Ok(None);
        };
        if !accepts(column) {
            return Ok(None);
        }
        let mut columns = select.columns.borrow_mut();
        let index = columns.iter().position(|prior| *prior == column).unwrap_or_else(|| {
            let index = columns.len();
            columns.push(column);
            index
        });
        Ok(Some(BoundExpr::InsertSelectColumn {
            index,
            ty: (!inserted_value).then_some(column.ty),
            inserted_value,
        }))
    }

    pub(crate) fn bind_target_column<E>(
        &self,
        path: &[Node],
        scope: &Namespace<'_, '_>,
        context: BindingContext<'_>,
        inserted_value: bool,
        catalog: &impl BindingCatalog<Error = E>,
    ) -> Result<BoundColumnRef, BindError<E>> {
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
            BindError::UnknownColumn(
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
                        .then_some(BoundColumnRef::Column(ColumnRef {
                            relation: VALUES_ALIAS_RELATION,
                            identity: crate::ColumnIdentity::Output(crate::OutputOrdinal(index)),
                            ty: column.ty,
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
            return Err(BindError::AmbiguousColumn(
                name.to_vec(),
                ColumnScope::FieldList,
            ));
        }
        match target_scope() {
            Err(error @ BindError::UnknownColumn(..)) => source_column.ok_or(error),
            result => result,
        }
    }
}

impl<'sql, E> InsertSelect<'sql, E> {
    pub fn bind(
        &mut self,
        namespace: &Namespace<'_, 'sql>,
        frame: QueryScope<'_, 'sql>,
        context: BindingContext<'_>,
        catalog: &impl BindingCatalog<Error = E>,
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
    pub ty: ColumnType,
}

pub struct DecimalTarget {
    pub id: u64,
    pub ty: sql_decimal::DecimalType,
}

pub struct InsertRows<E> {
    pub decimal_targets: Vec<DecimalTarget>,
    /// Positions in the user-supplied target order, with generated columns last.
    pub column_order: Vec<usize>,
    pub rows: Vec<InsertRow<E>>,
}

pub enum InsertRow<E> {
    Defaults,
    Values(Vec<AssignmentValue>),
    /// Materialize the preceding values before reporting the first row error.
    Error {
        prefix: Vec<AssignmentValue>,
        error: BindError<E>,
    },
}

pub(crate) fn bind_insert<'sql, C: BindingCatalog>(
    syntax: &'sql Node,
    original_sql: &'sql [u8],
    context: BindingContext<'sql>,
    catalog: &C,
) -> Result<Option<BoundInsert<'sql, C::Error>>, BindError<C::Error>> {
    let Some((target, columns)) = syntax.simple_insert_target() else {
        return Ok(None);
    };
    let context = BindingContext { unicode_column_names: true, ..context };
    let Some(explicit_columns) = columns
        .iter()
        .map(|column| match column.column_path()? {
            [name] if (ordinary_identifier(name.as_text()) || unicode_identifier(name.as_text()))
                && !name.as_text().starts_with(b"__") => {
                Some(name.as_text())
            }
            _ => None,
        })
        .collect::<Option<Vec<_>>>()
    else {
        return Ok(None);
    };
    let Some(table) = bind_write_target(
        target, original_sql, context, crate::view::WriteTargetMode::AssignColumns, catalog,
    )? else {
        return Ok(None);
    };
    if table.has_triggers {
        return Ok(None);
    }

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
    let columns = if explicit {
        let mut seen = std::collections::HashSet::with_capacity(explicit_columns.len());
        explicit_columns
            .iter()
            .map(|name| {
                let column = table.columns.iter()
                    .find(|column| catalog.identifier_names_equal(&column.name, name))
                    .ok_or_else(|| BindError::UnknownColumn(name.to_vec(), ColumnScope::FieldList))?;
                if !seen.insert(column.id) {
                    return Err(BindError::DuplicateWriteColumn(column.name.clone()));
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
    let source = syntax
        .insert_value_rows()
        .and_then(|rows| bind_rows(rows, &table, &columns, explicit, context, catalog))
        .map(BoundInsertSource::Rows);
    let duplicate_update = bind_duplicate_update(syntax, &table, &columns, context, catalog);
    let columns = columns
        .into_iter()
        .map(|column| WriteColumn {
            id: column.id,
            ty: column.ty,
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
) -> Option<InsertAssignments<C::Error>> {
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
) -> Option<InsertAssignments<C::Error>> {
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
            Err(BindError::UnknownColumn(..)) if unresolved_source_columns => return None,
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

fn bind_rows<'sql, C: BindingCatalog>(
    input: impl ExactSizeIterator<Item = &'sql [Node]>,
    table: &ScopedTable<'sql>,
    columns: &[&Column],
    explicit: bool,
    context: BindingContext<'_>,
    catalog: &C,
) -> Option<InsertRows<C::Error>> {
    let target = match &table.relation {
        BoundRelation::Table(table) | BoundRelation::View { table, .. } => table,
        _ => unreachable!("a named INSERT target resolves to a table or view"),
    };
    let scope = Namespace::from_tables(std::slice::from_ref(table));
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
        let width_error = || BindError::ValuesTargetColumnCount(index + 1);
        let row = if empty {
            if explicit || !first_empty {
                InsertRow::Error {
                    prefix: Vec::new(),
                    error: width_error(),
                }
            } else {
                InsertRow::Defaults
            }
        } else if values.len() != columns.len() {
            InsertRow::Error {
                prefix: Vec::new(),
                error: width_error(),
            }
        } else {
            let mut prefix = Vec::with_capacity(columns.len());
            let mut error = None;
            for &position in &column_order {
                let value = &values[position];
                let column = columns[position];
                if value.kind() == NodeKind::Default {
                    prefix.push(AssignmentValue::Default);
                    continue;
                }
                if matches!(column.ty.scalar, sql_types::column::ScalarType::Domain(sql_types::DomainType::Record)) {
                    if let Some(items) = value.row_expression() {
                        let record = record_literal(items, context)?;
                        prefix.push(AssignmentValue::Scalar(record));
                        continue;
                    }
                }
                let operand = OperandInput::read(value, context)?;
                if !is_insert_scalar(&operand, false) {
                    return None;
                }
                match operand.bind(&scope, context, ColumnScope::FieldList, catalog) {
                    Ok(Some(_)) if column.generated => {
                        error = Some(BindError::GeneratedValuesTarget {
                            table: target.name.clone(),
                            column: column.name.clone(),
                        });
                        break;
                    }
                    Ok(Some(value)) => prefix.push(AssignmentValue::Scalar(value)),
                    Ok(None) => return None,
                    Err(diagnostic) => {
                        error = Some(diagnostic);
                        break;
                    }
                }
            }
            if first_empty {
                error = error.or_else(|| Some(width_error()));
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
    let decimal_targets = columns.iter().filter_map(|column| {
        if column.generated || column.ty.scalar != crate::types::ScalarType::CompactDecimal {
            return None;
        }
        let ty = sql_decimal::DecimalType::new(
            column.ty.precision.try_into().ok()?,
            column.ty.scale.try_into().ok()?,
        ).ok()?;
        Some(DecimalTarget { id: column.id, ty })
    }).collect();
    Some(InsertRows { column_order, rows, decimal_targets })
}

// Fold literal ROW constructors into the same external form as record input.
// The target descriptor checks field count and field types at assignment.
fn record_literal(items: &[Node], context: BindingContext<'_>) -> Option<BoundExpr> {
    use parser::LiteralKind;
    let mut bytes = vec![b'('];
    for (slot, item) in items.iter().enumerate() {
        if slot != 0 { bytes.push(b','); }
        let literal = item.as_literal()?;
        match literal.kind {
            LiteralKind::Null => {}
            LiteralKind::Integer | LiteralKind::Unsigned | LiteralKind::Decimal | LiteralKind::Float =>
                bytes.extend_from_slice(literal.text),
            LiteralKind::String => {
                let quote = literal.text.is_empty() || literal.text.iter().any(|c|
                    matches!(c, b',' | b'(' | b')' | b'"' | b'\\') || c.is_ascii_whitespace());
                if quote { bytes.push(b'"'); }
                for &c in literal.text {
                    if matches!(c, b'"' | b'\\') { bytes.push(c); }
                    bytes.push(c);
                }
                if quote { bytes.push(b'"'); }
            }
            _ => return None,
        }
    }
    bytes.push(b')');
    crate::scalar::text_literal(std::borrow::Cow::Owned(bytes), context.connection_collation,
        context.utf8_connection, crate::LiteralForm::Text)
}

fn is_insert_scalar(operand: &OperandInput<'_>, allow_predicate: bool) -> bool {
    use crate::predicate::PredicateInput;
    match operand {
        OperandInput::Constant(_)
        | OperandInput::TemporalLiteral(..)
        | OperandInput::Parameter(_)
        | OperandInput::Column(_)
        | OperandInput::DefaultColumn(_)
        | OperandInput::InsertedColumn(_) => true,
        OperandInput::Arithmetic(_, operands) => operands
            .iter()
            .all(|operand| is_insert_scalar(operand, allow_predicate)),
        OperandInput::Bitwise(_, operands) | OperandInput::Round(_, operands) | OperandInput::IfNull(_, operands) | OperandInput::Coalesce(operands) | OperandInput::NullIf(_, operands)
        | OperandInput::StringEdit(parser::expression::StringEditFunction::Substring, _, operands)
        | OperandInput::CharsetFunction { values: operands, .. }
        | OperandInput::MapCall(_, operands)
        | OperandInput::ArrayCall(_, operands)
        | OperandInput::VectorCall(_, _, operands) => operands
            .iter()
            .all(|operand| is_insert_scalar(operand, allow_predicate)),
        OperandInput::ArrayLambda(lambda) => lambda.operands().all(|operand| is_insert_scalar(operand, true)),
        OperandInput::Cast { value, .. } | OperandInput::Collate { value, .. } => is_insert_scalar(value, allow_predicate),
        OperandInput::NumericSigns(value, _) | OperandInput::WeightString(value, _) =>
            is_insert_scalar(value, allow_predicate),
        OperandInput::Case(case) => case.operands().all(|operand| is_insert_scalar(operand, true)),
        OperandInput::Predicate(predicate) if allow_predicate => {
            !matches!(predicate.as_ref(), PredicateInput::Exists(_) | PredicateInput::QueryComparison(..))
                && !predicate.any_operand(|operand| !is_insert_scalar(operand, true))
        }
        _ => false,
    }
}
