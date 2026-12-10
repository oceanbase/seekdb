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

use std::{
    num::{NonZeroU32, NonZeroU64},
    ops::Bound::{Excluded, Included, Unbounded},
    time::{Duration, Instant},
};

use tablet_storage::TabletStore;
use transaction::{
    BaseRow, CommitProgress, EffectCommitError, EffectKind, Engine, InsertBase, Isolation, Mutation, ScanRange,
    Snapshot, Statement, StorageEffect, TabletId, Transaction,
};

use crate::{Error, Instance};

pub(crate) const TABLET: TabletId = TabletId(1);
pub const DEFAULT_DATABASE: &str = "test";
const TABLE_FORMAT: &[u8; 4] = b"STB3";
const TABLE_WITH_IDENTITY: &[u8; 4] = b"STB4";
const DATABASE_MARKER: &[u8] = b"SDB1";
const OID_COUNTER: &[u8] = &[2];
const FIRST_USER_OID: u32 = 16384;
// Reserve the upper half for projecting table identities in STB3 records.
const LEGACY_OID_START: u32 = 1 << 31;

#[derive(Clone, Copy)]
pub struct TableName<'a> {
    pub database: &'a str,
    pub table: &'a str,
}

impl<'a> From<&'a str> for TableName<'a> {
    fn from(table: &'a str) -> Self {
        Self {
            database: DEFAULT_DATABASE,
            table,
        }
    }
}

fn check_name(name: &str) -> Result<(), Error> {
    if name.is_empty() || name.as_bytes().contains(&0) {
        return Err(Error::InvalidCatalog);
    }
    Ok(())
}

fn database_key(database: &str) -> Result<Vec<u8>, Error> {
    check_name(database)?;
    let mut key = vec![0];
    key.extend_from_slice(database.as_bytes());
    Ok(key)
}

fn table_prefix(database: &str) -> Result<Vec<u8>, Error> {
    check_name(database)?;
    let mut key = vec![1];
    key.extend_from_slice(database.as_bytes());
    key.push(0);
    Ok(key)
}

impl TableName<'_> {
    fn key(self) -> Result<Vec<u8>, Error> {
        check_name(self.table)?;
        let mut key = table_prefix(self.database)?;
        key.extend_from_slice(self.table.as_bytes());
        Ok(key)
    }
}

/// Identity of a catalog relation, retained when its physical tablet changes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RelationId(pub u64);

pub struct Table {
    pub id: RelationId,
    oid: Option<NonZeroU32>,
    pub tablet: TabletId,
    pub revision: NonZeroU64,
    pub definition: Vec<u8>,
    pub indexes: Vec<Index>,
}

#[derive(Clone)]
pub struct Index {
    pub tablet: TabletId,
    pub column: u64,
    pub name: Vec<u8>,
    pub unique: bool,
}

type IndexKey<'a> = dyn FnMut(&[u8], &[u8]) -> Result<Option<Vec<u8>>, Error> + 'a;

enum Change<'a> {
    Create(&'a [u8]),
    Drop,
    Truncate,
    AddIndex {
        expected: NonZeroU64,
        name: &'a [u8],
        column: u64,
        unique: bool,
        key: &'a mut IndexKey<'a>,
    },
    DropIndex(&'a [u8]),
    Revise {
        expected: (RelationId, NonZeroU64),
        definition: &'a [u8],
        dropped_column: Option<u64>,
    },
}

impl Table {
    fn tablets(&self) -> impl Iterator<Item = TabletId> + '_ {
        std::iter::once(self.tablet).chain(self.indexes.iter().map(|index| index.tablet))
    }

    fn next_revision(&self) -> Result<NonZeroU64, Error> {
        self.revision.checked_add(1).ok_or(Error::InvalidCatalog)
    }

    fn encode(&self) -> Vec<u8> {
        let mut value = Vec::with_capacity(TABLE_FORMAT.len() + 16 + self.definition.len());
        if self.oid.is_none() && self.id.0 == self.tablet.0 {
            value.extend_from_slice(TABLE_FORMAT);
        } else {
            value.extend_from_slice(TABLE_WITH_IDENTITY);
            value.extend_from_slice(&self.id.0.to_le_bytes());
            value.extend_from_slice(&self.oid.map_or(0, NonZeroU32::get).to_le_bytes());
        }
        value.extend_from_slice(&self.tablet.0.to_le_bytes());
        value.extend_from_slice(&self.revision.get().to_le_bytes());
        value.extend_from_slice(&(self.indexes.len() as u32).to_le_bytes());
        for index in &self.indexes {
            value.extend_from_slice(&index.tablet.0.to_le_bytes());
            value.extend_from_slice(&index.column.to_le_bytes());
            value.push(u8::from(index.unique));
            value.extend_from_slice(&(index.name.len() as u32).to_le_bytes());
            value.extend_from_slice(&index.name);
        }
        value.extend_from_slice(&self.definition);
        value
    }

    fn decode_identity(
        value: &[u8],
    ) -> Result<(RelationId, Option<NonZeroU32>, TabletId, &[u8]), Error> {
        let (relation_id, oid, value) = if let Some(bytes) = value.strip_prefix(TABLE_WITH_IDENTITY) {
            let (id, rest) = bytes.split_first_chunk::<8>().ok_or(Error::InvalidCatalog)?;
            let (oid, rest) = rest.split_first_chunk().ok_or(Error::InvalidCatalog)?;
            let oid = NonZeroU32::new(u32::from_le_bytes(*oid));
            if oid.is_some_and(|oid| !(FIRST_USER_OID..LEGACY_OID_START).contains(&oid.get())) {
                return Err(Error::InvalidCatalog);
            }
            (Some(RelationId(decode_tablet(id)?.0)), oid, rest)
        } else {
            (None, None, value.strip_prefix(TABLE_FORMAT).ok_or(Error::InvalidCatalog)?)
        };
        let (tablet, rest) = value.split_first_chunk::<8>().ok_or(Error::InvalidCatalog)?;
        let tablet = decode_tablet(tablet)?;
        Ok((relation_id.unwrap_or(RelationId(tablet.0)), oid, tablet, rest))
    }

    fn decode(value: &[u8]) -> Result<Self, Error> {
        let (id, oid, tablet, rest) = Self::decode_identity(value)?;
        let (revision, rest) = rest.split_first_chunk().ok_or(Error::InvalidCatalog)?;
        let (count, mut rest) = rest.split_first_chunk().ok_or(Error::InvalidCatalog)?;
        let mut indexes = Vec::new();
        for _ in 0..u32::from_le_bytes(*count) {
            let (tablet, tail) = rest.split_first_chunk::<8>().ok_or(Error::InvalidCatalog)?;
            let (column, tail) = tail.split_first_chunk().ok_or(Error::InvalidCatalog)?;
            let (unique, tail) = match tail.split_first() {
                Some((0, tail)) => (false, tail),
                Some((1, tail)) => (true, tail),
                _ => return Err(Error::InvalidCatalog),
            };
            let (len, tail) = tail.split_first_chunk().ok_or(Error::InvalidCatalog)?;
            let (name, tail) = tail
                .split_at_checked(u32::from_le_bytes(*len) as usize)
                .ok_or(Error::InvalidCatalog)?;
            indexes.push(Index {
                tablet: decode_tablet(tablet)?,
                column: u64::from_le_bytes(*column),
                name: name.to_vec(),
                unique,
            });
            rest = tail;
        }
        Ok(Self {
            id,
            oid,
            tablet,
            revision: NonZeroU64::new(u64::from_le_bytes(*revision))
                .ok_or(Error::InvalidCatalog)?,
            definition: rest.to_vec(),
            indexes,
        })
    }

    pub fn write_target(&self) -> transaction::WriteTarget {
        transaction::WriteTarget {
            tablet: self.tablet,
            schema_version: Some(self.revision),
        }
    }
}

pub(crate) fn validate_live_roots(engine: &Engine, tablets: &TabletStore) -> Result<(), Error> {
    let snapshot = engine.snapshot(None).map_err(Error::Transaction)?;
    let catalog = tablets.pin_read(TABLET, &snapshot).map_err(Error::Tablet)?;
    let rows = catalog
        .scan(ScanRange {
            lower: Unbounded,
            upper: Unbounded,
            reverse: false,
            limit: usize::MAX,
        })
        .map_err(Error::Tablet)?;
    for row in rows {
        let (key, row) = row.map_err(Error::Tablet)?;
        if key.as_slice() == OID_COUNTER {
            decode_oid_counter(&row.value)?;
            continue;
        }
        if let Some((0, name)) = key.split_first() {
            check_name(std::str::from_utf8(name).map_err(|_| Error::InvalidCatalog)?)?;
            if row.value.as_ref() != DATABASE_MARKER {
                return Err(Error::InvalidCatalog);
            }
            continue;
        }
        let Some((1, name)) = key.split_first() else {
            return Err(Error::InvalidCatalog);
        };
        let delimiter = name
            .iter()
            .position(|&byte| byte == 0)
            .ok_or(Error::InvalidCatalog)?;
        let (database, rest) = name.split_at(delimiter);
        let relation = &rest[1..];
        let database = std::str::from_utf8(database).map_err(|_| Error::InvalidCatalog)?;
        check_name(std::str::from_utf8(relation).map_err(|_| Error::InvalidCatalog)?)?;
        if !has_database(&catalog, database)? {
            return Err(Error::InvalidCatalog);
        }
        let table = Table::decode(&row.value)?;
        tablets.pin(table.tablet).map_err(Error::Tablet)?;
        for index in table.indexes {
            tablets.pin(index.tablet).map_err(Error::Tablet)?;
        }
    }
    Ok(())
}

fn has_database(read: &tablet_storage::TabletRead, database: &str) -> Result<bool, Error> {
    if database == DEFAULT_DATABASE {
        return Ok(true);
    }
    let key = database_key(database)?;
    let [row] = read
        .get_many(&[&key])
        .map_err(Error::Tablet)?
        .try_into()
        .map_err(|_| Error::InvalidCatalog)?;
    match row {
        None => Ok(false),
        Some(row) if row.value.as_ref() == DATABASE_MARKER => Ok(true),
        Some(_) => Err(Error::InvalidCatalog),
    }
}

impl Instance {
    pub fn database_exists(&self, snapshot: &Snapshot, database: &str) -> Result<bool, Error> {
        let read = self
            .tablets
            .pin_read(TABLET, snapshot)
            .map_err(Error::Tablet)?;
        has_database(&read, database)
    }

    pub fn create_database(&self, database: &str) -> Result<(), Error> {
        self.change_database(database, true)
    }

    /// Retire every table and index in this namespace at the same version.
    pub fn drop_database(&self, database: &str) -> Result<(), Error> {
        self.change_database(database, false)
    }

    fn change_database(&self, database: &str, create: bool) -> Result<(), Error> {
        let key = database_key(database)?;
        let _guard = self.ddl.lock().map_err(|_| Error::InvalidCatalog)?;
        let snapshot = self.engine.snapshot(None).map_err(Error::Transaction)?;
        let catalog = self
            .tablets
            .pin_read(TABLET, &snapshot)
            .map_err(Error::Tablet)?;
        match (create, has_database(&catalog, database)?) {
            (true, true) => return Err(Error::DatabaseExists),
            (false, false) => return Err(Error::DatabaseNotFound),
            _ => {}
        }
        if !create && database == DEFAULT_DATABASE {
            return Err(Error::InvalidCatalog);
        }
        let tx = self
            .engine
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
                let table = Table::decode(&row.value)?;
                tablets.extend(table.tablets());
                tables.push((key, row.value));
            }
            if !tablets.is_empty() {
                self.engine
                    .stage_tablet_removal(&tx, &tablets)
                    .map_err(Error::Transaction)?;
            }
            for (key, value) in tables {
                self.change_catalog_record(&tx, &key, Some(&value), None)?;
            }
            self.change_catalog_record(&tx, &key, Some(DATABASE_MARKER), None)
        })();
        self.finish_catalog(&tx, staged)
    }

    pub fn find_table<'a>(
        &self,
        snapshot: &Snapshot,
        name: impl Into<TableName<'a>>,
    ) -> Result<Option<Table>, Error> {
        let name = name.into();
        let read = self
            .tablets
            .pin_read(TABLET, snapshot)
            .map_err(Error::Tablet)?;
        if !has_database(&read, name.database)? {
            return Err(Error::DatabaseNotFound);
        }
        let [row] = read
            .get_many(&[&name.key()?])
            .map_err(Error::Tablet)?
            .try_into()
            .map_err(|_| Error::InvalidCatalog)?;
        row.map(|row| Table::decode(&row.value)).transpose()
    }

    /// List relation names and OIDs visible in the supplied catalog snapshot.
    pub fn list_tables(
        &self,
        snapshot: &Snapshot,
        database: &str,
    ) -> Result<Vec<(String, u32)>, Error> {
        let read = self.tablets.pin_read(TABLET, snapshot).map_err(Error::Tablet)?;
        if !has_database(&read, database)? {
            return Err(Error::DatabaseNotFound);
        }
        let prefix = table_prefix(database)?;
        let mut upper = prefix.clone();
        *upper.last_mut().unwrap() = 1;
        let scan = read.scan(ScanRange {
            lower: Included(&prefix),
            upper: Excluded(&upper),
            reverse: false,
            limit: usize::MAX,
        }).map_err(Error::Tablet)?;
        scan.map(|row| {
            let (key, row) = row.map_err(Error::Tablet)?;
            let name = String::from_utf8(key[prefix.len()..].to_vec())
                .map_err(|_| Error::InvalidCatalog)?;
            let (id, oid, _, _) = Table::decode_identity(&row.value)?;
            let oid = match oid {
                Some(oid) => oid.get(),
                None => u32::try_from(id.0).ok()
                    .and_then(|id| id.checked_add(LEGACY_OID_START))
                    .ok_or(Error::InvalidCatalog)?,
            };
            Ok((name, oid))
        }).collect()
    }

    /// Move the catalog name in one commit while retaining the relation and tablet.
    pub fn rename_table(&self, from: TableName<'_>, to: TableName<'_>) -> Result<(), Error> {
        if from.database != to.database {
            return Err(Error::InvalidCatalog);
        }
        let from_key = from.key()?;
        let to_key = to.key()?;
        let _guard = self.ddl.lock().map_err(|_| Error::InvalidCatalog)?;
        let snapshot = self.engine.snapshot(None).map_err(Error::Transaction)?;
        let table = self.find_table(&snapshot, from)?.ok_or(Error::TableNotFound)?;
        if self.find_table(&snapshot, to)?.is_some() {
            return Err(Error::TableExists);
        }
        let tx = self.engine.begin(Isolation::ReadCommitted, false).map_err(Error::Transaction)?;
        let value = table.encode();
        let staged = (|| {
            self.change_catalog_record(&tx, &from_key, Some(&value), None)?;
            self.change_catalog_record(&tx, &to_key, None, Some(&value))
        })();
        self.finish_catalog(&tx, staged)
    }

    /// Publish the table definition and its tablet at the same commit version.
    pub fn create_table<'a>(
        &self,
        name: impl Into<TableName<'a>>,
        definition: &[u8],
    ) -> Result<TabletId, Error> {
        self.change_table(name.into(), Change::Create(definition))
    }

    /// Retire the tablet and remove the name. Pinned readers retain the old view.
    pub fn drop_table<'a>(&self, name: impl Into<TableName<'a>>) -> Result<TabletId, Error> {
        self.change_table(name.into(), Change::Drop)
    }

    /// Replace the base and secondary index tablets in one catalog commit.
    pub fn truncate_table<'a>(&self, name: impl Into<TableName<'a>>) -> Result<TabletId, Error> {
        self.change_table(name.into(), Change::Truncate)
    }

    /// Publish a new table definition and fence writers using the previous revision.
    /// The new definition must retain a way to read every existing row in this tablet.
    /// Secondary indexes on a dropped column retire in the same commit.
    pub fn revise_table<'a>(
        &self,
        name: impl Into<TableName<'a>>,
        expected: &Table,
        definition: &[u8],
        dropped_column: Option<u64>,
    ) -> Result<(), Error> {
        self.change_table(
            name.into(),
            Change::Revise {
                expected: (expected.id, expected.revision),
                definition,
                dropped_column,
            },
        )
        .map(|_| ())
    }

    /// Build from a pinned snapshot while the base table admits writes.
    /// Publish after reconciling the remaining changes under a write reservation.
    pub fn create_index<'a>(
        &self,
        table: impl Into<TableName<'a>>,
        expected: NonZeroU64,
        name: &[u8],
        column: u64,
        unique: bool,
        mut key: impl FnMut(&[u8], &[u8]) -> Result<Option<Vec<u8>>, Error>,
    ) -> Result<(), Error> {
        if name.is_empty() || name.len() > u32::MAX as usize {
            return Err(Error::InvalidCatalog);
        }
        self.change_table(
            table.into(),
            Change::AddIndex {
                expected,
                name,
                column,
                unique,
                key: &mut key,
            },
        )
        .map(|_| ())
    }

    /// Remove the index from the published schema and retire its tablet at the same version.
    pub fn drop_index<'a>(
        &self,
        table: impl Into<TableName<'a>>,
        name: &[u8],
    ) -> Result<(), Error> {
        self.change_table(table.into(), Change::DropIndex(name))
            .map(|_| ())
    }

    fn stage_relation_oid(
        &self,
        tx: &Transaction,
        snapshot: &Snapshot,
    ) -> Result<NonZeroU32, Error> {
        let read = self.tablets.pin_read(TABLET, snapshot).map_err(Error::Tablet)?;
        let [row] = read
            .get_many(&[OID_COUNTER])
            .map_err(Error::Tablet)?
            .try_into()
            .map_err(|_| Error::InvalidCatalog)?;
        let before = row.as_ref().map(|row| row.value.as_ref());
        let next = match before {
            None => FIRST_USER_OID,
            Some(value) => decode_oid_counter(value)? + 1,
        };
        if next >= LEGACY_OID_START {
            return Err(Error::InvalidCatalog);
        }
        self.change_catalog_record(tx, OID_COUNTER, before, Some(&next.to_le_bytes()))?;
        NonZeroU32::new(next).ok_or(Error::InvalidCatalog)
    }

    fn stage_create_tablet(&self, tx: &Transaction) -> Result<TabletId, Error> {
        Ok(self.stage_create_tablets(tx, 0)?[0])
    }

    fn stage_create_tablets(
        &self,
        tx: &Transaction,
        additional: usize,
    ) -> Result<Vec<TabletId>, Error> {
        let tablet_id = |id: u64| {
            id.checked_add(TABLET.0)
                .map(TabletId)
                .ok_or(Error::InvalidCatalog)
        };
        let mut tablets = vec![tablet_id(tx.id().0)?];
        for _ in 0..additional {
            let id = self
                .engine
                .allocate_object_id()
                .map_err(Error::Transaction)?;
            tablets.push(tablet_id(id.get())?);
        }
        self.engine
            .stage_native_tablet_creation(tx, &tablets)
            .map_err(Error::Transaction)?;
        Ok(tablets)
    }

    fn insert_backfill_key(
        &self,
        tx: &Transaction,
        statement: &Statement,
        index: &Index,
        key: &[u8],
        primary: &[u8],
    ) -> Result<(), Error> {
        if index.unique {
            self.engine.insert_statement_batch(
                tx,
                statement,
                index.tablet,
                &[Mutation::insert(key, primary)],
                InsertBase {
                    upper_version: 0,
                    physical_after: 0,
                    physical_through: 0,
                    rows: &[BaseRow::Absent],
                },
            )
        } else {
            self.engine.write_statement_batch(
                tx,
                statement,
                index.tablet,
                &[Mutation::put(key, primary)],
            )
        }
        .map_err(Error::Transaction)
    }

    fn backfill_index(
        &self,
        tx: &Transaction,
        table: TabletId,
        revision: NonZeroU64,
        index: &Index,
        project: &mut IndexKey<'_>,
    ) -> Result<(), Error> {
        let initial = self.engine.snapshot(None).map_err(Error::Transaction)?;
        let source = self
            .tablets
            .pin_read(table, &initial)
            .map_err(Error::Tablet)?;
        let rows = source
            .scan(ScanRange {
                lower: Unbounded,
                upper: Unbounded,
                reverse: false,
                limit: usize::MAX,
            })
            .map_err(Error::Tablet)?;
        let statement = self
            .engine
            .begin_statement(tx)
            .map_err(Error::Transaction)?;
        let result: Result<(), Error> = (|| {
            for row in rows {
                let (primary, row) = row.map_err(Error::Tablet)?;
                if let Some(key) = project(&primary, &row.value)? {
                    self.insert_backfill_key(tx, &statement, index, &key, &primary)?;
                }
            }
            Ok(())
        })();
        let end = self.engine.end_statement(tx, &statement, result.is_err());
        result?;
        end.map_err(Error::Transaction)?;
        drop(source);

        // Catch up while the table still accepts writes. Only changes arriving
        // during this pass or while waiting for admission remain at cutover.
        let caught_up = self.engine.snapshot(None).map_err(Error::Transaction)?;
        self.catch_up_index(tx, table, index, &initial, &caught_up, project)?;
        drop(initial);

        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            match self.engine.stage_write_schema(tx, &[table], revision) {
                Err(transaction::Error::Conflict) if Instant::now() < deadline => {
                    std::thread::sleep(Duration::from_millis(2));
                }
                result => {
                    result.map_err(Error::Transaction)?;
                    break;
                }
            }
        }
        let cutover = self.engine.snapshot(None).map_err(Error::Transaction)?;
        self.catch_up_index(tx, table, index, &caught_up, &cutover, project)
    }

    fn catch_up_index(
        &self,
        tx: &Transaction,
        table: TabletId,
        index: &Index,
        earlier: &Snapshot,
        later: &Snapshot,
        project: &mut IndexKey<'_>,
    ) -> Result<(), Error> {
        if earlier.version() == later.version() {
            return Ok(());
        }
        let changes = later
            .committed_rows_since(earlier, table)
            .map_err(Error::Transaction)?;
        let before = self
            .tablets
            .pin_read(table, earlier)
            .map_err(Error::Tablet)?;
        let after = self.tablets.pin_read(table, later).map_err(Error::Tablet)?;
        let statement = self
            .engine
            .begin_statement(tx)
            .map_err(Error::Transaction)?;
        let result: Result<(), Error> = (|| {
            let mut previous = None;
            let mut unique_insertions = Vec::new();
            for change in changes {
                let primary = change.map_err(Error::Transaction)?.key;
                if previous.as_ref() == Some(&primary) {
                    continue;
                }
                let mut key_at = |read: &tablet_storage::TabletRead| {
                    read.get_many(&[&primary])
                        .map_err(Error::Tablet)?
                        .pop()
                        .flatten()
                        .map(|row| project(&primary, &row.value))
                        .transpose()
                        .map(Option::flatten)
                };
                let old = key_at(&before)?;
                let new = key_at(&after)?;
                if old != new {
                    if let Some(key) = &old {
                        self.engine
                            .write_statement_batch(
                                tx,
                                &statement,
                                index.tablet,
                                &[Mutation::delete_row(key, Some(key), &primary)],
                            )
                            .map_err(Error::Transaction)?;
                    }
                    if let Some(key) = new {
                        if index.unique {
                            unique_insertions.push((key, primary.clone()));
                        } else {
                            self.insert_backfill_key(tx, &statement, index, &key, &primary)?;
                        }
                    }
                }
                previous = Some(primary);
            }
            // A value may move to a different primary key within this WAL window.
            for (key, primary) in unique_insertions {
                self.insert_backfill_key(tx, &statement, index, &key, &primary)?;
            }
            Ok(())
        })();
        let end = self.engine.end_statement(tx, &statement, result.is_err());
        result?;
        end.map_err(Error::Transaction)
    }

    fn change_table(&self, name: TableName<'_>, change: Change<'_>) -> Result<TabletId, Error> {
        let key = name.key()?;
        let _guard = self.ddl.lock().map_err(|_| Error::InvalidCatalog)?;
        let snapshot = self.engine.snapshot(None).map_err(Error::Transaction)?;
        let table = self.find_table(&snapshot, name)?;
        let tx = self
            .engine
            .begin(Isolation::ReadCommitted, false)
            .map_err(Error::Transaction)?;
        let staged = (|| {
            let key = key.as_slice();
            let (next, tablet) = match (change, table.as_ref()) {
                (Change::Create(_), Some(_)) => return Err(Error::TableExists),
                (
                    Change::Drop
                    | Change::Truncate
                    | Change::Revise { .. }
                    | Change::AddIndex { .. }
                    | Change::DropIndex(_),
                    None,
                ) => return Err(Error::TableNotFound),
                (Change::Create(definition), None) => {
                    let id = self.engine.allocate_object_id().map_err(Error::Transaction)?
                        .get().checked_add(TABLET.0).ok_or(Error::InvalidCatalog)?;
                    let oid = self.stage_relation_oid(&tx, &snapshot)?;
                    let tablet = self.stage_create_tablet(&tx)?;
                    (
                        Some(Table {
                            id: RelationId(id),
                            oid: Some(oid),
                            tablet,
                            revision: NonZeroU64::MIN,
                            definition: definition.to_vec(),
                            indexes: Vec::new(),
                        }),
                        tablet,
                    )
                }
                (Change::Drop, Some(table)) => {
                    let tablets: Vec<_> = table.tablets().collect();
                    self.engine
                        .stage_tablet_removal(&tx, &tablets)
                        .map_err(Error::Transaction)?;
                    (None, table.tablet)
                }
                (Change::Truncate, Some(table)) => {
                    let old: Vec<_> = table.tablets().collect();
                    self.engine
                        .stage_tablet_removal(&tx, &old)
                        .map_err(Error::Transaction)?;
                    let mut indexes = table.indexes.clone();
                    let tablets = self.stage_create_tablets(&tx, indexes.len())?;
                    let tablet = tablets[0];
                    for (index, id) in indexes.iter_mut().zip(tablets.into_iter().skip(1)) {
                        index.tablet = id;
                    }
                    let revision = table.next_revision()?;
                    (
                        Some(Table {
                            id: table.id,
                            oid: table.oid,
                            tablet,
                            revision,
                            definition: table.definition.clone(),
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
                    self.engine
                        .stage_write_schema(&tx, &[table.tablet], revision)
                        .map_err(Error::Transaction)?;
                    self.engine
                        .stage_tablet_removal(&tx, &[removed.tablet])
                        .map_err(Error::Transaction)?;
                    (
                        Some(Table {
                            id: table.id,
                            oid: table.oid,
                            tablet: table.tablet,
                            revision,
                            definition: table.definition.clone(),
                            indexes,
                        }),
                        table.tablet,
                    )
                }
                (
                    Change::Revise {
                        expected,
                        definition,
                        dropped_column,
                    },
                    Some(table),
                ) => {
                    if (table.id, table.revision) != expected {
                        return Err(Error::Transaction(transaction::Error::StaleSchema));
                    }
                    let revision = table.next_revision()?;
                    self.engine
                        .stage_write_schema(&tx, &[table.tablet], revision)
                        .map_err(Error::Transaction)?;
                    let mut indexes = table.indexes.clone();
                    if let Some(column) = dropped_column {
                        let removed: Vec<_> = indexes.extract_if(.., |index| index.column == column)
                            .map(|index| index.tablet).collect();
                        if !removed.is_empty() {
                            self.engine.stage_tablet_removal(&tx, &removed)
                                .map_err(Error::Transaction)?;
                        }
                    }
                    (
                        Some(Table {
                            id: table.id,
                            oid: table.oid,
                            tablet: table.tablet,
                            revision,
                            definition: definition.to_vec(),
                            indexes,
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
                        key,
                    },
                    Some(table),
                ) => {
                    if table.revision != expected {
                        return Err(Error::Transaction(transaction::Error::StaleSchema));
                    }
                    if table
                        .indexes
                        .iter()
                        .any(|index| index.name.eq_ignore_ascii_case(name))
                    {
                        return Err(Error::IndexExists);
                    }
                    let revision = table.next_revision()?;
                    let index = Index {
                        tablet: self.stage_create_tablet(&tx)?,
                        column,
                        name: name.to_vec(),
                        unique,
                    };
                    self.backfill_index(&tx, table.tablet, revision, &index, key)?;
                    let mut indexes = table.indexes.clone();
                    indexes.push(index);
                    (
                        Some(Table {
                            id: table.id,
                            oid: table.oid,
                            tablet: table.tablet,
                            revision,
                            definition: table.definition.clone(),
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
        })();
        self.finish_catalog(&tx, staged)
    }

    fn change_catalog_record(
        &self,
        tx: &Transaction,
        key: &[u8],
        before: Option<&[u8]>,
        after: Option<&[u8]>,
    ) -> Result<(), Error> {
        let mutation = match (before, after) {
            (None, Some(value)) => Mutation::insert(key, value),
            (Some(before), Some(value)) => Mutation::update(key, value, before),
            (Some(before), None) => Mutation::delete_row(key, Some(key), before),
            (None, None) => return Err(Error::InvalidCatalog),
        };
        let statement = self
            .engine
            .begin_statement(tx)
            .map_err(Error::Transaction)?;
        let write = if before.is_none() {
            self.tablets
                .insert_batch(&self.engine, tx, &statement, TABLET.into(), &[mutation])
                .map_err(Error::Tablet)
        } else {
            self.engine
                .write_statement_batch(tx, &statement, TABLET, &[mutation])
                .map_err(Error::Transaction)
        };
        let end = self.engine.end_statement(tx, &statement, write.is_err());
        write?;
        end.map_err(Error::Transaction)
    }

    fn finish_catalog<T>(&self, tx: &Transaction, staged: Result<T, Error>) -> Result<T, Error> {
        let value = match staged {
            Ok(value) => value,
            Err(error) => {
                self.engine.abort(tx).map_err(Error::Transaction)?;
                return Err(error);
            }
        };
        if let CommitProgress::Install(commit) = self
            .engine
            .commit_with_storage(tx)
            .map_err(Error::Transaction)?
        {
            commit
                .install(|commit| install_effects(&self.tablets, commit.effects()))
                .map_err(|error| {
                    let cause = match error {
                        EffectCommitError::Install(error) => error,
                        EffectCommitError::Transaction(error) => Error::Transaction(error),
                    };
                    Error::CommitUnknown(Box::new(cause))
                })?;
        }
        Ok(value)
    }
}

fn decode_oid_counter(value: &[u8]) -> Result<u32, Error> {
    let oid = u32::from_le_bytes(value.try_into().map_err(|_| Error::InvalidCatalog)?);
    if !(FIRST_USER_OID..LEGACY_OID_START).contains(&oid) {
        return Err(Error::InvalidCatalog);
    }
    Ok(oid)
}

fn decode_tablet(payload: &[u8]) -> Result<TabletId, Error> {
    let id = u64::from_le_bytes(payload.try_into().map_err(|_| Error::InvalidCatalog)?);
    if id <= TABLET.0 {
        return Err(Error::InvalidCatalog);
    }
    Ok(TabletId(id))
}

pub(crate) fn install_effects<T: AsRef<[u8]>>(
    tablets: &TabletStore,
    effects: &[StorageEffect<T>],
) -> Result<(), Error> {
    for effect in effects {
        match effect.kind {
            EffectKind::CreateNativeTablets => {
                let ids = effect
                    .created_native_tablets()
                    .ok_or(Error::InvalidCatalog)?
                    .collect::<Vec<_>>();
                if ids.iter().any(|id| id.0 <= TABLET.0) {
                    return Err(Error::InvalidCatalog);
                }
                tablets.register_batch(&ids).map_err(Error::Tablet)?;
            }
            // The transaction engine publishes retirement at the commit version.
            EffectKind::DropTablets => {
                let ids = effect.removed_tablets().ok_or(Error::InvalidCatalog)?;
                if ids.into_iter().any(|id| id.0 <= TABLET.0) {
                    return Err(Error::InvalidCatalog);
                }
            }
            EffectKind::WriteSchema => {}
            _ => return Err(Error::InvalidCatalog),
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use transaction::Transaction;

    #[test]
    fn replacing_a_tablet_preserves_relation_identity() {
        let dir = tempfile::tempdir().unwrap();
        let instance = Instance::open(dir.path()).unwrap();
        let tablet = instance.create_table("events", b"schema").unwrap();
        let snapshot = instance.engine().snapshot(None).unwrap();
        let original = instance.find_table(&snapshot, "events").unwrap().unwrap();
        assert_eq!(original.tablet, tablet);
        assert_ne!(original.id.0, tablet.0);

        let replacement = instance.truncate_table("events").unwrap();
        assert_ne!(replacement, tablet);
        let current = instance.engine().snapshot(None).unwrap();
        let truncated = instance.find_table(&current, "events").unwrap().unwrap();
        assert_eq!(truncated.id, original.id);
        assert_eq!(truncated.tablet, replacement);
        assert_eq!(
            instance.find_table(&snapshot, "events").unwrap().unwrap().tablet,
            tablet,
        );

        drop(current);
        drop(snapshot);
        drop(instance);
        let reopened = Instance::open_existing(dir.path()).unwrap();
        let snapshot = reopened.engine().snapshot(None).unwrap();
        let recovered = reopened.find_table(&snapshot, "events").unwrap().unwrap();
        assert_eq!(recovered.id, original.id);
        assert_eq!(recovered.tablet, replacement);
    }

    #[test]
    fn root_installation_rejects_the_whole_group_when_a_tablet_is_retired() {
        let dir = tempfile::tempdir().unwrap();
        let instance = Instance::open(dir.path()).unwrap();
        let retired = instance.create_table("retired", b"schema").unwrap();
        let first = TabletId(retired.0 + 64);
        let engine = instance.engine();
        let writer = engine.begin(Isolation::ReadCommitted, false).unwrap();
        let statement = engine.begin_statement(&writer).unwrap();
        engine
            .write_statement_batch(
                &writer,
                &statement,
                retired,
                &[Mutation::put(b"a", b"one"), Mutation::put(b"b", b"two")],
            )
            .unwrap();
        engine.end_statement(&writer, &statement, false).unwrap();
        engine.commit(&writer).unwrap();
        instance.tablets.flush(engine, retired).unwrap().unwrap();
        instance.drop_table("retired").unwrap();
        instance.checkpoint().unwrap();
        assert!(!instance
            .tablets
            .remove_retired_tablet(retired, std::num::NonZeroUsize::MIN)
            .unwrap());

        let payload = [first, retired]
            .into_iter()
            .flat_map(|id| id.0.to_le_bytes())
            .collect::<Vec<_>>();
        let effects = [StorageEffect {
            kind: EffectKind::CreateNativeTablets,
            payload,
        }];
        assert!(matches!(
            install_effects(&instance.tablets, &effects),
            Err(Error::Tablet(tablet_storage::Error::StaleRoot))
        ));

        drop(instance);
        let instance = Instance::open_existing(dir.path()).unwrap();
        assert!(matches!(
            instance.tablets.pin(first),
            Err(tablet_storage::Error::UnregisteredTablet(id)) if id == first
        ));
    }

    #[test]
    fn restart_installs_root_before_publishing_catalog_row() {
        let dir = tempfile::tempdir().unwrap();
        let roots;
        {
            let instance = Instance::open(dir.path()).unwrap();
            let tx = instance
                .engine
                .begin(Isolation::ReadCommitted, false)
                .unwrap();
            roots = instance.stage_create_tablets(&tx, 1).unwrap();
            persist_with_one_root(&instance, &tx, &roots);
            assert!(matches!(
                instance.tablets.pin(roots[1]),
                Err(tablet_storage::Error::UnregisteredTablet(id)) if id == roots[1]
            ));
        }
        let instance = Instance::open(dir.path()).unwrap();
        let snapshot = instance.engine.snapshot(None).unwrap();
        let table = instance.find_table(&snapshot, "pending").unwrap().unwrap();
        assert_eq!(table.tablet, roots[0]);
        assert_eq!(table.indexes[0].tablet, roots[1]);
        assert!(roots
            .into_iter()
            .all(|tablet| instance.tablets.pin(tablet).is_ok()));
    }

    fn persist_with_one_root(instance: &Instance, tx: &Transaction, roots: &[TabletId]) {
        let statement = instance.engine.begin_statement(tx).unwrap();
        instance
            .tablets
            .insert_batch(
                &instance.engine,
                tx,
                &statement,
                TABLET.into(),
                &[Mutation::insert(
                    &TableName::from("pending").key().unwrap(),
                    &Table {
                        id: RelationId(roots[0].0),
                        oid: None,
                        tablet: roots[0],
                        revision: NonZeroU64::MIN,
                        definition: vec![],
                        indexes: vec![Index {
                            tablet: roots[1],
                            column: 2,
                            name: b"by_value".to_vec(),
                            unique: false,
                        }],
                    }
                    .encode(),
                )],
            )
            .unwrap();
        instance
            .engine
            .end_statement(tx, &statement, false)
            .unwrap();
        let CommitProgress::Install(receipt) = instance.engine.commit_with_storage(tx).unwrap()
        else {
            panic!("create must wait for tablet installation");
        };
        let failed = receipt.install(|_| {
            instance.tablets.register(roots[0]).map_err(Error::Tablet)?;
            Err(Error::InvalidCatalog)
        });
        assert!(matches!(
            failed,
            Err(EffectCommitError::Install(Error::InvalidCatalog))
        ));
    }
}
