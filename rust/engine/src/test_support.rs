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

//! Deterministic maintenance and recovery fixtures for integration tests.
//! Keep the live transaction engine and tablet store private even in tests.

use std::num::{NonZeroU64, NonZeroUsize};
use std::path::Path;
use std::time::Instant;
use transaction::{SnapshotId, SnapshotPoint};

use crate::{kv, Snapshot, StorageEngine, TabletId, TabletStore, Transaction};

pub fn flush(db: &StorageEngine, id: TabletId, eviction: Option<NonZeroUsize>) -> usize {
    let evict = flush_before_eviction(db, id);
    eviction.map_or(0, |budget| evict(budget).0)
}

pub fn flush_before_eviction(
    db: &StorageEngine,
    id: TabletId,
) -> impl FnOnce(NonZeroUsize) -> (usize, bool) + '_ {
    let installed = db
        .tablets
        .flush(&db.engine, id)
        .unwrap()
        .expect("writes ready to flush");
    move |budget| installed.evict(&db.engine, budget).unwrap()
}

pub fn flush_and_reclaim(db: &StorageEngine, id: TabletId, deadline: Instant) {
    db.tablets
        .flush_and_reclaim(&db.engine, id, 0, deadline)
        .result
        .unwrap();
}

pub fn compact_history(db: &StorageEngine, id: TabletId) -> usize {
    db.tablets.compact_history(&db.engine, id).unwrap()
}

pub fn advance_history_floor(db: &StorageEngine, floor: u64) {
    db.engine.advance_history_floor(floor).unwrap();
}

pub fn try_merge(db: &StorageEngine, id: TabletId) -> Result<usize, crate::Error> {
    db.tablets.try_compact_history(&db.engine, id).map_err(crate::Error::Tablet)
}

pub fn plan_merge(db: &StorageEngine, id: TabletId, sweep: bool) -> Option<impl FnOnce() + '_> {
    let plan = db
        .tablets
        .plan_history(&db.engine, id, sweep)
        .unwrap()?;
    Some(move || {
        db.tablets.execute_history(&db.engine, plan).unwrap();
    })
}

pub fn scrub(db: &StorageEngine) {
    db.tablets.scrub().unwrap();
}

pub fn flush_coverage(db: &StorageEngine, id: TabletId) -> Option<u64> {
    db.tablets
        .pin(id)
        .unwrap()
        .coverage()
        .map(|root| root.through)
}

pub fn has_uncovered_redo(db: &StorageEngine, id: TabletId) -> bool {
    db.engine.tablets_requiring_coverage().unwrap().contains(&id)
}

pub fn tablet_ids(db: &StorageEngine) -> Vec<TabletId> {
    db.tablets
        .pin_all()
        .unwrap()
        .into_iter()
        .map(|root| root.id())
        .collect()
}

pub fn set_memory_budget(db: &StorageEngine, bytes: usize) {
    db.engine.set_memory_budget(bytes);
}

pub fn hold_snapshot(db: &StorageEngine, tx: &Transaction, tag: NonZeroU64, version: u64) {
    db.engine
        .stage_hold_snapshot(&tx.0, SnapshotId(tag), SnapshotPoint::At(version))
        .unwrap();
}

pub fn release_snapshot(db: &StorageEngine, tx: &Transaction, tag: NonZeroU64) {
    db.engine
        .stage_release_snapshot(&tx.0, SnapshotId(tag))
        .unwrap();
}

pub fn held_snapshot(db: &StorageEngine, tag: NonZeroU64) -> Option<Snapshot> {
    db.engine
        .open_held_snapshot(SnapshotId(tag))
        .unwrap()
        .map(|view| Snapshot { view, tablets: db.tablets.clone() })
}

pub fn wal_position(db: &StorageEngine) -> (u64, u64) {
    let position = db.engine.applied_wal_position(0).unwrap();
    (position.prev_scn, position.curr_lsn)
}

/// Call on an idle instance. Repeat a real, replayable freeze marker so the
/// next commit can become visible while the contiguous applied prefix stalls.
pub fn delay_wal_application(db: &StorageEngine) -> impl FnOnce() {
    let (scn, lsn) = wal_position(db);
    db.engine.seal_freeze_boundary(scn + 1).unwrap();
    let mut entries = db.stream.entries(lsn);
    let wal::Read::Record(marker) = entries.read(u64::MAX).unwrap() else {
        panic!("missing freeze marker");
    };
    let receipt = db.stream.submit_for_apply(marker.payload, 0).unwrap().wait().unwrap();
    move || receipt.mark_applied().unwrap()
}

/// Rebuild a copy with a deliberately inconsistent tablet publication.
pub fn copy_roots(
    db: &StorageEngine,
    destination: &Path,
    metadata: kv::Store,
    position: impl Fn(TabletId) -> (u64, u64),
) {
    let store = TabletStore::open_with_store(destination, metadata).unwrap();
    for root in db.tablets.pin_all().unwrap() {
        let (through, lsn) = position(root.id());
        let mut image = Vec::new();
        root.write_image(&mut image, through, lsn).unwrap();
        store.read_image(root.id(), through, image.as_slice()).unwrap();
    }
}

/// Read back an installed image using the same transaction snapshot as its source.
pub fn image_read(
    db: &StorageEngine, tablet: TabletId, destination: &Path, metadata: kv::Store, snapshot: &Snapshot,
) -> crate::TabletRead {
    let store = TabletStore::open_with_store(destination, metadata).unwrap();
    let root = db.tablets.pin(tablet).unwrap();
    let (scn, lsn) = wal_position(db);
    let mut bytes = Vec::new();
    root.write_image(&mut bytes, scn, lsn).unwrap();
    store.read_image(root.id(), scn, bytes.as_slice()).unwrap();
    store.bind_pending_transactions(db.engine.reader()).unwrap();
    store.pin_read(tablet, &snapshot.view).unwrap()
}

pub fn remove_empty_root(db: &StorageEngine, id: TabletId) {
    db.tablets
        .remove_retired_tablets(&[id], NonZeroUsize::MIN)
        .unwrap();
}

/// Keep a multi-key mutation in a single batch for backfill and merge tests.
pub fn write_batch(
    db: &StorageEngine,
    tx: &Transaction,
    target: crate::WriteTarget,
    rows: &[crate::Mutation<'_>],
) {
    let statement = db.begin_statement(tx).unwrap();
    write_statement_batch(db, tx, &statement, target, rows).unwrap();
    db.end_statement(tx, &statement, false).unwrap();
}

/// Keep the caller's statement boundary for tests of write admission and rollback.
pub fn write_statement_batch(
    db: &StorageEngine,
    tx: &Transaction,
    statement: &crate::Statement,
    target: crate::WriteTarget,
    rows: &[crate::Mutation<'_>],
) -> Result<(), crate::TransactionError> {
    db.engine
        .write_statement_batch(&tx.0, &statement.0, target, rows)
        .map_err(crate::TransactionError::classify)
}

pub fn frozen_count(db: &StorageEngine, id: TabletId) -> usize {
    db.tablets.memory.frozen_count(id)
}

pub fn resident_bytes(db: &StorageEngine) -> usize {
    db.engine.reader().retained_row_bytes()
}

pub fn set_resident_pressure(db: &StorageEngine, bytes: NonZeroUsize) {
    db.engine.set_resident_pressure(bytes);
}

/// Publish a checkpoint while leaving resident redo to the WAL, as a busy worker can do.
pub fn checkpoint_without_flush(db: &StorageEngine) {
    db.publish_checkpoint().unwrap();
}

pub fn retirement_pending(db: &StorageEngine) -> bool {
    !db.engine.retirement_batch(None, 1).unwrap().is_empty()
}

pub fn reclaim_retired(db: &StorageEngine) {
    db.maintenance.lock().unwrap().reclaim_retired(db, None).unwrap();
}

/// Pause between acquiring the physical root and registering its transaction lease.
pub fn read_during_retirement(
    db: &StorageEngine, id: TabletId, snapshot: &Snapshot,
) -> Result<crate::TabletRead, crate::TabletError> {
    db.tablets.pin_read_during(id, &snapshot.view, || {
        reclaim_retired(db);
        reclaim_retired(db);
    })
}

/// Shard count and resident payload bytes, excluding allocator overhead.
pub fn hidden_id_footprint(db: &crate::DatabaseStore) -> (usize, usize) {
    db.hidden_id_footprint()
}
