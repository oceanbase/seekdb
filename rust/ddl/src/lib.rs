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

//! Stage a single DDL command inside a caller-owned transaction.
//! Object handlers use the same savepoint, snapshot and storage lifecycle.

use catalog::{CatalogEdit, ClusterCatalog, ClusterEdit, DatabaseCatalog};
use catalog_types::native_table::VersionedColumns;
use catalog_storage::SchemaChange;
use storage_row::TabletId;

mod columns;
mod constraint;
mod deletion;
mod index;
mod namespace;
mod relation;
mod rewrite;
mod view;

pub use catalog::DropBehavior;
pub use columns::NotNullCheck;
pub use index::IndexKind;
pub use rewrite::Rewrite;

pub struct Ddl<S> {
    storage: S,
    database: catalog_types::Oid,
}

impl<S: SchemaChange> Ddl<S> {
    pub fn in_transaction(database: catalog_types::Oid, storage: S) -> Self {
        Self { storage, database }
    }

    fn execute_cluster<T>(
        &self,
        stage: impl FnOnce(ClusterEdit<'_>) -> error::Result<T>,
    ) -> error::Result<T> {
        self.storage.with_savepoint(|| {
            let snapshot = self.storage.view()?;
            stage(ClusterCatalog.edit(&self.storage, snapshot.as_ref()))
        })
    }

    /// Each public command runs under exactly one statement savepoint.
    /// Only the session decides whether to commit or retry the command.
    fn execute<T>(
        &self,
        stage: impl FnOnce(CatalogEdit<'_>) -> error::Result<T>,
    ) -> error::Result<T> {
        self.storage
            .with_savepoint(|| self.with_catalog(stage))
    }

    fn with_catalog<T>(
        &self,
        stage: impl FnOnce(CatalogEdit<'_>) -> error::Result<T>,
    ) -> error::Result<T> {
        let snapshot = self.storage.view()?;
        stage(DatabaseCatalog::for_ddl(self.database).edit(&self.storage, snapshot.as_ref()))
    }

    /// Root order matches the catalog definition. The base table is first.
    fn stage_table_roots(
        &self,
        catalog: &CatalogEdit<'_>,
        schema: &VersionedColumns,
        indexes: usize,
    ) -> error::Result<Vec<TabletId>> {
        let roots = catalog.new_tablets(1 + indexes)?;
        self.storage.stage_roots(&roots)?;
        self.stage_layout(roots[0], schema)?;
        Ok(roots)
    }

    fn stage_layout(&self, tablet: TabletId, schema: &VersionedColumns) -> error::Result<()> {
        let layout = row_store::RowCodec::physical_layout(schema)?;
        self.storage
            .stage_layout(tablet, Some(&layout))
    }

    fn retire(&self, tablets: &[TabletId]) -> error::Result<()> {
        self.storage.retire(tablets)?;
        for &tablet in tablets {
            self.storage.stage_layout(tablet, None)?;
        }
        Ok(())
    }
}
