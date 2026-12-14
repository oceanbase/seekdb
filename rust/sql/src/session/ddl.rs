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

#[cfg(test)]
use std::num::NonZeroU64;

use native_catalog::{Catalog, CatalogEdit, TableName};
#[cfg(test)]
use native_catalog::{Index, RelationId};
use catalog_metadata::native_table::VersionedColumns;
use crate::Table;
use engine::{Isolation, TabletId, Transaction};

use super::{QueryError, Session};

mod column_changes;
mod index_backfill;

#[cfg(test)]
mod tests;

pub(super) struct Ddl<'a> {
    storage: &'a engine::StorageEngine,
}

impl<'a> Ddl<'a> {
    pub(super) fn new(storage: &'a engine::StorageEngine) -> Self {
        Self { storage }
    }

    fn execute<T>(
        &self,
        stage: impl FnOnce(CatalogEdit<'_>, &Transaction) -> Result<T, QueryError>,
    ) -> Result<T, QueryError> {
        let _lifecycle = self
            .storage
            .lock_tablet_lifecycle()
            .map_err(QueryError::storage)?;
        let engine = self.storage;
        let snapshot = engine.snapshot(None).map_err(QueryError::Transaction)?;
        let tx = engine
            .begin(Isolation::ReadCommitted, false)
            .map_err(QueryError::Transaction)?;
        match stage(Catalog::new(self.storage).edit(&tx, &snapshot), &tx) {
            Ok(result) => {
                self.storage.commit(&tx).map_err(QueryError::storage)?;
                Ok(result)
            }
            Err(error) => {
                engine.abort(&tx).map_err(QueryError::Transaction)?;
                Err(error)
            }
        }
    }

    fn stage_layout(
        &self,
        tx: &Transaction,
        tablet: TabletId,
        schema: &VersionedColumns,
    ) -> Result<(), QueryError> {
        let layout = Table::physical_layout(schema)?;
        self.storage.stage_layout(tx, tablet, Some(&layout)).map_err(QueryError::storage)
    }

    fn retire(&self, tx: &Transaction, tablets: &[TabletId]) -> Result<(), QueryError> {
        self.storage.stage_retire_tablets(tx, tablets).map_err(QueryError::storage)?;
        for &tablet in tablets {
            self.storage.stage_layout(tx, tablet, None).map_err(QueryError::storage)?;
        }
        Ok(())
    }

    pub(super) fn create_database(&self, name: &str) -> Result<(), QueryError> {
        self.execute(|catalog, _| {
            catalog
                .stage_create_database(name)
                .map_err(QueryError::catalog)
        })
    }

    pub(super) fn drop_database(&self, name: &str) -> Result<(), QueryError> {
        self.execute(|catalog, tx| {
            let drop = catalog
                .prepare_drop_database(name)
                .map_err(QueryError::catalog)?;
            if !drop.tablets().is_empty() {
                self.retire(tx, drop.tablets())?;
            }
            catalog
                .stage_drop_database(drop)
                .map_err(QueryError::catalog)
        })
    }

    #[cfg(test)]
    pub(super) fn create_table<'n>(
        &self,
        name: impl Into<TableName<'n>>,
        schema: &VersionedColumns,
    ) -> Result<TabletId, QueryError> {
        self.execute(|catalog, tx| {
            let name = name.into();
            catalog
                .require_vacant_table(name)
                .map_err(QueryError::catalog)?;
            let tablet = self
                .storage
                .stage_create_tablet(tx)
                .map_err(QueryError::storage)?
                .id();
            self.stage_layout(tx, tablet, schema)?;
            catalog
                .stage_create_table(name, schema, tablet)
                .map_err(QueryError::catalog)?;
            Ok(tablet)
        })
    }

    #[cfg(test)]
    pub(super) fn drop_table<'n>(
        &self,
        name: impl Into<TableName<'n>>,
    ) -> Result<TabletId, QueryError> {
        self.execute(|catalog, tx| {
            let edit = catalog.table(name.into()).map_err(QueryError::catalog)?;
            let table = edit.table();
            let base = table.tablet;
            let tablets = table.tablets().collect::<Vec<_>>();
            self.retire(tx, &tablets)?;
            catalog
                .stage_drop_table(edit)
                .map_err(QueryError::catalog)?;
            Ok(base)
        })
    }

    pub(super) fn rename_table(&self, from: TableName<'_>, to: TableName<'_>) -> Result<(), QueryError> {
        self.execute(|catalog, _| {
            catalog
                .stage_rename_table(from, to)
                .map_err(QueryError::catalog)
        })
    }

    #[allow(
        dead_code,
        reason = "native truncate has no PostgreSQL statement dispatch"
    )]
    fn truncate_table<'n>(&self, name: impl Into<TableName<'n>>) -> Result<TabletId, QueryError> {
        self.execute(|catalog, tx| {
            let mut edit = catalog.table(name.into()).map_err(QueryError::catalog)?;
            let table = edit.table();
            let old = table.tablets().collect::<Vec<_>>();
            self.retire(tx, &old)?;
            let new = self
                .storage
                .stage_create_tablets(tx, table.indexes.len())
                .map_err(QueryError::storage)?;
            self.stage_layout(tx, new[0], &table.columns().map_err(QueryError::catalog)?)?;
            edit.replace_tablets(&new).map_err(QueryError::catalog)?;
            catalog.stage_table(edit).map_err(QueryError::catalog)?;
            Ok(new[0])
        })
    }

    fn revise_table<'n>(
        &self,
        name: impl Into<TableName<'n>>,
        expected: &native_catalog::Table,
        schema: &VersionedColumns,
        dropped_column: Option<u64>,
        declaration: Option<(&[u8], &[u8])>,
    ) -> Result<(), QueryError> {
        self.execute(|catalog, tx| {
            let mut edit = catalog.table(name.into()).map_err(QueryError::catalog)?;
            edit.require_identity((expected.id, expected.revision))
                .map_err(QueryError::catalog)?;
            if let Some((definition, original)) = declaration {
                edit.set_declaration(definition, original).map_err(QueryError::catalog)?;
            }
            let retired = edit
                .revise(schema, dropped_column)
                .map_err(QueryError::catalog)?;
            let table = edit.table();
            self.storage
                .stage_tablet_write_revision(tx, table.tablet, table.revision)
                .map_err(QueryError::storage)?;
            self.stage_layout(tx, table.tablet, schema)?;
            self.retire(tx, &retired)?;
            catalog.stage_table(edit).map_err(QueryError::catalog)
        })
    }

    #[cfg(test)]
    fn create_index<'n>(
        &self,
        name: impl Into<TableName<'n>>,
        expected: (RelationId, NonZeroU64),
        index_name: &[u8],
        column: u64,
        unique: bool,
        mut project: impl FnMut(&[u8], &[u8]) -> Result<Option<Vec<u8>>, QueryError>,
    ) -> Result<(), QueryError> {
        self.execute(|catalog, tx| {
            let mut edit = catalog.table(name.into()).map_err(QueryError::catalog)?;
            edit.require_identity(expected)
                .map_err(QueryError::catalog)?;
            let target = self.storage.stage_create_tablet(tx).map_err(QueryError::storage)?;
            let index = Index {
                tablet: target.id(),
                column,
                name: index_name.to_vec(),
                unique,
            };
            edit.add_index(index).map_err(QueryError::catalog)?;
            let table = edit.table();
            self.backfill_index(&target, table.tablet, table.revision, unique, &mut project)?;
            catalog.stage_table(edit).map_err(QueryError::catalog)
        })
    }

    #[cfg(test)]
    fn drop_index<'n>(
        &self,
        name: impl Into<TableName<'n>>,
        index: &[u8],
    ) -> Result<(), QueryError> {
        self.execute(|catalog, tx| {
            let mut edit = catalog.table(name.into()).map_err(QueryError::catalog)?;
            let retired = edit.drop_index(index).map_err(QueryError::catalog)?;
            let table = edit.table();
            self.storage
                .stage_tablet_write_revision(tx, table.tablet, table.revision)
                .map_err(QueryError::storage)?;
            self.retire(tx, &[retired])?;
            catalog.stage_table(edit).map_err(QueryError::catalog)
        })
    }
}
