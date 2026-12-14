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

use catalog_metadata::native_table::VersionedColumns;
use charset::TextCollation;
use std::{
    num::{NonZeroU32, NonZeroU64},
    ops::Bound::{Excluded, Included, Unbounded},
};

use engine::{ScanRange, Snapshot, StorageEngine, TabletId, METADATA_TABLET as TABLET};

mod edit;

pub use edit::{CatalogEdit, DatabaseDrop, TableEdit};

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("catalog transaction failure: {0}")]
    Transaction(#[source] engine::TransactionError),
    #[error("catalog tablet failure: {0}")]
    Tablet(#[source] engine::TabletError),
    #[error("invalid catalog")]
    InvalidCatalog,
    #[error("database requires migration to C ordering")]
    CollationMigrationRequired,
    #[error("database already exists")]
    DatabaseExists,
    #[error("database does not exist")]
    DatabaseNotFound,
    #[error("table already exists")]
    TableExists,
    #[error("index already exists")]
    IndexExists,
    #[error("index does not exist")]
    IndexNotFound,
    #[error("table does not exist")]
    TableNotFound,
}

pub struct Catalog<'a> {
    engine: &'a StorageEngine,
}

pub const DEFAULT_DATABASE: &str = "test";
const TABLE_FORMAT: &[u8; 4] = b"STB3";
const TABLE_WITH_IDENTITY: &[u8; 4] = b"STB4";
const DATABASE_MARKER: &[u8] = b"SDB1";
const DATABASE_WITH_ID: &[u8] = b"SDB2";
const DATABASE_WITH_NAME: &[u8] = b"SDB3";
const OID_COUNTER: &[u8] = &[2];
const FIRST_USER_OID: u32 = 16384;
// Reserve the upper half for projecting table identities in STB3 records.
const LEGACY_OID_START: u32 = 1 << 31;

#[derive(Clone, Copy)]
pub struct DatabaseOptions {
    pub default_collation: TextCollation,
}

impl Default for DatabaseOptions {
    fn default() -> Self {
        Self {
            default_collation: TextCollation::DEFAULT,
        }
    }
}

impl DatabaseOptions {
    fn decode(bytes: &[u8]) -> Result<Self, Error> {
        // Earlier formats used an implicit default or a numeric MySQL identifier.
        if bytes == DATABASE_MARKER || bytes.starts_with(DATABASE_WITH_ID) {
            return Err(Error::CollationMigrationRequired);
        }
        let name = bytes
            .strip_prefix(DATABASE_WITH_NAME)
            .ok_or(Error::InvalidCatalog)?;
        let default_collation =
            TextCollation::from_catalog_name(name).ok_or(Error::CollationMigrationRequired)?;
        Ok(Self { default_collation })
    }

    fn encode(self) -> Vec<u8> {
        [
            DATABASE_WITH_NAME,
            self.default_collation.sql_name().as_bytes(),
        ]
        .concat()
    }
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

/// Identity of a catalog relation, retained when its physical tablet changes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RelationId(pub u64);

pub struct Table {
    pub id: RelationId,
    oid: Option<NonZeroU32>,
    pub tablet: TabletId,
    pub revision: NonZeroU64,
    definition: Vec<u8>,
    pub indexes: Vec<Index>,
}

#[derive(Clone)]
pub struct Index {
    pub tablet: TabletId,
    pub column: u64,
    pub name: Vec<u8>,
    pub unique: bool,
}

impl Table {
    /// Decode on demand so identity checks need no column allocations.
    pub fn columns(&self) -> Result<VersionedColumns, Error> {
        VersionedColumns::decode(&self.definition).map_err(|error| match error {
            catalog_metadata::native_table::DefinitionError::CollationMigrationRequired => {
                Error::CollationMigrationRequired
            }
            _ => Error::InvalidCatalog,
        })
    }

    pub fn tablets(&self) -> impl Iterator<Item = TabletId> + '_ {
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
        let (relation_id, oid, value) = if let Some(bytes) = value.strip_prefix(TABLE_WITH_IDENTITY)
        {
            let (id, rest) = bytes
                .split_first_chunk::<8>()
                .ok_or(Error::InvalidCatalog)?;
            let (oid, rest) = rest.split_first_chunk().ok_or(Error::InvalidCatalog)?;
            let oid = NonZeroU32::new(u32::from_le_bytes(*oid));
            if oid.is_some_and(|oid| !(FIRST_USER_OID..LEGACY_OID_START).contains(&oid.get())) {
                return Err(Error::InvalidCatalog);
            }
            (Some(RelationId(decode_tablet(id)?.0)), oid, rest)
        } else {
            (
                None,
                None,
                value
                    .strip_prefix(TABLE_FORMAT)
                    .ok_or(Error::InvalidCatalog)?,
            )
        };
        let (tablet, rest) = value
            .split_first_chunk::<8>()
            .ok_or(Error::InvalidCatalog)?;
        let tablet = decode_tablet(tablet)?;
        Ok((
            relation_id.unwrap_or(RelationId(tablet.0)),
            oid,
            tablet,
            rest,
        ))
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

    pub fn write_target(&self) -> engine::WriteTarget {
        engine::WriteTarget {
            tablet: self.tablet,
            schema_version: Some(self.revision),
        }
    }
}

fn validate_storage_references(engine: &StorageEngine) -> Result<(), Error> {
    let snapshot = engine.snapshot(None).map_err(Error::Transaction)?;
    let catalog = engine
        .read(TABLET, &snapshot, None)
        .map_err(Error::Tablet)?;
    let rows = catalog
        .scan(ScanRange {
            lower: Unbounded,
            upper: Excluded(&[engine::LAYOUT_PREFIX]),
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
            DatabaseOptions::decode(&row.value)?;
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
        // The built-in database has no SDB record. Check each table's own
        // rule before admitting a database, including its persisted indexes.
        let columns = table.columns()?;
        for index in &table.indexes {
            let column = columns
                .columns
                .iter()
                .find(|column| {
                    column.lifetime.contains(columns.generation)
                        && column.definition.storage.id == index.column
                })
                .ok_or(Error::InvalidCatalog)?;
            if !column.definition.data_type.supports_native_index_key() {
                return Err(Error::CollationMigrationRequired);
            }
        }
        engine
            .validate_tablet(table.tablet)
            .map_err(Error::Tablet)?;
        for index in table.indexes {
            engine
                .validate_tablet(index.tablet)
                .map_err(Error::Tablet)?;
        }
    }
    Ok(())
}

fn has_database(read: &engine::TabletRead, database: &str) -> Result<bool, Error> {
    Ok(database_options(read, database)?.is_some())
}

fn database_options(
    read: &engine::TabletRead,
    database: &str,
) -> Result<Option<DatabaseOptions>, Error> {
    if database == DEFAULT_DATABASE {
        return Ok(Some(DatabaseOptions::default()));
    }
    database_record(read, &database_key(database)?)?
        .map(|value| DatabaseOptions::decode(&value))
        .transpose()
}

fn database_record(
    read: &engine::TabletRead,
    key: &[u8],
) -> Result<Option<std::sync::Arc<[u8]>>, Error> {
    let [row] = read
        .get_many(&[key])
        .map_err(Error::Tablet)?
        .try_into()
        .map_err(|_| Error::InvalidCatalog)?;
    Ok(row.map(|row| row.value))
}

impl<'storage> Catalog<'storage> {
    pub fn new(storage: &'storage StorageEngine) -> Self {
        Self { engine: storage }
    }

    /// Check SQL references after storage recovery has completed.
    pub fn validate_storage_references(&self) -> Result<(), Error> {
        validate_storage_references(self.engine)
    }

    pub fn database_exists(&self, snapshot: &Snapshot, database: &str) -> Result<bool, Error> {
        let read = self
            .engine
            .read(TABLET, snapshot, None)
            .map_err(Error::Tablet)?;
        has_database(&read, database)
    }

    pub fn find_table<'a>(
        &self,
        snapshot: &Snapshot,
        name: impl Into<TableName<'a>>,
    ) -> Result<Option<Table>, Error> {
        self.find_table_with_options(snapshot, name.into())
            .map(|(table, _)| table)
    }

    /// Resolve a table and its enclosing database from the same catalog read.
    fn find_table_with_options(
        &self,
        snapshot: &Snapshot,
        name: TableName<'_>,
    ) -> Result<(Option<Table>, DatabaseOptions), Error> {
        let read = self
            .engine
            .read(TABLET, snapshot, None)
            .map_err(Error::Tablet)?;
        let options = database_options(&read, name.database)?.ok_or(Error::DatabaseNotFound)?;
        let [row] = read
            .get_many(&[&name.key()?])
            .map_err(Error::Tablet)?
            .try_into()
            .map_err(|_| Error::InvalidCatalog)?;
        Ok((
            row.map(|row| Table::decode(&row.value)).transpose()?,
            options,
        ))
    }

    /// List relation names and OIDs visible in the supplied catalog snapshot.
    pub fn list_tables(
        &self,
        snapshot: &Snapshot,
        database: &str,
    ) -> Result<Vec<(String, u32)>, Error> {
        let read = self
            .engine
            .read(TABLET, snapshot, None)
            .map_err(Error::Tablet)?;
        if !has_database(&read, database)? {
            return Err(Error::DatabaseNotFound);
        }
        let prefix = table_prefix(database)?;
        let mut upper = prefix.clone();
        *upper.last_mut().unwrap() = 1;
        let scan = read
            .scan(ScanRange {
                lower: Included(&prefix),
                upper: Excluded(&upper),
                reverse: false,
                limit: usize::MAX,
            })
            .map_err(Error::Tablet)?;
        scan.map(|row| {
            let (key, row) = row.map_err(Error::Tablet)?;
            let name = String::from_utf8(key[prefix.len()..].to_vec())
                .map_err(|_| Error::InvalidCatalog)?;
            let (id, oid, _, _) = Table::decode_identity(&row.value)?;
            let oid = match oid {
                Some(oid) => oid.get(),
                None => u32::try_from(id.0)
                    .ok()
                    .and_then(|id| id.checked_add(LEGACY_OID_START))
                    .ok_or(Error::InvalidCatalog)?,
            };
            Ok((name, oid))
        })
        .collect()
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn database_default_is_persisted_by_name() {
        let options = DatabaseOptions::default();
        let bytes = options.encode();
        assert_eq!(bytes, b"SDB3C");
        let read = DatabaseOptions::decode(&bytes).unwrap();
        assert_eq!(read.default_collation, options.default_collation);
        for invalid in [
            b"SDB1".as_slice(),
            b"SDB2\xe0\0",
            b"SDB2\x3f\0",
            b"SDB3utf8mb4_general_ci",
            b"SDB3utf8mb4_unicode_ci",
            b"SDB3utf8mb4_bin",
            b"SDB3utf8_bin",
            b"SDB3",
            b"SDB345",
        ] {
            assert!(matches!(
                DatabaseOptions::decode(invalid),
                Err(Error::CollationMigrationRequired)
            ));
        }
    }
}
