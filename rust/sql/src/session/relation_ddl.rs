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

use std::{num::NonZeroU64,ops::Bound::{Included,Excluded}};
use native_catalog::{Catalog, Error, TableName, database_key, table_prefix, has_database, DEFAULT_DATABASE};
use native_catalog::relation::*;
use crate::RowStore;
use engine::{METADATA_TABLET as TABLET, Transaction, TabletId, Snapshot, ScanRange, Isolation};
const DATABASE_MARKER: &[u8;4] = b"SDB1";

type IndexKey<'a> = dyn FnMut(&[u8], &[u8]) -> Result<Option<Vec<u8>>, Error> + 'a;

enum Change<'a> {
    Create { schema: Option<&'a catalog_metadata::native_table::VersionedColumns>, definition: &'a [u8], postgres_definition: Option<&'a [u8]>, partitions: usize },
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
    Revise {
        expected: NonZeroU64,
        definition: &'a [u8],
        postgres_definition: Option<&'a [u8]>,
    },
}

impl RowStore {
    pub(crate) fn list_databases(&self, snapshot: &Snapshot) -> Result<Vec<String>, Error> {
        let read = self.engine().read(TABLET, snapshot, None).map_err(Error::Tablet)?;
        let rows = read.scan(ScanRange {
            lower: Included(&[0]),
            upper: Excluded(&[1]),
            reverse: false,
            limit: usize::MAX,
        }).map_err(Error::Tablet)?;
        let mut names = vec![DEFAULT_DATABASE.to_owned()];
        for row in rows {
            let (key, row) = row.map_err(Error::Tablet)?;
            if row.value.as_ref() != DATABASE_MARKER {
                return Err(Error::InvalidCatalog);
            }
            let name = std::str::from_utf8(&key[1..]).map_err(|_| Error::InvalidCatalog)?;
            if name != DEFAULT_DATABASE {
                names.push(name.to_owned());
            }
        }
        Ok(names)
    }

    pub(crate) fn list_tables(&self, snapshot: &Snapshot, database: &str) -> Result<Vec<CatalogTable>, Error> {
        let read = self.engine().read(TABLET, snapshot, None).map_err(Error::Tablet)?;
        if !has_database(&read, database)? {
            return Err(Error::DatabaseNotFound);
        }
        let prefix = table_prefix(database)?;
        let mut upper = prefix.clone();
        *upper.last_mut().unwrap() = 1;
        let rows = read.scan(ScanRange {
            lower: Included(&prefix),
            upper: Excluded(&upper),
            reverse: false,
            limit: usize::MAX,
        }).map_err(Error::Tablet)?;
        let mut tables = Vec::new();
        for row in rows {
            let (key, row) = row.map_err(Error::Tablet)?;
            let name = key.strip_prefix(prefix.as_slice()).ok_or(Error::InvalidCatalog)?;
            let name = std::str::from_utf8(name).map_err(|_| Error::InvalidCatalog)?.to_owned();
            if !DefinitionKind::matches(&row.value) {
                tables.push(CatalogTable { name, table: Table::decode(&row.value)? });
            }
        }
        Ok(tables)
    }

    /// Roles are cluster-wide. The record stores whether LOGIN was declared.
    pub(crate) fn role_login(&self, snapshot: &Snapshot, name: &str) -> Result<Option<bool>, Error> {
        let key = role_key(name)?;
        let read = self.engine().read(TABLET, snapshot, None).map_err(Error::Tablet)?;
        let row = read.get_many(&[&key]).map_err(Error::Tablet)?.pop().flatten();
        match row.as_ref().map(|row| row.value.as_ref()) {
            None => Ok(None),
            Some([0]) => Ok(Some(false)),
            Some([1]) => Ok(Some(true)),
            _ => Err(Error::InvalidCatalog),
        }
    }

    /// Returns false if the role already exists on create or is absent on drop.
    pub(crate) fn change_role(&self, active: Option<&Transaction>, name: &str, create: Option<bool>) -> Result<bool, Error> {
        let key = role_key(name)?;
        let _guard = self.engine().lock_tablet_lifecycle().map_err(|_| Error::InvalidCatalog)?;
        let snapshot = self.engine().snapshot(active).map_err(Error::Transaction)?;
        let existing = self.role_login(&snapshot, name)?;
        if existing.is_some() == create.is_some() {
            return Ok(false);
        }
        let before = existing.map(|login| [u8::from(login)]);
        let after = create.map(|login| [u8::from(login)]);
        let stage = |tx: &Transaction| self.change_catalog_record(tx, &key,
            before.as_ref().map(<[_; 1]>::as_slice), after.as_ref().map(<[_; 1]>::as_slice));
        if let Some(tx) = active {
            stage(tx)?;
        } else {
            let tx = self.engine().begin(Isolation::ReadCommitted, false).map_err(Error::Transaction)?;
            self.finish_catalog(&tx, stage(&tx))?;
        }
        Ok(true)
    }

    pub(crate) fn comment_table(
        &self, active: Option<&Transaction>, name: TableName<'_>, comment: Option<&str>,
    ) -> Result<(), Error> {
        self.edit_metadata(active, name, |table| {
            table.comment = comment.map(str::to_owned);
            Ok(())
        })
    }

    pub(crate) fn set_index_statistics(
        &self, active: Option<&Transaction>, name: TableName<'_>, tablet: TabletId,
        column: u16, target: Option<u16>,
    ) -> Result<(), Error> {
        self.edit_metadata(active, name, |table| {
            let index = table.indexes.iter_mut().find(|index| index.tablet == tablet)
                .ok_or(Error::IndexNotFound)?;
            index.statistics.retain(|(number, _)| *number != column);
            if let Some(target) = target {
                index.statistics.push((column, target));
            }
            Ok(())
        })
    }

    fn edit_metadata(
        &self, active: Option<&Transaction>, name: TableName<'_>,
        edit: impl FnOnce(&mut Table) -> Result<(), Error>,
    ) -> Result<(), Error> {
        let _guard = self.engine().lock_tablet_lifecycle().map_err(|_| Error::InvalidCatalog)?;
        let snapshot = self.engine().snapshot(active).map_err(Error::Transaction)?;
        let mut table = self.find_table(&snapshot, name)?.ok_or(Error::TableNotFound)?;
        let key = name.key()?;
        let before = table.encode();
        edit(&mut table)?;
        let after = table.encode();
        let stage = |tx: &Transaction| self.change_catalog_record(tx, &key, Some(&before), Some(&after));
        if let Some(tx) = active {
            stage(tx)
        } else {
            let tx = self.engine().begin(Isolation::ReadCommitted, false).map_err(Error::Transaction)?;
            self.finish_catalog(&tx, stage(&tx))
        }
    }

    pub(crate) fn create_database(&self, database: &str) -> Result<(), Error> {
        self.change_database(database, true)
    }

    /// Retire every table and index in this namespace at the same version.
    pub(crate) fn drop_database(&self, database: &str) -> Result<(), Error> {
        self.change_database(database, false)
    }

    fn change_database(&self, database: &str, create: bool) -> Result<(), Error> {
        let key = database_key(database)?;
        let _guard = self.engine().lock_tablet_lifecycle().map_err(|_| Error::InvalidCatalog)?;
        let snapshot = self.engine().snapshot(None).map_err(Error::Transaction)?;
        let catalog = self.engine().read(TABLET, &snapshot, None)
            .map_err(Error::Tablet)?;
        match (create, has_database(&catalog, database)?) {
            (true, true) => return Err(Error::DatabaseExists),
            (false, false) => return Err(Error::DatabaseNotFound),
            _ => {}
        }
        if !create && database == DEFAULT_DATABASE {
            return Err(Error::InvalidCatalog);
        }
        let tx = self.engine()
            .begin(Isolation::ReadCommitted, false)
            .map_err(Error::Transaction)?;
        let staged = (|| {
            if create {
                return self.change_catalog_record(&tx, &key, None, Some(DATABASE_MARKER));
            }
            let prefix = table_prefix(database)?;
            let mut upper = prefix.clone();
            *upper.last_mut().unwrap() = 1;
            let rows = catalog
                .scan(ScanRange {
                    lower: Included(&prefix),
                    upper: Excluded(&upper),
                    reverse: false,
                    limit: usize::MAX,
                })
                .map_err(Error::Tablet)?;
            let mut tables = Vec::new();
            let mut tablets = Vec::new();
            for row in rows {
                let (key, row) = row.map_err(Error::Tablet)?;
                if !DefinitionKind::matches(&row.value) {
                    let table = Table::decode(&row.value)?;
                    if !table.schema.is_empty() {
                        self.engine().stage_layout(&tx, table.tablet, None).map_err(Error::Storage)?;
                    }
                    tablets.extend(table.tablets());
                }
                tables.push((key, row.value));
            }
            if !tablets.is_empty() {
                self.engine()
                    .stage_retire_tablets(&tx, &tablets).map_err(Error::Storage)?;
            }
            for (key, value) in tables {
                self.change_catalog_record(&tx, &key, Some(&value), None)?;
            }
            self.change_catalog_record(&tx, &key, Some(DATABASE_MARKER), None)
        })();
        self.finish_catalog(&tx, staged)
    }

    pub(crate) fn find_definition(&self, kind: DefinitionKind, snapshot: &Snapshot, name: TableName<'_>) -> Result<Option<Vec<u8>>, Error> {
        let catalog = self.engine().read(TABLET, snapshot, None).map_err(Error::Tablet)?;
        let row = catalog.get_many(&[&kind.key(name)?]).map_err(Error::Tablet)?.pop().flatten();
        Ok(row.and_then(|row| row.value.strip_prefix(kind.prefix()).map(<[u8]>::to_vec)))
    }

    pub(crate) fn list_definitions(&self, kind: DefinitionKind, snapshot: &Snapshot, database: &str) -> Result<Vec<(String, Vec<u8>)>, Error> {
        let catalog = self.engine().read(TABLET, snapshot, None).map_err(Error::Tablet)?;
        let prefix = table_prefix(database)?;
        let mut upper = prefix.clone();
        *upper.last_mut().unwrap() = 1;
        let rows = catalog.scan(ScanRange {
            lower: Included(&prefix), upper: Excluded(&upper), reverse: false, limit: usize::MAX,
        }).map_err(Error::Tablet)?;
        let mut views = Vec::new();
        for row in rows {
            let (key, row) = row.map_err(Error::Tablet)?;
            if let Some(source) = row.value.strip_prefix(kind.prefix()) {
                let name = std::str::from_utf8(&key[prefix.len()..]).map_err(|_| Error::InvalidCatalog)?;
                let name = if kind == DefinitionKind::Function {
                    name.strip_suffix(DefinitionKind::FUNCTION_SUFFIX).ok_or(Error::InvalidCatalog)?
                } else { name };
                views.push((name.to_owned(), source.to_vec()));
            }
        }
        Ok(views)
    }

    pub(crate) fn change_definition(
        &self,
        kind: DefinitionKind,
        tx: &Transaction,
        name: TableName<'_>,
        definition: Option<&[u8]>,
        replace: bool,
    ) -> Result<(), Error> {
        let _guard = self.engine().lock_tablet_lifecycle().map_err(|_| Error::InvalidCatalog)?;
        let snapshot = self.engine().snapshot(Some(tx)).map_err(Error::Transaction)?;
        let catalog = self.engine().read(TABLET, &snapshot, None).map_err(Error::Tablet)?;
        if !has_database(&catalog, name.database)? { return Err(Error::DatabaseNotFound); }
        let key = kind.key(name)?;
        let current = catalog.get_many(&[&key]).map_err(Error::Tablet)?.pop().flatten();
        match (current, definition) {
            (None, Some(source)) => {
                let value = [kind.prefix(), source].concat();
                self.change_catalog_record(tx, &key, None, Some(&value))
            }
            (Some(row), Some(source)) if replace && row.value.starts_with(kind.prefix()) => {
                let value = [kind.prefix(), source].concat();
                self.change_catalog_record(tx, &key, Some(&row.value), Some(&value))
            }
            (Some(_), Some(_)) => Err(Error::TableExists),
            (Some(row), None) if row.value.starts_with(kind.prefix()) =>
                self.change_catalog_record(tx, &key, Some(&row.value), None),
            _ => Err(Error::TableNotFound),
        }
    }

    pub(crate) fn find_table<'a>(
        &self,
        snapshot: &Snapshot,
        name: impl Into<TableName<'a>>,
    ) -> Result<Option<Table>, Error> {
        let name = name.into();
        let read = self.engine().read(TABLET, snapshot, None)
            .map_err(Error::Tablet)?;
        if !has_database(&read, name.database)? {
            return Err(Error::DatabaseNotFound);
        }
        let [row] = read
            .get_many(&[&name.key()?])
            .map_err(Error::Tablet)?
            .try_into()
            .map_err(|_| Error::InvalidCatalog)?;
        row.filter(|row| !DefinitionKind::matches(&row.value)).map(|row| Table::decode(&row.value)).transpose()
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
        self.change_table_with(tx, name.into(), Change::Create {
            definition, postgres_definition: Some(postgres_definition), partitions, schema,
        })
    }

    pub(crate) fn create_postgres_table<'a>(
        &self,
        name: impl Into<TableName<'a>>,
        definition: &[u8],
        postgres_definition: &[u8],
        partitions: usize,
        schema: Option<&catalog_metadata::native_table::VersionedColumns>,
    ) -> Result<TabletId, Error> {
        self.change_table(name.into(), Change::Create {
            definition, postgres_definition: Some(postgres_definition), partitions, schema,
        })
    }

    /// Retire the tablet and remove the name. Pinned readers retain the old view.
    pub(crate) fn drop_table<'a>(&self, name: impl Into<TableName<'a>>) -> Result<TabletId, Error> {
        self.change_table(name.into(), Change::Drop)
    }

    pub(crate) fn drop_table_in<'a>(&self, tx: &Transaction, name: impl Into<TableName<'a>>) -> Result<TabletId, Error> {
        self.change_table_with(tx, name.into(), Change::Drop)
    }

    /// Replace the base and secondary index tablets in one catalog commit.
    pub(crate) fn truncate_table<'a>(&self, name: impl Into<TableName<'a>>) -> Result<TabletId, Error> {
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
        let change = Change::Revise { expected, definition, postgres_definition: Some(original) };
        match tx {
            Some(tx) => self.change_table_with(tx, name, change),
            None => self.change_table(name, change),
        }.map(|_| ())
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
        if name.is_empty() || name.len() > u32::MAX as usize || definition.len() > u32::MAX as usize {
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

    fn change_table(&self, name: TableName<'_>, change: Change<'_>) -> Result<TabletId, Error> {
        let tx = self.engine().begin(Isolation::ReadCommitted, false).map_err(Error::Transaction)?;
        let staged = self.change_table_with(&tx, name, change);
        self.finish_catalog(&tx, staged)
    }

    fn change_table_with(&self, tx: &Transaction, name: TableName<'_>, change: Change<'_>) -> Result<TabletId, Error> {
        let key = name.key()?;
        let _guard = self.engine().lock_tablet_lifecycle().map_err(|_| Error::InvalidCatalog)?;
        let snapshot = self.engine().snapshot(Some(tx)).map_err(Error::Transaction)?;
        let table = self.find_table(&snapshot, name)?;
        if matches!(change, Change::Create { .. }) && table.is_none() && (self.find_definition(DefinitionKind::View, &snapshot, name)?.is_some()
            || self.find_definition(DefinitionKind::Composite, &snapshot, name)?.is_some()
            || self.find_definition(DefinitionKind::Domain, &snapshot, name)?.is_some()) {
            return Err(Error::TableExists);
        }
        (|| {
            let key = key.as_slice();
            let (next, tablet) = match (change, table.as_ref()) {
                (Change::Create { .. }, Some(_)) => return Err(Error::TableExists),
                (
                    Change::Drop
                    | Change::Truncate
                    | Change::Revise { .. }
                    | Change::AddIndex { .. }
                    | Change::DropIndex(_),
                    None,
                ) => return Err(Error::TableNotFound),
                (Change::Create { definition, postgres_definition, partitions, schema }, None) => {
                    let tablets = self.engine().stage_create_tablets(tx, partitions - 1).map_err(Error::Storage)?;
                    let tablet = tablets[0];
                    if let Some(schema) = schema {
                        let layout = crate::Table::physical_layout(schema).map_err(|_| Error::InvalidCatalog)?;
                        self.engine().stage_layout(tx, tablet, Some(&layout)).map_err(Error::Storage)?;
                    }
                    (
                        Some(Table {
                            schema: schema.map(|s| s.encode()).transpose().map_err(|_| Error::InvalidCatalog)?.unwrap_or_default(),
                            oid: Catalog::new(self.engine()).edit(tx, &snapshot).stage_relation_oid()?,
                            tablet,
                            additional_tablets: tablets[1..].to_vec(),
                            revision: NonZeroU64::MIN,
                            definition: definition.to_vec(),
                            postgres_definition: postgres_definition.map(<[u8]>::to_vec),
                            comment: None,
                            indexes: Vec::new(),
                        }),
                        tablet,
                    )
                }
                (Change::Drop, Some(table)) => {
                    let tablets: Vec<_> = table.tablets().collect();
                    self.engine()
                        .stage_retire_tablets(&tx, &tablets).map_err(Error::Storage)?;
                    if !table.schema.is_empty() {
                        self.engine().stage_layout(tx, table.tablet, None).map_err(Error::Storage)?;
                    }
                    (None, table.tablet)
                }
                (Change::Truncate, Some(table)) => {
                    let old: Vec<_> = table.tablets().collect();
                    self.engine()
                        .stage_retire_tablets(&tx, &old).map_err(Error::Storage)?;
                    let mut indexes = table.indexes.clone();
                    let partitions = table.additional_tablets.len() + 1;
                    let tablets = self.engine().stage_create_tablets(tx, old.len() - 1).map_err(Error::Storage)?;
                    let tablet = tablets[0];
                    if !table.schema.is_empty() {
                        let schema = catalog_metadata::native_table::VersionedColumns::decode(&table.schema)
                            .map_err(|_| Error::InvalidCatalog)?;
                        let layout = crate::Table::physical_layout(&schema).map_err(|_| Error::InvalidCatalog)?;
                        self.engine().stage_layout(tx, table.tablet, None).map_err(Error::Storage)?;
                        self.engine().stage_layout(tx, tablet, Some(&layout)).map_err(Error::Storage)?;
                    }
                    let mut groups = tablets.chunks_exact(partitions);
                    let data = groups.next().ok_or(Error::InvalidCatalog)?;
                    for (index, group) in indexes.iter_mut().zip(groups) {
                        index.tablet = group[0];
                        index.additional_tablets.clone_from_slice(&group[1..]);
                    }
                    let revision = table.next_revision()?;
                    (
                        Some(Table {
                            oid: table.oid,
                            schema: table.schema.clone(),
                            tablet,
                            additional_tablets: data[1..].to_vec(),
                            revision,
                            definition: table.definition.clone(),
                            postgres_definition: table.postgres_definition.clone(),
                            comment: table.comment.clone(),
                            indexes,
                        }),
                        tablet,
                    )
                }
                (Change::DropIndex(name), Some(table)) => {
                    let mut indexes = table.indexes.clone();
                    let position = indexes
                        .iter()
                        .position(|index| index.name.eq_ignore_ascii_case(name))
                        .ok_or(Error::IndexNotFound)?;
                    let removed = indexes.remove(position);
                    let revision = table.next_revision()?;
                    for id in table.data_tablets() {
                        self.engine().stage_tablet_write_revision(tx, id, revision).map_err(Error::Storage)?;
                    }
                    self.engine()
                        .stage_retire_tablets(tx, &removed.tablets().collect::<Vec<_>>())
                        .map_err(Error::Storage)?;
                    (
                        Some(Table {
                            oid: table.oid,
                            schema: table.schema.clone(),
                            tablet: table.tablet,
                            additional_tablets: table.additional_tablets.clone(),
                            revision,
                            definition: table.definition.clone(),
                            postgres_definition: table.postgres_definition.clone(),
                            comment: table.comment.clone(),
                            indexes,
                        }),
                        table.tablet,
                    )
                }
                (
                    Change::Revise {
                        expected,
                        definition,
                        postgres_definition,
                    },
                    Some(table),
                ) => {
                    if table.revision != expected {
                        return Err(Error::Transaction(engine::TransactionError::StaleSchema));
                    }
                    let revision = table.next_revision()?;
                    for id in table.data_tablets() {
                        self.engine().stage_tablet_write_revision(tx, id, revision).map_err(Error::Storage)?;
                    }
                    (
                        Some(Table {
                            oid: table.oid,
                            schema: table.schema.clone(),
                            tablet: table.tablet,
                            additional_tablets: table.additional_tablets.clone(),
                            revision,
                            definition: definition.to_vec(),
                            comment: table.comment.clone(),
                            postgres_definition: postgres_definition.map_or_else(
                                || table.postgres_definition.clone(),
                                |definition| Some(definition.to_vec()),
                            ),
                            indexes: table.indexes.clone(),
                        }),
                        table.tablet,
                    )
                }
                (
                    Change::AddIndex {
                        expected,
                        name,
                        column,
                        unique,
                        definition,
                        key,
                    },
                    Some(table),
                ) => {
                    if table.revision != expected {
                        return Err(Error::Transaction(engine::TransactionError::StaleSchema));
                    }
                    if table
                        .indexes
                        .iter()
                        .any(|index| index.name.eq_ignore_ascii_case(name))
                    {
                        return Err(Error::IndexExists);
                    }
                    let revision = table.next_revision()?;
                    let mut tablets = Vec::new();
                    for tablet in table.data_tablets() {
                        let target = self.engine().stage_create_tablet(tx).map_err(Error::Storage)?;
                        super::ddl::Ddl::new(self.engine()).backfill_index(
                            &target, tablet, revision, unique, &mut |primary, row| key(primary,row).map_err(super::QueryError::catalog)
                        ).map_err(|err| match err {
                            super::QueryError::Transaction(e) => Error::Transaction(e),
                            super::QueryError::Tablet(e) => std::sync::Arc::try_unwrap(e).map_or(Error::InvalidCatalog, Error::Tablet),
                            _ => Error::InvalidCatalog,
                        })?;
                        tablets.push(target.id());
                    }
                    let index = Index {
                        tablet: tablets[0],
                        additional_tablets: tablets[1..].to_vec(),
                        column,
                        name: name.to_vec(),
                        unique,
                        definition: definition.to_vec(),
                        statistics: Vec::new(),
                    };
                    let mut indexes = table.indexes.clone();
                    indexes.push(index);
                    (
                        Some(Table {
                            oid: table.oid,
                            schema: table.schema.clone(),
                            tablet: table.tablet,
                            additional_tablets: table.additional_tablets.clone(),
                            revision,
                            definition: table.definition.clone(),
                            postgres_definition: table.postgres_definition.clone(),
                            comment: table.comment.clone(),
                            indexes,
                        }),
                        table.tablet,
                    )
                }
            };
            let before = table.as_ref().map(Table::encode);
            let after = next.as_ref().map(Table::encode);
            self.change_catalog_record(&tx, key, before.as_deref(), after.as_deref())?;
            Ok(tablet)
        })()
    }

    fn change_catalog_record(
        &self,
        tx: &Transaction,
        key: &[u8],
        before: Option<&[u8]>,
        after: Option<&[u8]>,
    ) -> Result<(), Error> {
        let snapshot = self.engine().snapshot(Some(tx)).map_err(Error::Transaction)?;
        Catalog::new(self.engine()).edit(tx, &snapshot).stage_record(key, before, after)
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
