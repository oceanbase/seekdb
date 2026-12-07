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

//! SQL text queries over one ordinary, versioned table.

use std::{num::NonZeroUsize, sync::atomic::AtomicBool};
use sql_executor::{BatchSource, Limit, Scan};
use physical_plan::{LimitPlan, ProjectPlan};

use sql_parser::{IndexHintKind, Node};
use sql_scalar::{ColumnDesc, NodeId, Program, Row, RowLayout, Value};
use sql_types::{CollationCoercibility, IntegerType, IntegerWidth, SqlType, TextCollation, TextType};

use crate::catalog::{self, CatalogSnapshot, ColumnVisibility, RelationLookup, TableName};
use crate::native_bridge::ffi::{
    NativeColumnDefinition, NativeColumnType, NativePointColumn, NativeTextCell, NativeTextColumn,
    NativeTextResult, NativeTextRow,
};
use crate::native_catalog::{Access, CatalogError, Session, Table, name_matches};
use crate::native_program::{Lowering, ProgramError};
use crate::native_transaction::{ExecutionError, IndexStorage, RowSelection, Statement};
use crate::native_transaction::storage::{RowRef, logical_type};
use crate::predicate::{Comparison, Predicate};
use crate::types::{BINARY_COLLATION, ScalarType, UTF8MB4_GENERAL_CI};
use crate::{BindError, ColumnType, Expression, LiteralForm, ParameterFacts, ParameterLookup, ProjectionTemplate, QueryContext, ValueRef};

pub(crate) enum QueryError {
    Unsupported,
    UnknownColumn,
    Catalog(CatalogError),
    Program(ProgramError),
}

impl From<CatalogError> for QueryError {
    fn from(error: CatalogError) -> Self { Self::Catalog(error) }
}

impl From<ProgramError> for QueryError {
    fn from(error: ProgramError) -> Self { Self::Program(error) }
}

pub(crate) struct ReadPlan {
    table: Table,
    root: LimitPlan<ProjectPlan<AccessPath>>,
    fields: Vec<NativeTextColumn>,
}

type AccessPath = physical_plan::TableAccess<IndexStorage>;

pub(crate) struct BindingSnapshot<'a> {
    pub(crate) table: &'a Table,
    pub(crate) columns: Vec<catalog::Column>,
}

impl CatalogSnapshot for BindingSnapshot<'_> {
    type Error = CatalogError;

    fn read_tables(&self, names: &[TableName<'_>]) -> Vec<Result<RelationLookup, CatalogError>> {
        let (database, table_name) = self.table.names();
        names.iter().map(|name| {
            Ok(if name_matches(false, database, name.database) && name_matches(false, table_name, name.name) {
                RelationLookup::Table(catalog::Table {
                    id: self.table.id(), version: self.table.version(), has_triggers: false,
                    columns: self.columns.clone(),
                })
            } else {
                RelationLookup::Missing
            })
        }).collect()
    }
}

impl ParameterFacts for BindingSnapshot<'_> {
    fn parameter(&self, _index: usize) -> ParameterLookup { ParameterLookup::Missing }
    fn projection_template(&self, _projection: &Node) -> Option<ProjectionTemplate> { None }
}

pub(crate) fn literal_limit(query: sql_parser::query::Query<'_>) -> Result<u64, QueryError> {
    Ok(match query.limit() {
        None => u64::MAX,
        Some(limit) if limit.offset.is_none() => limit.count.literal()
            .filter(|value| matches!(value.kind, sql_parser::LiteralKind::Integer | sql_parser::LiteralKind::Unsigned))
            .ok_or(QueryError::Unsupported)?.integer,
        _ => return Err(QueryError::Unsupported),
    })
}

pub(crate) fn bind(session: &Session, node: &Node, sql: &[u8]) -> Result<ReadPlan, QueryError> {
    let query = node.as_query().filter(|query| query.has_only_projection_source_filter_limit()).ok_or(QueryError::Unsupported)?;
    let parallel = match query.hints() {
        [] => false,
        [hint] if hint.explicit_parallel_hint_degree() == Some(2) => true,
        _ => return Err(QueryError::Unsupported),
    };
    let limit = literal_limit(query)?;
    let [source] = query.sources() else { return Err(QueryError::Unsupported); };
    let source = source.as_named_query_table().filter(|source| source.sampling.is_none()
        && source.snapshot.is_none() && source.partitions.is_empty()).ok_or(QueryError::Unsupported)?;
    let mut catalog = session.catalog()?;
    let table = catalog.resolve(source.database.map(Node::as_text), source.name.as_text(), Access::Select)?;
    catalog.require_base_storage(&table, true)?;
    let mut columns = catalog.columns(&table)?;
    columns.sort_by_key(|column| (column.key_position == 0, column.key_position, column.id));
    let mut binding = columns.iter().map(binding_column).collect::<Result<Vec<_>, _>>()?;
    // The binder expands stars in declaration order. The evaluator instead
    // reads inputs in physical projection order and addresses them by ID.
    binding.sort_by_key(|column| column.id);
    let (database, table_name) = table.names();
    let snapshot = BindingSnapshot { table: &table, columns: binding };
    let context = QueryContext { native_parallel_hint: parallel, default_database: database, ..QueryContext::default() };
    let bound = crate::bind_query(node, sql, context, &snapshot).map_err(binding_error)?
        .ok_or(QueryError::Unsupported)?;
    let ids = columns.iter().map(|column| u64::try_from(column.id)).collect::<Result<Vec<_>, _>>()
        .map_err(|_| QueryError::Catalog(CatalogError::InvalidSnapshot))?;
    let key_id = columns.first().filter(|column| column.key_position == 1).map(|column| column.id as u64);
    let selection = plan_access(&mut catalog, &table, &bound.filter, key_id, source.index_hints)?;
    let selection = if parallel && matches!(selection, AccessPath::Base(RowSelection::Full)) { AccessPath::ParallelScan } else { selection };
    let mut lowering = Lowering::new(&ids);
    let filter = bound.filter.iter().map(|predicate| lowering.predicate(predicate)).collect::<Result<_, _>>()?;
    let output = RowLayout::new(bound.projection.iter().map(|item| output_column(&item.expression))
        .collect::<Result<_, _>>()?);
    let mut projection = Vec::with_capacity(output.len());
    let mut fields = Vec::with_capacity(output.len());
    for (slot, item) in bound.projection.into_iter().enumerate() {
        let column = output.column(slot).ok_or(QueryError::Unsupported)?;
        let (kind, size, unsigned) = wire_type(column.ty)?;
        projection.push(lowering.expression(&item.expression)?);
        fields.push(NativeTextColumn {
            kind, is_unsigned: unsigned,
            field: NativePointColumn {
                database: database.to_vec(), table: source.alias.map_or(table_name, Node::as_text).to_vec(),
                original_table: table_name.to_vec(), name: item.display_name.into_owned(),
                original_name: item.source_name.into_owned(), size, nullable: column.nullable,
            },
        });
    }
    let expressions = lowering.finish()?;
    let project = physical_plan::Projection { expressions, filter, projection, output };
    let root = LimitPlan { count: limit, input: ProjectPlan { input: selection, project } };
    Ok(ReadPlan { table, root, fields })
}

fn plan_access(
    catalog: &mut crate::native_catalog::Catalog<'_>, table: &Table,
    predicates: &[Predicate], base_key: Option<u64>, hints: &[Node],
) -> Result<AccessPath, QueryError> {
    use sql_parser::query::{index_hint_kind, index_hint_names};
    let hint = match hints {
        [] => None,
        [hint] => Some((index_hint_kind(hint), index_hint_names(hint))),
        _ => return Err(QueryError::Unsupported),
    };
    let base = choose_access(predicates, base_key);
    let forced = hint.is_some_and(|(kind, _)| kind == IndexHintKind::Force);
    if matches!(base, RowSelection::PrimaryKey(_)) && hint.is_none() {
        return Ok(AccessPath::Base(base));
    }
    let allowed = |name: &[u8]| {
        hint.is_none_or(|(kind, names)| {
            let listed = names.iter().any(|candidate| name_matches(false, candidate.as_text(), name));
            if kind == IndexHintKind::Ignore { !listed } else { listed }
        })
    };
    if let Some(base_key) = base_key {
        for fact in catalog.indexes(table)? {
            if !allowed(&fact.name) {
                continue;
            }
            if let Some(storage) = Statement::index_storage(catalog, fact, base_key)? {
                if let Some(value) = equality_value(predicates, storage.key_column) {
                    return Ok(AccessPath::Index { storage, value });
                }
            }
        }
    }
    if forced {
        return Err(QueryError::Unsupported);
    }
    Ok(AccessPath::Base(if allowed(b"PRIMARY") { base } else { RowSelection::Full }))
}

fn equality_value(predicates: &[Predicate], column_id: u64) -> Option<Value> {
    for predicate in predicates {
        if let Predicate::Compare { operator: Comparison::Equal, left, right } = predicate {
            for (column, expression) in [(left, right), (right, left)] {
                let Expression::Column(ValueRef::Column(column)) = column else { continue; };
                if column.id != column_id {
                    continue;
                }
                match expression {
                    Expression::SignedInteger { value, .. } => return Some(Value::Signed(*value)),
                    Expression::Literal(literal) if column.ty.scalar == ScalarType::Varchar
                        && column.ty.collation == literal.ty.collation => {
                        if literal.ty.collation == BINARY_COLLATION && matches!(literal.form, LiteralForm::Hex | LiteralForm::Text) {
                            return Some(Value::Binary(literal.bytes.as_ref().into()));
                        }
                        if literal.ty.collation == UTF8MB4_GENERAL_CI && literal.form == LiteralForm::Text {
                            return Some(Value::Text(literal.bytes.as_ref().into(),
                                TextType::utf8mb4(TextCollation::Utf8mb4GeneralCi, CollationCoercibility::Coercible)));
                        }
                    }
                    _ => {}
                }
            }
        }
    }
    None
}

pub(crate) fn binding_error(error: BindError<CatalogError>) -> QueryError {
    match error {
        BindError::UnknownColumn(..) => QueryError::UnknownColumn,
        BindError::Catalog(error) => QueryError::Catalog(error),
        _ => QueryError::Unsupported,
    }
}

pub(crate) fn binding_column(column: &NativeColumnDefinition) -> Result<catalog::Column, QueryError> {
    let scalar = match column.data_type {
        NativeColumnType::Varbinary | NativeColumnType::Utf8mb4GeneralCi => ScalarType::Varchar,
        kind => ScalarType::Integer(IntegerType::Signed(kind.signed_width().ok_or(QueryError::Unsupported)?)),
    };
    let text = column.data_type == NativeColumnType::Utf8mb4GeneralCi;
    Ok(catalog::Column {
        id: u64::try_from(column.id).map_err(|_| QueryError::Catalog(CatalogError::InvalidSnapshot))?,
        name: column.name.clone(), generated: column.generated, auto_increment: column.storage.autoincrement,
        visibility: if column.visible { ColumnVisibility::Visible } else { ColumnVisibility::Invisible },
        not_null_for_read: !column.nullable,
        ty: ColumnType {
            scalar, nullable: column.nullable, precision: column.storage.precision, scale: column.storage.scale,
            length: i32::try_from(column.size).map_err(|_| QueryError::Catalog(CatalogError::InvalidSnapshot))?,
            length_in_characters: text, collation: if text { UTF8MB4_GENERAL_CI } else { BINARY_COLLATION },
        },
    })
}

pub(crate) fn choose_access(filter: &[Predicate], key_id: Option<u64>) -> RowSelection {
    for predicate in filter {
        if let Predicate::Compare { operator: Comparison::Equal, left, right } = predicate {
            for (column, value) in [(left, right), (right, left)] {
                if let Expression::Column(ValueRef::Column(column)) = column {
                    if Some(column.id) == key_id {
                        if let Expression::SignedInteger { value, .. } = value {
                            return RowSelection::PrimaryKey(*value);
                        }
                    }
                }
            }
        }
    }
    RowSelection::Full
}

pub(crate) fn output_column(expression: &Expression) -> Result<ColumnDesc, QueryError> {
    let signed = SqlType::Integer(IntegerType::Signed(IntegerWidth::Bits64));
    let unsigned = SqlType::Integer(IntegerType::Unsigned(IntegerWidth::Bits64));
    let result = |ty, nullable| Ok(ColumnDesc { ty, nullable });
    let ty = match expression {
        Expression::Column(column) => column.ty(),
        Expression::Literal(literal) => literal.ty,
        Expression::Arithmetic(arithmetic) => arithmetic.ty.ok_or(QueryError::Unsupported)?,
        Expression::SignedInteger { .. } | Expression::Boolean(_) => return result(signed, false),
        Expression::UnsignedInteger { .. } => return result(unsigned, false),
        Expression::Predicate(_) | Expression::Negate(_) => return result(signed, true),
        Expression::Null => return result(SqlType::Null, true),
        _ => return Err(QueryError::Unsupported),
    };
    let coercibility = if matches!(expression, Expression::Literal(_)) {
        CollationCoercibility::Coercible
    } else {
        CollationCoercibility::Implicit
    };
    let logical = match ty.scalar {
        ScalarType::Integer(IntegerType::Signed(width)) => Some(SqlType::Integer(IntegerType::Signed(width))),
        ScalarType::Varchar if ty.collation == UTF8MB4_GENERAL_CI =>
            logical_type(NativeColumnType::Utf8mb4GeneralCi, ty.length as u32, coercibility),
        ScalarType::Varchar if ty.collation == BINARY_COLLATION =>
            logical_type(NativeColumnType::Varbinary, ty.length as u32, coercibility),
        _ => return Err(QueryError::Unsupported),
    };
    result(logical.ok_or(QueryError::Unsupported)?, ty.nullable)
}

pub(crate) fn wire_type(ty: SqlType) -> Result<(NativeColumnType, u32, bool), QueryError> {
    Ok(match ty {
        SqlType::Null => (NativeColumnType::Other, 0, false),
        SqlType::Integer(ty) => {
            let (width, unsigned) = match ty {
                IntegerType::Signed(width) => (width, false),
                IntegerType::Unsigned(width) => (width, true),
            };
            let (kind, size) = NativeColumnType::signed_column(width);
            (kind, size, unsigned)
        }
        SqlType::Varchar(ty) => (NativeColumnType::Utf8mb4GeneralCi, ty.max_chars.saturating_mul(4), false),
        SqlType::Varbinary(ty) => (NativeColumnType::Varbinary, ty.max_bytes, false),
        _ => return Err(QueryError::Unsupported),
    })
}

pub(crate) fn matches_filter(program: &Program, filter: &[NodeId], row: &impl Row) -> Result<bool, ExecutionError> {
    sql_executor::matches_filter(program, filter, row).map_err(scalar_error)
}

impl ReadPlan {
    pub(crate) fn explain(self, out: &mut NativeTextResult) {
        let (access, key) = match &self.root.input.input {
            AccessPath::ParallelScan => (&b"PARALLEL TABLE SCAN"[..], None),
            AccessPath::Base(RowSelection::PrimaryKey(_)) => (&b"PRIMARY KEY LOOKUP"[..], Some(b"PRIMARY".as_slice())),
            AccessPath::Base(RowSelection::Full) => (&b"TABLE SCAN"[..], None),
            AccessPath::Index { storage, .. } => (&b"SECONDARY INDEX LOOKUP"[..], Some(storage.fact.name.as_slice())),
        };
        let (_, table) = self.table.names();
        for name in [b"access".as_slice(), b"table", b"key"] {
            out.columns.push(NativeTextColumn {
                kind: NativeColumnType::Utf8mb4GeneralCi, is_unsigned: false,
                field: NativePointColumn {
                    database: Vec::new(), table: Vec::new(), original_table: Vec::new(),
                    name: name.to_vec(), original_name: Vec::new(), size: 256, nullable: name == b"key",
                },
            });
        }
        out.rows.push(NativeTextRow { cells: [Some(access), Some(table), key].into_iter().map(|value| {
            NativeTextCell { is_null: value.is_none(), bytes: value.unwrap_or_default().to_vec() }
        }).collect() });
    }

    pub(crate) fn execute(
        self, statement: &mut Statement<'_, '_>, mut response_budget: usize, out: &mut NativeTextResult, closed: Option<&AtomicBool>,
    ) -> Result<(), ExecutionError> {
        let Self { table, root, fields } = self;
        let LimitPlan { count: limit, input: ProjectPlan { input: selection, project } } = root;
        let storage = statement.prepare_storage(&table, Access::Select)?;

        let qualify = |row: RowRef<'_>, budget: &mut usize| {
            check_open(closed)?;
            if matches_filter(&project.expressions, &project.filter, &row)? {
                Ok(Some(encode_row(&project, &row, budget)?))
            } else {
                Ok(None)
            }
        };
        if limit != 0 {
            match selection {
                AccessPath::ParallelScan => statement.with_parallel_scan(&storage, closed, |source| {
                    let root = sql_executor::FilterProject { input: source, evaluate: |row: sql_scalar::OwnedRow<'_>| {
                        if matches_filter(&project.expressions, &project.filter, &row)? {
                            Ok(Some(encode_row(&project, &row, &mut response_budget)?))
                        } else { Ok(None) }
                    }};
                    drain(root, limit, out)
                })?,
                AccessPath::Base(selection) => {
                    let read = crate::native_transaction::ReadStatement::new(statement);
                    let mut cursor = read.scan(&storage, selection)?;
                    let source = Scan(|| loop {
                        let Some(row) = cursor.advance()? else { return Ok(None) };
                        if let Some(row) = qualify(row, &mut response_budget)? { return Ok(Some(row)); }
                    });
                    drain(source, limit, out)?;
                }
                AccessPath::Index { storage: index, value } => {
                    let read = crate::native_transaction::ReadStatement::new(statement);
                    let mut keys = read.index(&storage, &index, &value)?;
                    let source = Scan(|| loop {
                        check_open(closed)?;
                        let Some(entry) = keys.advance()? else { return Ok(None) };
                        let sql_scalar::ValueRef::Signed(key) = entry.value(1).map_err(scalar_error)? else {
                            return Err(ExecutionError::InvalidHandle);
                        };
                        let mut point = read.scan(&storage, RowSelection::PrimaryKey(key))?;
                        if let Some(row) = point.advance()? {
                            if let Some(row) = qualify(row, &mut response_budget)? { return Ok(Some(row)); }
                        }
                    });
                    drain(source, limit, out)?;
                }
            }
        }
        out.columns = fields;
        Ok(())
    }
}

pub(crate) fn check_open(closed: Option<&AtomicBool>) -> Result<(), ExecutionError> {
    if crate::native_connection::disconnected(closed) {
        Err(ExecutionError::Engine(crate::native_connection::QUERY_INTERRUPTED))
    } else {
        Ok(())
    }
}

pub(crate) fn drain(input: impl BatchSource<Row = NativeTextRow, Error = ExecutionError>, limit: u64, out: &mut NativeTextResult) -> Result<(), ExecutionError> {
    let mut root = Limit::new(input, limit);
    while let Some(rows) = root.next_batch(NonZeroUsize::new(64).unwrap())? {
        out.rows.extend(rows);
    }
    Ok(())
}

pub(crate) fn encode_row(project: &physical_plan::Projection, row: &impl Row, response_budget: &mut usize) -> Result<NativeTextRow, ExecutionError> {
    let row_overhead = std::mem::size_of::<NativeTextRow>()
        + std::mem::size_of::<NativeTextCell>() * project.projection.len();
    *response_budget = response_budget.checked_sub(row_overhead)
        .ok_or(ExecutionError::ResultTooLarge)?;
    let mut cells = Vec::with_capacity(project.output.len());
    for value in sql_executor::project(project, row) {
        let value = value.map_err(scalar_error)?;
        let cell = match value {
            Value::Null => NativeTextCell { is_null: true, bytes: Vec::new() },
            Value::Signed(value) => NativeTextCell { is_null: false, bytes: value.to_string().into_bytes() },
            Value::Unsigned(value) => NativeTextCell { is_null: false, bytes: value.to_string().into_bytes() },
            Value::Text(value, _) | Value::Binary(value) => {
                *response_budget = response_budget.checked_sub(value.len())
                    .ok_or(ExecutionError::ResultTooLarge)?;
                cells.push(NativeTextCell { is_null: false, bytes: value.to_vec() });
                continue;
            }
            _ => return Err(ExecutionError::InvalidHandle),
        };
        *response_budget = response_budget.checked_sub(cell.bytes.len())
            .ok_or(ExecutionError::ResultTooLarge)?;
        cells.push(cell);
    }
    Ok(NativeTextRow { cells })
}

pub(crate) fn scalar_error(error: sql_scalar::Error) -> ExecutionError {
    use sql_scalar::Error;
    ExecutionError::Engine(match error {
        Error::Overflow { .. } | Error::UnsignedOverflow { .. } | Error::SignedSubtractOverflow { .. }
        | Error::MixedIntegerOverflow { .. } | Error::NegationOverflow => -4157,
        Error::SignedOutOfRange { .. } | Error::UnsignedOutOfRange { .. } | Error::IntegerDomainOutOfRange => -4224,
        Error::StringTooLong | Error::ValueTooLong => -5167,
        Error::TypeMismatch | Error::ProgramLimit => -4007,
        _ => -4016,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{ColumnRef, RelationId};
    use sql_scalar::{TextCollation, TextType, CollationCoercibility};

    #[test]
    fn shared_scalar_program_filters_text_and_projects_by_physical_id() {
        let text = |id| {
            Expression::Column(ValueRef::Column(ColumnRef {
                relation: RelationId(0), id, generated: false,
                ty: ColumnType {
                    scalar: ScalarType::Varchar, nullable: true, precision: -1, scale: -1,
                    length: 20, length_in_characters: true, collation: UTF8MB4_GENERAL_CI,
                },
            }))
        };
        let text_type = TextType::utf8mb4(TextCollation::Utf8mb4GeneralCi, CollationCoercibility::Implicit);
        let mut compiler = Lowering::new(&[19, 21, 16]);
        let equivalent = compiler.predicate(&Predicate::Compare {
            operator: Comparison::Equal, left: text(16), right: text(21),
        }).unwrap();
        let projection = compiler.expression(&text(16)).unwrap();
        let program = compiler.finish().unwrap();
        let row = [Value::Signed(5), Value::Text(b"e"[..].into(), text_type),
            Value::Text("É ".as_bytes().into(), text_type)];
        assert_eq!(program.evaluate(equivalent, &row).unwrap().truth(), Ok(sql_scalar::Truth::True));
        assert_eq!(program.evaluate(projection, &row).unwrap(), row[2]);
    }
}
