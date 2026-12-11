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
    sync::{Arc, TryLockError},
    time::{Duration, Instant},
};

use tablet_storage::TabletStore;
use transaction::{
    BaseRow, CommitProgress, EffectCommitError, EffectKind, Engine, InsertBase, Isolation, Mutation, ScanRange,
    Snapshot, Statement, StorageEffect, TabletId, Transaction, WriteTarget,
};

use crate::{Error, Instance, RowWriteTarget};

mod build;
mod fork;
mod rebuild;
mod view;
pub use view::View;
pub use build::{IndexBuildId, IndexBuildJob, IndexBuildProgress, IndexBuildSource};

pub(crate) const TABLET: TabletId = TabletId(1);
pub const DEFAULT_DATABASE: &str = "test";
const TABLE_KEY_TAG: u8 = 1;
const TABLE_FORMAT: &[u8; 4] = b"STB4";
const TABLE_WITH_BUILD_FORMAT: &[u8; 4] = b"STB5";
const PARTITIONED_TABLE_FORMAT: &[u8; 4] = b"STB6";
const LEGACY_TABLE_FORMAT: &[u8; 4] = b"STB3";
const DATABASE_MARKER: &[u8] = b"SDB1";
const MAX_INDEXES_PER_TABLE: usize = 128;
const MAX_FULLTEXT_COLUMNS: usize = 64;
pub const MAX_PARTITIONS: usize = 8192;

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
    let mut key = vec![TABLE_KEY_TAG];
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

#[derive(Clone)]
pub struct Table {
    pub tablet: TabletId,
    partitions: Vec<TabletId>,
    pub revision: NonZeroU64,
    pub definition: Vec<u8>,
    pub indexes: Vec<Index>,
    building: Option<TabletId>,
}

#[derive(Clone)]
pub struct Index {
    pub tablet: TabletId,
    pub column: u64,
    pub name: Vec<u8>,
    pub kind: IndexKind,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum IndexKind {
    Secondary { unique: bool },
    DocumentMapping,
    Fulltext { additional_columns: Vec<u64>, parser: Vec<u8>, properties: Vec<u8> },
}

impl Index {
    pub fn columns(&self) -> impl Iterator<Item = u64> + '_ {
        let additional = match &self.kind {
            IndexKind::Secondary { .. } | IndexKind::DocumentMapping => &[][..],
            IndexKind::Fulltext { additional_columns, .. } => &additional_columns[..],
        };
        std::iter::once(self.column).chain(additional.iter().copied())
    }

    fn encode_into(&self, value: &mut Vec<u8>) {
        value.extend_from_slice(&self.tablet.0.to_le_bytes());
        value.extend_from_slice(&self.column.to_le_bytes());
        let tag = match &self.kind {
            IndexKind::Secondary { unique } => u8::from(*unique),
            IndexKind::Fulltext { additional_columns, .. } if additional_columns.is_empty() => 2,
            IndexKind::Fulltext { .. } => 3,
            IndexKind::DocumentMapping => 4,
        };
        value.push(tag);
        encode_bytes(value, &self.name);
        if let IndexKind::Fulltext { additional_columns, parser, properties } = &self.kind {
            encode_bytes(value, parser);
            encode_bytes(value, properties);
            if !additional_columns.is_empty() {
                let size = (additional_columns.len() * size_of::<u64>()) as u32;
                value.extend_from_slice(&size.to_le_bytes());
                for column in additional_columns {
                    value.extend_from_slice(&column.to_le_bytes());
                }
            }
        }
    }

    fn decode_from(value: &[u8], legacy: bool) -> Result<(Self, &[u8]), Error> {
        let (tablet, tail) = value.split_first_chunk::<8>().ok_or(Error::InvalidCatalog)?;
        let (column, tail) = tail.split_first_chunk::<8>().ok_or(Error::InvalidCatalog)?;
        let column = u64::from_le_bytes(*column);
        let (&tag, tail) = tail.split_first().ok_or(Error::InvalidCatalog)?;
        let (name, mut tail) = decode_bytes(tail)?;
        let kind = match tag {
            0 | 1 => IndexKind::Secondary { unique: tag == 1 },
            4 if !legacy && name.is_empty() => IndexKind::DocumentMapping,
            2 | 3 if !legacy => {
                let (parser, rest) = decode_bytes(tail)?;
                let (properties, remaining) = decode_bytes(rest)?;
                if parser.is_empty() {
                    return Err(Error::InvalidCatalog);
                }
                tail = remaining;
                let additional_columns = if tag == 3 {
                    let (bytes, remaining) = decode_bytes(tail)?;
                    if bytes.is_empty() || !bytes.len().is_multiple_of(size_of::<u64>())
                        || bytes.len() / size_of::<u64>() >= MAX_FULLTEXT_COLUMNS
                    {
                        return Err(Error::InvalidCatalog);
                    }
                    let columns = bytes.chunks_exact(size_of::<u64>()).map(|bytes| {
                        u64::from_le_bytes(bytes.try_into().unwrap())
                    }).collect::<Vec<_>>();
                    if !valid_fulltext_columns(column, &columns) {
                        return Err(Error::InvalidCatalog);
                    }
                    tail = remaining;
                    columns
                } else {
                    Vec::new()
                };
                IndexKind::Fulltext {
                    additional_columns,
                    parser: parser.to_vec(),
                    properties: properties.to_vec(),
                }
            }
            _ => return Err(Error::InvalidCatalog),
        };
        Ok((Self {
            tablet: decode_tablet(tablet)?,
            column,
            name: name.to_vec(),
            kind,
        }, tail))
    }
}

/// Index metadata supplied by SQL. The catalog allocates its tablet.
pub struct IndexDefinition {
    pub column: u64,
    pub name: Vec<u8>,
    pub kind: IndexKind,
}

impl IndexDefinition {
    /// Internal unique document ID to primary key mapping for typed row keys.
    pub fn document_mapping(column: u64) -> Self {
        Self { column, name: Vec::new(), kind: IndexKind::DocumentMapping }
    }

    fn validate(&self) -> Result<(), Error> {
        if matches!(self.kind, IndexKind::DocumentMapping) {
            return if self.name.is_empty() { Ok(()) } else { Err(Error::InvalidCatalog) };
        }
        if self.name.is_empty() || self.name.len() > u32::MAX as usize {
            return Err(Error::InvalidCatalog);
        }
        if matches!(
            &self.kind,
            IndexKind::Fulltext { additional_columns, parser, properties }
                if parser.is_empty() || parser.len() > u32::MAX as usize
                    || properties.len() > u32::MAX as usize
                    || !valid_fulltext_columns(self.column, additional_columns)
        ) {
            return Err(Error::InvalidCatalog);
        }
        Ok(())
    }
}

fn valid_fulltext_columns(first: u64, additional: &[u64]) -> bool {
    additional.len() < MAX_FULLTEXT_COLUMNS && additional.iter().enumerate().all(|(pos, column)| {
        *column != first && !additional[..pos].contains(column)
    })
}

/// Writes one projected index mutation while its key and value are still borrowed.
pub type IndexBuildWrite<'a, E> = dyn FnMut(Mutation<'_>) -> Result<(), E> + 'a;

type IndexBuildRows<'a, E> = dyn FnMut(
    &[u8],
    Option<&[u8]>,
    Option<&[u8]>,
    &mut IndexBuildWrite<'_, E>,
) -> Result<(), E> + 'a;

enum Change<'a> {
    Create {
        definition: &'a [u8],
        indexes: Vec<IndexDefinition>,
        partition_count: usize,
    },
    Drop,
    Truncate,
    DropIndex(&'a [u8]),
    Revise {
        expected: NonZeroU64,
        definition: &'a [u8],
    },
}

impl Table {
    pub fn base_tablets(&self) -> impl Iterator<Item = TabletId> + '_ {
        std::iter::once(self.tablet).chain(self.partitions.iter().copied())
    }

    fn tablets(&self) -> impl Iterator<Item = TabletId> + '_ {
        self.base_tablets().chain(self.indexes.iter().map(|index| index.tablet))
    }

    pub fn partition_count(&self) -> usize {
        self.partitions.len() + 1
    }

    fn stage_write_revision(&self, engine: &Engine, tx: &Transaction, revision: NonZeroU64) -> Result<(), Error> {
        let tablets = self.base_tablets().collect::<Vec<_>>();
        engine.stage_write_schema(tx, &tablets, revision).map_err(Error::Transaction)
    }

    fn user_index_count(&self) -> usize {
        self.indexes.iter().filter(|index| index.kind != IndexKind::DocumentMapping).count()
    }

    fn relocate(&self, roots: Vec<TabletId>, revision: NonZeroU64) -> Self {
        let partition_count = self.partition_count();
        let tablet = roots[0];
        let partitions = roots[1..partition_count].to_vec();
        let mut indexes = self.indexes.clone();
        for (index, root) in indexes.iter_mut().zip(roots.into_iter().skip(partition_count)) {
            index.tablet = root;
        }
        Self {
            tablet,
            partitions,
            revision,
            indexes,
            definition: self.definition.clone(),
            building: None,
        }
    }

    fn next_revision(&self) -> Result<NonZeroU64, Error> {
        self.revision.checked_add(1).ok_or(Error::InvalidCatalog)
    }

    fn encode(&self) -> Vec<u8> {
        let mut value = Vec::with_capacity(TABLE_FORMAT.len() + 20 + self.definition.len());
        let format = if !self.partitions.is_empty() {
            PARTITIONED_TABLE_FORMAT
        } else if self.building.is_some() {
            TABLE_WITH_BUILD_FORMAT
        } else {
            TABLE_FORMAT
        };
        value.extend_from_slice(format);
        value.extend_from_slice(&self.tablet.0.to_le_bytes());
        value.extend_from_slice(&self.revision.get().to_le_bytes());
        if format == PARTITIONED_TABLE_FORMAT {
            let building = self.building.map_or(0, |tablet| tablet.0);
            value.extend_from_slice(&building.to_le_bytes());
            value.extend_from_slice(&(self.partitions.len() as u32).to_le_bytes());
            for partition in &self.partitions {
                value.extend_from_slice(&partition.0.to_le_bytes());
            }
        } else if let Some(building) = self.building {
            value.extend_from_slice(&building.0.to_le_bytes());
        }
        value.extend_from_slice(&(self.indexes.len() as u32).to_le_bytes());
        for index in &self.indexes {
            index.encode_into(&mut value);
        }
        value.extend_from_slice(&self.definition);
        value
    }

    fn decode(value: &[u8]) -> Result<Self, Error> {
        let (format, value) = value.split_first_chunk::<4>().ok_or(Error::InvalidCatalog)?;
        let has_build = match format {
            TABLE_WITH_BUILD_FORMAT | PARTITIONED_TABLE_FORMAT => true,
            TABLE_FORMAT | LEGACY_TABLE_FORMAT => false,
            _ => return Err(Error::InvalidCatalog),
        };
        let (id, rest) = value.split_first_chunk::<8>().ok_or(Error::InvalidCatalog)?;
        let (revision, rest) = rest.split_first_chunk().ok_or(Error::InvalidCatalog)?;
        let (building, rest) = if has_build {
            let (tablet, rest) = rest.split_first_chunk::<8>().ok_or(Error::InvalidCatalog)?;
            let building = if format == PARTITIONED_TABLE_FORMAT && u64::from_le_bytes(*tablet) == 0 {
                None
            } else {
                Some(decode_tablet(tablet)?)
            };
            (building, rest)
        } else {
            (None, rest)
        };
        let (partitions, rest) = if format == PARTITIONED_TABLE_FORMAT {
            let (count, mut input) = rest.split_first_chunk().ok_or(Error::InvalidCatalog)?;
            let count = u32::from_le_bytes(*count) as usize;
            if count == 0 || count >= MAX_PARTITIONS {
                return Err(Error::InvalidCatalog);
            }
            let mut seen = std::collections::BTreeSet::from([decode_tablet(id)?]);
            let mut partitions = Vec::with_capacity(count);
            for _ in 0..count {
                let (root, remaining) = input.split_first_chunk::<8>().ok_or(Error::InvalidCatalog)?;
                let root = decode_tablet(root)?;
                if !seen.insert(root) {
                    return Err(Error::InvalidCatalog);
                }
                partitions.push(root);
                input = remaining;
            }
            (partitions, input)
        } else {
            (Vec::new(), rest)
        };
        let (count, mut rest) = rest.split_first_chunk().ok_or(Error::InvalidCatalog)?;
        let mut indexes = Vec::new();
        for _ in 0..u32::from_le_bytes(*count) {
            let (index, remaining) = Index::decode_from(rest, format == LEGACY_TABLE_FORMAT)?;
            indexes.push(index);
            rest = remaining;
        }
        Ok(Self {
            tablet: decode_tablet(id)?,
            partitions,
            revision: NonZeroU64::new(u64::from_le_bytes(*revision))
                .ok_or(Error::InvalidCatalog)?,
            definition: rest.to_vec(),
            indexes,
            building,
        })
    }

    pub fn row_write_target(&self) -> RowWriteTarget {
        self.partition_write_target(0).expect("the table has a base tablet")
    }

    pub fn partition_write_target(&self, ordinal: usize) -> Option<RowWriteTarget> {
        let tablet = if ordinal == 0 { self.tablet } else { *self.partitions.get(ordinal - 1)? };
        Some(RowWriteTarget {
            target: transaction::WriteTarget { tablet, schema_version: Some(self.revision) },
            capture: self.building.map(|target| crate::rows::IndexCapture {
                base: self.tablet,
                target,
                partition: (!self.partitions.is_empty()).then_some(ordinal as u16),
            }),
        })
    }

    pub fn write_target(&self) -> transaction::WriteTarget {
        transaction::WriteTarget {
            tablet: self.tablet,
            schema_version: Some(self.revision),
        }
    }
}

fn encode_bytes(output: &mut Vec<u8>, bytes: &[u8]) {
    output.extend_from_slice(&(bytes.len() as u32).to_le_bytes());
    output.extend_from_slice(bytes);
}

fn decode_bytes(bytes: &[u8]) -> Result<(&[u8], &[u8]), Error> {
    let (length, bytes) = bytes.split_first_chunk().ok_or(Error::InvalidCatalog)?;
    bytes
        .split_at_checked(u32::from_le_bytes(*length) as usize)
        .ok_or(Error::InvalidCatalog)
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
        if let Some((0, name)) = key.split_first() {
            check_name(std::str::from_utf8(name).map_err(|_| Error::InvalidCatalog)?)?;
            if row.value.as_ref() != DATABASE_MARKER {
                return Err(Error::InvalidCatalog);
            }
            continue;
        }
        if let Some((&build::KEY_TAG, tablet)) = key.split_first() {
            build::validate_root(engine, tablets, &catalog, decode_tablet(tablet)?, &row.value)?;
            continue;
        }
        if let Some((&view::KEY_TAG, name)) = key.split_first() {
            let split = name.iter().position(|&byte| byte == 0).ok_or(Error::InvalidCatalog)?;
            let (database, tail) = name.split_at(split);
            let table = &tail[1..];
            check_name(std::str::from_utf8(database).map_err(|_| Error::InvalidCatalog)?)?;
            check_name(std::str::from_utf8(table).map_err(|_| Error::InvalidCatalog)?)?;
            View::decode(&row.value)?;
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
        build::validate_table_build(&catalog, &table)?;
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
    pub fn fulltext_index_tablets(&self, snapshot: &Snapshot) -> Result<Vec<(TabletId, usize)>, Error> {
        let catalog = self.tablets.pin_read(TABLET, snapshot).map_err(Error::Tablet)?;
        let tables = catalog.scan(ScanRange {
            lower: Included(&[TABLE_KEY_TAG]),
            upper: Excluded(&[build::KEY_TAG]),
            reverse: false,
            limit: usize::MAX,
        }).map_err(Error::Tablet)?;
        let mut indexes = Vec::new();
        for row in tables {
            let (_, row) = row.map_err(Error::Tablet)?;
            let table = Table::decode(&row.value)?;
            let leaves = table.partition_count();
            indexes.extend(table.indexes.into_iter().filter_map(|index| {
                matches!(index.kind, IndexKind::Fulltext { .. }).then_some((index.tablet, leaves))
            }));
        }
        Ok(indexes)
    }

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
                if table.building.is_some() {
                    return Err(Error::Transaction(transaction::Error::Conflict));
                }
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
            for (key, before) in view::records(&catalog, database)? {
                self.change_catalog_record(&tx, &key, Some(&before), None)?;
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
        self.table_record(snapshot, name.into())?
            .as_deref()
            .map(Table::decode)
            .transpose()
    }

    fn table_record(
        &self,
        snapshot: &Snapshot,
        name: TableName<'_>,
    ) -> Result<Option<Arc<[u8]>>, Error> {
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
        Ok(row.map(|row| row.value))
    }

    /// Publish the table definition and its tablet at the same commit version.
    pub fn create_table<'a>(
        &self,
        name: impl Into<TableName<'a>>,
        definition: &[u8],
    ) -> Result<TabletId, Error> {
        self.create_table_with_indexes(name, definition, Vec::new())
    }

    /// Publish the base and all inline index roots with the catalog record.
    pub fn create_table_with_indexes<'a>(
        &self,
        name: impl Into<TableName<'a>>,
        definition: &[u8],
        indexes: Vec<IndexDefinition>,
    ) -> Result<TabletId, Error> {
        self.create_partitioned_table(name, definition, indexes, 1)
    }

    pub fn create_partitioned_table<'a>(
        &self, name: impl Into<TableName<'a>>, definition: &[u8],
        indexes: Vec<IndexDefinition>, partition_count: usize,
    ) -> Result<TabletId, Error> {
        if !(1..=MAX_PARTITIONS).contains(&partition_count) {
            return Err(Error::InvalidCatalog);
        }
        if indexes.iter().filter(|index| index.kind != IndexKind::DocumentMapping).count() > MAX_INDEXES_PER_TABLE {
            return Err(Error::TooManyIndexes);
        }
        for (position, index) in indexes.iter().enumerate() {
            index.validate()?;
            if indexes[..position]
                .iter()
                .any(|other| other.name.eq_ignore_ascii_case(&index.name))
            {
                return Err(Error::IndexExists);
            }
        }
        self.change_table(name.into(), Change::Create { definition, indexes, partition_count })
    }

    /// Publish all name changes together while retaining each table's roots.
    pub fn rename_tables(&self, pairs: &[(TableName<'_>, TableName<'_>)]) -> Result<(), Error> {
        struct Entry {
            before: Option<Arc<[u8]>>,
            table: Option<Table>,
        }

        let _guard = self.ddl.lock().map_err(|_| Error::InvalidCatalog)?;
        let snapshot = self.engine.snapshot(None).map_err(Error::Transaction)?;
        let mut entries = std::collections::BTreeMap::new();
        for &(source, destination) in pairs {
            let source_key = source.key()?;
            let destination_key = destination.key()?;
            for (key, name) in [(&source_key, source), (&destination_key, destination)] {
                if let std::collections::btree_map::Entry::Vacant(entry) = entries.entry(key.clone()) {
                    let before = self.table_record(&snapshot, name)?;
                    let table = before.as_deref().map(Table::decode).transpose()?;
                    entry.insert(Entry { before, table });
                }
            }
            if entries[&source_key].table.is_none() {
                return Err(Error::TableNotFound);
            }
            if entries[&destination_key].table.is_some() || self.find_view(&snapshot, destination)?.is_some() {
                return Err(Error::TableExists);
            }
            let table = entries.get_mut(&source_key).unwrap().table.take().unwrap();
            if table.building.is_some() {
                return Err(Error::Transaction(transaction::Error::Conflict));
            }
            entries.get_mut(&destination_key).unwrap().table = Some(table);
        }
        drop(snapshot);

        let tx = self.engine.begin(Isolation::ReadCommitted, false).map_err(Error::Transaction)?;
        let staged = (|| {
            for (key, entry) in entries {
                let after = if let Some(mut table) = entry.table {
                    table.revision = table.next_revision()?;
                    table.stage_write_revision(&self.engine, &tx, table.revision)?;
                    Some(table.encode())
                } else {
                    None
                };
                if entry.before.is_some() || after.is_some() {
                    self.change_catalog_record(&tx, &key, entry.before.as_deref(), after.as_deref())?;
                }
            }
            Ok(())
        })();
        self.finish_catalog(&tx, staged)
    }

    /// Retire the tablet and remove the name. Pinned readers retain the old view.
    pub fn drop_table<'a>(&self, name: impl Into<TableName<'a>>) -> Result<TabletId, Error> {
        self.change_table(name.into(), Change::Drop)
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
            },
        )
        .map(|_| ())
    }

    /// Build from a pinned snapshot while the base table admits writes.
    /// Publish after reconciling the remaining changes under a write reservation.
    pub fn create_index<'a>(
        &self,
        table: impl Into<TableName<'a>>,
        expected: WriteTarget,
        name: &[u8],
        column: u64,
        unique: bool,
        mut key: impl FnMut(&[u8], &[u8]) -> Result<Option<Vec<u8>>, Error>,
    ) -> Result<(), Error> {
        self.create_index_from_rows(
            table,
            expected,
            IndexDefinition {
                column,
                name: name.to_vec(),
                kind: IndexKind::Secondary { unique },
            },
            || Ok(()),
            |primary, before, after, write| {
                let old = before.map(|row| key(primary, row)).transpose()?.flatten();
                let new = after.map(|row| key(primary, row)).transpose()?.flatten();
                if old != new {
                    if let Some(key) = &old {
                        write(Mutation::delete_row(key, Some(key), primary))?;
                    }
                    if let Some(key) = &new {
                        write(Mutation::put(key, primary))?;
                    }
                }
                Ok(())
            },
        )
    }

    /// Build a private index from row images and publish it at cutover.
    /// The projector receives the base row key and the before and after images
    /// of that row. For the initial scan only the after image is present.
    pub fn create_index_from_rows<'a, E: From<Error>>(
        &self,
        name: impl Into<TableName<'a>>,
        expected: WriteTarget,
        definition: IndexDefinition,
        mut check: impl FnMut() -> Result<(), E>,
        mut project: impl FnMut(
            &[u8],
            Option<&[u8]>,
            Option<&[u8]>,
            &mut IndexBuildWrite<'_, E>,
        ) -> Result<(), E>,
    ) -> Result<(), E> {
        definition.validate()?;
        let name = name.into();
        let key = name.key()?;
        let _guard = loop {
            check()?;
            match self.ddl.try_lock() {
                Ok(guard) => break guard,
                Err(TryLockError::Poisoned(_)) => return Err(Error::InvalidCatalog.into()),
                Err(TryLockError::WouldBlock) => std::thread::sleep(Duration::from_millis(2)),
            }
        };
        check()?;

        let snapshot = self.engine.snapshot(None).map_err(Error::Transaction)?;
        let before = self.table_record(&snapshot, name)?.ok_or(Error::TableNotFound)?;
        let mut table = Table::decode(&before)?;
        drop(snapshot);
        if table.tablet != expected.tablet {
            return Err(Error::Transaction(transaction::Error::StaleSchema).into());
        }
        if table.partition_count() != 1 {
            return Err(Error::InvalidCatalog.into());
        }
        if table.indexes.iter().any(|index| index.name.eq_ignore_ascii_case(&definition.name)) {
            return Err(Error::IndexExists.into());
        }
        if table.user_index_count() >= MAX_INDEXES_PER_TABLE {
            return Err(Error::TooManyIndexes.into());
        }
        if Some(table.revision) != expected.schema_version {
            return Err(Error::Transaction(transaction::Error::StaleSchema).into());
        }
        if table.building.is_some() {
            return Err(Error::Transaction(transaction::Error::Conflict).into());
        }

        let revision = table.next_revision()?;
        let tx = self.engine.begin(Isolation::ReadCommitted, false).map_err(Error::Transaction)?;
        let staged = (|| {
            let index = Index {
                tablet: self.stage_create_tablet(&tx)?,
                column: definition.column,
                name: definition.name,
                kind: definition.kind,
            };
            self.backfill_index(&tx, table.tablet, revision, &index, &mut check, &mut project)?;
            check()?;
            table.revision = revision;
            table.indexes.push(index);
            self.change_catalog_record(&tx, &key, Some(&before), Some(&table.encode()))?;
            Ok(())
        })();
        self.finish_catalog(&tx, staged)
    }

    /// Remove the index from the published schema and retire its tablet at the same version.
    pub fn drop_index<'a>(
        &self,
        table: impl Into<TableName<'a>>,
        name: &[u8],
    ) -> Result<(), Error> {
        let table = table.into();
        if self.cancel_index_by_name(table, name)? {
            return Ok(());
        }
        let dropped = self.change_table(table, Change::DropIndex(name));
        if matches!(dropped, Err(Error::Transaction(transaction::Error::Conflict)))
            && self.cancel_index_by_name(table, name)?
        {
            return Ok(());
        }
        dropped.map(|_| ())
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

    fn write_backfill_mutation(
        &self,
        tx: &Transaction,
        statement: &Statement,
        index: &Index,
        mutation: Mutation<'_>,
    ) -> Result<(), Error> {
        let unique = matches!(index.kind, IndexKind::Secondary { unique: true });
        let write = if let (true, Some(value)) = (unique, mutation.full_value()) {
            self.engine.insert_statement_batch(
                tx,
                statement,
                index.tablet,
                &[Mutation::insert(mutation.key(), value)],
                InsertBase {
                    upper_version: 0,
                    physical_after: 0,
                    physical_through: 0,
                    rows: &[BaseRow::Absent],
                },
            )
        } else {
            self.engine.write_statement_batch(tx, statement, index.tablet, &[mutation])
        };
        write.map_err(Error::Transaction)
    }

    fn backfill_index<E: From<Error>>(
        &self,
        tx: &Transaction,
        table: TabletId,
        revision: NonZeroU64,
        index: &Index,
        check: &mut dyn FnMut() -> Result<(), E>,
        project: &mut IndexBuildRows<'_, E>,
    ) -> Result<(), E> {
        let initial = self.engine.snapshot(None).map_err(Error::Transaction)?;
        let source = self.tablets.pin_read(table, &initial).map_err(Error::Tablet)?;
        let rows = source
            .scan(ScanRange {
                lower: Unbounded,
                upper: Unbounded,
                reverse: false,
                limit: usize::MAX,
            })
            .map_err(Error::Tablet)?;
        let statement = self.engine.begin_statement(tx).map_err(Error::Transaction)?;
        let result: Result<(), E> = (|| {
            let mut write = |mutation: Mutation<'_>| {
                self.write_backfill_mutation(tx, &statement, index, mutation).map_err(E::from)
            };
            for row in rows {
                check()?;
                let (primary, row) = row.map_err(Error::Tablet)?;
                project(&primary, None, Some(&row.value), &mut write)?;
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
        self.catch_up_index(tx, table, index, &initial, &caught_up, check, project)?;
        drop(initial);

        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            check()?;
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
        self.catch_up_index(tx, table, index, &caught_up, &cutover, check, project)
    }

    fn catch_up_index<E: From<Error>>(
        &self,
        tx: &Transaction,
        table: TabletId,
        index: &Index,
        earlier: &Snapshot,
        later: &Snapshot,
        check: &mut dyn FnMut() -> Result<(), E>,
        project: &mut IndexBuildRows<'_, E>,
    ) -> Result<(), E> {
        if earlier.version() == later.version() {
            return Ok(());
        }
        let changes = later.committed_rows_since(earlier, table).map_err(Error::Transaction)?;
        let before = self.tablets.pin_read(table, earlier).map_err(Error::Tablet)?;
        let after = self.tablets.pin_read(table, later).map_err(Error::Tablet)?;
        let statement = self.engine.begin_statement(tx).map_err(Error::Transaction)?;
        let result: Result<(), E> = (|| {
            let mut previous = None;
            let mut unique_insertions = Vec::new();
            for change in changes {
                check()?;
                let primary = change.map_err(Error::Transaction)?.key;
                if previous.as_ref() == Some(&primary) {
                    continue;
                }

                let old = before.get_many(&[&primary]).map_err(Error::Tablet)?.pop().flatten();
                let new = after.get_many(&[&primary]).map_err(Error::Tablet)?.pop().flatten();
                project(
                    &primary,
                    old.as_ref().map(|row| row.value.as_ref()),
                    new.as_ref().map(|row| row.value.as_ref()),
                    &mut |mutation| {
                        let unique = matches!(index.kind, IndexKind::Secondary { unique: true });
                        if let (true, Some(value)) = (unique, mutation.full_value()) {
                            unique_insertions.push((mutation.key().to_vec(), value.to_vec()));
                        } else {
                            self.write_backfill_mutation(tx, &statement, index, mutation)?;
                        }
                        Ok(())
                    },
                )?;
                previous = Some(primary);
            }
            // A value may move to a different primary key within this WAL window.
            for (key, value) in unique_insertions {
                check()?;
                self.write_backfill_mutation(tx, &statement, index, Mutation::put(&key, &value))?;
            }
            Ok(())
        })();
        let end = self.engine.end_statement(tx, &statement, result.is_err());
        result?;
        end.map_err(Error::Transaction)?;
        Ok(())
    }

    fn change_table(&self, name: TableName<'_>, change: Change<'_>) -> Result<TabletId, Error> {
        let key = name.key()?;
        let _guard = self.ddl.lock().map_err(|_| Error::InvalidCatalog)?;
        let snapshot = self.engine.snapshot(None).map_err(Error::Transaction)?;
        let before = self.table_record(&snapshot, name)?;
        let table = before.as_deref().map(Table::decode).transpose()?;
        if matches!(change, Change::Create { .. }) && self.find_view(&snapshot, name)?.is_some() {
            return Err(Error::TableExists);
        }
        let tx = self
            .engine
            .begin(Isolation::ReadCommitted, false)
            .map_err(Error::Transaction)?;
        let staged = (|| {
            let key = key.as_slice();
            if !matches!(change, Change::Create { .. })
                && table.as_ref().is_some_and(|table| table.building.is_some())
            {
                return Err(Error::Transaction(transaction::Error::Conflict));
            }
            let (next, tablet) = match (change, table.as_ref()) {
                (Change::Create { .. }, Some(_)) => return Err(Error::TableExists),
                (
                    Change::Drop
                    | Change::Truncate
                    | Change::Revise { .. }
                    | Change::DropIndex(_),
                    None,
                ) => return Err(Error::TableNotFound),
                (Change::Create { definition, indexes, partition_count }, None) => {
                    let tablets = self.stage_create_tablets(&tx, partition_count - 1 + indexes.len())?;
                    let tablet = tablets[0];
                    let partitions = tablets[1..partition_count].to_vec();
                    let indexes = indexes
                        .into_iter()
                        .zip(tablets.into_iter().skip(partition_count))
                        .map(|(index, tablet)| Index {
                            tablet,
                            column: index.column,
                            name: index.name,
                            kind: index.kind,
                        })
                        .collect();
                    (
                        Some(Table {
                            tablet,
                            partitions,
                            revision: NonZeroU64::MIN,
                            definition: definition.to_vec(),
                            indexes,
                            building: None,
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
                    let roots = self.stage_create_tablets(&tx, table.partition_count() - 1 + table.indexes.len())?;
                    let table = table.relocate(roots, table.next_revision()?);
                    let tablet = table.tablet;
                    (Some(table), tablet)
                }
                (Change::DropIndex(name), Some(table)) => {
                    let mut indexes = table.indexes.clone();
                    let position = indexes
                        .iter()
                        .position(|index| index.kind != IndexKind::DocumentMapping && index.name.eq_ignore_ascii_case(name))
                        .ok_or(Error::IndexNotFound)?;
                    let removed = indexes.remove(position);
                    let revision = table.next_revision()?;
                    table.stage_write_revision(&self.engine, &tx, revision)?;
                    self.engine
                        .stage_tablet_removal(&tx, &[removed.tablet])
                        .map_err(Error::Transaction)?;
                    (
                        Some(Table {
                            tablet: table.tablet,
                            partitions: table.partitions.clone(),
                            revision,
                            definition: table.definition.clone(),
                            indexes,
                            building: None,
                        }),
                        table.tablet,
                    )
                }
                (
                    Change::Revise {
                        expected,
                        definition,
                    },
                    Some(table),
                ) => {
                    if table.revision != expected {
                        return Err(Error::Transaction(transaction::Error::StaleSchema));
                    }
                    let revision = table.next_revision()?;
                    table.stage_write_revision(&self.engine, &tx, revision)?;
                    (
                        Some(Table {
                            tablet: table.tablet,
                            partitions: table.partitions.clone(),
                            revision,
                            definition: definition.to_vec(),
                            indexes: table.indexes.clone(),
                            building: None,
                        }),
                        table.tablet,
                    )
                }
            };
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

    fn finish_catalog<T, E: From<Error>>(&self, tx: &Transaction, staged: Result<T, E>) -> Result<T, E> {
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
            // These effects are applied by the transaction engine when it publishes the decision.
            EffectKind::WriteSchema | EffectKind::SnapshotRetention => {}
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
    fn restart_and_drop_a_secondary_index_from_the_previous_catalog_format() {
        let dir = tempfile::tempdir().unwrap();
        let name = TableName::from("legacy");
        let key = name.key().unwrap();
        let [base, index] = {
            let instance = Instance::open(dir.path()).unwrap();
            let tx = instance.engine.begin(Isolation::ReadCommitted, false).unwrap();
            let [base, index]: [_; 2] = instance.stage_create_tablets(&tx, 1).unwrap().try_into().unwrap();
            let record = [
                b"STB3".as_slice(),
                &base.0.to_le_bytes(),
                &1u64.to_le_bytes(),
                &1u32.to_le_bytes(),
                &index.0.to_le_bytes(),
                &16u64.to_le_bytes(),
                &[1],
                &2u32.to_le_bytes(),
                b"ix",
                b"legacy definition",
            ].concat();
            let staged = instance.change_catalog_record(&tx, &key, None, Some(&record));
            instance.finish_catalog(&tx, staged).unwrap();
            [base, index]
        };

        let instance = Instance::open_existing(dir.path()).unwrap();
        let snapshot = instance.engine.snapshot(None).unwrap();
        let table = instance.find_table(&snapshot, name).unwrap().unwrap();
        let [secondary] = table.indexes.as_slice() else { panic!("expected an index"); };
        assert_eq!(table.tablet, base);
        assert_eq!(secondary.tablet, index);
        assert_eq!(secondary.column, 16);
        assert_eq!(secondary.kind, IndexKind::Secondary { unique: true });
        assert_eq!(table.definition, b"legacy definition");

        instance.drop_index(name, b"ix").unwrap();
        let snapshot = instance.engine.snapshot(None).unwrap();
        let table = instance.find_table(&snapshot, name).unwrap().unwrap();
        assert_eq!(table.tablet, base);
        assert!(table.indexes.is_empty());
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
                        tablet: roots[0],
                        partitions: Vec::new(),
                        revision: NonZeroU64::MIN,
                        definition: vec![],
                        building: None,
                        indexes: vec![Index {
                            tablet: roots[1],
                            column: 2,
                            name: b"by_value".to_vec(),
                            kind: IndexKind::Secondary { unique: false },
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
