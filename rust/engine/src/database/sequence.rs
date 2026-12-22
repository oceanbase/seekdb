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

//! The database row contains a recovery frontier. Only the live incarnation
//! exposes the consumed position. A session's lease is above this layer.
use super::{DatabaseStore, Retired};
use crate::{Mutation, Snapshot, TabletError, Transaction};
use catalog_storage::{
    database_metadata, SequenceKey, SequenceLog, SequencePosition, SEQUENCE_PREFIX,
};
use std::{
    collections::HashMap,
    num::NonZeroU64,
    sync::{
        atomic::{AtomicI64, AtomicU64, AtomicU8, Ordering::SeqCst},
        Arc, Mutex,
    },
};

fn row_key(key: SequenceKey) -> [u8; 5] {
    let mut row = [SEQUENCE_PREFIX; 5];
    row[1..].copy_from_slice(&key.oid.to_be_bytes());
    row
}

fn encode(key: SequenceKey, p: SequencePosition) -> [u8; 33] {
    let mut b = [0; 33];
    b[..8].copy_from_slice(&key.generation.to_be_bytes());
    b[8..16].copy_from_slice(&p.revision.get().to_be_bytes());
    b[16..24].copy_from_slice(&p.value.to_be_bytes());
    b[24] = u8::from(p.called);
    b[25..].copy_from_slice(&p.page_lsn.to_be_bytes());
    b
}

pub(crate) fn snapshot_position(
    view: &Snapshot,
    key: SequenceKey,
) -> Result<Option<SequencePosition>, TabletError> {
    Ok(snapshot_record(view, key)?
        .and_then(|(stored, position)| (stored == key).then_some(position)))
}

fn snapshot_record(
    view: &Snapshot,
    mut key: SequenceKey,
) -> Result<Option<(SequenceKey, SequencePosition)>, TabletError> {
    let id = database_metadata(key.database);
    let Some(b) = DatabaseStore::read_state(view, id, &row_key(key))? else {
        return Ok(None);
    };
    if b.len() != 33 || b[24] > 1 {
        return Err(TabletError::Corrupt);
    }
    key.generation = u64::from_be_bytes(b[..8].try_into().unwrap());
    if key.generation == 0 {
        return Err(TabletError::Corrupt);
    }
    Ok(Some((
        key,
        SequencePosition {
            revision: NonZeroU64::new(u64::from_be_bytes(b[8..16].try_into().unwrap()))
                .ok_or(TabletError::Corrupt)?,
            value: i64::from_be_bytes(b[16..24].try_into().unwrap()),
            called: b[24] == 1,
            log_cnt: 0,
            page_lsn: u64::from_be_bytes(b[25..].try_into().unwrap()),
        },
    )))
}

// Zero revision excludes writers during publication. A refill does I/O
// under this object's mutex only. Readers wait for the durable frontier
// before observing the new position.
struct Counter {
    revision: AtomicU64,
    value: AtomicI64,
    flags: AtomicU8,
    page_lsn: AtomicU64,
    refill: Mutex<()>,
}

impl Counter {
    fn new(p: SequencePosition) -> Self {
        Self {
            revision: AtomicU64::new(p.revision.get()),
            value: AtomicI64::new(p.value),
            flags: AtomicU8::new(u8::from(p.called)),
            page_lsn: AtomicU64::new(p.page_lsn),
            refill: Mutex::new(()),
        }
    }

    fn read(&self) -> SequencePosition {
        loop {
            let Some(revision) = NonZeroU64::new(self.revision.load(SeqCst)) else {
                // Wait for a durable refill without spinning through a WAL sync.
                drop(self.refill.lock().unwrap());
                continue;
            };
            let flags = self.flags.load(SeqCst);
            let p = SequencePosition {
                revision,
                value: self.value.load(SeqCst),
                called: flags & 1 != 0,
                log_cnt: flags >> 1,
                page_lsn: self.page_lsn.load(SeqCst),
            };
            if self.revision.load(SeqCst) == revision.get() {
                return p;
            }
        }
    }

    fn update(
        &self,
        mut next: SequencePosition,
        log: SequenceLog,
        persist: impl FnOnce(SequencePosition) -> error::Result<()>,
    ) -> error::Result<bool> {
        let prior = next.revision.get() - 1;
        if prior == 0 || next.log_cnt > 127 {
            return Err(TabletError::Corrupt.into());
        }
        let _guard =
            matches!(log, SequenceLog::ReserveThrough(_)).then(|| self.refill.lock().unwrap());
        if self
            .revision
            .compare_exchange(prior, 0, SeqCst, SeqCst)
            .is_err()
        {
            return Ok(false);
        }
        match log {
            SequenceLog::Covered => {
                let flags = self.flags.load(SeqCst);
                if !next.called || flags & 1 == 0 || flags >> 1 <= next.log_cnt {
                    self.revision.store(prior, SeqCst);
                    return Err(TabletError::Corrupt.into());
                }
                next.page_lsn = self.page_lsn.load(SeqCst);
            }
            SequenceLog::ReserveThrough(value) => {
                if let Err(e) = persist(SequencePosition {
                    value,
                    log_cnt: 0,
                    ..next
                }) {
                    self.revision.store(prior, SeqCst);
                    return Err(e);
                }
            }
        }
        self.value.store(next.value, SeqCst);
        self.flags
            .store(next.log_cnt << 1 | u8::from(next.called), SeqCst);
        self.page_lsn.store(next.page_lsn, SeqCst);
        self.revision.store(next.revision.get(), SeqCst);
        Ok(true)
    }
}

type Shard = Mutex<HashMap<SequenceKey, Arc<Counter>>>;
pub(super) struct Sequences([Shard; 64]);

impl Default for Sequences {
    fn default() -> Self {
        Self(std::array::from_fn(|_| Mutex::default()))
    }
}

impl Sequences {
    #[cfg(feature = "test-support")]
    pub(super) fn len(&self) -> usize {
        self.0.iter().map(|s| s.lock().unwrap().len()).sum()
    }

    fn shard(&self, key: SequenceKey) -> &Shard {
        &self.0[key.oid as usize % self.0.len()]
    }
}

// Private generations are transactional, but an allocation on a surviving
// generation must not rewind when an inner statement or savepoint rolls back.
pub(super) type PrivatePositions = Mutex<HashMap<SequenceKey, SequencePosition>>;

impl Transaction {
    fn private_position(&self, key: SequenceKey) -> Option<SequencePosition> {
        self.1.private.get()?.lock().unwrap().get(&key).copied()
    }
}

enum Position {
    Live(Arc<Counter>),
    Private(Option<SequencePosition>),
}

impl DatabaseStore {
    fn counter(&self, tx: &Transaction, key: SequenceKey) -> error::Result<Position> {
        let id = database_metadata(key.database);
        self.with_database(key.database, |db| {
            let entries = db.sequences.get_or_init(Default::default).shard(key);
            if let Some(counter) = entries.lock().unwrap().get(&key).cloned() {
                return Ok(Position::Live(counter));
            }
            let view = self.storage.catalog_snapshot(tx)?;
            if view.written_by_owner(id, &row_key(key))? {
                let position = snapshot_position(&view, key)?
                    .map(|initial| tx.private_position(key).unwrap_or(initial));
                return Ok(Position::Private(position));
            }
            let Some(p) = snapshot_position(&self.fresh()?, key)? else {
                return Err(TabletError::Corrupt.into());
            };
            let mut guard = entries.lock().unwrap();
            let counter = guard
                .entry(key)
                .or_insert_with(|| Arc::new(Counter::new(p)));
            Ok(Position::Live(counter.clone()))
        })
    }

    pub(crate) fn position(
        &self,
        tx: &Transaction,
        key: SequenceKey,
    ) -> error::Result<Option<SequencePosition>> {
        Ok(match self.counter(tx, key)? {
            Position::Live(counter) => Some(counter.read()),
            Position::Private(p) => p,
        })
    }

    pub(crate) fn update_sequence(
        &self,
        tx: &Transaction,
        key: SequenceKey,
        mut next: SequencePosition,
        log: SequenceLog,
    ) -> error::Result<bool> {
        let id = database_metadata(key.database);
        let row = row_key(key);
        if next.revision == NonZeroU64::MIN {
            // The catalog allocates a fresh generation on CREATE or RESTART.
            self.stage_state(tx, id, Mutation::put(&row, &encode(key, next)))?;
            return Ok(true);
        }
        match self.counter(tx, key)? {
            Position::Private(Some(old)) => {
                let positions = tx.1.private.get_or_init(Default::default);
                let mut positions = positions.lock().unwrap();
                let current = positions.entry(key).or_insert(old);
                if current.revision.get() != next.revision.get() - 1 {
                    return Ok(false);
                }
                next.log_cnt = 0;
                *current = next;
                Ok(true)
            }
            Position::Private(_) => Err(TabletError::Corrupt.into()),
            Position::Live(counter) => {
                self.stream
                    .check_local_append_enabled()
                    .map_err(crate::Error::wal)?;
                if matches!(log, SequenceLog::ReserveThrough(_)) {
                    next.page_lsn = self.current_wal_lsn()?;
                }
                counter.update(next, log, |p| {
                    self.persist(id, &row, &encode(key, p), tx.deadline())?;
                    Ok(())
                })
            }
        }
    }

    // Publish the last session lease (including unused values) in the same
    // WAL decision as CREATE/RESTART. Never resurrect a discarded generation.
    pub(super) fn stage_private_positions(&self, tx: &Transaction) -> Result<(), crate::Error> {
        let Some(positions) = tx.1.private.get() else {
            return Ok(());
        };
        let view = self
            .storage
            .catalog_snapshot(tx)
            .map_err(crate::Error::Transaction)?;
        for (&key, &position) in positions.lock().unwrap().iter() {
            if snapshot_position(&view, key)
                .map_err(crate::Error::Tablet)?
                .is_some()
            {
                let row = row_key(key);
                self.stage_state(
                    tx,
                    database_metadata(key.database),
                    Mutation::put(&row, &encode(key, position)),
                )
                .map_err(crate::Error::Tablet)?;
            }
        }
        Ok(())
    }

    pub(crate) fn remove_sequence(&self, tx: &Transaction, key: SequenceKey) -> error::Result<()> {
        // The DDL lock excludes refills until the transaction is decided.
        // Refuse to retire a replacement using a stale catalog descriptor.
        if snapshot_position(&self.storage.catalog_snapshot(tx)?, key)?.is_none() {
            return Err(
                crate::TransactionError::Outcome(error::transaction::Failure::StaleWrite).into(),
            );
        }
        self.stage_state(
            tx,
            database_metadata(key.database),
            Mutation::delete_storage_key(&row_key(key)),
        )?;
        tx.1.push(Retired::Sequence(key));
        Ok(())
    }

    pub(super) fn forget_if_replaced(&self, snapshot: &Snapshot, key: SequenceKey) {
        if matches!(snapshot_position(snapshot, key), Ok(None)) {
            self.with_database(key.database, |db| {
                if let Some(sequences) = db.sequences.get() {
                    sequences.shard(key).lock().unwrap().remove(&key);
                }
            });
        }
    }
}

impl DatabaseStore {
    pub(crate) fn visible_position(
        &self,
        tx: Option<&Transaction>,
        key: SequenceKey,
    ) -> error::Result<Option<SequencePosition>> {
        let live = |key: SequenceKey| {
            self.with_database(key.database, |db| {
                db.sequences
                    .get()?
                    .shard(key)
                    .lock()
                    .unwrap()
                    .get(&key)
                    .cloned()
            })
        };
        if let Some(counter) = live(key) {
            return Ok(Some(counter.read()));
        }
        // An old pg_sequences snapshot can name a replaced generation. The
        // definition is snapshot-visible, but last_value follows the OID.
        let view = match tx {
            Some(tx) => self.storage.catalog_snapshot(tx)?,
            None => self.fresh()?,
        };
        let Some((current, stored)) = snapshot_record(&view, key)? else {
            return Ok(None);
        };
        if let Some(private) = tx.and_then(|t| t.private_position(current)) {
            return Ok(Some(private));
        }
        // The first writer installs the counter before logging a frontier.
        // Recheck after the read so a racing refill cannot expose the bound.
        Ok(Some(live(current).map_or(stored, |counter| counter.read())))
    }
}

impl catalog_storage::SequenceRead for DatabaseStore {
    fn sequence_position(&self, key: SequenceKey) -> error::Result<Option<SequencePosition>> {
        self.visible_position(None, key)
    }
}
