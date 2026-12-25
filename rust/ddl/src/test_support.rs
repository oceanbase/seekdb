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

//! Transaction fixtures for tests that drive the SQL engine's storage directly.
use crate::Ddl;
use catalog::{RelationVersion, TableName};
use catalog_storage::SchemaChange;
use catalog_types::native_table::VersionedColumns;

pub use crate::drop_relation::DropRelations;
pub use crate::index::IndexKind;

pub fn in_transaction<'a, S: SchemaChange>(catalog: catalog::DatabaseCatalog<'a>, storage: S) -> Ddl<'a, S> {
    Ddl::maintenance(catalog, storage)
}

pub fn create_table(
    ddl: &Ddl<'_, impl SchemaChange>,
    name: &str,
    columns: &VersionedColumns,
) -> error::Result<()> {
    ddl.create_table(name, columns).map(|_| ())
}

pub fn truncate_table(ddl: &Ddl<'_, impl SchemaChange>, name: &str) -> error::Result<()> {
    ddl.truncate_table(name)
}

pub fn drop_table(ddl: &Ddl<'_, impl SchemaChange>, name: &str) -> error::Result<()> {
    ddl.drop_tables(vec![name.into()], catalog::DropBehavior::Restrict)
}

pub fn rename_table(ddl: &Ddl<'_, impl SchemaChange>, from: &str, to: &str) -> error::Result<()> {
    ddl.rename_table(from.into(), to.into())
}

pub fn rename_column(
    ddl: &Ddl<'_, impl SchemaChange>,
    name: &str,
    expected: RelationVersion,
    from: &str,
    to: &str,
) -> error::Result<()> {
    ddl.rename_column(name.into(), expected, from, to, false)
}

pub fn create_database(ddl: &Ddl<'_, impl SchemaChange>, name: &str) -> error::Result<()> {
    ddl.create_database(name)
}

pub fn drop_database(ddl: &Ddl<'_, impl SchemaChange>, name: &str) -> error::Result<()> {
    ddl.drop_database(name)
}

impl<S: SchemaChange> Ddl<'_, S> {
    /// Project an index key and its optional covering value against the locked revision.
    pub fn create_index_with<'n>(
        &self,
        name: impl Into<TableName<'n>>,
        expected: RelationVersion,
        index_name: &[u8],
        column: u64,
        kind: IndexKind,
        concurrently: bool,
        mut project: impl FnMut(&[u8], &[u8]) -> error::Result<Option<(Vec<u8>, Option<Vec<u8>>)>>,
    ) -> error::Result<()> {
        self.build_projected_index(
            name.into(),
            expected,
            index_name,
            column,
            kind,
            concurrently,
            catalog::IndexAccess::Btree,
            Vec::new(),
            None,
            None,
            &mut |key, row| {
                Ok(project(key, row)?
                    .into_iter()
                    .map(|(key, value)| storage_row::IndexRow { key, value })
                    .collect())
            },
        )
        .map(|_| ())
    }
}
