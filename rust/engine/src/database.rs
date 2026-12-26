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

//! Instance-owned handles above the storage engine. An admitted connection
//! binds once. A handle owns no process-global state.
mod ranges;
mod sequence;
pub(crate) use sequence::snapshot_position;

use crate::{
    Error, Mutation, Snapshot, StorageDirectory, StorageEngine, TabletError, TabletId, Transaction,
    TransactionError,
};
use catalog_storage::{database_metadata, SequenceKey, OID_BOUND, ROW_ID_BOUND};
use ranges::{OidAllocator, RangeAllocator};
use std::{
    collections::BTreeMap,
    num::NonZeroU64,
    ops::Range,
    sync::{Arc, Mutex, OnceLock},
    time::Instant,
};

const ROW_END: u64 = i64::MAX as u64 + 1;

struct Database {
    id: u32,
    metadata: TabletId,
    oids: OidAllocator,
    rows: OnceLock<RangeAllocator>,
    sequences: OnceLock<Box<sequence::Sequences>>,
}

impl Database {
    fn new(id: u32) -> Self {
        Self {
            id,
            metadata: database_metadata(id),
            oids: OidAllocator::new(),
            rows: OnceLock::new(),
            sequences: OnceLock::new(),
        }
    }
}

#[derive(Default)]
struct DatabaseManager(Mutex<BTreeMap<u32, Arc<Database>>>);

impl DatabaseManager {
    fn get(&self, id: u32) -> Arc<Database> {
        self.0
            .lock()
            .unwrap()
            .entry(id)
            .or_insert_with(|| Arc::new(Database::new(id)))
            .clone()
    }
}

pub struct DatabaseStore {
    pub(crate) storage: Arc<StorageEngine>,
    manager: Arc<DatabaseManager>,
    global: Arc<Database>,
    current: Arc<Database>,
}

impl std::ops::Deref for DatabaseStore {
    type Target = Arc<StorageEngine>;
    fn deref(&self) -> &Self::Target {
        &self.storage
    }
}

/// Both sets are lazy. Savepoint rollback can undo a generation or
/// retirement, so only act on entries that survive in the metadata view.
#[derive(Default)]
pub(crate) struct DatabaseTransaction {
    private: OnceLock<Box<sequence::PrivatePositions>>,
    dropped: OnceLock<Mutex<Vec<Retired>>>,
}

enum Retired {
    Database(TabletId),
    Sequence(SequenceKey),
}

impl DatabaseTransaction {
    fn push(&self, item: Retired) {
        self.dropped
            .get_or_init(Default::default)
            .lock()
            .unwrap()
            .push(item);
    }
}

impl DatabaseStore {
    pub fn open_follower(directory: StorageDirectory, metadata: crate::kv::Store) -> Result<Self, Error> {
        let options = crate::StorageOptions {
            wal_segment_size: crate::SegmentSize::Standard,
            table_layout: crate::TableLayout::default().with_root(crate::METADATA_TABLET, None),
            directory_durability: crate::DirectoryDurability::Required,
        };
        let recovered = directory.recover(options, metadata, &mut Default::default())?;
        Ok(Self::new(recovered.into_follower()?))
    }

    pub fn open_rows(
        directory: StorageDirectory,
        metadata: crate::kv::Store,
    ) -> Result<Self, Error> {
        Ok(Self::new(StorageEngine::open_rows(directory, metadata)?))
    }

    #[cfg(feature = "test-support")]
    pub fn open_directory(
        directory: StorageDirectory,
        options: crate::StorageOptions,
        metadata: crate::kv::Store,
        summary: &mut file_io::DirectorySyncSummary,
    ) -> Result<Self, Error> {
        Ok(Self::new(StorageEngine::open_directory(
            directory, options, metadata, summary,
        )?))
    }

    fn new(storage: StorageEngine) -> Self {
        let manager = Arc::new(DatabaseManager::default());
        let global = Arc::new(Database::new(0));
        Self {
            storage: Arc::new(storage),
            manager,
            current: global.clone(),
            global,
        }
    }

    pub fn bind(&self, db: u32) -> Self {
        Self {
            storage: self.storage.clone(),
            manager: self.manager.clone(),
            current: if db == 0 {
                self.global.clone()
            } else {
                self.manager.get(db)
            },
            global: self.global.clone(),
        }
    }

    fn with_database<R>(&self, id: u32, f: impl FnOnce(&Database) -> R) -> R {
        if id == self.current.id {
            f(&self.current)
        } else if id == self.global.id {
            f(&self.global)
        } else {
            f(&self.manager.get(id))
        }
    }

    pub fn stage_retire_tablets(&self, tx: &Transaction, ids: &[TabletId]) -> Result<(), Error> {
        self.storage.stage_retire_tablets(tx, ids)?;
        for &id in ids {
            if id == crate::layout::metadata_for(id) {
                tx.1.push(Retired::Database(id));
            }
        }
        Ok(())
    }

    fn cleanup(&self, tx: &Transaction) {
        let Some(pending) = tx.1.dropped.get() else {
            return;
        };
        let Ok(snapshot) = self.storage.snapshot(None) else {
            return;
        };
        for item in pending.lock().unwrap().drain(..) {
            match item {
                Retired::Database(id) => {
                    let key = transaction::MetadataKey::Tablet(id).encode();
                    if matches!(
                        Self::read_state(&snapshot, crate::METADATA_TABLET, &key),
                        Ok(None)
                    ) {
                        self.manager
                            .0
                            .lock()
                            .unwrap()
                            .remove(&((id.0 >> 32) as u32));
                    }
                }
                Retired::Sequence(key) => self.forget_if_replaced(&snapshot, key),
            }
        }
    }

    pub fn commit(&self, tx: &Transaction) -> Result<u64, Error> {
        self.stage_private_positions(tx)?;
        let version = self.storage.commit(tx)?;
        self.cleanup(tx);
        Ok(version)
    }

    pub fn commit_grouped(&self, tx: &Transaction) -> Result<u64, Error> {
        self.stage_private_positions(tx)?;
        let version = self.storage.commit_grouped(tx)?;
        self.cleanup(tx);
        Ok(version)
    }

    fn read_state(
        view: &Snapshot,
        id: TabletId,
        key: &[u8],
    ) -> Result<Option<Vec<u8>>, TabletError> {
        let reader = view.tablets.pin_read(id, &view.view)?;
        Ok(reader
            .get_many(&[key])?
            .pop()
            .flatten()
            .map(|row| row.value.to_vec()))
    }

    fn bound(view: &Snapshot, id: TabletId, key: &[u8], max: u64) -> Result<u64, TabletError> {
        let Some(value) = Self::read_state(view, id, key)? else {
            return Ok(1);
        };
        let n = u64::from_be_bytes(value.try_into().map_err(|_| TabletError::Corrupt)?);
        if !(1..=max).contains(&n) {
            return Err(TabletError::Corrupt);
        }
        Ok(n)
    }

    fn stage_state(
        &self,
        tx: &Transaction,
        id: TabletId,
        mutation: Mutation<'_>,
    ) -> Result<(), TabletError> {
        let stmt = self
            .engine
            .begin_catalog_statement(&tx.0)
            .map_err(TabletError::transaction)?;
        let written = self
            .engine
            .write_statement_batch(&tx.0, &stmt, id, &[mutation]);
        let end = self.engine.end_statement(&tx.0, &stmt, written.is_err());
        written.and(end).map_err(TabletError::transaction)
    }

    // Never publish a lease from inside a user transaction. A failed or
    // uncertain commit cannot be used to issue even a single ID.
    fn persist(
        &self,
        id: TabletId,
        key: &[u8],
        value: &[u8],
        deadline: Option<Instant>,
    ) -> Result<(), TabletError> {
        let tx = self
            .begin_client_transaction(crate::Isolation::ReadCommitted, false, deadline, 0, false)
            .map_err(TabletError::Transaction)?;
        if let Err(err) = self.stage_state(&tx, id, Mutation::put(key, value)) {
            let _ = self.abort(&tx);
            return Err(err);
        }
        self.storage.commit(&tx).map(|_| ()).map_err(|e| match e {
            Error::Transaction(t) => TabletError::Transaction(t),
            Error::Tablet(t) => t,
            cause => TabletError::Reservation(Box::new(cause)),
        })
    }

    fn fresh(&self) -> Result<Snapshot, TabletError> {
        self.storage
            .snapshot(None)
            .map_err(TabletError::Transaction)
    }

    pub(crate) fn reserve_oids(
        &self,
        tx: &Transaction,
        database: u32,
        count: NonZeroU64,
        limit: u64,
    ) -> error::Result<Option<Range<u64>>> {
        let id = database_metadata(database);
        self.engine
            .check_reservation_write(&tx.0, id)
            .map_err(TransactionError::classify)?;
        let reserve = |db: &Database| {
            db.oids.reserve(count, limit, |size, next, cached| {
                let high = Self::bound(&self.fresh()?, id, OID_BOUND, limit)?;
                let start = if high == cached { next } else { high };
                let Some(end) = start.checked_add(size).filter(|&end| end <= limit) else {
                    return Ok(None);
                };
                let through = (high + 8192).min(limit).max(end);
                self.persist(id, OID_BOUND, &through.to_be_bytes(), tx.deadline())?;
                Ok(Some(start..through))
            })
        };
        if self.current.metadata != id && id != crate::METADATA_TABLET {
            let view = self.storage.catalog_snapshot(tx)?;
            if view
                .view
                .owns_unpublished_tablet(id)
                .map_err(TransactionError::classify)?
            {
                let start = Self::bound(&view, id, OID_BOUND, limit)?;
                let Some(end) = start.checked_add(count.get()).filter(|&end| end <= limit) else {
                    return Ok(None);
                };
                self.stage_state(tx, id, Mutation::put(OID_BOUND, &end.to_be_bytes()))?;
                return Ok(Some(start..end));
            }
        }
        Ok(self.with_database(database, reserve)?)
    }

    pub(crate) fn reserve_hidden_ids(
        &self,
        tablet: TabletId,
        count: NonZeroU64,
        deadline: Option<Instant>,
    ) -> Result<Range<u64>, TabletError> {
        let id = crate::layout::metadata_for(tablet);
        self.with_database((tablet.0 >> 32) as u32, |db| {
            db.rows
                .get_or_init(RangeAllocator::new)
                .reserve(count, |minimum| {
                    let start = Self::bound(&self.fresh()?, id, ROW_ID_BOUND, ROW_END)?;
                    if minimum > ROW_END - start {
                        return Err(TabletError::RowIdExhausted);
                    }
                    let end = start + minimum.max(65536).min(ROW_END - start);
                    self.persist(id, ROW_ID_BOUND, &end.to_be_bytes(), deadline)?;
                    Ok(start..end)
                })
        })
    }

    /// Fence the bound database's writers and drain outstanding batches
    /// before importing a physical image, including historical versions.
    pub fn advance_hidden_row_ids(
        &self,
        imported_max: u64,
        deadline: Option<Instant>,
    ) -> Result<(), Error> {
        self.stream
            .check_local_append_enabled()
            .map_err(Error::wal)?;
        let floor = imported_max
            .checked_add(1)
            .filter(|&v| v <= ROW_END)
            .ok_or(Error::Tablet(TabletError::RowIdExhausted))?;
        let id = self.current.metadata;
        self.current
            .rows
            .get_or_init(RangeAllocator::new)
            .advance(floor, || {
                if floor > Self::bound(&self.fresh()?, id, ROW_ID_BOUND, ROW_END)? {
                    self.persist(id, ROW_ID_BOUND, &floor.to_be_bytes(), deadline)?;
                }
                Ok(())
            })
            .map_err(Error::Tablet)
    }

    #[cfg(feature = "test-support")]
    pub fn runtime_counts(&self) -> (usize, usize) {
        let dbs = self.manager.0.lock().unwrap();
        (
            dbs.len(),
            dbs.values()
                .filter_map(|db| db.sequences.get())
                .map(|m| m.len())
                .sum(),
        )
    }

    #[cfg(feature = "test-support")]
    pub(crate) fn hidden_id_footprint(&self) -> (usize, usize) {
        self.current
            .rows
            .get()
            .map_or((0, 0), RangeAllocator::footprint)
    }
}
