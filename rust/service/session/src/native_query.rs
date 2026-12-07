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

use physical_plan::ReadSource;
use crate::select::Plan;

use sql_parser::{IndexHintKind, Node};
use row_data::{Row, Value};
use sql_scalar::{NodeId, Program};
use sql_types::{IntegerType, SqlType};

use catalog_metadata::{self as catalog, ColumnType, ColumnVisibility, RelationLookup, TableName};
use sql_binding::catalog::CatalogSnapshot;
use crate::native_bridge::ffi::{
    NativeColumnDefinition, NativeColumnType, NativePointColumn, NativeTextCell, NativeTextColumn,
    NativeTextResult, NativeTextRow,
};
use crate::native_catalog::{CatalogError, Table, name_matches};
use sql_codegen::ProgramError;
use crate::native_transaction::{ExecutionError, IndexStorage, RowSelection, Statement};
use sql_binding::types::{BINARY_COLLATION, ScalarType, UTF8MB4_GENERAL_CI};
use sql_binding::{BindError, ParameterFacts, ParameterLookup, ProjectionTemplate};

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

impl From<sql_optimizer::Unsupported> for QueryError {
    fn from(_: sql_optimizer::Unsupported) -> Self { Self::Unsupported }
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

pub(crate) fn plan(
    catalog: &mut crate::native_catalog::Catalog<'_>, input: crate::select::Input,
    index_hints: &[Node], bound: sql_logical_plan::LogicalQuery<'_>, parallel: bool,
) -> Result<Plan, QueryError> {
    let crate::select::Input { table, alias, slots: ids, key_id, .. } = input;
    use sql_parser::query::{index_hint_kind, index_hint_names};
    let hint = match index_hints {
        [] => None,
        [hint] => Some((index_hint_kind(hint), index_hint_names(hint))),
        _ => return Err(QueryError::Unsupported),
    };
    let allowed = |name: &[u8]| {
        hint.is_none_or(|(kind, names)| {
            let listed = names.iter().any(|candidate| name_matches(false, candidate.as_text(), name));
            if kind == IndexHintKind::Ignore { !listed } else { listed }
        })
    };
    let policy = match hint {
        None => sql_optimizer::IndexPolicy::Automatic,
        Some((IndexHintKind::Force, _)) => sql_optimizer::IndexPolicy::ForceIndex,
        _ if allowed(b"PRIMARY") => sql_optimizer::IndexPolicy::AllowPrimary,
        _ => sql_optimizer::IndexPolicy::ExcludePrimary,
    };
    let optimized = sql_optimizer::optimize_table(bound, key_id, policy, parallel, |filter, base_key| {
        for fact in catalog.indexes(&table)? {
            if allowed(&fact.name) {
                if let Some(storage) = Statement::index_storage(catalog, fact, base_key)? {
                    if let Some(value) = sql_optimizer::index_search_key(filter, storage.key_column) {
                        return Ok::<_, QueryError>(Some((storage, value)));
                    }
                }
            }
        }
        Ok(None)
    })?;
    let sql_codegen::GeneratedQuery { root, projection } =
        sql_codegen::generate(optimized, [(table, &ids)])?;
    let ReadSource::Table { table, .. } = &root.input.input else { return Err(QueryError::Unsupported) };
    let (database, table_name) = table.names();
    let mut fields = Vec::with_capacity(projection.len());
    for (slot, item) in projection.into_iter().enumerate() {
        let column = root.input.project.output.column(slot).ok_or(QueryError::Unsupported)?;
        let (kind, size, unsigned) = wire_type(column.ty)?;
        fields.push(NativeTextColumn {
            kind, is_unsigned: unsigned,
            field: NativePointColumn {
                database: database.to_vec(), table: alias.clone(),
                original_table: table_name.to_vec(), name: item.display_name.into_owned(),
                original_name: item.source_name.into_owned(), size, nullable: column.nullable,
            },
        });
    }
    Ok(Plan { root, fields })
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
    program.matches_filter(filter, row).map_err(scalar_error)
}

impl Plan {
    pub(crate) fn explain(self, out: &mut NativeTextResult) -> Result<(), QueryError> {
        let ReadSource::Table { table, access } = &self.root.input.input else { return Err(QueryError::Unsupported) };
        let (access, key) = match access {
            AccessPath::ParallelScan => (&b"PARALLEL TABLE SCAN"[..], None),
            AccessPath::Base(RowSelection::PrimaryKey(_)) => (&b"PRIMARY KEY LOOKUP"[..], Some(b"PRIMARY".as_slice())),
            AccessPath::Base(RowSelection::Full) => (&b"TABLE SCAN"[..], None),
            AccessPath::Index { storage, .. } => (&b"SECONDARY INDEX LOOKUP"[..], Some(storage.fact.name.as_slice())),
        };
        let (_, table) = table.names();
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
        Ok(())
    }
}

pub(crate) struct TextEncoder(pub(crate) usize);

impl sql_executor::RowEncoder for TextEncoder {
    type Output = NativeTextRow;
    type Error = ExecutionError;

    fn encode(&mut self, layout: &row_data::RowLayout, values: impl Iterator<Item = Result<Value, sql_scalar::Error>>)
        -> Result<NativeTextRow, ExecutionError>
    {
        let overhead = std::mem::size_of::<NativeTextRow>() + std::mem::size_of::<NativeTextCell>() * layout.len();
        self.0 = self.0.checked_sub(overhead).ok_or(ExecutionError::ResultTooLarge)?;
        let mut cells = Vec::with_capacity(layout.len());
        for value in values {
            let cell = match value? {
                Value::Null => NativeTextCell { is_null: true, bytes: Vec::new() },
                Value::Signed(value) => NativeTextCell { is_null: false, bytes: value.to_string().into_bytes() },
                Value::Unsigned(value) => NativeTextCell { is_null: false, bytes: value.to_string().into_bytes() },
                Value::Text(value, _) | Value::Binary(value) => {
                    self.0 = self.0.checked_sub(value.len()).ok_or(ExecutionError::ResultTooLarge)?;
                    cells.push(NativeTextCell { is_null: false, bytes: value.to_vec() });
                    continue;
                }
                _ => return Err(ExecutionError::InvalidHandle),
            };
            self.0 = self.0.checked_sub(cell.bytes.len()).ok_or(ExecutionError::ResultTooLarge)?;
            cells.push(cell);
        }
        Ok(NativeTextRow { cells })
    }
}

impl From<sql_scalar::Error> for ExecutionError {
    fn from(error: sql_scalar::Error) -> Self { scalar_error(error) }
}

pub(crate) fn scalar_error(error: impl Into<sql_scalar::Error>) -> ExecutionError {
    use sql_scalar::Error;
    ExecutionError::Engine(match error.into() {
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
    use sql_binding::{ColumnRef, Comparison, Expression, Predicate, RelationId, ValueRef};
    use sql_codegen::Lowering;
    use sql_types::{TextCollation, TextType, CollationCoercibility};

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
        assert_eq!(program.evaluate(equivalent, &row).unwrap().truth(), Ok(row_data::Truth::True));
        assert_eq!(program.evaluate(projection, &row).unwrap(), row[2]);
    }
}
