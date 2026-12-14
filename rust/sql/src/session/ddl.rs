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

use std::num::NonZeroU64;

use native_catalog::{Catalog, CatalogEdit, Index, RelationId, TableName};
use crate::{DdlStatement, TransactionCommand};
use catalog_metadata::native_table::VersionedColumns;
use crate::Table;
use engine::{Isolation, TabletId, Transaction};

use crate::rows::{table_name, Access};
use sql_types::TextCollation;

use super::{QueryError, Session};

mod column_changes;
mod index_backfill;

#[cfg(test)]
mod tests;

impl Session {
    pub(super) fn ddl(&mut self, command: DdlStatement<'_>) -> Result<(), QueryError> {
        match command {
            DdlStatement::CreateDatabase {
                name,
                if_not_exists,
                collation,
            } => {
                let database = std::str::from_utf8(name).map_err(|_| QueryError::Syntax)?;
                self.begin_ddl()?;
                match Ddl::new(self.instance.engine()).create_database(database, collation) {
                    Ok(()) => Ok(()),
                    Err(QueryError::Catalog(error))
                        if matches!(*error, native_catalog::Error::DatabaseExists)
                            && if_not_exists =>
                    {
                        Ok(())
                    }
                    Err(error) => Err(error),
                }
            }
            DdlStatement::DropDatabase { name, if_exists } => {
                let database = std::str::from_utf8(name).map_err(|_| QueryError::Syntax)?;
                if database == native_catalog::DEFAULT_DATABASE {
                    return Err(QueryError::Unsupported);
                }
                self.begin_ddl()?;
                match Ddl::new(self.instance.engine()).drop_database(database) {
                    Ok(()) => Ok(()),
                    Err(QueryError::Catalog(error))
                        if matches!(*error, native_catalog::Error::DatabaseNotFound)
                            && if_exists =>
                    {
                        Ok(())
                    }
                    Err(error) => Err(error),
                }
            }
            DdlStatement::CreateTable(table) => {
                let columns = table
                    .bind_elements_for_storage::<()>(true)
                    .map_err(|_| QueryError::Unsupported)?;
                if !columns.indexes.is_empty() {
                    return Err(QueryError::Unsupported);
                }
                Table::validate_layout(&columns.columns)?;
                self.begin_ddl()?;
                let name = table_name(self.database.as_bytes(), table.target)?;
                let create = Ddl::new(self.instance.engine()).create_table_with(name, |default| {
                    // Resolve inheritance in the same snapshot used to publish the table.
                    let bound = if default == TextCollation::DEFAULT {
                        columns
                    } else {
                        table.bind_elements_with_default::<()>(true, default)
                            .map_err(|_| QueryError::Unsupported)?
                    };
                    Ok(VersionedColumns {
                        default_collation: bound.default_collation,
                        ..VersionedColumns::initial(bound.columns)
                    })
                });
                match create {
                    Ok(_) => Ok(()),
                    Err(QueryError::Catalog(error))
                        if matches!(*error, native_catalog::Error::TableExists)
                            && table.if_not_exists =>
                    {
                        Ok(())
                    }
                    Err(error) => Err(error),
                }
            }
            DdlStatement::RenameTable { from, to } => {
                self.begin_ddl()?;
                let from = table_name(self.database.as_bytes(), from)?;
                let to = table_name(self.database.as_bytes(), to)?;
                Ddl::new(self.instance.engine()).rename_table(from, to)
            }
            DdlStatement::AlterColumn { table, change } => self.alter_column(table, change),
            DdlStatement::CreateIndex(index) => {
                self.begin_ddl()?;
                let snapshot = self
                    .instance.engine()
                    .snapshot(None)
                    .map_err(QueryError::Transaction)?;
                let access = Access {
                    instance: &self.instance,
                    snapshot,
                    database: self.database.as_bytes(),
                    dependencies: None,
                };
                let reference = crate::TableReference {
                    database: index.database,
                    name: index.table,
                };
                let table = access.table(reference)?;
                let name = table_name(access.database, reference)?;
                let column = table.index_column(&index.column)?;
                match Ddl::new(self.instance.engine()).create_index(
                    name,
                    table.catalog_identity(),
                    index.name,
                    column,
                    index.unique,
                    |primary, row| table.backfill_key(column, index.unique, primary, row)
                        .map_err(|_| QueryError::catalog(native_catalog::Error::InvalidCatalog)),
                ) {
                    Ok(()) => Ok(()),
                    Err(QueryError::Catalog(error))
                        if matches!(*error, native_catalog::Error::IndexExists)
                            && index.if_not_exists =>
                    {
                        Ok(())
                    }
                    Err(error) => Err(error),
                }
            }
            DdlStatement::DropIndex { table, name } => {
                self.begin_ddl()?;
                let table = table_name(self.database.as_bytes(), table)?;
                Ddl::new(self.instance.engine()).drop_index(table, name)
            }
            DdlStatement::DropTables {
                relations,
                if_exists,
            } => {
                let [table] = relations.as_slice() else {
                    return Err(QueryError::Unsupported);
                };
                self.begin_ddl()?;
                let name = table_name(self.database.as_bytes(), *table)?;
                match Ddl::new(self.instance.engine()).drop_table(name) {
                    Ok(_) => Ok(()),
                    Err(QueryError::Catalog(error))
                        if matches!(*error, native_catalog::Error::TableNotFound) && if_exists =>
                    {
                        Ok(())
                    }
                    Err(error) => Err(error),
                }
            }
        }
    }

    fn begin_ddl(&mut self) -> Result<(), QueryError> {
        let active_read_only = self.active.as_ref().is_some_and(Transaction::is_read_only);
        self.transaction(TransactionCommand::Commit)?;
        // Catalog DDL commits separately and uses the session access mode.
        self.next.read_only = None;
        if active_read_only || self.read_only() {
            return Err(QueryError::Transaction(engine::TransactionError::ReadOnly));
        }
        Ok(())
    }
}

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

    fn create_database(&self, name: &str, collation: TextCollation) -> Result<(), QueryError> {
        self.execute(|catalog, _| {
            catalog
                .stage_create_database(name, native_catalog::DatabaseOptions {
                    collation_id: Some(collation.catalog_id()),
                })
                .map_err(QueryError::catalog)
        })
    }

    fn drop_database(&self, name: &str) -> Result<(), QueryError> {
        self.execute(|catalog, tx| {
            let drop = catalog
                .prepare_drop_database(name)
                .map_err(QueryError::catalog)?;
            self.retire(tx, drop.tablets())?;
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
        self.create_table_with(name.into(), |_| Ok(schema))
    }

    fn create_table_with<S: std::borrow::Borrow<VersionedColumns>>(
        &self,
        name: TableName<'_>,
        bind: impl FnOnce(TextCollation) -> Result<S, QueryError>,
    ) -> Result<TabletId, QueryError> {
        self.execute(|catalog, tx| {
            let options = catalog
                .require_vacant_table(name)
                .map_err(QueryError::catalog)?;
            let default = match options.collation_id {
                Some(id) => TextCollation::from_catalog_id(id).ok_or(QueryError::InvalidRow)?,
                None => TextCollation::DEFAULT,
            };
            let schema = bind(default)?;
            let schema = schema.borrow();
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

    fn rename_table(&self, from: TableName<'_>, to: TableName<'_>) -> Result<(), QueryError> {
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
    ) -> Result<(), QueryError> {
        self.execute(|catalog, tx| {
            let mut edit = catalog.table(name.into()).map_err(QueryError::catalog)?;
            edit.require_identity((expected.id, expected.revision))
                .map_err(QueryError::catalog)?;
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
