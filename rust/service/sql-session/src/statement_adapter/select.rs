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

use sql_engine::{QuerySource, ReadCatalog, ReadTable, CompiledQuery, TableReference};

use crate::native_catalog::{Access, Catalog, CatalogError, Session, Table, TableMetadata};
use crate::native_transaction::{IndexStorage, Statement};
use super::{columns::catalog_column, StatementError};

pub(crate) type Plan = CompiledQuery<Table, IndexStorage>;

pub(crate) fn prepare(
    session: &Session, query: QuerySource<'_>, parameters: bool,
) -> Result<CompiledQuery<Table, IndexStorage>, StatementError> {
    sql_engine::prepare_select(session.database_name(), query, parameters, || session.catalog().map(SelectCatalog))
}

struct SelectCatalog<'a>(Catalog<'a>);

impl ReadCatalog for SelectCatalog<'_> {
    type Metadata = TableMetadata;
    type Table = Table;
    type Index = IndexStorage;
    type Error = CatalogError;

    fn lookup_table(&mut self, source: TableReference<'_>) -> Result<ReadTable<TableMetadata>, StatementError> {
        let table = self.0.lookup_table(source.database, source.name)?;
        let mut physical = self.0.columns_at(table.id(), table.version())?;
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
            let bound = match catalog_column(column) {
                Ok(bound) => bound,
                Err(StatementError::Unsupported) => {
                    ordinary_columns = false;
                    fulltext_columns &= !column.visible;
                    let vector = ann_indexes.iter()
                        .find(|index| Some(index.column) == u64::try_from(column.id).ok());
                    match vector {
                        Some(index) => super::columns::catalog_vector_column(column, index.dimension)?,
                        None => super::columns::catalog_typed_column(column, sql_types::column::ScalarType::Untyped)?,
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

    fn authorize_select(&mut self, metadata: TableMetadata) -> Result<Table, CatalogError> {
        self.0.authorize(metadata, Access::Select)
    }

    fn require_base_storage(&mut self, table: &Table) -> Result<(), CatalogError> {
        self.0.require_base_storage(table, true).map(|_| ())
    }

    fn fulltext_indexes(&mut self, table: &Table) -> Result<Vec<catalog_metadata::FulltextIndex>, CatalogError> {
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
