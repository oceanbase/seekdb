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

//! Adapt an authenticated session to SELECT planning and result delivery.

use parser::{query::NamedTable, Node};
use sql::{ReadCatalog, ReadTable, SelectColumn, SelectPlan};

use crate::native_bridge::ffi::{NativePointColumn, NativeTextCell, NativeTextColumn, NativeTextRow};
use crate::native_catalog::{Access, Catalog, CatalogError, Session, Table};
use crate::native_transaction::{ExecutionError, IndexStorage, ReadStatement, Statement};
use super::{binding::binding_column, output::wire_type, QueryError};

pub(crate) type Plan = SelectPlan<Table, IndexStorage, NativeTextColumn>;

pub(crate) fn execute(
    plan: Plan,
    statement: &mut Statement<'_, '_>,
    budget: usize,
    encoder: &mut impl executor::RowEncoder<Output = NativeTextRow, Error = ExecutionError>,
    closed: Option<&std::sync::atomic::AtomicBool>,
    emit: impl FnMut(&[NativeTextColumn], Vec<NativeTextRow>) -> Result<(), ExecutionError>,
) -> Result<Vec<NativeTextColumn>, ExecutionError> {
    let mut reader = ReadStatement::new(statement, closed);
    let row_upper_bound = plan.columns.iter().fold(std::mem::size_of::<NativeTextRow>(), |bytes, field| {
        bytes.saturating_add(std::mem::size_of::<NativeTextCell>())
            .saturating_add((field.field.size as usize).max(22))
    });
    let max_rows = std::num::NonZeroUsize::new((budget / row_upper_bound).clamp(1, 64)).unwrap();
    plan.execute_encoded(&mut reader, encoder, max_rows, emit)
}

pub(crate) fn prepare(session: &Session, node: &Node, source: &[u8]) -> Result<Plan, QueryError> {
    sql::prepare_select(session.database_name(), node, source, || session.catalog().map(AuthorizedCatalog))?
        .map_columns(wire_column)
}

fn wire_column(column: SelectColumn) -> Result<NativeTextColumn, QueryError> {
    let (kind, size, is_unsigned) = wire_type(column.descriptor.ty)?;
    Ok(NativeTextColumn {
        kind,
        is_unsigned,
        field: NativePointColumn {
            database: column.database, table: column.table, original_table: column.original_table,
            name: column.name, original_name: column.original_name, size, nullable: column.descriptor.nullable,
        },
    })
}

struct AuthorizedCatalog<'a>(Catalog<'a>);

impl ReadCatalog for AuthorizedCatalog<'_> {
    type Table = Table;
    type Index = IndexStorage;
    type Error = CatalogError;

    fn resolve(&mut self, source: &NamedTable<'_>) -> Result<ReadTable<Table>, QueryError> {
        let table = self.0.resolve(
            source.database.map(Node::as_text),
            source.name.as_text(),
            Access::Select,
        )?;
        let mut physical = self.0.columns(&table)?;
        let ann_indexes = if physical.iter().any(|column| {
            column.visible && column.data_type == crate::native_bridge::ffi::NativeColumnType::Other
        }) {
            self.0.ann_indexes(&table)?
        } else {
            Vec::new()
        };
        physical.sort_by_key(|c| (c.key_position == 0, c.key_position, c.id));
        let key_id = physical
            .first()
            .filter(|c| c.key_position == 1)
            .map(|c| c.id as u64);
        let mut columns = Vec::with_capacity(physical.len());
        let mut ordinary_columns = true;
        let mut fulltext_columns = true;
        for column in &physical {
            let bound = match binding_column(column) {
                Ok(bound) => bound,
                Err(QueryError::Unsupported) => {
                    ordinary_columns = false;
                    fulltext_columns &= !column.visible;
                    let vector = ann_indexes.iter()
                        .find(|index| Some(index.column) == u64::try_from(column.id).ok());
                    match vector {
                        Some(index) => super::binding::binding_vector_column(column, index.dimension)?,
                        None => super::binding::binding_typed_column(column, sql_types::column::ScalarType::Untyped)?,
                    }
                }
                Err(error) => return Err(error),
            };
            columns.push(bound);
        }
        let slots = columns.iter().map(|c| c.id).collect();
        columns.sort_by_key(|c| c.id);
        let (database, name) = table.names();
        Ok(ReadTable {
            columns: catalog_metadata::Table {
                id: table.id(), version: table.version(), has_triggers: false, columns,
            },
            database: database.to_vec(),
            name: name.to_vec(),
            handle: table,
            slots,
            primary_key: key_id,
            ann_indexes,
            ordinary_columns,
            fulltext_columns,
        })
    }

    fn require_base_storage(&mut self, table: &Table) -> Result<(), CatalogError> {
        self.0.require_base_storage(table, true).map(|_| ())
    }

    fn fulltext_indexes(&mut self, table: &Table) -> Result<Vec<optimizer::FulltextIndex>, CatalogError> {
        self.0.fulltext_indexes(table)
    }

    fn find_index<V>(
        &mut self, table: &Table, primary: u64,
        allowed: impl Fn(&[u8]) -> bool,
        mut match_column: impl FnMut(u64) -> Option<V>,
    ) -> Result<Option<(IndexStorage, V)>, CatalogError> {
        for fact in self.0.indexes(table)? {
            if allowed(&fact.name) {
                if let Some(index) = Statement::index_storage(&self.0, fact, primary)? {
                    if let Some(value) = match_column(index.key_column) {
                        return Ok(Some((index, value)));
                    }
                }
            }
        }
        Ok(None)
    }
}

#[cfg(test)]
mod tests {
    use binding::{ColumnRef, Comparison, Expression, Predicate, RelationId, ValueRef};
    use sql_types::column::{ColumnType, ScalarType, UTF8MB4_GENERAL_CI};
    use row_data::Value;
    use codegen::Lowering;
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
