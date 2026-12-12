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
    num::NonZeroU64,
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
const PARTITIONED_TABLE_FORMAT: &[u8; 4] = b"STB4";
const POSTGRES_TABLE_FORMAT: &[u8; 4] = b"STB5";
const DATABASE_MARKER: &[u8] = b"SDB1";
const ROLE_PREFIX: u8 = 2;
// Views share the relation namespace but own no storage tablets.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum DefinitionKind {
    View,
    Composite,
    Domain,
    Function,
}

impl DefinitionKind {
    const FUNCTION_SUFFIX: &'static str = "\0fn";

    fn prefix(self) -> &'static [u8] {
        match self {
            Self::View => b"SVW1",
            Self::Composite => b"SCT1",
            Self::Domain => b"SDM1",
            Self::Function => b"SFN1",
        }
    }

    fn key(self, name: TableName<'_>) -> Result<Vec<u8>, Error> {
        let mut key = name.key()?;
        // Names cannot contain a zero byte. Keep routine signatures separate
        // from relation names while preserving the database scan prefix.
        if self == Self::Function { key.extend_from_slice(Self::FUNCTION_SUFFIX.as_bytes()); }
        Ok(key)
    }

    fn matches(value: &[u8]) -> bool {
        [Self::View, Self::Composite, Self::Domain, Self::Function].iter().any(|kind| value.starts_with(kind.prefix()))
    }
}

fn role_key(name: &str) -> Result<Vec<u8>, Error> {
    check_name(name)?;
    let mut key = vec![ROLE_PREFIX];
    key.extend_from_slice(name.as_bytes());
    Ok(key)
}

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

pub struct Table {
    pub tablet: TabletId,
    additional_tablets: Vec<TabletId>,
    pub revision: NonZeroU64,
    pub definition: Vec<u8>,
    pub postgres_definition: Option<Vec<u8>>,
    pub comment: Option<String>,
    pub indexes: Vec<Index>,
}

pub struct CatalogTable {
    pub name: String,
    pub table: Table,
}

#[derive(Clone)]
pub struct Index {
    pub tablet: TabletId,
    additional_tablets: Vec<TabletId>,
    /// A single searchable integer column, or zero for a computed key.
    pub column: u64,
    pub definition: Vec<u8>,
    pub statistics: Vec<(u16, u16)>,
    pub name: Vec<u8>,
    pub unique: bool,
}

type IndexKey<'a> = dyn FnMut(&[u8], &[u8]) -> Result<Option<Vec<u8>>, Error> + 'a;

enum Change<'a> {
    Create { definition: &'a [u8], postgres_definition: Option<&'a [u8]>, partitions: usize },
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

impl Index {
    fn tablets(&self) -> impl Iterator<Item = TabletId> + '_ {
        std::iter::once(self.tablet).chain(self.additional_tablets.iter().copied())
    }

    /// Physical index for one data partition, in the same ordinal order as the table.
    pub fn for_partition(&self, ordinal: usize) -> Self {
        let tablet = match ordinal {
            0 => self.tablet,
            n => self.additional_tablets[n - 1],
        };
        Self {
            tablet,
            additional_tablets: Vec::new(),
            name: self.name.clone(),
            column: self.column,
            definition: self.definition.clone(),
            statistics: self.statistics.clone(),
            unique: self.unique,
        }
    }
}

impl Table {
    pub fn data_tablets(&self) -> impl Iterator<Item = TabletId> + '_ {
        std::iter::once(self.tablet).chain(self.additional_tablets.iter().copied())
    }

    fn tablets(&self) -> impl Iterator<Item = TabletId> + '_ {
        self.data_tablets().chain(self.indexes.iter().flat_map(Index::tablets))
    }

    fn next_revision(&self) -> Result<NonZeroU64, Error> {
        self.revision.checked_add(1).ok_or(Error::InvalidCatalog)
    }

    fn encode(&self) -> Vec<u8> {
        let mut value = Vec::with_capacity(TABLE_FORMAT.len() + 16 + self.definition.len());
        if let Some(comment) = &self.comment {
            value.extend_from_slice(b"SCM1");
            value.extend_from_slice(&(comment.len() as u32).to_le_bytes());
            value.extend_from_slice(comment.as_bytes());
        }
        if let Some(postgres) = &self.postgres_definition {
            value.extend_from_slice(POSTGRES_TABLE_FORMAT);
            value.extend_from_slice(&(self.additional_tablets.len() as u32).to_le_bytes());
            for tablet in &self.additional_tablets {
                value.extend_from_slice(&tablet.0.to_le_bytes());
            }
            value.extend_from_slice(&(self.definition.len() as u32).to_le_bytes());
            value.extend_from_slice(&(postgres.len() as u32).to_le_bytes());
        } else if self.additional_tablets.is_empty() {
            value.extend_from_slice(TABLE_FORMAT);
        } else {
            value.extend_from_slice(PARTITIONED_TABLE_FORMAT);
            value.extend_from_slice(&(self.additional_tablets.len() as u32).to_le_bytes());
            for tablet in &self.additional_tablets {
                value.extend_from_slice(&tablet.0.to_le_bytes());
            }
        }
        value.extend_from_slice(&self.tablet.0.to_le_bytes());
        value.extend_from_slice(&self.revision.get().to_le_bytes());
        value.extend_from_slice(&(self.indexes.len() as u32).to_le_bytes());
        for index in &self.indexes {
            for tablet in index.tablets() {
                value.extend_from_slice(&tablet.0.to_le_bytes());
            }
            value.extend_from_slice(&index.column.to_le_bytes());
            let extended = !index.definition.is_empty();
            value.push(u8::from(index.unique) | (u8::from(extended) << 1));
            if extended {
                value.extend_from_slice(&(index.definition.len() as u32).to_le_bytes());
                value.extend_from_slice(&index.definition);
                value.extend_from_slice(&(index.statistics.len() as u16).to_le_bytes());
                for (position, target) in &index.statistics {
                    value.extend_from_slice(&position.to_le_bytes());
                    value.extend_from_slice(&target.to_le_bytes());
                }
            }
            value.extend_from_slice(&(index.name.len() as u32).to_le_bytes());
            value.extend_from_slice(&index.name);
        }
        value.extend_from_slice(&self.definition);
        if let Some(postgres) = &self.postgres_definition {
            value.extend_from_slice(postgres);
        }
        value
    }

    fn decode(value: &[u8]) -> Result<Self, Error> {
        let (comment, value) = if let Some(rest) = value.strip_prefix(b"SCM1") {
            let (size, rest) = rest.split_first_chunk().ok_or(Error::InvalidCatalog)?;
            let (bytes, rest) = rest.split_at_checked(u32::from_le_bytes(*size) as usize)
                .ok_or(Error::InvalidCatalog)?;
            let text = std::str::from_utf8(bytes).map_err(|_| Error::InvalidCatalog)?;
            (Some(text.to_owned()), rest)
        } else {
            (None, value)
        };
        let (additional_tablets, value, postgres_lengths) = if let Some(rest) = value.strip_prefix(POSTGRES_TABLE_FORMAT) {
            let (count, rest) = rest.split_first_chunk().ok_or(Error::InvalidCatalog)?;
            let count = u32::from_le_bytes(*count) as usize;
            let (tablets, rest) = decode_tablets(rest, count)?;
            let (definition, rest) = rest.split_first_chunk().ok_or(Error::InvalidCatalog)?;
            let (postgres, rest) = rest.split_first_chunk().ok_or(Error::InvalidCatalog)?;
            (tablets, rest, Some((u32::from_le_bytes(*definition) as usize, u32::from_le_bytes(*postgres) as usize)))
        } else if let Some(rest) = value.strip_prefix(PARTITIONED_TABLE_FORMAT) {
            let (count, rest) = rest.split_first_chunk().ok_or(Error::InvalidCatalog)?;
            let count = u32::from_le_bytes(*count) as usize;
            if count == 0 {
                return Err(Error::InvalidCatalog);
            }
            let (tablets, rest) = decode_tablets(rest, count)?;
            (tablets, rest, None)
        } else {
            (Vec::new(), value.strip_prefix(TABLE_FORMAT).ok_or(Error::InvalidCatalog)?, None)
        };
        let (id, rest) = value
            .split_first_chunk::<8>()
            .ok_or(Error::InvalidCatalog)?;
        let (revision, rest) = rest.split_first_chunk().ok_or(Error::InvalidCatalog)?;
        let (count, mut rest) = rest.split_first_chunk().ok_or(Error::InvalidCatalog)?;
        let mut indexes = Vec::new();
        for _ in 0..u32::from_le_bytes(*count) {
            let (tablet, tail) = rest.split_first_chunk::<8>().ok_or(Error::InvalidCatalog)?;
            let (local_tablets, tail) = decode_tablets(tail, additional_tablets.len())?;
            let (column, tail) = tail.split_first_chunk().ok_or(Error::InvalidCatalog)?;
            let (&flags, mut tail) = tail.split_first().ok_or(Error::InvalidCatalog)?;
            if flags > 3 { return Err(Error::InvalidCatalog); }
            let unique = flags & 1 != 0;
            let mut definition = Vec::new();
            let mut statistics = Vec::new();
            if flags & 2 != 0 {
                let (size, rest) = tail.split_first_chunk().ok_or(Error::InvalidCatalog)?;
                let (sql, rest) = rest.split_at_checked(u32::from_le_bytes(*size) as usize)
                    .ok_or(Error::InvalidCatalog)?;
                if sql.is_empty() { return Err(Error::InvalidCatalog); }
                definition.extend_from_slice(sql);
                let (count, rest) = rest.split_first_chunk().ok_or(Error::InvalidCatalog)?;
                tail = rest;
                for _ in 0..u16::from_le_bytes(*count) {
                    let (position, rest) = tail.split_first_chunk().ok_or(Error::InvalidCatalog)?;
                    let (target, rest) = rest.split_first_chunk().ok_or(Error::InvalidCatalog)?;
                    statistics.push((u16::from_le_bytes(*position), u16::from_le_bytes(*target)));
                    tail = rest;
                }
            }
            let (len, tail) = tail.split_first_chunk().ok_or(Error::InvalidCatalog)?;
            let (name, tail) = tail
                .split_at_checked(u32::from_le_bytes(*len) as usize)
                .ok_or(Error::InvalidCatalog)?;
            indexes.push(Index {
                tablet: decode_tablet(tablet)?,
                additional_tablets: local_tablets,
                column: u64::from_le_bytes(*column),
                definition,
                statistics,
                name: name.to_vec(),
                unique,
            });
            rest = tail;
        }
        let (definition, postgres_definition) = if let Some((definition, postgres)) = postgres_lengths {
            let (native, rest) = rest.split_at_checked(definition).ok_or(Error::InvalidCatalog)?;
            let (postgres, rest) = rest.split_at_checked(postgres).ok_or(Error::InvalidCatalog)?;
            if !rest.is_empty() {
                return Err(Error::InvalidCatalog);
            }
            (native.to_vec(), Some(postgres.to_vec()))
        } else {
            (rest.to_vec(), None)
        };
        Ok(Self {
            tablet: decode_tablet(id)?,
            additional_tablets,
            revision: NonZeroU64::new(u64::from_le_bytes(*revision))
                .ok_or(Error::InvalidCatalog)?,
            definition,
            comment,
            postgres_definition,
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
        if let Some((&ROLE_PREFIX, name)) = key.split_first() {
            check_name(std::str::from_utf8(name).map_err(|_| Error::InvalidCatalog)?)?;
            if !matches!(row.value.as_ref(), [0] | [1]) {
                return Err(Error::InvalidCatalog);
            }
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
        let relation = if row.value.starts_with(DefinitionKind::Function.prefix()) {
            rest[1..].strip_suffix(DefinitionKind::FUNCTION_SUFFIX.as_bytes()).ok_or(Error::InvalidCatalog)?
        } else {
            &rest[1..]
        };
        let database = std::str::from_utf8(database).map_err(|_| Error::InvalidCatalog)?;
        check_name(std::str::from_utf8(relation).map_err(|_| Error::InvalidCatalog)?)?;
        if !has_database(&catalog, database)? {
            return Err(Error::InvalidCatalog);
        }
        if DefinitionKind::matches(&row.value) { continue; }
        let table = Table::decode(&row.value)?;
        for tablet in table.tablets() {
            tablets.pin(tablet).map_err(Error::Tablet)?;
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
    pub fn list_databases(&self, snapshot: &Snapshot) -> Result<Vec<String>, Error> {
        let read = self.tablets.pin_read(TABLET, snapshot).map_err(Error::Tablet)?;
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

    pub fn list_tables(&self, snapshot: &Snapshot, database: &str) -> Result<Vec<CatalogTable>, Error> {
        let read = self.tablets.pin_read(TABLET, snapshot).map_err(Error::Tablet)?;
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
    pub fn role_login(&self, snapshot: &Snapshot, name: &str) -> Result<Option<bool>, Error> {
        let key = role_key(name)?;
        let read = self.tablets.pin_read(TABLET, snapshot).map_err(Error::Tablet)?;
        let row = read.get_many(&[&key]).map_err(Error::Tablet)?.pop().flatten();
        match row.as_ref().map(|row| row.value.as_ref()) {
            None => Ok(None),
            Some([0]) => Ok(Some(false)),
            Some([1]) => Ok(Some(true)),
            _ => Err(Error::InvalidCatalog),
        }
    }

    /// Returns false if the role already exists on create or is absent on drop.
    pub fn change_role(&self, active: Option<&Transaction>, name: &str, create: Option<bool>) -> Result<bool, Error> {
        let key = role_key(name)?;
        let _guard = self.ddl.lock().map_err(|_| Error::InvalidCatalog)?;
        let snapshot = self.engine.snapshot(active).map_err(Error::Transaction)?;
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
            let tx = self.engine.begin(Isolation::ReadCommitted, false).map_err(Error::Transaction)?;
            self.finish_catalog(&tx, stage(&tx))?;
        }
        Ok(true)
    }

    pub fn database_exists(&self, snapshot: &Snapshot, database: &str) -> Result<bool, Error> {
        let read = self
            .tablets
            .pin_read(TABLET, snapshot)
            .map_err(Error::Tablet)?;
        has_database(&read, database)
    }

    pub fn comment_table(
        &self, active: Option<&Transaction>, name: TableName<'_>, comment: Option<&str>,
    ) -> Result<(), Error> {
        self.edit_metadata(active, name, |table| {
            table.comment = comment.map(str::to_owned);
            Ok(())
        })
    }

    pub fn set_index_statistics(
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
        let _guard = self.ddl.lock().map_err(|_| Error::InvalidCatalog)?;
        let snapshot = self.engine.snapshot(active).map_err(Error::Transaction)?;
        let mut table = self.find_table(&snapshot, name)?.ok_or(Error::TableNotFound)?;
        let key = name.key()?;
        let before = table.encode();
        edit(&mut table)?;
        let after = table.encode();
        let stage = |tx: &Transaction| self.change_catalog_record(tx, &key, Some(&before), Some(&after));
        if let Some(tx) = active {
            stage(tx)
        } else {
            let tx = self.engine.begin(Isolation::ReadCommitted, false).map_err(Error::Transaction)?;
            self.finish_catalog(&tx, stage(&tx))
        }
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
                if !DefinitionKind::matches(&row.value) {
                    tablets.extend(Table::decode(&row.value)?.tablets());
                }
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

    pub fn find_definition(&self, kind: DefinitionKind, snapshot: &Snapshot, name: TableName<'_>) -> Result<Option<Vec<u8>>, Error> {
        let catalog = self.tablets.pin_read(TABLET, snapshot).map_err(Error::Tablet)?;
        let row = catalog.get_many(&[&kind.key(name)?]).map_err(Error::Tablet)?.pop().flatten();
        Ok(row.and_then(|row| row.value.strip_prefix(kind.prefix()).map(<[u8]>::to_vec)))
    }

    pub fn list_definitions(&self, kind: DefinitionKind, snapshot: &Snapshot, database: &str) -> Result<Vec<(String, Vec<u8>)>, Error> {
        let catalog = self.tablets.pin_read(TABLET, snapshot).map_err(Error::Tablet)?;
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

    pub fn change_definition(
        &self,
        kind: DefinitionKind,
        tx: &Transaction,
        name: TableName<'_>,
        definition: Option<&[u8]>,
        replace: bool,
    ) -> Result<(), Error> {
        let _guard = self.ddl.lock().map_err(|_| Error::InvalidCatalog)?;
        let snapshot = self.engine.snapshot(Some(tx)).map_err(Error::Transaction)?;
        let catalog = self.tablets.pin_read(TABLET, &snapshot).map_err(Error::Tablet)?;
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
        row.filter(|row| !DefinitionKind::matches(&row.value)).map(|row| Table::decode(&row.value)).transpose()
    }

    /// Publish the table definition and its tablet at the same commit version.
    pub fn create_table<'a>(
        &self,
        name: impl Into<TableName<'a>>,
        definition: &[u8],
    ) -> Result<TabletId, Error> {
        self.create_partitioned_table(name, definition, 1)
    }

    pub fn create_partitioned_table<'a>(
        &self,
        name: impl Into<TableName<'a>>,
        definition: &[u8],
        partitions: usize,
    ) -> Result<TabletId, Error> {
        if partitions == 0 || partitions >= wal::MAX_LOG_BODY_SIZE / size_of::<u64>() {
            return Err(Error::InvalidCatalog);
        }
        self.change_table(name.into(), Change::Create { definition, postgres_definition: None, partitions })
    }

    pub fn create_partitioned_table_in<'a>(
        &self,
        tx: &Transaction,
        name: impl Into<TableName<'a>>,
        definition: &[u8],
        partitions: usize,
    ) -> Result<TabletId, Error> {
        if partitions == 0 || partitions >= wal::MAX_LOG_BODY_SIZE / size_of::<u64>() {
            return Err(Error::InvalidCatalog);
        }
        self.change_table_with(tx, name.into(), Change::Create { definition, postgres_definition: None, partitions })
    }

    pub fn create_postgres_table_in<'a>(
        &self,
        tx: &Transaction,
        name: impl Into<TableName<'a>>,
        definition: &[u8],
        postgres_definition: &[u8],
        partitions: usize,
    ) -> Result<TabletId, Error> {
        self.change_table_with(tx, name.into(), Change::Create {
            definition, postgres_definition: Some(postgres_definition), partitions,
        })
    }

    pub fn create_postgres_table<'a>(
        &self,
        name: impl Into<TableName<'a>>,
        definition: &[u8],
        postgres_definition: &[u8],
        partitions: usize,
    ) -> Result<TabletId, Error> {
        self.change_table(name.into(), Change::Create {
            definition, postgres_definition: Some(postgres_definition), partitions,
        })
    }

    /// Retire the tablet and remove the name. Pinned readers retain the old view.
    pub fn drop_table<'a>(&self, name: impl Into<TableName<'a>>) -> Result<TabletId, Error> {
        self.change_table(name.into(), Change::Drop)
    }

    pub fn drop_table_in<'a>(&self, tx: &Transaction, name: impl Into<TableName<'a>>) -> Result<TabletId, Error> {
        self.change_table_with(tx, name.into(), Change::Drop)
    }

    /// Replace the base and secondary index tablets in one catalog commit.
    pub fn truncate_table<'a>(&self, name: impl Into<TableName<'a>>) -> Result<TabletId, Error> {
        self.change_table(name.into(), Change::Truncate)
    }

    /// Publish metadata for the same physical layout. The expected revision
    /// protects a caller that prepared the new metadata before acquiring DDL admission.
    pub fn revise_table<'a>(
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
    pub fn revise_table_definitions(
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

    pub fn revise_table_in<'a>(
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
    pub fn create_index<'a>(
        &self,
        table: impl Into<TableName<'a>>,
        expected: NonZeroU64,
        name: &[u8],
        column: u64,
        unique: bool,
        key: impl FnMut(&[u8], &[u8]) -> Result<Option<Vec<u8>>, Error>,
    ) -> Result<(), Error> {
        self.create_index_with_definition(table, expected, name, column, unique, &[], key)
    }

    pub fn create_index_with_definition<'a>(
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
    pub fn drop_index<'a>(
        &self,
        table: impl Into<TableName<'a>>,
        name: &[u8],
    ) -> Result<(), Error> {
        self.change_table(table.into(), Change::DropIndex(name))
            .map(|_| ())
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
        // Multiple CREATE statements can share one transaction.
        let mut tablets = Vec::with_capacity(additional + 1);
        for _ in 0..=additional {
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
        let tx = self.engine.begin(Isolation::ReadCommitted, false).map_err(Error::Transaction)?;
        let staged = self.change_table_with(&tx, name, change);
        self.finish_catalog(&tx, staged)
    }

    fn change_table_with(&self, tx: &Transaction, name: TableName<'_>, change: Change<'_>) -> Result<TabletId, Error> {
        let key = name.key()?;
        let _guard = self.ddl.lock().map_err(|_| Error::InvalidCatalog)?;
        let snapshot = self.engine.snapshot(Some(tx)).map_err(Error::Transaction)?;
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
                (Change::Create { definition, postgres_definition, partitions }, None) => {
                    let tablets = self.stage_create_tablets(&tx, partitions - 1)?;
                    let tablet = tablets[0];
                    (
                        Some(Table {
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
                    let partitions = table.additional_tablets.len() + 1;
                    let tablets = self.stage_create_tablets(&tx, old.len() - 1)?;
                    let tablet = tablets[0];
                    let mut groups = tablets.chunks_exact(partitions);
                    let data = groups.next().ok_or(Error::InvalidCatalog)?;
                    for (index, group) in indexes.iter_mut().zip(groups) {
                        index.tablet = group[0];
                        index.additional_tablets.clone_from_slice(&group[1..]);
                    }
                    let revision = table.next_revision()?;
                    (
                        Some(Table {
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
                    self.engine
                        .stage_write_schema(&tx, &table.data_tablets().collect::<Vec<_>>(), revision)
                        .map_err(Error::Transaction)?;
                    self.engine
                        .stage_tablet_removal(&tx, &removed.tablets().collect::<Vec<_>>())
                        .map_err(Error::Transaction)?;
                    (
                        Some(Table {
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
                        return Err(Error::Transaction(transaction::Error::StaleSchema));
                    }
                    let revision = table.next_revision()?;
                    self.engine
                        .stage_write_schema(&tx, &table.data_tablets().collect::<Vec<_>>(), revision)
                        .map_err(Error::Transaction)?;
                    (
                        Some(Table {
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
                    let tablets = self.stage_create_tablets(&tx, table.additional_tablets.len())?;
                    let index = Index {
                        tablet: tablets[0],
                        additional_tablets: tablets[1..].to_vec(),
                        column,
                        name: name.to_vec(),
                        unique,
                        definition: definition.to_vec(),
                        statistics: Vec::new(),
                    };
                    for (ordinal, tablet) in table.data_tablets().enumerate() {
                        self.backfill_index(&tx, tablet, revision, &index.for_partition(ordinal), key)?;
                    }
                    let mut indexes = table.indexes.clone();
                    indexes.push(index);
                    (
                        Some(Table {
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

    pub fn commit_client(&self, tx: &Transaction) -> Result<(), Error> {
        if let CommitProgress::Install(commit) = self.engine.commit_with_storage(tx).map_err(Error::Transaction)? {
            commit.install(|commit| install_effects(&self.tablets, commit.effects())).map_err(|error| {
                let cause = match error {
                    EffectCommitError::Install(error) => error,
                    EffectCommitError::Transaction(error) => Error::Transaction(error),
                };
                Error::CommitUnknown(Box::new(cause))
            })?;
        }
        Ok(())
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

fn decode_tablets(input: &[u8], count: usize) -> Result<(Vec<TabletId>, &[u8]), Error> {
    let len = count.checked_mul(size_of::<u64>()).ok_or(Error::InvalidCatalog)?;
    let (values, tail) = input.split_at_checked(len).ok_or(Error::InvalidCatalog)?;
    Ok((values.chunks_exact(size_of::<u64>()).map(decode_tablet).collect::<Result<_, _>>()?, tail))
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
            EffectKind::ReserveTabletSequence => {
                tablets.apply_sequence_reservation(effect.payload.as_ref()).map_err(Error::Tablet)?;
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
    fn restart_preserves_committed_row_id_reservations_after_interrupted_installation() {
        let dir = tempfile::tempdir().unwrap();
        let ids = {
            let instance = Instance::open(dir.path()).unwrap();
            instance.create_partitioned_table("heap", b"schema", 2).unwrap();
            let snapshot = instance.engine.snapshot(None).unwrap();
            let table = instance.find_table(&snapshot, "heap").unwrap().unwrap();
            let ids: [TabletId; 2] = table.data_tablets().collect::<Vec<_>>().try_into().unwrap();
            let tx = instance.engine.begin(Isolation::ReadCommitted, false).unwrap();
            let payload = [ids[1].0.to_be_bytes(), 10_u64.to_be_bytes()].concat();
            instance.engine.stage_storage_effect(&tx, StorageEffect {
                kind: EffectKind::ReserveTabletSequence, payload: &payload,
            }).unwrap();
            let CommitProgress::Install(commit) = instance.engine.commit_with_storage(&tx).unwrap() else {
                panic!("row ID reservation needs a physical installation");
            };
            drop(commit);
            ids
        };
        let instance = Instance::open_existing(dir.path()).unwrap();
        let deadline = Instant::now() + Duration::from_secs(5);
        let reserve = |id| instance.reserve_row_ids(id, NonZeroU64::MIN, deadline).unwrap();
        assert_eq!(reserve(ids[0]), 1..2);
        assert_eq!(reserve(ids[1]), 10..11);
    }

    #[test]
    fn restart_installs_partition_and_index_roots_before_publishing_catalog_row() {
        let dir = tempfile::tempdir().unwrap();
        let roots;
        {
            let instance = Instance::open(dir.path()).unwrap();
            let tx = instance
                .engine
                .begin(Isolation::ReadCommitted, false)
                .unwrap();
            roots = instance.stage_create_tablets(&tx, 3).unwrap();
            persist_with_one_root(&instance, &tx, &roots);
            assert!(matches!(
                instance.tablets.pin(roots[1]),
                Err(tablet_storage::Error::UnregisteredTablet(id)) if id == roots[1]
            ));
        }
        let instance = Instance::open(dir.path()).unwrap();
        let snapshot = instance.engine.snapshot(None).unwrap();
        let table = instance.find_table(&snapshot, "pending").unwrap().unwrap();
        assert_eq!(table.data_tablets().collect::<Vec<_>>(), roots[..2]);
        assert_eq!(table.indexes[0].tablets().collect::<Vec<_>>(), roots[2..]);
        assert!(roots.iter().all(|&tablet| instance.tablets.pin(tablet).is_ok()));
        drop(snapshot);

        instance.truncate_table("pending").unwrap();
        let current = instance.engine.snapshot(None).unwrap();
        let truncated = instance.find_table(&current, "pending").unwrap().unwrap();
        assert_eq!(truncated.data_tablets().count(), 2);
        assert_eq!(truncated.indexes[0].tablets().count(), 2);
        assert!(truncated.tablets().all(|tablet| !roots.contains(&tablet)));
        for tablet in truncated.tablets() {
            assert!(instance.tablets.pin(tablet).is_ok());
        }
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
                        tablet: roots[0],
                        additional_tablets: vec![roots[1]],
                        revision: NonZeroU64::MIN,
                        definition: vec![],
                        postgres_definition: None,
                        comment: None,
                        indexes: vec![Index {
                            tablet: roots[2],
                            additional_tablets: vec![roots[3]],
                            column: 2,
                            name: b"by_value".to_vec(),
                            definition: Vec::new(),
                            statistics: Vec::new(),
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
