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
    ops::Bound::Unbounded,
    time::{Duration, Instant},
};

use tablet_storage::TabletStore;
use transaction::{
    BaseRow, CommitProgress, EffectKind, Engine, InsertBase, Isolation, Mutation, ScanRange,
    Snapshot, Statement, StorageEffect, TabletId, Transaction,
};

use crate::{Error, Instance};

pub(crate) const TABLET: TabletId = TabletId(1);
const TABLE_FORMAT: &[u8; 4] = b"STB3";

pub struct Table {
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
    AddIndex {
        expected: NonZeroU64,
        name: &'a [u8],
        column: u64,
        unique: bool,
        key: &'a mut IndexKey<'a>,
    },
    DropIndex(&'a [u8]),
    Revise {
        expected: NonZeroU64,
        definition: &'a [u8],
    },
}

impl Table {
    fn encode(&self) -> Vec<u8> {
        let mut value = Vec::with_capacity(TABLE_FORMAT.len() + 16 + self.definition.len());
        value.extend_from_slice(TABLE_FORMAT);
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

    fn decode(value: &[u8]) -> Result<Self, Error> {
        let value = value
            .strip_prefix(TABLE_FORMAT)
            .ok_or(Error::InvalidCatalog)?;
        let (id, rest) = value
            .split_first_chunk::<8>()
            .ok_or(Error::InvalidCatalog)?;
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
            tablet: decode_tablet(id)?,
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
        let (_, row) = row.map_err(Error::Tablet)?;
        let table = Table::decode(&row.value)?;
        tablets.pin(table.tablet).map_err(Error::Tablet)?;
        for index in table.indexes {
            tablets.pin(index.tablet).map_err(Error::Tablet)?;
        }
    }
    Ok(())
}

impl Instance {
    pub fn find_table(&self, snapshot: &Snapshot, name: &str) -> Result<Option<Table>, Error> {
        let read = self
            .tablets
            .pin_read(TABLET, snapshot)
            .map_err(Error::Tablet)?;
        let [row] = read
            .get_many(&[name.as_bytes()])
            .map_err(Error::Tablet)?
            .try_into()
            .map_err(|_| Error::InvalidCatalog)?;
        row.map(|row| Table::decode(&row.value)).transpose()
    }

    /// Publish the table definition and its tablet at the same commit version.
    pub fn create_table(&self, name: &str, definition: &[u8]) -> Result<TabletId, Error> {
        self.change_table(name, Change::Create(definition))
    }

    /// Retire the tablet and remove the name. Pinned readers retain the old view.
    pub fn drop_table(&self, name: &str) -> Result<TabletId, Error> {
        self.change_table(name, Change::Drop)
    }

    /// Publish metadata for the same physical layout. The expected revision
    /// protects a caller that prepared the new metadata before acquiring DDL admission.
    pub fn revise_table(
        &self,
        name: &str,
        expected: NonZeroU64,
        definition: &[u8],
    ) -> Result<(), Error> {
        self.change_table(
            name,
            Change::Revise {
                expected,
                definition,
            },
        )
        .map(|_| ())
    }

    /// Build from a pinned snapshot while the base table admits writes.
    /// Publish after reconciling the remaining changes under a write reservation.
    pub fn create_index(
        &self,
        table: &str,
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
            table,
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
    pub fn drop_index(&self, table: &str, name: &[u8]) -> Result<(), Error> {
        self.change_table(table, Change::DropIndex(name))
            .map(|_| ())
    }

    fn stage_create_tablet(&self, tx: &Transaction) -> Result<TabletId, Error> {
        let tablet = TabletId(
            tx.id()
                .0
                .checked_add(TABLET.0)
                .ok_or(Error::InvalidCatalog)?,
        );
        let id = tablet.0.to_le_bytes();
        self.engine
            .stage_storage_effect(
                tx,
                StorageEffect {
                    kind: EffectKind::CreateNativeTablets,
                    payload: &id,
                },
            )
            .map_err(Error::Transaction)?;
        Ok(tablet)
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

    fn change_table(&self, name: &str, change: Change<'_>) -> Result<TabletId, Error> {
        if name.is_empty() {
            return Err(Error::InvalidCatalog);
        }
        let _guard = self.ddl.lock().map_err(|_| Error::InvalidCatalog)?;
        let snapshot = self.engine.snapshot(None).map_err(Error::Transaction)?;
        let table = self.find_table(&snapshot, name)?;
        let tx = self
            .engine
            .begin(Isolation::ReadCommitted, false)
            .map_err(Error::Transaction)?;
        let staged = (|| {
            let key = name.as_bytes();
            let (next, tablet) = match (change, table.as_ref()) {
                (Change::Create(_), Some(_)) => return Err(Error::TableExists),
                (
                    Change::Drop
                    | Change::Revise { .. }
                    | Change::AddIndex { .. }
                    | Change::DropIndex(_),
                    None,
                ) => return Err(Error::TableNotFound),
                (Change::Create(definition), None) => {
                    let tablet = self.stage_create_tablet(&tx)?;
                    (
                        Some(Table {
                            tablet,
                            revision: NonZeroU64::MIN,
                            definition: definition.to_vec(),
                            indexes: Vec::new(),
                        }),
                        tablet,
                    )
                }
                (Change::Drop, Some(table)) => {
                    let tablets: Vec<_> = std::iter::once(table.tablet)
                        .chain(table.indexes.iter().map(|index| index.tablet))
                        .collect();
                    self.engine
                        .stage_tablet_removal(&tx, &tablets)
                        .map_err(Error::Transaction)?;
                    (None, table.tablet)
                }
                (Change::DropIndex(name), Some(table)) => {
                    let mut indexes = table.indexes.clone();
                    let position = indexes
                        .iter()
                        .position(|index| index.name.eq_ignore_ascii_case(name))
                        .ok_or(Error::IndexNotFound)?;
                    let removed = indexes.remove(position);
                    let revision = table.revision.checked_add(1).ok_or(Error::InvalidCatalog)?;
                    self.engine
                        .stage_write_schema(&tx, &[table.tablet], revision)
                        .map_err(Error::Transaction)?;
                    self.engine
                        .stage_tablet_removal(&tx, &[removed.tablet])
                        .map_err(Error::Transaction)?;
                    (
                        Some(Table {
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
                    },
                    Some(table),
                ) => {
                    if table.revision != expected {
                        return Err(Error::Transaction(transaction::Error::StaleSchema));
                    }
                    let revision = table.revision.checked_add(1).ok_or(Error::InvalidCatalog)?;
                    self.engine
                        .stage_write_schema(&tx, &[table.tablet], revision)
                        .map_err(Error::Transaction)?;
                    (
                        Some(Table {
                            tablet: table.tablet,
                            revision,
                            definition: definition.to_vec(),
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
                    let revision = table.revision.checked_add(1).ok_or(Error::InvalidCatalog)?;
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
                            tablet: table.tablet,
                            revision,
                            definition: table.definition.clone(),
                            indexes,
                        }),
                        table.tablet,
                    )
                }
            };
            let statement = self
                .engine
                .begin_statement(&tx)
                .map_err(Error::Transaction)?;
            let write = match (&next, &table) {
                (Some(next), None) => self
                    .tablets
                    .insert_batch(
                        &self.engine,
                        &tx,
                        &statement,
                        TABLET.into(),
                        &[Mutation::insert(key, &next.encode())],
                    )
                    .map_err(Error::Tablet),
                (Some(next), Some(previous)) => self
                    .engine
                    .write_statement_batch(
                        &tx,
                        &statement,
                        TABLET,
                        &[Mutation::update(key, &next.encode(), &previous.encode())],
                    )
                    .map_err(Error::Transaction),
                (None, Some(previous)) => self
                    .engine
                    .write_statement_batch(
                        &tx,
                        &statement,
                        TABLET,
                        &[Mutation::delete_row(key, Some(key), &previous.encode())],
                    )
                    .map_err(Error::Transaction),
                (None, None) => Err(Error::InvalidCatalog),
            };
            let end = self.engine.end_statement(&tx, &statement, write.is_err());
            write?;
            end.map_err(Error::Transaction)?;
            Ok(tablet)
        })();
        let tablet = match staged {
            Ok(tablet) => tablet,
            Err(error) => {
                self.engine.abort(&tx).map_err(Error::Transaction)?;
                return Err(error);
            }
        };
        if let CommitProgress::Install(commit) = self
            .engine
            .commit_with_storage(&tx)
            .map_err(Error::Transaction)?
        {
            install(&self.tablets, commit.effects())
                .map_err(|error| Error::CommitUnknown(Box::new(error)))?;
            commit
                .publish()
                .map_err(|error| Error::CommitUnknown(Box::new(Error::Transaction(error))))?;
        }
        Ok(tablet)
    }
}

fn decode_tablet(payload: &[u8]) -> Result<TabletId, Error> {
    let id = u64::from_le_bytes(payload.try_into().map_err(|_| Error::InvalidCatalog)?);
    if id <= TABLET.0 {
        return Err(Error::InvalidCatalog);
    }
    Ok(TabletId(id))
}

pub(crate) fn install<T: AsRef<[u8]>>(
    tablets: &TabletStore,
    effects: &[StorageEffect<T>],
) -> Result<(), Error> {
    for effect in effects {
        match effect.kind {
            EffectKind::CreateNativeTablets => tablets
                .register(decode_tablet(effect.payload.as_ref())?)
                .map_err(Error::Tablet)?,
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
    fn restart_installs_root_before_publishing_catalog_row() {
        let dir = tempfile::tempdir().unwrap();
        let tablet;
        {
            let instance = Instance::open(dir.path()).unwrap();
            let tx = instance
                .engine
                .begin(Isolation::ReadCommitted, false)
                .unwrap();
            tablet = TabletId(tx.id().0 + TABLET.0);
            persist_without_installing(&instance, &tx, tablet);
            assert!(matches!(
                instance.tablets.pin(tablet),
                Err(tablet_storage::Error::UnregisteredTablet(id)) if id == tablet
            ));
        }
        let instance = Instance::open(dir.path()).unwrap();
        let snapshot = instance.engine.snapshot(None).unwrap();
        assert_eq!(
            instance
                .find_table(&snapshot, "pending")
                .unwrap()
                .unwrap()
                .tablet,
            tablet
        );
        assert!(instance.tablets.pin(tablet).is_ok());
    }

    fn persist_without_installing(instance: &Instance, tx: &Transaction, tablet: TabletId) {
        let id = tablet.0.to_le_bytes();
        let statement = instance.engine.begin_statement(tx).unwrap();
        instance
            .tablets
            .insert_batch(
                &instance.engine,
                tx,
                &statement,
                TABLET.into(),
                &[Mutation::insert(
                    b"pending",
                    &Table {
                        tablet,
                        revision: NonZeroU64::MIN,
                        definition: vec![],
                        indexes: vec![],
                    }
                    .encode(),
                )],
            )
            .unwrap();
        instance
            .engine
            .end_statement(tx, &statement, false)
            .unwrap();
        instance
            .engine
            .stage_storage_effect(
                tx,
                StorageEffect {
                    kind: EffectKind::CreateNativeTablets,
                    payload: &id,
                },
            )
            .unwrap();
        let CommitProgress::Install(receipt) = instance.engine.commit_with_storage(tx).unwrap()
        else {
            panic!("create must wait for tablet installation");
        };
        drop(receipt);
    }
}
