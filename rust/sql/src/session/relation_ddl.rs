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

use crate::RowStore;
use engine::{Isolation, Snapshot, TabletId, Transaction};
use native_catalog::relation::{CatalogTable, DefinitionKind, Table};
use native_catalog::{Catalog, CatalogEdit, Error, TableName};
use std::num::NonZeroU64;

use engine::{Mutation, WriteTarget};
pub(crate) struct RowRewrite {
    pub tablet: TabletId,
    pub key: Vec<u8>,
    pub before: Vec<u8>,
    pub after: Vec<u8>,
}

type IndexKey<'a> = dyn FnMut(&[u8], &[u8]) -> Result<Option<Vec<u8>>, Error> + 'a;

enum Change<'a> {
    Create {
        schema: Option<&'a catalog_metadata::native_table::VersionedColumns>,
        definition: &'a [u8],
        postgres_definition: Option<&'a [u8]>,
        partitions: usize,
    },
    Drop,
    Truncate,
    AddIndex {
        expected: NonZeroU64,
        name: &'a [u8],
        column: u64,
        unique: bool,
        definition: &'a [u8],
        key: &'a mut IndexKey<'a>,
    },
    DropIndex(&'a [u8]),
    ReviseRows {
        expected: NonZeroU64,
        definition: &'a [u8],
        postgres_definition: &'a [u8],
        rows: &'a [RowRewrite],
    },
    Revise {
        expected: NonZeroU64,
        definition: &'a [u8],
        postgres_definition: Option<&'a [u8]>,
    },
}

impl RowStore {
    pub(crate) fn list_databases(&self, snapshot: &Snapshot) -> Result<Vec<String>, Error> {
        Catalog::new(self.engine()).list_databases(snapshot)
    }

    pub(crate) fn list_tables(
        &self,
        snapshot: &Snapshot,
        database: &str,
    ) -> Result<Vec<CatalogTable>, Error> {
        Catalog::new(self.engine()).list_relations(snapshot, database)
    }

    pub(crate) fn role_login(
        &self,
        snapshot: &Snapshot,
        name: &str,
    ) -> Result<Option<bool>, Error> {
        Catalog::new(self.engine()).role_login(snapshot, name)
    }

    pub(crate) fn find_definition(
        &self,
        kind: DefinitionKind,
        snapshot: &Snapshot,
        name: TableName<'_>,
    ) -> Result<Option<Vec<u8>>, Error> {
        Catalog::new(self.engine()).find_definition(kind, snapshot, name)
    }

    pub(crate) fn list_definitions(
        &self,
        kind: DefinitionKind,
        snapshot: &Snapshot,
        database: &str,
    ) -> Result<Vec<(String, Vec<u8>)>, Error> {
        Catalog::new(self.engine()).list_definitions(kind, snapshot, database)
    }

    pub(crate) fn find_table<'a>(
        &self,
        snapshot: &Snapshot,
        name: impl Into<TableName<'a>>,
    ) -> Result<Option<Table>, Error> {
        Catalog::new(self.engine()).find_relation(snapshot, name)
    }

    fn edit_catalog<T>(
        &self,
        active: Option<&Transaction>,
        stage: impl FnOnce(CatalogEdit<'_>, &Transaction) -> Result<T, Error>,
    ) -> Result<T, Error> {
        let _guard = self
            .engine()
            .lock_tablet_lifecycle()
            .map_err(|_| Error::InvalidCatalog)?;
        let snapshot = self.engine().snapshot(active).map_err(Error::Transaction)?;
        let catalog = Catalog::new(self.engine());
        if let Some(tx) = active {
            return stage(catalog.edit(tx, &snapshot), tx);
        }
        let tx = self
            .engine()
            .begin(Isolation::ReadCommitted, false)
            .map_err(Error::Transaction)?;
        self.finish_catalog(&tx, stage(catalog.edit(&tx, &snapshot), &tx))
    }

    pub(crate) fn change_role(
        &self,
        active: Option<&Transaction>,
        name: &str,
        create: Option<bool>,
    ) -> Result<bool, Error> {
        self.edit_catalog(active, |catalog, _| catalog.stage_role(name, create))
    }

    pub(crate) fn comment_table(
        &self,
        active: Option<&Transaction>,
        name: TableName<'_>,
        comment: Option<&str>,
    ) -> Result<(), Error> {
        self.edit_catalog(active, |catalog, _| {
            let mut edit = catalog.prepare_relation(name)?;
            edit.set_comment(comment);
            catalog.stage_relation(edit)
        })
    }

    pub(crate) fn set_index_statistics(
        &self,
        active: Option<&Transaction>,
        name: TableName<'_>,
        tablet: TabletId,
        column: u16,
        target: Option<u16>,
    ) -> Result<(), Error> {
        self.edit_catalog(active, |catalog, _| {
            let mut edit = catalog.prepare_relation(name)?;
            edit.set_index_statistics(tablet, column, target)?;
            catalog.stage_relation(edit)
        })
    }

    pub(crate) fn change_definition(
        &self,
        kind: DefinitionKind,
        tx: &Transaction,
        name: TableName<'_>,
        definition: Option<&[u8]>,
        replace: bool,
    ) -> Result<(), Error> {
        self.edit_catalog(Some(tx), |catalog, _| {
            catalog.stage_definition(kind, name, definition, replace)
        })
    }

    pub(crate) fn create_postgres_table_in<'a>(
        &self,
        tx: &Transaction,
        name: impl Into<TableName<'a>>,
        definition: &[u8],
        postgres_definition: &[u8],
        partitions: usize,
        schema: Option<&catalog_metadata::native_table::VersionedColumns>,
    ) -> Result<TabletId, Error> {
        self.change_table_with(
            tx,
            name.into(),
            Change::Create {
                definition,
                postgres_definition: Some(postgres_definition),
                partitions,
                schema,
            },
        )
    }

    pub(crate) fn create_postgres_table<'a>(
        &self,
        name: impl Into<TableName<'a>>,
        definition: &[u8],
        postgres_definition: &[u8],
        partitions: usize,
        schema: Option<&catalog_metadata::native_table::VersionedColumns>,
    ) -> Result<TabletId, Error> {
        self.change_table(
            name.into(),
            Change::Create {
                definition,
                postgres_definition: Some(postgres_definition),
                partitions,
                schema,
            },
        )
    }

    /// Retire the tablet and remove the name. Pinned readers retain the old view.
    pub(crate) fn drop_table<'a>(&self, name: impl Into<TableName<'a>>) -> Result<TabletId, Error> {
        self.change_table(name.into(), Change::Drop)
    }

    pub(crate) fn drop_table_in<'a>(
        &self,
        tx: &Transaction,
        name: impl Into<TableName<'a>>,
    ) -> Result<TabletId, Error> {
        self.change_table_with(tx, name.into(), Change::Drop)
    }

    /// Replace the base and secondary index tablets in one catalog commit.
    pub(crate) fn truncate_table<'a>(
        &self,
        name: impl Into<TableName<'a>>,
    ) -> Result<TabletId, Error> {
        self.change_table(name.into(), Change::Truncate)
    }

    /// Publish metadata for the same physical layout. The expected revision
    /// protects a caller that prepared the new metadata before acquiring DDL admission.
    pub(crate) fn revise_table<'a>(
        &self,
        name: impl Into<TableName<'a>>,
        expected: NonZeroU64,
        definition: &[u8],
    ) -> Result<(), Error> {
        self.change_table(
            name.into(),
            Change::Revise {
                expected,
                definition,
                postgres_definition: None,
            },
        )
        .map(|_| ())
    }

    /// Publish both catalog definitions without rewriting unchanged row bytes.
    pub(crate) fn revise_table_definitions(
        &self,
        tx: Option<&Transaction>,
        name: TableName<'_>,
        expected: NonZeroU64,
        definition: &[u8],
        original: &[u8],
    ) -> Result<(), Error> {
        let change = Change::Revise {
            expected,
            definition,
            postgres_definition: Some(original),
        };
        match tx {
            Some(tx) => self.change_table_with(tx, name, change),
            None => self.change_table(name, change),
        }
        .map(|_| ())
    }

    pub(crate) fn revise_table_in<'a>(
        &self,
        tx: &Transaction,
        name: impl Into<TableName<'a>>,
        expected: NonZeroU64,
        definition: &[u8],
    ) -> Result<(), Error> {
        self.change_table_with(
            tx,
            name.into(),
            Change::Revise {
                expected,
                definition,
                postgres_definition: Some(definition),
            },
        )
        .map(|_| ())
    }

    /// Build from a pinned snapshot while the base table admits writes.
    /// Publish after reconciling the remaining changes under a write reservation.
    pub(crate) fn revise_table_rows<'a>(
        &self,
        name: impl Into<TableName<'a>>,
        expected: NonZeroU64,
        definition: &[u8],
        postgres_definition: &[u8],
        rows: &[RowRewrite],
    ) -> Result<(), Error> {
        self.change_table(
            name.into(),
            Change::ReviseRows {
                expected,
                definition,
                postgres_definition,
                rows,
            },
        )
        .map(|_| ())
    }

    pub(crate) fn revise_table_rows_in<'a>(
        &self,
        tx: &Transaction,
        name: impl Into<TableName<'a>>,
        expected: NonZeroU64,
        definition: &[u8],
        postgres_definition: &[u8],
        rows: &[RowRewrite],
    ) -> Result<(), Error> {
        self.change_table_with(
            tx,
            name.into(),
            Change::ReviseRows {
                expected,
                definition,
                postgres_definition,
                rows,
            },
        )
        .map(|_| ())
    }

    pub fn rename_table<'a>(
        &self,
        name: impl Into<TableName<'a>>,
        replacement: impl Into<TableName<'a>>,
    ) -> Result<(), Error> {
        let tx = self
            .engine()
            .begin(Isolation::ReadCommitted, false)
            .map_err(Error::Transaction)?;
        let staged = self.rename_table_with(&tx, name.into(), replacement.into());
        self.finish_catalog(&tx, staged)
    }

    pub fn rename_table_in<'a>(
        &self,
        tx: &Transaction,
        name: impl Into<TableName<'a>>,
        replacement: impl Into<TableName<'a>>,
    ) -> Result<(), Error> {
        self.rename_table_with(tx, name.into(), replacement.into())
    }

    fn rename_table_with(
        &self,
        tx: &Transaction,
        name: TableName<'_>,
        replacement: TableName<'_>,
    ) -> Result<(), Error> {
        self.edit_catalog(Some(tx), |catalog, _| {
            let mut edit = catalog.prepare_relation(name)?;
            catalog.require_vacant_table(replacement)?;
            edit.advance_revision()?;
            self.stage_revision(tx, edit.table())?;
            catalog.stage_rename_relation(edit, replacement)
        })
    }

    /// Build from a pinned snapshot while the base table admits writes.
    /// Publish after reconciling the remaining changes under a write reservation.
    pub(crate) fn create_index_with_definition<'a>(
        &self,
        table: impl Into<TableName<'a>>,
        expected: NonZeroU64,
        name: &[u8],
        column: u64,
        unique: bool,
        definition: &[u8],
        mut key: impl FnMut(&[u8], &[u8]) -> Result<Option<Vec<u8>>, Error>,
    ) -> Result<(), Error> {
        if name.is_empty() || name.len() > u32::MAX as usize || definition.len() > u32::MAX as usize
        {
            return Err(Error::InvalidCatalog);
        }
        self.change_table(
            table.into(),
            Change::AddIndex {
                expected,
                name,
                column,
                unique,
                definition,
                key: &mut key,
            },
        )
        .map(|_| ())
    }

    /// Remove the index from the published schema and retire its tablet at the same version.
    pub(crate) fn drop_index<'a>(
        &self,
        table: impl Into<TableName<'a>>,
        name: &[u8],
    ) -> Result<(), Error> {
        self.change_table(table.into(), Change::DropIndex(name))
            .map(|_| ())
    }

    fn stage_revision(&self, tx: &Transaction, table: &Table) -> Result<(), Error> {
        for id in table.data_tablets() {
            self.engine()
                .stage_tablet_write_revision(tx, id, table.revision)
                .map_err(Error::Storage)?;
        }
        Ok(())
    }

    fn change_table(&self, name: TableName<'_>, change: Change<'_>) -> Result<TabletId, Error> {
        self.edit_catalog(None, |catalog, tx| {
            self.stage_change(catalog, tx, name, change)
        })
    }

    fn change_table_with(
        &self,
        tx: &Transaction,
        name: TableName<'_>,
        change: Change<'_>,
    ) -> Result<TabletId, Error> {
        self.edit_catalog(Some(tx), |catalog, tx| {
            self.stage_change(catalog, tx, name, change)
        })
    }

    fn stage_change(
        &self,
        catalog: CatalogEdit<'_>,
        tx: &Transaction,
        name: TableName<'_>,
        change: Change<'_>,
    ) -> Result<TabletId, Error> {
        if let Change::Create {
            definition,
            postgres_definition,
            partitions,
            schema,
        } = change
        {
            catalog.require_vacant_table(name)?;
            let tablets = self
                .engine()
                .stage_create_tablets(tx, partitions.checked_sub(1).ok_or(Error::InvalidCatalog)?)
                .map_err(Error::Storage)?;
            let tablet = tablets[0];
            if let Some(schema) = schema {
                let layout =
                    crate::Table::physical_layout(schema).map_err(|_| Error::InvalidCatalog)?;
                self.engine()
                    .stage_layout(tx, tablet, Some(&layout))
                    .map_err(Error::Storage)?;
            }
            catalog.stage_create_relation(
                name,
                &tablets,
                schema,
                definition,
                postgres_definition,
            )?;
            return Ok(tablet);
        }
        let mut edit = catalog.prepare_relation(name)?;
        let table = edit.table();
        match change {
            Change::Create { .. } => unreachable!(),
            Change::Drop | Change::Truncate => {
                let old: Vec<_> = table.tablets().collect();
                self.engine()
                    .stage_retire_tablets(tx, &old)
                    .map_err(Error::Storage)?;
                if table.has_layout() {
                    self.engine()
                        .stage_layout(tx, table.tablet, None)
                        .map_err(Error::Storage)?;
                }
                if matches!(change, Change::Drop) {
                    let tablet = table.tablet;
                    catalog.stage_drop_relation(edit)?;
                    return Ok(tablet);
                }
                let tablets = self
                    .engine()
                    .stage_create_tablets(tx, old.len() - 1)
                    .map_err(Error::Storage)?;
                if table.has_layout() {
                    let layout = crate::Table::physical_layout(&table.columns()?)
                        .map_err(|_| Error::InvalidCatalog)?;
                    self.engine()
                        .stage_layout(tx, tablets[0], Some(&layout))
                        .map_err(Error::Storage)?;
                }
                edit.replace_tablets(&tablets)?;
            }
            Change::DropIndex(name) => {
                let removed = edit.drop_index(name)?;
                self.stage_revision(tx, edit.table())?;
                self.engine()
                    .stage_retire_tablets(tx, &removed.tablets().collect::<Vec<_>>())
                    .map_err(Error::Storage)?;
            }
            Change::Revise {
                expected,
                definition,
                postgres_definition,
            } => {
                edit.revise(expected, definition, postgres_definition)?;
                self.stage_revision(tx, edit.table())?;
            }
            Change::ReviseRows {
                expected,
                definition,
                postgres_definition,
                rows,
            } => {
                edit.revise(expected, definition, Some(postgres_definition))?;
                let table = edit.table();
                let revision = table.revision;
                let tablets = table.data_tablets().collect::<Vec<_>>();
                for &tablet in &tablets {
                    self.engine()
                        .stage_tablet_write_revision(tx, tablet, revision)
                        .map_err(Error::Storage)?;
                    if table.has_layout() {
                        self.engine()
                            .stage_layout(tx, tablet, None)
                            .map_err(Error::Storage)?;
                    }
                }
                for row in rows {
                    if !tablets.contains(&row.tablet) {
                        return Err(Error::InvalidCatalog);
                    }
                    let statement = self
                        .engine()
                        .begin_statement(tx)
                        .map_err(Error::Transaction)?;
                    let write = self
                        .engine()
                        .write_in_statement(
                            tx,
                            &statement,
                            WriteTarget {
                                tablet: row.tablet,
                                schema_version: Some(revision),
                            },
                            Mutation::update(&row.key, &row.after, &row.before),
                        )
                        .map_err(Error::Tablet);
                    let end = self.engine().end_statement(tx, &statement, write.is_err());
                    write?;
                    end.map_err(Error::Transaction)?;
                }
                edit.clear_layout();
            }

            Change::AddIndex {
                expected,
                name,
                column,
                unique,
                definition,
                key,
            } => {
                edit.add_index(
                    expected,
                    name,
                    column,
                    unique,
                    definition,
                    |tablet, revision| {
                        let target = self
                            .engine()
                            .stage_create_tablet(tx)
                            .map_err(Error::Storage)?;
                        super::ddl::Ddl::new(self.engine())
                            .backfill_index(
                                &target,
                                tablet,
                                revision,
                                unique,
                                &mut |primary, row| {
                                    key(primary, row).map_err(super::QueryError::catalog)
                                },
                            )
                            .map_err(|err| match err {
                                super::QueryError::Transaction(e) => Error::Transaction(e),
                                super::QueryError::Tablet(e) => std::sync::Arc::try_unwrap(e)
                                    .map_or(Error::InvalidCatalog, Error::Tablet),
                                _ => Error::InvalidCatalog,
                            })?;

                        Ok(target.id())
                    },
                )?;
            }
        }
        let tablet = edit.table().tablet;
        catalog.stage_relation(edit)?;
        Ok(tablet)
    }

    pub(crate) fn commit_client(&self, tx: &Transaction) -> Result<(), Error> {
        self.engine().commit(tx).map(|_| ()).map_err(Error::Storage)
    }

    fn finish_catalog<T>(&self, tx: &Transaction, staged: Result<T, Error>) -> Result<T, Error> {
        let value = match staged {
            Ok(value) => value,
            Err(error) => {
                self.engine().abort(tx).map_err(Error::Transaction)?;
                return Err(error);
            }
        };
        self.commit_client(tx)?;
        Ok(value)
    }
}
