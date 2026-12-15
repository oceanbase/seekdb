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
use engine::{TabletId, Transaction};

mod columns;
mod constraint;
mod deletion;
mod index;
mod index_backfill;
mod namespace;
mod relation;
mod rewrite;
mod view;

pub use catalog::DropBehavior;
pub use columns::NotNullCheck;
pub use index::IndexKind;
pub use rewrite::Rewrite;

pub struct Ddl<'a> {
    storage: &'a engine::StorageEngine,
    tx: &'a Transaction,
    catalog: DatabaseCatalog<'a>,
}

impl<'a> Ddl<'a> {
    pub fn in_transaction(catalog: DatabaseCatalog<'a>, tx: &'a Transaction) -> Self {
        Self {
            storage: catalog.engine(),
            tx,
            catalog,
        }
    }

    fn execute_cluster<T>(
        &self,
        stage: impl FnOnce(ClusterEdit<'_>) -> error::Result<T>,
    ) -> error::Result<T> {
        self.storage.with_savepoint(self.tx, || {
            let snapshot = self.storage.catalog_snapshot(self.tx)?;
            stage(ClusterCatalog::new(self.storage).edit(self.tx, &snapshot))
        })
    }

    /// Each public command runs under exactly one statement savepoint.
    /// Only the session decides whether to commit or retry the command.
    fn execute<T>(
        &self,
        stage: impl FnOnce(CatalogEdit<'_>) -> error::Result<T>,
    ) -> error::Result<T> {
        self.storage
            .with_savepoint(self.tx, || self.with_catalog(stage))
    }

    fn with_catalog<T>(
        &self,
        stage: impl FnOnce(CatalogEdit<'_>) -> error::Result<T>,
    ) -> error::Result<T> {
        let snapshot = self.storage.catalog_snapshot(self.tx)?;
        stage(self.catalog.edit(self.tx, &snapshot))
    }

    /// A row copy or backfill owns a storage statement within the DDL savepoint.
    fn with_statement<T>(
        &self,
        operation: impl FnOnce(&engine::Statement) -> error::Result<T>,
    ) -> error::Result<T> {
        let statement = self.storage.begin_statement(self.tx)?;
        let result = operation(&statement);
        let end = self
            .storage
            .end_statement(self.tx, &statement, result.is_err());
        let value = result?;
        end?;
        Ok(value)
    }

    /// Root order matches the catalog definition. The base table is first.
    fn stage_table_roots(
        &self,
        catalog: &CatalogEdit<'_>,
        schema: &VersionedColumns,
        indexes: usize,
    ) -> error::Result<Vec<TabletId>> {
        let roots = catalog.new_tablets(1 + indexes)?;
        self.storage.stage_roots(self.tx, &roots)?;
        self.stage_layout(roots[0], schema)?;
        Ok(roots)
    }

    fn stage_layout(&self, tablet: TabletId, schema: &VersionedColumns) -> error::Result<()> {
        let layout = row_store::RowCodec::physical_layout(schema)?;
        self.storage
            .stage_layout(self.tx, tablet, Some(&layout))
            .map_err(error::Error::from)
    }

    fn retire(&self, tablets: &[TabletId]) -> error::Result<()> {
        self.storage.stage_retire_tablets(self.tx, tablets)?;
        for &tablet in tablets {
            self.storage.stage_layout(self.tx, tablet, None)?;
        }
        Ok(())
    }
}
