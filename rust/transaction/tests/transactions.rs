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

use error::transaction::Failure as TxFailure;
use std::{
    num::{NonZeroU64, NonZeroUsize},
    sync::Arc,
    thread,
    time::{Duration, Instant},
};
use tempfile::{tempdir, TempDir};
use transaction::{
    BaseRow, ChangeCheckpoint, ChangePoll, ChangeStream, CommitProgress, Dml, EffectKind, Engine,
    Error, InsertBase, Isolation, Mutation, Outcome, Recovery, RowData, RowLockMode, SnapshotId, StorageEffect,
    TabletId, TabletPublication, Transaction,
};
use wal::{BaseInfo, RecoveryLog, Stream};

fn new_wal() -> (TempDir, Stream) {
    let dir = tempdir().unwrap();
    let wal = Stream::create(dir.path(), BaseInfo::ORIGIN, 0).unwrap();
    (dir, wal)
}

fn recover(wal: Stream) -> Engine {
    recover_from(wal, None)
}

fn recover_from(wal: Stream, checkpoint: Option<&[u8]>) -> Engine {
    let log = RecoveryLog::open(&wal).unwrap();
    let mut recovery = Recovery::open(wal.clone(), checkpoint).unwrap();
    recovery.validate_physical_coverage(&[]).unwrap();
    let end = log
        .replay_from(recovery.required_wal_lsn(), |entry| {
            recovery
                .apply_record(entry.lsn, entry.scn, entry.payload)
                .unwrap();
            Ok::<_, wal::Error>(())
        })
        .unwrap();
    recovery.seal(end).unwrap();
    recovery.promote().unwrap()
}

fn new_engine() -> (TempDir, Engine) {
    let (directory, wal) = new_wal();
    (directory, recover(wal))
}

fn unversioned_base(rows: &[BaseRow]) -> InsertBase<'_> {
    InsertBase {
        publication: None,
        upper_version: 0,
        physical_after: 0,
        physical_through: 0,
        rows,
    }
}

fn insert(
    engine: &Engine,
    tx: &Transaction,
    tablet: TabletId,
    rows: &[Mutation<'_>],
) -> Result<(), Error> {
    let stmt = engine.begin_statement(tx)?;
    let result = engine.insert_statement_batch(
        tx,
        &stmt,
        tablet,
        rows,
        unversioned_base(&vec![BaseRow::Absent; rows.len()]),
    );
    engine.end_statement(tx, &stmt, result.is_err())?;
    result
}

fn write(
    engine: &Engine,
    tx: &Transaction,
    tablet: TabletId,
    rows: &[Mutation<'_>],
) -> Result<(), Error> {
    let stmt = engine.begin_statement(tx)?;
    let result = engine.write_statement_batch(tx, &stmt, tablet, rows);
    engine.end_statement(tx, &stmt, result.is_err())?;
    result
}

#[test]
fn catalog_generation_tracks_visible_ddl_across_shared_and_retired_views() {
    let (_dir, engine) = new_engine();
    let initial = engine.snapshot(None).unwrap();
    let generation = initial.catalog_generation().unwrap();
    let writer = engine.begin(Isolation::ReadCommitted, false).unwrap();
    write(&engine, &writer, TabletId(20), &[Mutation::put(b"k", b"v")]).unwrap();
    engine.commit(&writer).unwrap();
    assert_eq!(initial.catalog_generation(), Some(generation));

    let before = engine.snapshot(None).unwrap();
    let ddl = engine.begin(Isolation::ReadCommitted, false).unwrap();
    engine.invalidate_on_commit(&ddl, &[7]).unwrap();
    let private = engine.snapshot(Some(&ddl)).unwrap();
    assert_eq!(private.catalog_generation(), None);
    assert_eq!(before.catalog_generation(), Some(generation));
    assert_eq!(engine.snapshot(None).unwrap().catalog_generation(), Some(generation));

    write(&engine, &ddl, TabletId(20), &[Mutation::put(b"definition", b"new")]).unwrap();
    engine.commit(&ddl).unwrap();
    assert_eq!(initial.catalog_generation(), None);
    assert_eq!(before.catalog_generation(), None);
    assert_eq!(private.catalog_generation(), None);
    let published = engine.snapshot(None).unwrap().catalog_generation().unwrap();
    assert!(published > generation);
    let reader = engine.begin(Isolation::ReadCommitted, true).unwrap();
    assert_eq!(engine.snapshot(Some(&reader)).unwrap().catalog_generation(), Some(published));
    engine.commit(&reader).unwrap();
}

#[test]
fn relation_readers_block_ddl_on_each_table_and_respect_savepoints() {
    use transaction::{LockObject, ObjectLockKind, ObjectLockMode, ObjectLockOwner};
    use ObjectLockMode::{AccessExclusive, AccessShare};

    let (_dir, engine) = new_engine();
    let engine = Arc::new(engine);
    let begin = |client| engine.begin_for_client(Isolation::ReadCommitted, false, None, client, true).unwrap();
    let table = |id| LockObject { kind: ObjectLockKind::Table, id: NonZeroU64::new(id).unwrap() };
    let lock = |tx: &Transaction, id, mode, timeout| {
        engine.wait_for_object_locks(
            tx, vec![(table(id), mode)], ObjectLockOwner { category: 0, id: 0 },
            false, None, 0, timeout,
        )
    };
    let reader = begin(1);
    for id in [1, 2, 2] {
        lock(&reader, id, AccessShare, Duration::ZERO).unwrap();
    }
    let view = engine.snapshot(None).unwrap();
    let locks = view.lock_activity().unwrap().objects;
    assert_eq!(locks.len(), 2);
    for id in [1, 2] {
        assert!(locks.iter().any(|l| l.client_id == 1 && l.object == table(id) && l.mode == AccessShare));
    }

    let ddl = begin(2);
    thread::scope(|scope| {
        let waiter = scope.spawn(|| lock(&ddl, 2, AccessExclusive, Duration::from_secs(5)));
        let deadline = Instant::now() + Duration::from_secs(3);
        while !engine.lock_waiting_clients().contains_key(&2) {
            assert!(Instant::now() < deadline);
            thread::yield_now();
        }
        assert_eq!(engine.blocking_clients(2), [1].into());
        // An existing reader may reenter, but a newcomer must not bypass DDL.
        lock(&reader, 2, AccessShare, Duration::ZERO).unwrap();
        let other = begin(3);
        assert_eq!(lock(&other, 2, AccessShare, Duration::ZERO), Err(TxFailure::Conflict.into()));
        let save = engine.savepoint(&reader).unwrap();
        lock(&reader, 3, AccessShare, Duration::ZERO).unwrap();
        engine.rollback_to(&reader, &save).unwrap();
        lock(&other, 3, AccessExclusive, Duration::ZERO).unwrap();
        assert_eq!(lock(&other, 1, AccessExclusive, Duration::ZERO), Err(TxFailure::Conflict.into()));
        engine.abort(&other).unwrap();
        assert_eq!(engine.blocking_clients(2), [1].into());
        assert!(matches!(engine.commit_with_storage(&reader).unwrap(), CommitProgress::Published(_)));
        waiter.join().unwrap().unwrap();
    });
    engine.abort(&ddl).unwrap();
    assert!(view.lock_activity().unwrap().objects.is_empty());
}

#[test]
fn relation_lock_upgrades_obey_ddl_queue_and_rollback() {
    use transaction::{LockObject, ObjectLockKind, ObjectLockMode, ObjectLockOwner};
    use ObjectLockMode::{AccessShare, Exclusive, RowExclusive, RowShare, Share, ShareUpdateExclusive};

    let (_dir, engine) = new_engine();
    let engine = Arc::new(engine);
    let begin = |client| engine.begin_for_client(Isolation::ReadCommitted, false, None, client, true).unwrap();
    let table = LockObject { kind: ObjectLockKind::Table, id: NonZeroU64::new(1).unwrap() };
    let lock = |tx: &Transaction, mode, timeout| {
        engine.wait_for_object_locks(
            tx, vec![(table, mode)], ObjectLockOwner { category: 0, id: 0 },
            false, None, 0, timeout,
        )
    };
    let writer = begin(1);
    let ddl = begin(2);
    let other = begin(3);
    let now = Duration::ZERO;
    let conflict = Err(TxFailure::Conflict.into());
    lock(&writer, AccessShare, now).unwrap();
    lock(&writer, RowShare, now).unwrap();
    assert_eq!(lock(&ddl, Exclusive, now), conflict);
    // An atomic multi-object request can include a previously granted mode.
    let second = LockObject { id: NonZeroU64::new(2).unwrap(), ..table };
    engine.wait_for_object_locks(
        &writer, vec![(table, RowShare), (second, AccessShare)],
        ObjectLockOwner { category: 0, id: 0 }, false, None, 0, now,
    ).unwrap();
    let activity = engine.snapshot(None).unwrap().lock_activity().unwrap();
    assert_eq!(activity.objects.iter().filter(|l| l.object == table && l.mode == RowShare).count(), 1);
    let save = engine.savepoint(&writer).unwrap();
    lock(&writer, RowExclusive, now).unwrap();
    lock(&other, RowExclusive, now).unwrap();
    lock(&other, ShareUpdateExclusive, now).unwrap();
    engine.abort(&other).unwrap();

    thread::scope(|scope| {
        let waiter = scope.spawn(|| lock(&ddl, Share, Duration::from_secs(5)));
        let deadline = Instant::now() + Duration::from_secs(3);
        while !engine.lock_waiting_clients().contains_key(&2) {
            assert!(Instant::now() < deadline);
            thread::yield_now();
        }
        assert_eq!(engine.blocking_clients(2), [1].into());
        lock(&writer, RowExclusive, now).unwrap();
        let newcomer = begin(4);
        assert_eq!(lock(&newcomer, RowExclusive, now), conflict);
        lock(&newcomer, RowShare, now).unwrap();
        engine.abort(&newcomer).unwrap();
        engine.rollback_to(&writer, &save).unwrap();
        waiter.join().unwrap().unwrap();
    });
    assert_eq!(lock(&writer, RowExclusive, now), conflict);
    assert_eq!(lock(&ddl, Exclusive, now), conflict);
    engine.abort(&writer).unwrap();
    lock(&ddl, Exclusive, now).unwrap();
    engine.abort(&ddl).unwrap();
}

#[test]
fn shared_reads_follow_the_current_transaction_and_visible_rows() {
    let (_dir, engine) = new_engine();
    let tablet = TabletId(1);
    let reader = engine.begin(Isolation::ReadCommitted, false).unwrap();
    let writer = engine.begin(Isolation::ReadCommitted, false).unwrap();
    let get = |view| engine.reader().read_batch(view, tablet, &[b"k"]).unwrap().pop().unwrap();
    let original = engine.snapshot(Some(&reader)).unwrap();
    let next = engine.snapshot(Some(&reader)).unwrap();
    assert!(original.can_share_read_view(&next));

    // Readers can pin the same committed history but have different owners.
    let peer = engine.snapshot(Some(&writer)).unwrap();
    let retained = original.retain_shared_read(&peer).unwrap();
    assert!(retained.can_share_read_view(&next));
    assert!(!original.can_share_read_view(&peer));
    write(&engine, &writer, tablet, &[Mutation::put(b"k", b"committed")]).unwrap();
    engine.commit(&writer).unwrap();
    let published = engine.snapshot(Some(&reader)).unwrap();
    assert_eq!(original.catalog_generation(), published.catalog_generation());
    assert!(original.retain_shared_read(&published).is_none());
    assert!(!original.can_share_read_view(&published));
    assert_eq!(get(&original), None);
    assert_eq!(get(&published).unwrap(), b"committed");

    write(&engine, &reader, tablet, &[Mutation::put(b"k", b"private")]).unwrap();
    let private = engine.snapshot(Some(&reader)).unwrap();
    assert!(private.retain_shared_read(&published).is_none());
    assert!(!published.can_share_read_view(&private));
    assert_eq!(get(&published).unwrap(), b"committed");
    assert_eq!(get(&private).unwrap(), b"private");
    engine.abort(&reader).unwrap();
}

#[test]
fn catalog_rechecks_use_the_transaction_read_view() {
    let (_dir, engine) = new_engine();
    let (_other_dir, other) = new_engine();
    let view = engine.snapshot(None).unwrap();
    let original = view.catalog_generation().unwrap();
    let reader = engine.begin(Isolation::ReadCommitted, true).unwrap();
    let fixed = engine.begin(Isolation::RepeatableRead, true).unwrap();
    for tx in [&reader, &fixed] {
        assert_eq!(engine.snapshot_catalog_generation(tx, &view), Ok(Some(original)));
        assert_eq!(other.snapshot_catalog_generation(tx, &view), Err(Error::InvalidHandle));
    }

    let ddl = engine.begin(Isolation::ReadCommitted, false).unwrap();
    engine.invalidate_on_commit(&ddl, &[7]).unwrap();
    assert_eq!(engine.snapshot_catalog_generation(&ddl, &view), Ok(None));
    write(&engine, &ddl, TabletId(20), &[Mutation::put(b"column", b"new")]).unwrap();
    engine.commit(&ddl).unwrap();

    let published = engine.snapshot(None).unwrap().catalog_generation().unwrap();
    assert!(published > original);
    assert_eq!(engine.snapshot_catalog_generation(&reader, &view), Ok(Some(published)));
    assert_eq!(engine.snapshot_catalog_generation(&fixed, &view), Ok(None));
    for tx in [&reader, &fixed] {
        let expected = engine.snapshot(Some(tx)).unwrap().catalog_generation();
        assert_eq!(engine.snapshot_catalog_generation(tx, &view), Ok(expected));
        engine.commit(tx).unwrap();
        assert_eq!(engine.snapshot_catalog_generation(tx, &view), Err(Error::Finished));
    }
}

#[test]
fn row_writes_preserve_catalog_cache_visibility_until_catalog_changes() {
    let (_dir, engine) = new_engine();
    let initial = engine.snapshot(None).unwrap();
    let generation = initial.cache_generation(7).unwrap();
    let tx = engine.begin(Isolation::ReadCommitted, false).unwrap();
    write(&engine, &tx, TabletId(20), &[Mutation::put(b"k", b"v")]).unwrap();
    let after_dml = engine.snapshot(Some(&tx)).unwrap();
    assert_eq!(after_dml.cache_generation(7), Some(generation));
    assert_eq!(engine.catalog_snapshot(&tx).unwrap().cache_generation(7), Some(generation));

    engine.invalidate_on_commit(&tx, &[7]).unwrap();
    let private = engine.catalog_snapshot(&tx).unwrap();
    assert_eq!(private.cache_generation(7), None);
    assert_eq!(engine.snapshot(Some(&tx)).unwrap().cache_generation(7), None);
    assert_eq!(after_dml.cache_generation(7), Some(generation));
    assert_eq!(engine.snapshot(None).unwrap().cache_generation(7), Some(generation));

    engine.commit(&tx).unwrap();
    assert_eq!(private.cache_generation(7), None);
    assert_eq!(after_dml.cache_generation(7), None);
    assert_eq!(initial.cache_generation(7), None);
    let now = engine.snapshot(None).unwrap();
    assert!(now.cache_generation(7).unwrap() > generation);
    assert_eq!(after_dml.cache_generation(8), now.cache_generation(8));
    let read = |view| engine.reader().read_batch(view, TabletId(20), &[b"k"]).unwrap();
    assert_eq!(read(&initial), [None]);
    assert_eq!(read(&now), [Some(b"v".to_vec())]);
}

#[test]
fn pinned_decisions_are_stable_at_an_applied_boundary() {
    let (_dir, engine) = new_engine();
    engine.set_memory_budget(0);
    for commit in [false, true] {
        let tx = engine.begin(Isolation::ReadCommitted, false).unwrap();
        write(&engine, &tx, TabletId(20), &[Mutation::put(b"k", b"v")]).unwrap();
        let pin = engine.reader().pin_pending_transaction(tx.id(), 1).unwrap();
        let before = engine.decision_boundary().unwrap();
        assert_eq!(pin.outcome_at(before), Outcome::Active);
        let expected = if commit {
            Outcome::Committed { version: engine.commit(&tx).unwrap() }
        } else {
            engine.abort(&tx).unwrap();
            Outcome::Aborted
        };
        let after = engine.decision_boundary().unwrap();
        assert!(after.scn() > before.scn());
        assert_eq!(pin.outcome_at(before), Outcome::Active);
        assert_eq!(pin.outcome_at(after), expected);
        let snapshot = engine.snapshot(None).unwrap();
        assert_eq!(
            snapshot.reader().read_batch(&snapshot, TabletId(20), &[b"k"]).unwrap(),
            [commit.then(|| b"v".to_vec())]
        );
    }
}

#[test]
fn repeated_point_reads_keep_their_snapshot_across_freeze() {
    let (_dir, engine) = new_engine();
    let tablet = TabletId(24);
    let tx = engine.begin(Isolation::ReadCommitted, false).unwrap();
    write(&engine, &tx, tablet, &[Mutation::put(b"k", b"before")]).unwrap();
    engine.commit(&tx).unwrap();

    let snapshot = engine.snapshot(None).unwrap();
    let first = snapshot.pin_physical(tablet, None).unwrap();
    let second = first.worker_factory()().unwrap();
    let keys: &[&[u8]] = &[b"k", b"gap", b"k"];
    let check = |lease: &transaction::PhysicalReadLease, expected: &[u8], gap: Option<&[u8]>| {
        let batch = lease.read_changes(keys).unwrap();
        let values = batch.iter().map(|c| c.as_ref().and_then(|c| c.value.as_deref())).collect::<Vec<_>>();
        assert_eq!(values, [Some(expected), gap, Some(expected)]);
        for (key, value) in keys.iter().zip(values) {
            let single = lease.read_changes(&[key]).unwrap();
            assert_eq!(single[0].as_ref().and_then(|c| c.value.as_deref()), value);
        }
    };
    let before = engine.reader().retained_row_bytes();
    for _ in 0..2048 {
        check(&first, b"before", None);
    }
    check(&second, b"before", None);
    drop(first);
    assert_eq!(engine.reader().retained_row_bytes(), before);

    drop(engine.freeze_for_publication(tablet, 0).unwrap());
    let tx = engine.begin(Isolation::ReadCommitted, false).unwrap();
    write(&engine, &tx, tablet, &[Mutation::put(b"k", b"after"), Mutation::put(b"gap", b"added")]).unwrap();
    let own = engine.snapshot(Some(&tx)).unwrap().pin_physical(tablet, None).unwrap();
    check(&own, b"after", Some(b"added"));
    engine.commit(&tx).unwrap();
    assert!(matches!(own.read_changes(keys), Err(Error::InvalidSnapshot)));
    let current = engine.snapshot(None).unwrap().pin_physical(tablet, None).unwrap();
    check(&current, b"after", Some(b"added"));
    check(&second, b"before", None);
    let retained = engine.reader().retained_row_bytes();
    drop(second);
    assert_eq!(engine.reader().retained_row_bytes(), retained);
    check(&current, b"after", Some(b"added"));
}

#[test]
fn repeated_point_reads_allow_aborted_rows_to_be_reclaimed_and_observe_fencing() {
    let (_dir, engine) = new_engine();
    let tablet = TabletId(25);
    let tx = engine.begin(Isolation::ReadCommitted, false).unwrap();
    write(&engine, &tx, tablet, &[Mutation::put(b"k", b"keep")]).unwrap();
    engine.commit(&tx).unwrap();
    let committed = engine.reader().retained_row_bytes();
    let aborted_key = [b'g'; 2048];
    let tx = engine.begin(Isolation::ReadCommitted, false).unwrap();
    write(&engine, &tx, tablet, &[Mutation::put(&aborted_key, b"uncommitted")]).unwrap();
    let lease = engine.snapshot(None).unwrap().pin_physical(tablet, None).unwrap();
    let _peer = lease.worker_factory()().unwrap();
    let keys: &[&[u8]] = &[b"k", &aborted_key, b"k"];
    let check = || {
        let batch = lease.read_changes(keys).unwrap();
        assert_eq!(batch.len(), 3);
        assert!(lease.read_changes(&[&aborted_key]).unwrap()[0].is_none());
        assert_eq!(lease.read_changes(&[b"k"]).unwrap()[0].as_ref().unwrap().value.as_deref(), Some(&b"keep"[..]));
        assert_eq!(batch[0].as_ref().unwrap().value.as_deref(), Some(&b"keep"[..]));
        assert!(batch[1].is_none());
        assert_eq!(batch[2].as_ref().unwrap().value.as_deref(), Some(&b"keep"[..]));
    };
    for _ in 0..2048 { check(); }
    assert!(engine.reader().retained_row_bytes() > committed);
    engine.abort(&tx).unwrap();
    engine.reclaim_outcome_batch().unwrap();
    assert_eq!(engine.reader().retained_row_bytes(), committed);
    check();
    engine.retire();
    assert!(matches!(lease.read_changes(&[b"k"]), Err(Error::Fenced)));
    assert!(matches!(lease.read_changes(keys), Err(Error::Fenced)));
}

#[test]
fn point_reads_preserve_request_order_and_duplicates_across_a_large_key_range() {
    let (_dir, engine) = new_engine();
    let tablet = TabletId(26);
    let keys = (0..1200_u16).map(u16::to_be_bytes).collect::<Vec<_>>();
    let tx = engine.begin(Isolation::ReadCommitted, false).unwrap();
    let rows = keys.iter().rev().map(|k| Mutation::put(k, k)).collect::<Vec<_>>();
    write(&engine, &tx, tablet, &rows).unwrap();
    engine.commit(&tx).unwrap();
    let lease = engine.snapshot(None).unwrap().pin_physical(tablet, None).unwrap();
    let probes: &[&[u8]] = &[
        &keys[1199], &keys[511], &keys[512], &keys[599], &keys[600], &keys[601], &keys[0], &keys[1199],
    ];
    let batch = lease.read_changes(probes).unwrap();
    let values = batch.iter().map(|c| c.as_ref().unwrap().value.as_deref().unwrap()).collect::<Vec<_>>();
    assert_eq!(values, probes);
}

#[test]
fn covered_point_batches_still_validate_a_reused_lease_after_fencing() {
    let (_dir, wal) = new_wal();
    let engine = recover(wal.clone());
    let tablet = TabletId(20);
    let tx = engine.begin(Isolation::ReadCommitted, false).unwrap();
    write(&engine, &tx, tablet, &[Mutation::put(b"k", b"base")]).unwrap();
    engine.commit(&tx).unwrap();
    let position = wal.applied_tail().unwrap();
    let root = TabletPublication {
        tablet,
        from_exclusive: 0,
        through: position.prev_scn,
        replay_lsn: position.curr_lsn,
    };
    let snapshot = engine.snapshot(None).unwrap();
    let lease = snapshot.pin_physical(tablet, Some(root)).unwrap();
    let keys: &[&[u8]] = &[b"k", b"gap", b"k"];
    for _ in 0..2 {
        let changes = lease.read_live_changes(keys).unwrap().unwrap();
        assert_eq!(changes.len(), keys.len());
        assert!(changes.iter().all(Option::is_none));
    }
    engine.retire();
    assert!(matches!(lease.read_live_changes(keys), Err(Error::Fenced)));
}

#[test]
fn eviction_skips_only_fully_superseded_roots_and_reads_still_require_coverage() {
    let (_dir, wal) = new_wal();
    let engine = recover(wal.clone());
    let tablet = TabletId(20);
    let commit = |id, key: &[u8]| {
        let tx = engine.begin(Isolation::ReadCommitted, false).unwrap();
        write(&engine, &tx, id, &[Mutation::insert(key, b"v")]).unwrap();
        engine.commit(&tx).unwrap();
        wal.applied_tail().unwrap()
    };
    let start = commit(TabletId(21), b"other").prev_scn;
    let root = |position: BaseInfo| TabletPublication {
        tablet,
        from_exclusive: start,
        through: position.prev_scn,
        replay_lsn: position.curr_lsn,
    };
    let old = root(commit(tablet, b"a"));
    let current = root(commit(tablet, b"b"));
    let evict = |proof| engine.evict_installed_tablet_rows(proof, NonZeroUsize::MAX);
    // The pinned base supplies a. A newer root must not evict b between
    // pages, even though it could serve both keys to a new reader.
    let snapshot = engine.snapshot(None).unwrap();
    let lease = snapshot.pin_physical(tablet, Some(old)).unwrap();
    let range = || transaction::ScanRange {
        lower: std::ops::Bound::Unbounded,
        upper: std::ops::Bound::Unbounded,
        reverse: false,
        limit: 1,
    };
    assert_eq!(lease.scan_key_changes(range()).unwrap(), [(b"b".to_vec(), true)]);
    assert_eq!(evict(current), Ok((0, false)));
    assert_eq!(lease.bounded_uncovered_rows(range(), 10).unwrap(), (1, true));
    let changes = lease.scan_point_changes(range()).unwrap();
    assert_eq!(changes.len(), 1);
    assert_eq!(changes[0].0, b"b");
    assert_eq!(changes[0].1.value.as_deref(), Some(b"v".as_slice()));
    assert_eq!(lease.scan_changes(range()).unwrap()[0].key, b"b");
    let worker = lease.worker_factory()().unwrap();
    drop(lease);
    assert_eq!(evict(current), Ok((0, false)));
    let batch = worker.read_changes(&[b"b"]).unwrap();
    assert_eq!(batch[0].as_ref().unwrap().value.as_deref(), Some(b"v".as_slice()));
    drop(worker);
    assert_eq!(evict(current), Ok((2, false)));
    assert_eq!(evict(old), Ok((0, false)));
    assert_eq!(engine.reader().read_batch(&snapshot, tablet, &[b"b"]), Err(Error::PhysicalMergeRequired));

    // An earlier cutoff alone does not imply that the entire range is covered.
    let overlapping = TabletPublication { from_exclusive: 0, ..old };
    assert_eq!(evict(overlapping), Err(Error::PhysicalMergeRequired));
    assert!(matches!(
        snapshot.pin_physical(tablet, Some(old)),
        Err(Error::PhysicalMergeRequired)
    ));
    snapshot.pin_physical(tablet, Some(current)).unwrap();

    // A probe without a read lease may have raced eviction. Matching the
    // visible range alone cannot authorize a different WAL position.
    let writer = engine.begin(Isolation::ReadCommitted, false).unwrap();
    let statement = engine.begin_statement(&writer).unwrap();
    let insert = |publication| engine.insert_statement_batch(
        &writer, &statement, tablet, &[Mutation::insert(b"b", b"v2")],
        InsertBase {
            publication,
            physical_after: current.from_exclusive,
            physical_through: current.through,
            upper_version: 0,
            rows: &[BaseRow::Present],
        },
    );
    assert_eq!(insert(None), Err(Error::PhysicalMergeRequired));
    let stale = TabletPublication { replay_lsn: old.replay_lsn, ..current };
    assert_eq!(insert(Some(stale)), Err(Error::PhysicalMergeRequired));
    let wrong = TabletPublication { tablet: TabletId(21), ..current };
    assert_eq!(insert(Some(wrong)), Err(Error::InvalidVersion));
    assert_eq!(insert(Some(current)), Err(Error::Outcome(TxFailure::DuplicateKey { row: 0 })));
    engine.end_statement(&writer, &statement, true).unwrap();
    engine.abort(&writer).unwrap();
}

#[test]
fn statement_rolls_back_all_tablets_on_duplicate() {
    let (dir, engine) = new_engine();
    let table = TabletId(20);
    let index = TabletId(21);
    let row = Mutation::insert(b"id", b"record");
    let index_row = Mutation::insert(b"unique", b"id");
    let writer = engine.begin(Isolation::ReadCommitted, false).unwrap();
    let abandoned = engine.begin_statement(&writer).unwrap();
    let base = unversioned_base(&[BaseRow::Present]);
    engine
        .insert_statement_batch(
            &writer,
            &abandoned,
            table,
            &[row],
            unversioned_base(&[BaseRow::Absent]),
        )
        .unwrap();
    assert_eq!(
        engine.insert_statement_batch(&writer, &abandoned, index, &[index_row], base),
        Err(Error::Outcome(TxFailure::DuplicateKey { row: 0 }))
    );
    engine.end_statement(&writer, &abandoned, true).unwrap();
    assert_eq!(
        engine.insert_statement_batch(
            &writer,
            &abandoned,
            table,
            &[row],
            unversioned_base(&[BaseRow::Absent])
        ),
        Err(Error::InvalidStatement)
    );
    let own = engine.snapshot(Some(&writer)).unwrap();
    assert_eq!(
        engine.reader().read_batch(&own, table, &[b"id"]).unwrap(),
        vec![None]
    );

    let accepted = engine.begin_statement(&writer).unwrap();
    engine
        .insert_statement_batch(
            &writer,
            &accepted,
            table,
            &[row],
            unversioned_base(&[BaseRow::Absent]),
        )
        .unwrap();
    engine
        .insert_statement_batch(
            &writer,
            &accepted,
            index,
            &[index_row],
            unversioned_base(&[BaseRow::Absent]),
        )
        .unwrap();
    engine.end_statement(&writer, &accepted, false).unwrap();
    assert_eq!(
        engine.insert_statement_batch(
            &writer,
            &accepted,
            table,
            &[row],
            unversioned_base(&[BaseRow::Absent])
        ),
        Err(Error::InvalidStatement)
    );
    let before = engine.snapshot(None).unwrap();
    engine.commit(&writer).unwrap();
    for (tablet, key) in [(table, b"id".as_slice()), (index, b"unique".as_slice())] {
        assert_eq!(
            engine.reader().read_batch(&before, tablet, &[key]).unwrap(),
            vec![None]
        );
    }
    drop(engine);
    let recovered = recover(Stream::open(dir.path()).unwrap());
    let after = recovered.snapshot(None).unwrap();
    assert_eq!(
        recovered
            .reader()
            .read_batch(&after, table, &[b"id"])
            .unwrap(),
        vec![Some(b"record".to_vec())]
    );
    assert_eq!(
        recovered
            .reader()
            .read_batch(&after, index, &[b"unique"])
            .unwrap(),
        vec![Some(b"id".to_vec())]
    );
}

#[test]
fn savepoint_undo_and_later_writes_survive_replay() {
    let (dir, engine) = new_engine();
    let tablet = TabletId(9);
    let writer = engine.begin(Isolation::ReadCommitted, false).unwrap();
    let point = engine.savepoint(&writer).unwrap();
    write(
        &engine,
        &writer,
        tablet,
        &[
            Mutation::put(b"row", b"rolled back"),
            Mutation::put(b"discarded", b"only before rollback"),
        ],
    )
    .unwrap();
    engine.rollback_to(&writer, &point).unwrap();
    write(&engine, &writer, tablet, &[Mutation::put(b"row", b"kept")]).unwrap();
    engine.commit(&writer).unwrap();
    drop((writer, engine));

    let engine = recover(Stream::open(dir.path()).unwrap());
    let view = engine.snapshot(None).unwrap();
    assert_eq!(
        view.reader()
            .read_batch(&view, tablet, &[b"row", b"discarded"])
            .unwrap(),
        [Some(b"kept".to_vec()), None]
    );
}

fn lock_row(
    engine: &Engine,
    tx: &Transaction,
    tablet: TabletId,
    key: &[u8],
    mode: RowLockMode,
) -> Result<(), Error> {
    let stmt = engine.begin_statement(tx)?;
    let result = engine.lock_statement_row(tx, &stmt, tablet.into(), key, mode);
    engine.end_statement(tx, &stmt, result.is_err())?;
    result
}

#[test]
fn row_grants_rollback_restores_prior_strength() {
    check_lock_upgrade(false);
    check_lock_upgrade(true);
}

fn check_lock_upgrade(freeze: bool) {
    use RowLockMode::{KeyShare, NoKeyUpdate, Share, Update};

    let (_dir, engine) = new_engine();
    let tablet = TabletId(7);
    let begin = || engine.begin(Isolation::ReadCommitted, false).unwrap();
    let owner = begin();
    let peer = begin();
    let waiter = begin();
    let lock = |tx, mode| lock_row(&engine, tx, tablet, b"k", mode);
    let conflict = Err(Error::Outcome(TxFailure::Conflict));

    lock(&owner, KeyShare).unwrap();
    lock(&peer, KeyShare).unwrap();
    let point = engine.savepoint(&owner).unwrap();
    if freeze {
        drop(engine.freeze_for_publication(tablet, 0).unwrap());
    }
    lock(&owner, NoKeyUpdate).unwrap();
    lock(&owner, NoKeyUpdate).unwrap();
    assert_eq!(lock(&waiter, Share), conflict);
    assert_eq!(lock(&owner, Update), conflict);
    engine.rollback_to(&owner, &point).unwrap();
    lock(&waiter, Share).unwrap();
    engine.abort(&peer).unwrap();
    engine.commit(&waiter).unwrap();

    let successor = begin();
    assert_eq!(lock(&successor, Update), conflict);
    engine.commit(&owner).unwrap();
    lock(&successor, Update).unwrap();
    engine.reclaim_outcome_batch().unwrap();
    let reader = begin();
    assert_eq!(lock(&reader, KeyShare), conflict);
    engine.abort(&successor).unwrap();
    lock(&reader, Update).unwrap();
    engine.abort(&reader).unwrap();
}

#[test]
fn row_grants_batch_is_atomic_and_undo_preserves_earlier_keys() {
    let (_dir, engine) = new_engine();
    let tablet = TabletId(7);
    let begin = || engine.begin(Isolation::ReadCommitted, false).unwrap();
    let a = begin();
    let b = begin();
    let lock = |tx, key: &[u8]| lock_row(&engine, tx, tablet, key, RowLockMode::Update);
    let conflict = Err(Error::Outcome(TxFailure::Conflict));

    lock(&a, b"a").unwrap();
    let point = engine.savepoint(&a).unwrap();
    lock(&b, b"c").unwrap();
    let stmt = engine.begin_statement(&a).unwrap();
    let batch = || engine.lock_statement_batch(&a, &stmt, tablet, &[b"b", b"a", b"b", b"c"]);
    assert_eq!(batch(), conflict);
    // The failed call must leave b free even before statement rollback.
    lock(&b, b"b").unwrap();
    engine.abort(&b).unwrap();
    batch().unwrap();
    engine.end_statement(&a, &stmt, false).unwrap();
    let observer = begin();
    assert_eq!(lock(&observer, b"b"), conflict);
    engine.rollback_to(&a, &point).unwrap();
    lock(&observer, b"b").unwrap();
    lock(&observer, b"c").unwrap();
    assert_eq!(lock(&observer, b"a"), conflict);
    engine.abort(&a).unwrap();
    engine.abort(&observer).unwrap();
}

#[test]
fn row_grants_key_share_excludes_delete_through_reinsert_and_freeze() {
    let (_dir, engine) = new_engine();
    let tablet = TabletId(7);
    let begin = || engine.begin(Isolation::ReadCommitted, false).unwrap();
    let seed = begin();
    write(&engine, &seed, tablet, &[Mutation::put(b"k", b"old")]).unwrap();
    engine.commit(&seed).unwrap();

    let writer = begin();
    let delete = || write(&engine, &writer, tablet, &[Mutation::delete_row(b"k", Some(b"k"), b"old")]);
    let share = |tx| lock_row(&engine, tx, tablet, b"k", RowLockMode::KeyShare);
    let reader = begin();
    share(&reader).unwrap();
    assert_eq!(delete(), Err(Error::Outcome(TxFailure::Conflict)));
    engine.abort(&reader).unwrap();

    let point = engine.savepoint(&writer).unwrap();
    delete().unwrap();
    drop(engine.freeze_for_publication(tablet, 0).unwrap());
    write(&engine, &writer, tablet, &[Mutation::put(b"k", b"new")]).unwrap();
    let next = begin();
    assert_eq!(share(&next), Err(Error::Outcome(TxFailure::Conflict)));
    engine.rollback_to(&writer, &point).unwrap();
    share(&next).unwrap();
    engine.abort(&next).unwrap();
    engine.abort(&writer).unwrap();
}

#[test]
fn expired_transaction_cannot_publish_rows_or_keep_row_locks() {
    let (dir, engine) = new_engine();
    let tablet = TabletId(7);
    let deadline = Instant::now() + Duration::from_secs(1);
    let engine = Arc::new(engine);
    let expired = engine
        .begin_for_client(Isolation::RepeatableRead, false, Some(deadline), 0, true)
        .unwrap();
    insert(
        &engine,
        &expired,
        tablet,
        &[Mutation::insert(b"row", b"expired")],
    )
    .unwrap();

    let committed = engine
        .begin_for_client(Isolation::ReadCommitted, false, Some(deadline), 0, true)
        .unwrap();
    insert(
        &engine,
        &committed,
        tablet,
        &[Mutation::insert(b"committed", b"kept")],
    )
    .unwrap();
    let version = engine.commit(&committed).unwrap();

    let with_effect = engine
        .begin_for_client(Isolation::ReadCommitted, false, Some(deadline), 0, true)
        .unwrap();
    let held = SnapshotId(NonZeroU64::new(41).unwrap());
    engine
        .stage_hold_snapshot(&with_effect, held, transaction::SnapshotPoint::Commit)
        .unwrap();

    let replacement = engine.begin(Isolation::ReadCommitted, false).unwrap();
    let attempt = [Mutation::insert(b"row", b"replacement")];
    assert_eq!(
        insert(&engine, &replacement, tablet, &attempt),
        Err(Error::Outcome(TxFailure::Conflict))
    );
    let statement = engine.begin_statement(&replacement).unwrap();
    let release = engine
        .watch_statement_write_blocker(&replacement, &statement, tablet, &[b"row"])
        .unwrap()
        .unwrap();
    let wait_deadline = Instant::now() + Duration::from_secs(5);
    while !release.is_ready() {
        assert!(
            Instant::now() < wait_deadline,
            "expired transaction still holds the row"
        );
        thread::sleep(Duration::from_millis(1));
    }
    engine
        .end_statement(&replacement, &statement, false)
        .unwrap();
    // The owner has not called any operation since staging its writes.
    assert_eq!(engine.transaction_outcome(&expired), Ok(Outcome::Aborted));
    assert_eq!(engine.commit(&expired), Err(Error::Outcome(TxFailure::TimedOut)));
    assert!(engine.abort(&expired).is_ok());
    assert_eq!(
        engine.transaction_outcome(&committed),
        Ok(Outcome::Committed { version })
    );
    assert!(matches!(
        engine.commit_with_storage(&with_effect),
        Err(Error::Outcome(TxFailure::TimedOut))
    ));
    assert!(engine.open_held_snapshot(held).unwrap().is_none());

    let reader = engine
        .begin_for_client(Isolation::ReadCommitted, true, Some(deadline), 0, true)
        .unwrap();
    assert!(matches!(
        engine.snapshot(Some(&reader)),
        Err(Error::Outcome(TxFailure::TimedOut))
    ));
    assert_eq!(engine.transaction_outcome(&reader), Ok(Outcome::Aborted));
    insert(&engine, &replacement, tablet, &attempt).unwrap();
    engine.commit(&replacement).unwrap();

    drop(engine);
    let engine = recover(Stream::open(dir.path()).unwrap());
    let snapshot = engine.snapshot(None).unwrap();
    let rows = engine
        .reader()
        .read_batch(&snapshot, tablet, &[b"row", b"committed"])
        .unwrap();
    assert_eq!(rows[0], Some(b"replacement".to_vec()));
    assert_eq!(rows[1], Some(b"kept".to_vec()));
    assert!(engine.open_held_snapshot(held).unwrap().is_none());
}

#[test]
fn net_changes_keep_transaction_boundaries_and_original_before_images() {
    let (directory, wal) = new_wal();
    let engine = recover(wal.clone());
    let tablet = TabletId(50);
    let other = TabletId(51);
    let seed = engine.begin(Isolation::ReadCommitted, false).unwrap();
    insert(
        &engine,
        &seed,
        tablet,
        &[
            Mutation::insert(b"edit", b"original"),
            Mutation::insert(b"remove", b"old"),
            Mutation::insert(b"replace", b"first"),
        ],
    )
    .unwrap();
    engine.commit(&seed).unwrap();
    let cutoff = wal.applied_tail().unwrap().curr_lsn;
    let start = ChangeCheckpoint {
        replay_lsn: cutoff,
        delivered_through_lsn: cutoff,
        catalog_version: 0,
    };

    let tx = engine.begin(Isolation::ReadCommitted, false).unwrap();
    insert(
        &engine,
        &tx,
        tablet,
        &[
            Mutation::insert(b"new", b"first"),
            Mutation::insert(b"temporary", b"transient"),
        ],
    )
    .unwrap();
    write(
        &engine,
        &tx,
        tablet,
        &[
            Mutation::update(b"edit", b"intermediate", b"original"),
            Mutation::update(b"new", b"final new", b"first"),
            Mutation::update(b"remove", b"transient", b"old"),
            Mutation::delete_row(b"replace", Some(b"key"), b"first"),
            Mutation::delete_row(b"temporary", None, b"transient"),
            Mutation::put(b"untyped", b"unknown before-image"),
        ],
    )
    .unwrap();
    insert(
        &engine,
        &tx,
        tablet,
        &[Mutation::insert(b"replace", b"last")],
    )
    .unwrap();
    engine.savepoint_named(&tx, b"discard").unwrap();
    write(
        &engine,
        &tx,
        tablet,
        &[Mutation::update(b"edit", b"rolled back", b"intermediate")],
    )
    .unwrap();
    engine.rollback_to_named(&tx, b"discard").unwrap();
    write(
        &engine,
        &tx,
        tablet,
        &[
            Mutation::update(b"edit", b"last", b"intermediate"),
            Mutation::delete_row(b"remove", Some(b"physical key"), b"transient"),
            Mutation::update(b"untyped", b"last", b"unknown before-image"),
        ],
    )
    .unwrap();
    insert(
        &engine,
        &tx,
        other,
        &[Mutation::insert(b"edit", b"other tablet")],
    )
    .unwrap();
    let version = engine.commit(&tx).unwrap();
    drop((engine, wal));

    let wal = Stream::open(directory.path()).unwrap();
    let mut stream = ChangeStream::open(wal, start).unwrap();
    let budget = NonZeroUsize::new(128).unwrap();
    let ChangePoll::Ready(commit) = stream.poll(u64::MAX, budget).unwrap() else {
        panic!("missing committed changes");
    };
    assert_eq!(commit.version, version);
    let changes = stream.dispatch_commit(commit).unwrap();
    let net: Vec<_> = changes.net_changes().unwrap().collect();
    assert_eq!(net, changes.net_changes().unwrap().collect::<Vec<_>>());
    let output: Vec<_> = net
        .into_iter()
        .map(|(tablet, row)| (tablet, row.key, row.dml, row.data))
        .collect();
    assert_eq!(
        output,
        vec![
            (
                tablet,
                b"edit".to_vec(),
                Some(Dml::Update {
                    before: b"original".to_vec()
                }),
                RowData::Value(b"last".to_vec())
            ),
            (
                tablet,
                b"new".to_vec(),
                Some(Dml::Insert),
                RowData::Value(b"final new".to_vec())
            ),
            (
                tablet,
                b"remove".to_vec(),
                Some(Dml::Delete {
                    before: b"old".to_vec()
                }),
                RowData::Delete(Some(b"physical key".to_vec()))
            ),
            (
                tablet,
                b"replace".to_vec(),
                Some(Dml::Update {
                    before: b"first".to_vec()
                }),
                RowData::Value(b"last".to_vec())
            ),
            (
                tablet,
                b"untyped".to_vec(),
                None,
                RowData::Value(b"last".to_vec())
            ),
            (
                other,
                b"edit".to_vec(),
                Some(Dml::Insert),
                RowData::Value(b"other tablet".to_vec())
            ),
        ]
    );
}

#[test]
fn change_stream_reopens_after_an_acknowledged_commit_with_an_older_writer() {
    let (directory, wal) = new_wal();
    let engine = recover(wal.clone());
    let source = TabletId(60);
    let destination = TabletId(61);
    let initial = ChangeCheckpoint::default();
    let mut stream = ChangeStream::open(wal.clone(), initial).unwrap();
    let budget = NonZeroUsize::new(128).unwrap();
    let poll_commit = |stream: &mut ChangeStream| {
        let ChangePoll::Ready(commit) = stream.poll(u64::MAX, budget).unwrap() else {
            panic!("expected a commit");
        };
        commit
    };
    let write = |engine: &Engine, tablet, key: &[u8]| {
        let tx = engine.begin(Isolation::ReadCommitted, false).unwrap();
        insert(engine, &tx, tablet, &[Mutation::insert(key, key)]).unwrap();
        tx
    };
    let first = write(&engine, source, b"first");
    // Keep the second writer's redo in the WAL while the first writer commits.
    engine.set_memory_budget(0);
    let late = write(&engine, source, b"late");
    let first_version = engine.commit(&first).unwrap();

    let commit = poll_commit(&mut stream);
    assert_eq!(commit.version, first_version);
    assert_eq!(
        stream.touched_tablets().unwrap().collect::<Vec<_>>(),
        [source]
    );
    let lease = stream.dispatch_commit(commit).unwrap();

    assert_eq!(poll_commit(&mut stream), commit);
    let checkpoint = stream.checkpoint_after_batch(commit).unwrap();
    assert!(checkpoint.covers_only(&lease));
    let mut parallel = ChangeStream::open(wal.clone(), initial).unwrap();
    let same = poll_commit(&mut parallel);
    assert_eq!(commit, same);
    assert!(!checkpoint.covers_only(&parallel.dispatch_commit(same).unwrap()));
    drop(parallel);
    assert!(checkpoint.position().replay_lsn < checkpoint.position().delivered_through_lsn);

    let tx = engine.begin(Isolation::ReadCommitted, false).unwrap();
    let statement = engine.begin_statement(&tx).unwrap();
    for (_, row) in lease.net_changes().unwrap() {
        let RowData::Value(value) = row.data else {
            panic!("expected a row value");
        };
        engine
            .insert_statement_batch(
                &tx,
                &statement,
                destination,
                &[Mutation::insert(&row.key, &value)],
                unversioned_base(&[BaseRow::Absent]),
            )
            .unwrap();
    }
    engine.end_statement(&tx, &statement, false).unwrap();
    let destination_version = engine.commit(&tx).unwrap();
    stream.acknowledge_batch(&checkpoint).unwrap();
    assert_eq!(stream.skip(commit), Err(Error::InvalidHandle));
    let stored = checkpoint.position();
    let late_version = engine.commit(&late).unwrap();
    drop((checkpoint, lease, stream, engine, wal));

    let wal = Stream::open(directory.path()).unwrap();
    let engine = recover(wal.clone());
    let mut resumed = ChangeStream::open(wal, stored).unwrap();
    assert_eq!(
        engine
            .reader()
            .read_batch(&engine.snapshot(None).unwrap(), destination, &[b"first"])
            .unwrap(),
        vec![Some(b"first".to_vec())],
    );

    let self_write = poll_commit(&mut resumed);
    assert_eq!(self_write.version, destination_version);
    assert_eq!(
        resumed.touched_tablets().unwrap().collect::<Vec<_>>(),
        [destination],
    );
    resumed.skip(self_write).unwrap();
    let discovered_late = poll_commit(&mut resumed);
    assert_eq!(discovered_late.version, late_version);
    let late_rows = resumed.dispatch_commit(discovered_late).unwrap();
    assert_eq!(
        late_rows.net_changes().unwrap().next().unwrap().1.key,
        b"late"
    );
}

#[test]
fn change_stream_recovers_the_catalog_at_the_delivery_boundary() {
    use std::num::NonZeroU64;

    let (directory, wal) = new_wal();
    let engine = Arc::new(recover(wal.clone()));
    let tablet = TabletId(73);
    let publish_catalog = |version| {
        let tx = engine.begin(Isolation::ReadCommitted, false).unwrap();
        engine
            .stage_storage_effect(
                &tx,
                StorageEffect {
                    kind: EffectKind::DdlSignal,
                    payload: &u64::to_be_bytes(version),
                },
            )
            .unwrap();
        let CommitProgress::Install(receipt) = engine.commit_with_storage(&tx).unwrap() else {
            panic!("expected an effect receipt");
        };
        receipt.publish().unwrap()
    };
    publish_catalog(100);

    let cutoff = wal.applied_tail().unwrap().curr_lsn;
    let mut stream = ChangeStream::open(
        wal.clone(),
        ChangeCheckpoint {
            replay_lsn: cutoff,
            delivered_through_lsn: cutoff,
            catalog_version: 100,
        },
    )
    .unwrap();
    let budget = NonZeroUsize::new(32).unwrap();
    let poll_commit = |stream: &mut ChangeStream| {
        let ChangePoll::Ready(commit) = stream.poll(u64::MAX, budget).unwrap() else {
            panic!("expected a commit");
        };
        commit
    };
    let row = engine.begin(Isolation::ReadCommitted, false).unwrap();
    insert(&engine, &row, tablet, &[Mutation::insert(b"row", b"first")]).unwrap();
    let first_version = engine.commit(&row).unwrap();
    let ddl_version = publish_catalog(200);

    let first = poll_commit(&mut stream);
    assert_eq!(first.version, first_version);
    let first_lease = stream.dispatch_commit(first).unwrap();
    let before_ddl = stream.checkpoint_after_batch(first).unwrap();
    let position = before_ddl.position();
    assert_eq!(position.catalog_version, 100);
    assert_eq!(poll_commit(&mut stream), first);

    stream.acknowledge_batch(&before_ddl).unwrap();
    drop((before_ddl, first_lease, stream, engine, wal));

    let wal = Stream::open(directory.path()).unwrap();
    let mut resumed = ChangeStream::open(wal, position).unwrap();
    assert_eq!(resumed.catalog_version().map(NonZeroU64::get), Some(100));
    let ddl = poll_commit(&mut resumed);
    assert_eq!(ddl.version, ddl_version);
    assert_eq!(resumed.catalog_version().map(NonZeroU64::get), Some(200));
    resumed.skip(ddl).unwrap();
    assert_eq!(resumed.poll(u64::MAX, budget), Ok(ChangePoll::CaughtUp));
}

#[test]
fn only_read_committed_refreshes_between_statements() {
    for isolation in [Isolation::ReadCommitted, Isolation::RepeatableRead, Isolation::Serializable] {
        let (_dir, engine) = new_engine();
        let tablet = TabletId(1);
        let update = |value: &[u8]| {
            let tx = engine.begin(Isolation::ReadCommitted, false).unwrap();
            write(&engine, &tx, tablet, &[Mutation::put(b"k", value)]).unwrap();
            engine.commit(&tx).unwrap();
        };
        update(b"initial");
        let reader = engine.begin(isolation, false).unwrap();
        let first = engine.begin_statement(&reader).unwrap();
        let get = |statement| {
            let snapshot = engine.statement_snapshot(statement).unwrap();
            engine
                .reader()
                .read_batch(&snapshot, tablet, &[b"k"])
                .unwrap()
                .pop()
                .unwrap()
                .unwrap()
        };
        assert_eq!(get(&first), b"initial");
        update(b"new");
        assert!(matches!(
            engine.watch_statement_write_blocker(&reader, &first, tablet, &[b"k"]),
            Err(Error::Outcome(TxFailure::StaleWrite))
        ));
        assert_eq!(get(&first), b"initial");
        assert_eq!(
            engine.write_statement_batch(&reader, &first, tablet, &[Mutation::delete(b"k")]),
            Err(Error::Outcome(TxFailure::StaleWrite))
        );
        engine.end_statement(&reader, &first, true).unwrap();
        let next = engine.begin_statement(&reader).unwrap();
        let expected: &[u8] = match isolation {
            Isolation::ReadCommitted => b"new",
            Isolation::RepeatableRead | Isolation::Serializable => b"initial",
        };
        assert_eq!(get(&next), expected);
        engine.end_statement(&reader, &next, false).unwrap();
        engine.abort(&reader).unwrap();
    }
}

#[test]
fn closing_a_lock_cycle_aborts_the_requester_regardless_of_age() {
    for requester_is_older in [false, true] {
        check_lock_cycle(requester_is_older);
    }
}

fn check_lock_cycle(requester_is_older: bool) {
    let (dir, engine) = new_engine();
    let table = TabletId(1);
    let first = engine.begin(Isolation::ReadCommitted, false).unwrap();
    let second = engine.begin(Isolation::ReadCommitted, false).unwrap();
    let (waiter, requester) = if requester_is_older { (second, first) } else { (first, second) };
    write(&engine, &waiter, table, &[Mutation::put(b"a", b"first")]).unwrap();
    write(&engine, &requester, table, &[Mutation::put(b"b", b"second")]).unwrap();
    let a = engine.begin_statement(&waiter).unwrap();
    let b = engine.begin_statement(&requester).unwrap();
    let waiting = engine
        .watch_statement_write_blocker(&waiter, &a, table, &[b"b"])
        .unwrap()
        .unwrap();
    assert!(!waiting.is_ready());
    assert!(matches!(
        engine.watch_statement_write_blocker(&requester, &b, table, &[b"a"]),
        Err(Error::Outcome(TxFailure::Deadlock))
    ));
    assert!(waiting.is_ready());
    assert_eq!(engine.transaction_outcome(&requester), Ok(Outcome::Aborted));
    engine
        .write_statement_batch(&waiter, &a, table, &[Mutation::put(b"b", b"winner")])
        .unwrap();
    engine.end_statement(&waiter, &a, false).unwrap();
    engine.commit(&waiter).unwrap();
    drop((waiting, a, b, waiter, requester, engine));
    let engine = recover(Stream::open(dir.path()).unwrap());
    assert_eq!(
        engine
            .reader()
            .read_batch(&engine.snapshot(None).unwrap(), table, &[b"a", b"b"])
            .unwrap(),
        [Some(b"first".to_vec()), Some(b"winner".to_vec())]
    );
}

#[test]
fn row_reclamation_advances_past_live_keys_to_aborted_versions() {
    let (_dir, engine) = new_engine();
    engine.set_memory_budget(0);
    let tablet = TabletId(41);
    let keys = (0..300_u16).map(u16::to_be_bytes).collect::<Vec<_>>();
    let live = engine.begin(Isolation::ReadCommitted, false).unwrap();
    let batch = keys.iter().map(|key| Mutation::put(key, b"live")).collect::<Vec<_>>();
    write(&engine, &live, tablet, &batch).unwrap();
    engine.commit(&live).unwrap();
    let retained = engine.reader().retained_row_bytes();

    let aborted = engine.begin(Isolation::ReadCommitted, false).unwrap();
    let last = keys.last().unwrap();
    write(&engine, &aborted, tablet, &[
        Mutation::put(last, b"discard"),
        Mutation::put(b"later", b"discard"),
    ]).unwrap();
    engine.abort(&aborted).unwrap();
    let with_aborted = engine.reader().retained_row_bytes();
    assert!(with_aborted > retained);

    // Allow even a single-key sweep to reach the aborted versions.
    for _ in 0..=keys.len() {
        engine.reclaim_outcome_batch().unwrap();
        if engine.reader().retained_row_bytes() == retained {
            break;
        }
    }
    assert_eq!(engine.reader().retained_row_bytes(), retained);
    let snapshot = engine.snapshot(None).unwrap();
    assert_eq!(
        engine.reader().read_batch(&snapshot, tablet, &[&keys[0], last, b"later"]).unwrap(),
        [Some(b"live".to_vec()), Some(b"live".to_vec()), None],
    );
}

#[test]
fn overlapping_freezes_keep_their_writer_cut_and_one_ordered_key_stream() {
    use std::ops::Bound::Unbounded;
    let (_dir, engine) = new_engine();
    engine.set_memory_budget(0);
    let tablet = TabletId(41);
    let writer = engine.begin(Isolation::ReadCommitted, false).unwrap();
    let keys = (0..180_u16).map(u16::to_be_bytes).collect::<Vec<_>>();
    let batch = |start: usize, value: &'static [u8]| {
        keys.iter().skip(start).step_by(2)
            .map(|key| Mutation::put(key, value)).collect::<Vec<_>>()
    };
    write(&engine, &writer, tablet, &batch(0, b"first")).unwrap();
    let point = engine.savepoint(&writer).unwrap();
    let (_, first) = engine.freeze_for_publication(tablet, 0).unwrap();
    write(&engine, &writer, tablet, &batch(1, b"second")).unwrap();
    write(&engine, &writer, tablet, &[Mutation::put(&keys[0], b"replace")]).unwrap();
    let (_, second) = engine.freeze_for_publication(tablet, 0).unwrap();
    let other = engine.begin(Isolation::ReadCommitted, false).unwrap();
    assert_eq!(write(&engine, &other, tablet, &[Mutation::put(&keys[2], b"busy")]),
        Err(Error::Outcome(TxFailure::Conflict)));
    engine.rollback_to(&writer, &point).unwrap();
    write(&engine, &other, tablet, &batch(1, b"third")).unwrap();
    engine.commit(&other).unwrap();
    let before = engine.snapshot(None).unwrap();
    engine.commit(&writer).unwrap();
    let collect = |rows: transaction::FrozenRows| rows.map(|row| {
        let row = row.unwrap();
        (row.key.to_vec(), row.data.payload().to_vec())
    }).collect::<Vec<_>>();
    let old = collect(first);
    assert_eq!(old.len(), 90);
    assert!(old.iter().zip(keys.iter().step_by(2)).all(|((key, val), expected)| key == expected && val == b"first"));
    let both = collect(second);
    assert_eq!(both.len(), 181);
    assert_eq!(both[0].1, b"replace");
    assert_eq!(both[1].1, b"first");
    assert_eq!(both[2].1, b"second");
    assert!(both.windows(2).all(|pair| pair[0].0 <= pair[1].0));
    let scan = |snapshot: transaction::Snapshot, reverse| {
        snapshot.pin_physical(tablet, None).unwrap().scan_changes(transaction::ScanRange {
            lower: Unbounded, upper: Unbounded, reverse, limit: 150,
        }).unwrap()
    };
    assert_eq!(scan(before, false).len(), 90);
    let latest = scan(engine.snapshot(None).unwrap(), true);
    assert_eq!(latest.len(), 150);
    for (i, row) in latest.iter().enumerate() {
        assert_eq!(row.key, keys[179-i]);
        assert_eq!(row.value.as_deref().unwrap(), if i % 2 == 0 { b"third" } else { b"first" });
    }
}

#[test]
fn rejected_first_reservation_does_not_nominate_an_empty_tablet() {
    let (dir, engine) = new_engine();
    let tx = engine.begin(Isolation::ReadCommitted, false).unwrap();
    let statement = engine.begin_statement(&tx).unwrap();
    let tablet = TabletId(23);
    let result = engine.insert_statement_batch(
        &tx,
        &statement,
        tablet,
        &[Mutation::insert(b"existing", b"fail")],
        unversioned_base(&[BaseRow::Present]),
    );
    assert_eq!(result, Err(Error::Outcome(TxFailure::DuplicateKey { row: 0 })));
    engine.end_statement(&tx, &statement, true).unwrap();
    engine.abort(&tx).unwrap();
    assert!(engine.tablets_for_publication().unwrap().is_empty());
    assert_eq!(engine.reader().retained_row_bytes(), 0);

    let retry = engine.begin(Isolation::ReadCommitted, false).unwrap();
    insert(&engine, &retry, tablet, &[Mutation::insert(b"fresh", b"ok")]).unwrap();
    engine.commit(&retry).unwrap();
    assert_eq!(engine.tablets_for_publication().unwrap(), [tablet]);
    drop((tx, retry, engine));

    let recovered = recover(Stream::open(dir.path()).unwrap());
    let snapshot = recovered.snapshot(None).unwrap();
    assert_eq!(
        snapshot.reader().read_batch(&snapshot, tablet, &[b"existing", b"fresh"]).unwrap(),
        [None, Some(b"ok".to_vec())]
    );
}

#[test]
fn batch_reads_keep_duplicates_gaps_and_order_across_sealed_indexes() {
    use std::ops::Bound::{Excluded, Included};

    let (_dir, engine) = new_engine();
    engine.set_memory_budget(0);
    let id = TabletId(24);
    let keys = (0..128_u8).map(|i| [i]).collect::<Vec<_>>();
    let tx = engine.begin(Isolation::ReadCommitted, false).unwrap();
    let rows = keys.iter().map(|k| Mutation::put(k, k)).collect::<Vec<_>>();
    write(&engine, &tx, id, &rows).unwrap();
    engine.commit(&tx).unwrap();
    let mut views = vec![(engine.snapshot(None).unwrap(), keys[5].as_slice())];
    drop(engine.freeze_for_publication(id, 0).unwrap());
    for value in [b"second".as_slice(), b"third", b"fourth"] {
        let tx = engine.begin(Isolation::ReadCommitted, false).unwrap();
        write(&engine, &tx, id, &[Mutation::put(&keys[5], value)]).unwrap();
        engine.commit(&tx).unwrap();
        drop(engine.freeze_for_publication(id, 0).unwrap());
        views.push((engine.snapshot(None).unwrap(), value));
    }
    for (snapshot, visible) in &views {
        let lease = snapshot.pin_physical(id, None).unwrap();
        let expected_value = |key: u8| match key {
            129 => None,
            5 => Some(visible.to_vec()),
            _ => Some(vec![key]),
        };
        let mut inputs = [[0_u8], [1], [5], [5], [6], [73], [74], [127], [129]];
        for _ in 0..2 {
            let keys = inputs.iter().map(|k| &k[..]).collect::<Vec<_>>();
            let expected = inputs.iter().map(|k| expected_value(k[0])).collect::<Vec<_>>();
            assert_eq!(engine.reader().read_batch(snapshot, id, &keys).unwrap(), expected);
            let overlay = lease.read_changes(&keys).unwrap().into_iter()
                .map(|change| change.and_then(|c| c.value)).collect::<Vec<_>>();
            assert_eq!(overlay, expected);
            inputs.reverse();
        }

        // Key 5 is present in all four frozen generations. Each snapshot must
        // emit it exactly once, even at a range boundary or a page limit.
        let scan = |lower, upper, reverse, limit| {
            lease.scan_changes(transaction::ScanRange { lower, upper, reverse, limit })
                .unwrap()
                .into_iter()
                .map(|row| (row.key, row.value))
                .collect::<Vec<_>>()
        };
        let row = |key| (vec![key], expected_value(key));
        for reverse in [false, true] {
            let (first, last) = if reverse { (6, 4) } else { (4, 6) };
            assert_eq!(
                scan(Excluded(&keys[3]), Included(&keys[6]), reverse, 4),
                [row(first), row(5), row(last)]
            );
            assert_eq!(
                scan(Included(&keys[4]), Excluded(&keys[7]), reverse, 2),
                [row(first), row(5)]
            );
            assert_eq!(scan(Included(&keys[5]), Included(&keys[5]), reverse, 2), [row(5)]);
            assert!(scan(Excluded(&keys[5]), Excluded(&keys[6]), reverse, 2).is_empty());
        }
    }
}

#[test]
fn installed_root_can_resume_eviction_while_later_wal_is_pending() {
    let (_dir, wal) = new_wal();
    let engine = recover(wal.clone());
    let tablet = TabletId(31);
    let tx = engine.begin(Isolation::ReadCommitted, false).unwrap();
    write(&engine, &tx, tablet, &[Mutation::put(b"k", b"v")]).unwrap();
    engine.commit(&tx).unwrap();
    let (cut, rows) = engine.freeze_for_publication(tablet, 0).unwrap();
    assert_eq!(rows.count(), 1);
    let position = cut.applied_position();
    let installed = TabletPublication {
        tablet, from_exclusive: 0, through: position.prev_scn, replay_lsn: position.curr_lsn,
    };
    let gap = wal.submit_for_apply(b"hold application", 0).unwrap().wait().unwrap();
    let ahead = TabletPublication { through: gap.position().scn, ..installed };
    assert_eq!(
        engine.evict_installed_tablet_rows(ahead, NonZeroUsize::MAX),
        Err(Error::Wal(wal::Error::ApplyPending)),
    );
    let (removed, more) = engine.evict_installed_tablet_rows(installed, NonZeroUsize::MAX).unwrap();
    assert_eq!((removed, more), (1, false));
    gap.mark_applied().unwrap();
}

#[test]
fn freeze_with_an_apply_gap_keeps_earlier_redo_and_defers_only_uncovered_tablets() {
    use transaction::FrozenRowVersion;
    let (_dir, wal) = new_wal();
    let engine = recover(wal.clone());
    engine.set_memory_budget(0);
    let (ready, crossing, later) = (TabletId(41), TabletId(42), TabletId(43));
    let before = engine.begin(Isolation::ReadCommitted, false).unwrap();
    write(&engine, &before, ready, &[Mutation::put(b"a", b"ready")]).unwrap();
    let first = engine.commit(&before).unwrap();

    let writer = engine.begin(Isolation::ReadCommitted, false).unwrap();
    write(&engine, &writer, crossing, &[Mutation::put(b"b", b"kept")]).unwrap();
    let save = engine.savepoint(&writer).unwrap();
    write(&engine, &writer, crossing, &[Mutation::put(b"c", b"discarded")]).unwrap();
    engine.rollback_to(&writer, &save).unwrap();
    let cut = engine.decision_boundary().unwrap();
    engine.set_memory_budget(256 << 20);
    let private = engine.begin(Isolation::ReadCommitted, false).unwrap();
    write(&engine, &private, ready, &[Mutation::put(b"private", b"buffered")]).unwrap();
    assert_eq!(engine.decision_boundary().unwrap().scn(), cut.scn());
    engine.set_memory_budget(0);
    // Leave one durable receipt outstanding while the next two decisions publish.
    let gap = wal.submit_for_apply(b"hold application", 0).unwrap().wait().unwrap();
    let commit = engine.commit(&writer).unwrap();
    assert!(commit > cut.scn());
    let after = engine.begin(Isolation::ReadCommitted, false).unwrap();
    write(&engine, &after, later, &[Mutation::put(b"d", b"late")]).unwrap();
    let last = engine.commit(&after).unwrap();
    assert_eq!(engine.decision_boundary().unwrap().scn(), cut.scn());

    let mut group = engine.freeze_memtables(&[(ready, 0), (crossing, 0), (later, 0)]).unwrap().into_iter();
    let mut stable = group.next().unwrap().unwrap();
    let mut pending = group.next().unwrap().unwrap();
    assert!(group.next().unwrap().is_none());
    gap.mark_applied().unwrap();
    engine.commit(&private).unwrap();
    assert_eq!(stable.boundary.applied_position().prev_scn, cut.scn());
    assert_eq!(pending.boundary.applied_position().prev_scn, cut.scn());
    assert_eq!(stable.rows.next().unwrap().unwrap().version, FrozenRowVersion::Committed { version: first });
    assert!(stable.rows.next().is_none());
    let row = pending.rows.next().unwrap().unwrap();
    assert_eq!(row.key.as_ref(), b"b");
    assert_eq!(row.data.payload(), b"kept");
    assert_eq!(row.version, FrozenRowVersion::Pending { transaction: writer.id(), sequence: 1 });
    assert!(pending.rows.next().is_none());
    let pin = engine.reader().pin_pending_transaction(writer.id(), 1).unwrap();
    assert_eq!(pin.outcome_at(cut), Outcome::Active);
    assert_eq!(pin.outcome_at(engine.decision_boundary().unwrap()), Outcome::Committed { version: commit });
    let (_, mut rows) = engine.freeze_for_publication(later, 0).unwrap();
    assert_eq!(rows.next().unwrap().unwrap().version, FrozenRowVersion::Committed { version: last });
}

#[test]
fn buffered_rows_share_the_effect_commit_application_boundary() {
    let (_dir, wal) = new_wal();
    let engine = Arc::new(recover(wal.clone()));
    let tx = engine.begin(Isolation::ReadCommitted, false).unwrap();
    let tablet = TabletId(70);
    write(&engine, &tx, tablet, &[Mutation::put(b"key", b"value")]).unwrap();
    engine.stage_storage_effect(&tx, StorageEffect {
        kind: EffectKind::DdlSignal,
        payload: &1u64.to_be_bytes(),
    }).unwrap();
    let before = wal.applied_tail().unwrap();
    let CommitProgress::Install(receipt) = engine.commit_with_storage(&tx).unwrap() else {
        panic!("expected an installation receipt");
    };
    assert_eq!(wal.applied_boundary().unwrap(), before);
    assert_eq!(engine.transaction_outcome(&tx), Ok(Outcome::Active));
    let version = receipt.publish().unwrap();
    assert_eq!(wal.applied_tail().unwrap().prev_scn, version);
    let view = engine.snapshot(None).unwrap();
    assert_eq!(view.reader().read_batch(&view, tablet, &[b"key"]).unwrap(), [Some(b"value".to_vec())]);
}

#[test]
fn large_effect_commit_can_still_follow_buffered_rows() {
    let (_dir, engine) = new_engine();
    let engine = Arc::new(engine);
    let tx = engine.begin(Isolation::ReadCommitted, false).unwrap();
    write(&engine, &tx, TabletId(70), &[Mutation::put(b"k", b"v")]).unwrap();
    let payload = vec![1u8; wal::MAX_APPEND_BATCH_BYTES];
    engine.stage_storage_effect(&tx, StorageEffect {
        kind: EffectKind::External(transaction::ExternalEffectId::new(8).unwrap()),
        payload: &payload,
    }).unwrap();
    let CommitProgress::Install(receipt) = engine.commit_with_storage(&tx).unwrap() else {
        panic!("expected an installation receipt");
    };
    assert_eq!(receipt.effects()[0].payload.as_ref(), payload);
    receipt.publish().unwrap();
    let snapshot = engine.snapshot(None).unwrap();
    assert_eq!(
        snapshot.reader().read_batch(&snapshot, TabletId(70), &[b"k"]).unwrap(),
        [Some(b"v".to_vec())]
    );
}

#[test]
fn serial_redo_spills_do_not_wait_for_wal_but_commit_does() {
    use std::sync::{mpsc, Mutex};
    let (_dir, wal) = new_wal();
    let engine = Arc::new(recover(wal.clone()));
    let tx = engine.begin(Isolation::ReadCommitted, false).unwrap();
    let blocker = engine.begin(Isolation::ReadCommitted, false).unwrap();
    let tablet = TabletId(80);
    write(&engine, &blocker, tablet, &[Mutation::put(b"x", b"seed")]).unwrap();
    let (entered, ready) = mpsc::channel();
    let (release, stop) = mpsc::channel();
    let gate = Mutex::new(Some(stop));
    // A durable append can wake its waiter before the flush callback runs.
    // Ignore late notifications for records preceding the blocker commit.
    let prior = wal.applied_tail().unwrap().prev_scn;
    wal.set_flush_callback(move |_, scn| {
        if scn <= prior { return; }
        if let Some(stop) = gate.lock().unwrap().take() {
            entered.send(scn).unwrap();
            let _ = stop.recv_timeout(Duration::from_secs(10));
        }
    }).unwrap();
    let committed = engine.commit(&blocker).unwrap();
    assert_eq!(ready.recv_timeout(Duration::from_secs(5)).unwrap(), committed);
    let before = wal.applied_tail().unwrap();
    thread::scope(|scope| {
        let (sent, progress) = mpsc::channel();
        let writer = Arc::clone(&engine);
        let worker = scope.spawn(move || {
            let data = vec![42; 40_000];
            for key in [b"a", b"b", b"c"] {
                write(&writer, &tx, tablet, &[Mutation::put(key, &data)]).unwrap();
            }
            write(&writer, &tx, tablet, &[Mutation::put(b"d", &vec![7; 96_000])]).unwrap();
            write(&writer, &tx, tablet, &[Mutation::put(b"e", b"tail")]).unwrap();
            sent.send(()).unwrap();
            writer.commit(&tx).unwrap()
        });
        let staged = progress.recv_timeout(Duration::from_secs(3));
        assert_eq!(wal.applied_boundary().unwrap(), before);
        assert!(wal.apply_progress().unwrap().has_pending);
        assert!(matches!(engine.checkpoint(), Err(Error::Wal(wal::Error::ApplyPending))));
        assert!(!worker.is_finished());
        release.send(()).unwrap();
        staged.expect("WAL writer was blocked, statements must still finish");
        let version = worker.join().unwrap();
        assert_eq!(wal.applied_tail().unwrap().prev_scn, version);
    });
}

#[test]
fn spill_checkpoint_replays_private_tail_and_savepoint_undo() {
    let (dir, wal) = new_wal();
    let engine = recover(wal.clone());
    let tx = engine.begin(Isolation::ReadCommitted, false).unwrap();
    let tablet = TabletId(81);
    let data = vec![3; 40_000];
    write(&engine, &tx, tablet, &[Mutation::put(b"a", &data)]).unwrap();
    write(&engine, &tx, tablet, &[Mutation::put(b"b", &data)]).unwrap();
    let deadline = Instant::now() + Duration::from_secs(5);
    while wal.apply_progress().unwrap().has_pending {
        assert!(Instant::now() < deadline, "idle writer pinned WAL application");
        thread::yield_now();
    }
    let checkpoint = engine.checkpoint().unwrap();
    let keep = engine.savepoint(&tx).unwrap();
    for key in [b"c", b"d", b"e"] {
        write(&engine, &tx, tablet, &[Mutation::put(key, &data)]).unwrap();
    }
    engine.rollback_to(&tx, &keep).unwrap();
    write(&engine, &tx, tablet, &[Mutation::put(b"f", &vec![9; 80_000])]).unwrap();
    write(&engine, &tx, tablet, &[Mutation::put(b"g", b"tail")]).unwrap();
    let (send, recv) = std::sync::mpsc::channel();
    let handle = engine.submit_row_commit(&tx).unwrap().unwrap();
    thread::spawn(move || send.send(handle.wait()).unwrap());
    assert!(matches!(recv.recv_timeout(Duration::from_secs(5)), Ok(Ok(Outcome::Committed { .. }))));
    drop((tx, engine, wal));

    let engine = recover_from(Stream::open(dir.path()).unwrap(), Some(checkpoint.bytes()));
    let view = engine.snapshot(None).unwrap();
    let keys: &[&[u8]] = &[b"a", b"b", b"c", b"d", b"e", b"f", b"g"];
    let rows = view.reader().read_batch(&view, tablet, keys).unwrap();
    assert_eq!(rows[0].as_ref(), Some(&data));
    assert_eq!(rows[1].as_ref(), Some(&data));
    assert_eq!(&rows[2..5], &[None, None, None]);
    assert_eq!(rows[5], Some(vec![9; 80_000]));
    assert_eq!(rows[6], Some(b"tail".to_vec()));
}

#[test]
fn successive_spills_reuse_the_same_buffer_budget() {
    let (_dir, wal) = new_wal();
    let engine = recover(wal.clone());
    engine.set_memory_budget(256 * 64 * 1024); // One 64 KiB redo buffer.
    let tx = engine.begin(Isolation::ReadCommitted, false).unwrap();
    let data = vec![42; 40_000];
    let append = |key: &[u8]| {
        write(&engine, &tx, TabletId(83), &[Mutation::put(key, &data)]).unwrap();
        let deadline = Instant::now() + Duration::from_secs(5);
        while wal.apply_progress().unwrap().has_pending {
            assert!(Instant::now() < deadline, "WAL application stalled");
            thread::yield_now();
        }
        wal.applied_tail().unwrap().curr_lsn
    };
    let start = wal.applied_tail().unwrap().curr_lsn;
    assert_eq!(append(b"a"), start);
    let first = append(b"b");
    assert!(first > start);
    assert!(append(b"c") > first, "the second record should spill on the third write");
    engine.commit(&tx).unwrap();
}

#[test]
fn failed_spill_admission_preserves_the_private_tail_for_retry() {
    let (dir, wal) = new_wal();
    let engine = recover(wal.clone());
    let tx = engine.begin(Isolation::ReadCommitted, false).unwrap();
    let tablet = TabletId(82);
    let data = vec![3; 40_000];
    write(&engine, &tx, tablet, &[Mutation::put(b"a", &data)]).unwrap();
    wal.set_local_append_enabled(false).unwrap();
    assert_eq!(write(&engine, &tx, tablet, &[Mutation::put(b"b", &data)]),
        Err(Error::Wal(wal::Error::LocalAppendDisabled)));
    wal.set_local_append_enabled(true).unwrap();
    write(&engine, &tx, tablet, &[Mutation::put(b"b", &data)]).unwrap();
    engine.commit(&tx).unwrap();
    drop((tx, engine, wal));

    let engine = recover(Stream::open(dir.path()).unwrap());
    let view = engine.snapshot(None).unwrap();
    let rows = view.reader().read_batch(&view, tablet, &[b"a", b"b"]).unwrap();
    assert_eq!(rows[0].as_ref(), Some(&data));
    assert_eq!(rows[1].as_ref(), Some(&data));
}

#[test]
fn metadata_redo_waits_for_a_normal_commit_on_both_change_cursors() {
    let (_dir, wal) = new_wal();
    let engine = Arc::new(recover(wal.clone()));
    let tx = engine.begin(Isolation::ReadCommitted, false).unwrap();
    let start = wal.applied_tail().unwrap().curr_lsn;
    let stage = |version: u64| engine.stage_storage_effect(&tx, StorageEffect {
        kind: EffectKind::DdlSignal, payload: &version.to_be_bytes(),
    }).unwrap();
    stage(15);
    let point = engine.savepoint(&tx).unwrap();
    stage(42);
    engine.rollback_to(&tx, &point).unwrap();
    let CommitProgress::Install(commit) = engine.commit_with_storage(&tx).unwrap() else {
        panic!("metadata must be installed before publication");
    };
    let version = commit.publish().unwrap();
    let mut catalog = ChangeStream::open_catalog(wal.clone(), start).unwrap();
    let budget = NonZeroUsize::new(64).unwrap();
    assert_eq!(catalog.poll(version - 1, budget), Ok(ChangePoll::CaughtUp));
    assert_eq!(catalog.catalog_version(), None);
    let cp = catalog.checkpoint().unwrap();
    assert!(cp.replay_lsn < cp.delivered_through_lsn);
    catalog.confirm_checkpoint(cp).unwrap();
    let mut resumed = ChangeStream::open_catalog(wal.clone(), cp.replay_lsn).unwrap();
    for reader in [&mut catalog, &mut resumed] {
        let ChangePoll::Ready(change) = reader.poll(version, budget).unwrap() else { panic!() };
        assert_eq!(change.version, version);
        assert_eq!(reader.schema_version().unwrap().get(), 15);
        reader.acknowledge_catalog(change).unwrap();
        assert_eq!(reader.poll(version, budget), Ok(ChangePoll::CaughtUp));
    }
    let mut all = ChangeStream::open(wal, cp).unwrap();
    assert!(matches!(all.poll(version, budget), Ok(ChangePoll::Ready(_))));
    assert_eq!(all.catalog_version().unwrap().get(), 15);
}

#[test]
fn a_durable_metadata_prefix_cannot_publish_without_the_decision_or_installer() {
    let (_dir, wal) = new_wal();
    let engine = Arc::new(recover(wal.clone()));
    let id = TabletId(73);
    let tx = engine.begin(Isolation::ReadCommitted, false).unwrap();
    let key = transaction::MetadataKey::Tablet(id).encode();
    assert_eq!(
        write(&engine, &tx, storage_row::METADATA_TABLET, &[Mutation::put(&key, &[1])]),
        Err(Error::InvalidBatch)
    );
    engine.stage_tablet_creation(&tx, &[id]).unwrap();
    write(&engine, &tx, id, &[Mutation::put(b"k", b"data")]).unwrap();
    let CommitProgress::Install(receipt) = engine.commit_with_storage(&tx).unwrap() else {
        panic!("expected a durable receipt");
    };
    let decision = receipt.lsn();
    let version = receipt.publish().unwrap();
    drop((tx, engine));

    // Copy the intact WAL prefix to another instance, stopping exactly
    // between the last metadata row and the transaction decision.
    let (_other, prefix) = new_wal();
    let mut recovery = Recovery::open(wal.clone(), None).unwrap();
    recovery.validate_physical_coverage(&[]).unwrap();
    let log = RecoveryLog::open(&wal).unwrap();
    let end = log.replay_from(0, |entry| {
        if entry.lsn < decision {
            prefix.submit_for_apply(entry.payload, 0)?.wait()?.mark_applied()?;
            recovery.apply_record(entry.lsn, entry.scn, entry.payload).unwrap();
        } else {
            assert_eq!(entry.lsn, decision);
            assert_eq!(entry.scn, version);
            assert!(recovery.live_tablets().is_empty());
            let result = recovery.apply_record_with_effects(entry.lsn, entry.scn, entry.payload, |_| Err(()));
            assert!(matches!(result, Err(transaction::EffectCommitError::Install(()))));
            assert!(recovery.live_tablets().is_empty());
            recovery.apply_record_with_effects(entry.lsn, entry.scn, entry.payload, |pending| {
                assert_eq!(pending.effects[0].created_tablets().unwrap().collect::<Vec<_>>(), [id]);
                Ok::<_, ()>(())
            }).unwrap();
        }
        Ok::<_, wal::Error>(())
    }).unwrap();
    recovery.seal(end).unwrap();
    assert_eq!(recovery.live_tablets(), [id]);
    for (db, published) in [(recover(prefix), false), (recovery.promote().unwrap(), true)] {
        let view = db.snapshot(None).unwrap();
        let data = view.reader().read_batch(&view, id, &[b"k"]).unwrap();
        let meta = view.reader().read_batch(&view, storage_row::METADATA_TABLET, &[&key]).unwrap();
        assert_eq!(data, [published.then(|| b"data".to_vec())]);
        assert_eq!(meta, [published.then(|| vec![1])]);
    }
}

#[test]
fn interleaved_spills_preserve_each_writers_prefix_across_checkpoint_and_replay() {
    let (dir, wal) = new_wal();
    let engine = recover(wal.clone());
    let tablet = TabletId(83);
    let begin = || engine.begin(Isolation::ReadCommitted, false).unwrap();
    let writers = [begin(), begin(), begin()];
    let keys: Vec<_> = (0..16_u8).flat_map(|row| (0..3).map(move |id| [id, row])).collect();
    for &[id, row] in &keys {
        let value = vec![id * 16 + row; 40_000];
        write(&engine, &writers[id as usize], tablet, &[Mutation::put(&[id, row], &value)]).unwrap();
    }
    let deadline = Instant::now() + Duration::from_secs(5);
    while wal.apply_progress().unwrap().has_pending {
        assert!(Instant::now() < deadline, "redo did not reach the checkpoint boundary");
        thread::yield_now();
    }
    let checkpoint = engine.checkpoint().unwrap();
    engine.commit(&writers[2]).unwrap();
    engine.abort(&writers[1]).unwrap();
    engine.commit(&writers[0]).unwrap();
    drop((writers, engine, wal));

    let engine = recover_from(Stream::open(dir.path()).unwrap(), Some(checkpoint.bytes()));
    let view = engine.snapshot(None).unwrap();
    let probes = keys.iter().map(|k| k.as_slice()).collect::<Vec<_>>();
    let rows = view.reader().read_batch(&view, tablet, &probes).unwrap();
    assert_eq!(rows.len(), keys.len());
    for (value, [id, row]) in rows.into_iter().zip(keys) {
        if id == 1 {
            assert!(value.is_none());
        } else {
            let value = value.unwrap();
            assert_eq!(value.len(), 40_000);
            assert!(value.iter().all(|&v| v == id * 16 + row));
        }
    }
}

#[test]
fn write_pressure_requires_two_frozen_generations_and_allows_retry_after_relief() {
    let (_dir, engine) = new_engine();
    let tablet = TabletId(84);
    let tx = engine.begin(Isolation::ReadCommitted, false).unwrap();
    engine.set_memory_budget(0);
    engine.set_resident_pressure(NonZeroUsize::MIN);
    let put = |key: &[u8]| write(&engine, &tx, tablet, &[Mutation::put(key, key)]);
    put(b"a").unwrap();
    let first = engine.freeze_for_publication(tablet, 0).unwrap();
    put(b"b").unwrap();
    let second = engine.freeze_for_publication(tablet, 0).unwrap();
    assert_eq!(put(b"c"), Err(Error::Exhausted));
    engine.set_resident_pressure(NonZeroUsize::MAX);
    put(b"c").unwrap();
    drop((first, second));
    engine.commit(&tx).unwrap();
    let view = engine.snapshot(None).unwrap();
    let keys: &[&[u8]] = &[b"a", b"b", b"c"];
    let rows = view.reader().read_batch(&view, tablet, keys).unwrap();
    assert_eq!(rows, keys.iter().map(|key| Some(key.to_vec())).collect::<Vec<_>>());
}

#[test]
fn insert_rechecks_physical_coverage_across_eviction_and_checkpoint() {
    let (_dir, wal) = new_wal();
    let pages = Arc::new(std::sync::Mutex::new(std::collections::BTreeMap::<Vec<u8>, Vec<u8>>::new()));
    let source = pages.clone();
    let tablet = TabletId(20);
    let mut recovery = Recovery::open_paged(
        wal.clone(), None,
        Arc::new(move |key| source.lock().unwrap().get(key).cloned().ok_or(Error::InvalidCheckpoint)),
        tablet,
    ).unwrap();
    recovery.validate_physical_coverage(&[]).unwrap();
    recovery.seal(wal.applied_tail().unwrap().curr_lsn).unwrap();
    let engine = Arc::new(recovery.promote().unwrap());

    let first = engine.begin(Isolation::ReadCommitted, false).unwrap();
    let seed = TabletId(22);
    engine.stage_tablet_creation(&first, &[seed]).unwrap();
    write(&engine, &first, seed, &[Mutation::put(b"seed", b"value")]).unwrap();
    write(&engine, &first, tablet, &[Mutation::put(b"existing", b"value")]).unwrap();
    let CommitProgress::Install(receipt) = engine.commit_with_storage(&first).unwrap() else {
        panic!("expected a durable receipt");
    };
    receipt.publish().unwrap();
    let position = wal.applied_tail().unwrap();
    let root = TabletPublication {
        tablet,
        from_exclusive: 0,
        through: position.prev_scn,
        replay_lsn: position.curr_lsn,
    };

    let checkpoint = |roots: &[(TabletId, TabletPublication)]| {
        let publications = roots.iter().copied().collect();
        let records = engine.checkpoint_records_with_publications(None, &publications).unwrap();
        pages.lock().unwrap().extend(records.entries().map(|(key, value)| (key.to_vec(), value.to_vec())));
        engine.acknowledge_checkpoint_records(&records).unwrap();
    };
    // Start with a populated checkpoint that has no requirement for this tablet.
    let initial = TabletPublication { tablet: seed, ..root };
    assert_eq!(engine.evict_installed_tablet_rows(initial, NonZeroUsize::MAX), Ok((1, false)));
    checkpoint(&[(seed, initial)]);

    let writer = engine.begin(Isolation::ReadCommitted, false).unwrap();
    insert(&engine, &writer, tablet, &[Mutation::insert(b"before", b"1")]).unwrap();
    assert_eq!(engine.evict_installed_tablet_rows(root, NonZeroUsize::MAX), Ok((1, false)));
    let stale_probe = || insert(&engine, &writer, tablet, &[Mutation::insert(b"existing", b"new")]);
    assert_eq!(stale_probe(), Err(Error::PhysicalMergeRequired));

    // Publishing replaces the live requirement with the same proof in a
    // selected page. The writer must still reject a probe without a root.
    checkpoint(&[(seed, initial), (tablet, root)]);
    assert_eq!(stale_probe(), Err(Error::PhysicalMergeRequired));

    // A private tablet needs no physical proof. Its absence must not carry
    // over to a later insert into the original tablet in the same generation.
    let other = TabletId(21);
    engine.stage_tablet_creation(&writer, &[other]).unwrap();
    insert(&engine, &writer, other, &[Mutation::insert(b"private", b"2")]).unwrap();
    assert_eq!(stale_probe(), Err(Error::PhysicalMergeRequired));
    engine.abort(&writer).unwrap();
}

#[test]
fn an_insert_racing_eviction_cannot_miss_a_late_commit() {
    let (_dir, wal) = new_wal();
    let engine = recover(wal.clone());
    let tablet = TabletId(71);
    let root = || {
        let position = wal.applied_tail().unwrap();
        TabletPublication { tablet, from_exclusive: 0, through: position.prev_scn, replay_lsn: position.curr_lsn }
    };
    let begin = || engine.begin(Isolation::ReadCommitted, false).unwrap();
    let first = begin();
    write(&engine, &first, tablet, &[Mutation::put(b"first", b"v")]).unwrap();
    engine.commit(&first).unwrap();
    let old = root();
    let owner = begin();
    write(&engine, &owner, tablet, &[Mutation::put(b"duplicate", b"v")]).unwrap();
    drop(engine.freeze_for_publication(tablet, 0).unwrap());
    let evict = |proof| engine.evict_installed_tablet_rows(proof, NonZeroUsize::MAX).unwrap();
    assert_eq!(evict(old).0, 1);
    assert_eq!(engine.reader().frozen_count(tablet), 1);
    engine.commit(&owner).unwrap();
    assert_eq!(evict(old).0, 0);

    // The old physical probe predates the commit. Admission must either
    // preserve the resident duplicate or require a fresh physical probe.
    let installed = root();
    let tx = begin();
    let probe = || {
        let stmt = engine.begin_statement(&tx).unwrap();
        let result = engine.insert_statement_batch(
            &tx, &stmt, tablet, &[Mutation::insert(b"duplicate", b"new")],
            InsertBase {
                publication: Some(old), physical_after: 0, physical_through: old.through,
                upper_version: old.through, rows: &[BaseRow::Absent],
            },
        );
        engine.end_statement(&tx, &stmt, true).unwrap();
        result
    };
    let duplicate = Err(Error::Outcome(TxFailure::DuplicateKey { row: 0 }));
    assert_eq!(probe(), duplicate);
    let gate = std::sync::Barrier::new(2);
    thread::scope(|scope| {
        let worker = scope.spawn(|| {
            gate.wait();
            evict(installed)
        });
        gate.wait();
        let result = probe();
        assert!(result == duplicate || result == Err(Error::PhysicalMergeRequired), "{result:?}");
        assert_eq!(worker.join().unwrap(), (1, false));
    });
    assert_eq!(probe(), Err(Error::PhysicalMergeRequired));
    engine.abort(&tx).unwrap();
    assert_eq!(engine.reader().retained_row_bytes(), 0);
}

#[test]
fn old_writes_and_locks_do_not_pin_later_generations() {
    let (_dir, wal) = new_wal();
    let engine = recover(wal.clone());
    let tablet = TabletId(72);
    let begin = || engine.begin(Isolation::ReadCommitted, false).unwrap();
    let writer = begin();
    let locker = begin();
    write(&engine, &writer, tablet, &[Mutation::put(b"pending", b"v")]).unwrap();
    lock_row(&engine, &locker, tablet, b"locked", RowLockMode::Update).unwrap();
    drop(engine.freeze_for_publication(tablet, 0).unwrap());

    // The next generation has no pending owner. A one-version incremental
    // budget must still allow the entire covered generation to retire.
    let other = begin();
    write(&engine, &other, tablet, &[Mutation::put(b"a", b"1"), Mutation::put(b"b", b"2")]).unwrap();
    engine.commit(&other).unwrap();
    drop(engine.freeze_for_publication(tablet, 0).unwrap());
    let position = wal.applied_tail().unwrap();
    let root = TabletPublication {
        tablet, from_exclusive: 0, through: position.prev_scn, replay_lsn: position.curr_lsn,
    };
    assert_eq!(engine.evict_installed_tablet_rows(root, NonZeroUsize::MIN).unwrap().0, 2);
    assert_eq!(engine.reader().frozen_count(tablet), 1);
    let waiter = begin();
    for key in [b"pending".as_slice(), b"locked"] {
        assert_eq!(lock_row(&engine, &waiter, tablet, key, RowLockMode::Update),
            Err(Error::Outcome(TxFailure::Conflict)));
    }
    engine.abort(&waiter).unwrap();
    engine.abort(&locker).unwrap();
    engine.abort(&writer).unwrap();
}

#[test]
fn incremental_eviction_preserves_writes_on_both_sides_of_the_cursor() {
    let (_dir, wal) = new_wal();
    let engine = recover(wal.clone());
    let tablet = TabletId(71);
    let commit = |keys: &[[u8; 2]]| {
        let tx = engine.begin(Isolation::ReadCommitted, false).unwrap();
        let rows: Vec<_> = keys.iter().map(|key| Mutation::put(key, b"v")).collect();
        write(&engine, &tx, tablet, &rows).unwrap();
        engine.commit(&tx).unwrap();
        let position = wal.applied_tail().unwrap();
        TabletPublication {
            tablet, from_exclusive: 0, through: position.prev_scn, replay_lsn: position.curr_lsn,
        }
    };
    let keys: Vec<_> = (1..=4097u16).map(u16::to_be_bytes).collect();
    let installed = commit(&keys);
    {
        let snapshot = engine.snapshot(None).unwrap();
        let lease = snapshot.pin_physical(tablet, None).unwrap();
        assert_eq!(lease.estimate_resident_rows(8), Ok(Some(keys.len())));
        assert_eq!(lease.estimate_resident_rows(keys.len()), Ok(Some(keys.len())));
    }
    let step = || engine.evict_installed_tablet_rows(installed, NonZeroUsize::MIN).unwrap();
    assert_eq!(step(), (1, true));
    let later = [[0, 0], [255, 255]];
    let latest = commit(&later);
    // A storage export can start between two batches. Its pinned slots must
    // survive even when earlier batches already published the whole interval.
    let export = engine.freeze_committed_tablet(tablet, installed.through).unwrap();
    assert_eq!(step(), (0, false));
    let (_, rows) = export.into_rows();
    assert_eq!(rows.collect::<Result<Vec<_>, _>>().unwrap().len(), later.len());
    let mut removed = 1;
    for i in 0..=keys.len() + later.len() {
        let (count, more) = step();
        removed += count;
        if !more {
            break;
        }
        assert!(i < keys.len() + later.len());
    }
    assert_eq!(removed, keys.len());
    {
        let snapshot = engine.snapshot(None).unwrap();
        let lease = snapshot.pin_physical(tablet, Some(installed)).unwrap();
        let changes = lease.scan_key_changes(transaction::ScanRange {
            lower: std::ops::Bound::Unbounded,
            upper: std::ops::Bound::Unbounded,
            reverse: false,
            limit: 10,
        }).unwrap();
        assert_eq!(changes, later.map(|key| (key.to_vec(), true)));
    }
    assert_eq!(engine.evict_installed_tablet_rows(latest, NonZeroUsize::MAX), Ok((2, false)));
    assert_eq!(engine.reader().retained_row_bytes(), 0);
}

#[test]
fn point_batches_follow_visible_history_across_frozen_generations() {
    let (_dir, engine) = new_engine();
    let tablet = TabletId(53);
    let encode = |fields: &[(u32, &[u8])]| {
        let mut row = storage_row::Encoder::with_capacity(64);
        for &(id, value) in fields {
            row.push(id, Some(value)).unwrap();
        }
        row.finish()
    };
    let base = encode(&[(1, b"keep"), (2, b"old")]);
    let patch = encode(&[(2, b"new")]);
    let expected = encode(&[(1, b"keep"), (2, b"new")]);
    let commit = |rows: &[Mutation<'_>]| {
        let tx = engine.begin(Isolation::ReadCommitted, false).unwrap();
        write(&engine, &tx, tablet, rows).unwrap();
        engine.commit(&tx).unwrap();
    };
    commit(&[
        Mutation::put(b"a", b"before"),
        Mutation::put(b"c", &base),
        Mutation::put(b"d", b"removed"),
    ]);
    let old = engine.snapshot(None).unwrap();
    assert!(engine.freeze_memtables(&[(tablet, 0)]).unwrap()[0].is_some());
    commit(&[Mutation::put(b"b", b"middle")]);
    assert!(engine.freeze_memtables(&[(tablet, 0)]).unwrap()[0].is_some());
    commit(&[
        Mutation::put(b"a", b"after"),
        Mutation::patch_columns(b"c", &patch, &base),
        Mutation::delete(b"d"),
    ]);
    let current = engine.snapshot(None).unwrap();
    let keys: [&[u8]; 8] = [b"a", b"a", b"b", b"c", b"c", b"d", b"e", b"f"];
    let prior = Some(b"before".to_vec());
    let now = Some(b"after".to_vec());
    let reader = engine.reader();
    for snapshot in [&old, &current] {
        let batch = reader.read_batch(snapshot, tablet, &keys).unwrap();
        for (key, expected) in keys.iter().zip(batch) {
            assert_eq!(reader.read_batch(snapshot, tablet, &[*key]).unwrap(), [expected]);
        }
    }
    assert_eq!(
        reader.read_batch(&old, tablet, &keys).unwrap(),
        [prior.clone(), prior, None, Some(base.clone()), Some(base), Some(b"removed".to_vec()), None, None]
    );
    assert_eq!(
        reader.read_batch(&current, tablet, &keys).unwrap(),
        [now.clone(), now, Some(b"middle".to_vec()), Some(expected.clone()), Some(expected.clone()), None, None, None]
    );
    assert_eq!(
        reader.read_batch(&current, tablet, &[b"d", b"c", b"b"]).unwrap(),
        [None, Some(expected), Some(b"middle".to_vec())]
    );
}

#[test]
fn abort_passes_held_ddl_but_a_later_commit_waits() {
    use std::sync::mpsc;
    let (_dir, wal) = new_wal();
    let engine = Arc::new(recover(wal.clone()));
    let begin = || engine.begin(Isolation::ReadCommitted, false).unwrap();
    let ddl = begin();
    engine.stage_tablet_creation(&ddl, &[TabletId(73)]).unwrap();
    let CommitProgress::Install(hold) = engine.commit_with_storage(&ddl).unwrap() else {
        panic!()
    };
    let pinned = wal.applied_boundary().unwrap();
    assert!(pinned.prev_scn < hold.version());
    let tablet = TabletId(80);
    let tx = begin();
    let data = vec![7u8; 40000];
    for key in [b"a", b"b", b"c"] {
        write(&engine, &tx, tablet, &[Mutation::put(key, &data)]).unwrap();
    }
    let (done, wait) = mpsc::channel();
    let worker = engine.clone();
    let t = thread::spawn(move || done.send(worker.abort(&tx)).unwrap());
    wait.recv_timeout(Duration::from_secs(3))
        .expect("abort stalled behind DDL")
        .unwrap();
    t.join().unwrap();
    assert_eq!(wal.applied_boundary().unwrap(), pinned);
    let next = begin();
    write(&engine, &next, tablet, &[Mutation::put(b"a", b"later")]).unwrap();
    let before = wal.recovery_bounds().unwrap().durable_end_lsn;
    let (flush, flushed) = mpsc::channel();
    wal.set_flush_callback(move |end, scn| {
        if end > before {
            let _ = flush.send(scn);
        }
    })
    .unwrap();
    let (done, wait) = mpsc::channel();
    let handle = engine.submit_row_commit(&next).unwrap().unwrap();
    thread::spawn(move || done.send(handle.wait()).unwrap());
    let scn = flushed.recv_timeout(Duration::from_secs(3)).unwrap();
    assert!(scn > hold.version());
    assert_eq!(wal.applied_boundary().unwrap(), pinned);
    assert!(matches!(wait.try_recv(), Err(mpsc::TryRecvError::Empty)));
    let read = || {
        let view = engine.snapshot(None).unwrap();
        view.reader()
            .read_batch(&view, tablet, &[b"a", b"b", b"c"])
            .unwrap()
    };
    assert_eq!(read(), [None, None, None]);
    hold.publish().unwrap();
    assert_eq!(
        wait.recv_timeout(Duration::from_secs(3)).unwrap().unwrap(),
        Outcome::Committed { version: scn }
    );
    assert_eq!(wal.applied_tail().unwrap().prev_scn, scn);
    assert_eq!(read(), [Some(b"later".to_vec()), None, None]);
}

#[test]
fn active_writer_and_object_ids_survive_admission_rotation_and_replay() {
    let (dir, wal) = new_wal();
    let engine = recover(wal.clone());
    let tablet = TabletId(75);
    let writer = engine.begin(Isolation::ReadCommitted, false).unwrap();
    write(&engine, &writer, tablet, &[Mutation::put(b"k", b"saved")]).unwrap();
    let checkpoint = engine.checkpoint().unwrap();
    // Consume the shared ID space without opening additional transactions.
    let mut last = writer.id().0;
    for _ in 0..3000 {
        let id = engine.allocate_object_id().unwrap().get();
        assert!(id > last);
        last = id;
    }
    engine.close_admission().unwrap();
    assert!(!engine.transactions_drained().unwrap());
    engine.commit(&writer).unwrap();
    assert!(engine.transactions_drained().unwrap());
    drop((writer, engine, wal));

    let engine = recover_from(Stream::open(dir.path()).unwrap(), Some(checkpoint.bytes()));
    assert!(engine.allocate_object_id().unwrap().get() > last);
    let view = engine.snapshot(None).unwrap();
    assert_eq!(view.reader().read_batch(&view, tablet, &[b"k"]).unwrap(), [Some(b"saved".to_vec())]);
}

#[test]
fn snapshots_never_split_a_commit_across_tablets_or_replay() {
    let (dir, wal) = new_wal();
    let engine = recover(wal.clone());
    let [a, b] = [TabletId(71), TabletId(72)];
    let write_pair = |value: u8| {
        let tx = engine.begin(Isolation::ReadCommitted, false).unwrap();
        for tablet in [a, b] {
            write(&engine, &tx, tablet, &[Mutation::put(b"k", &[value])]).unwrap();
        }
        tx
    };
    let read = |view: &transaction::Snapshot, tablet| {
        view.reader().read_batch(view, tablet, &[b"k"]).unwrap().pop().unwrap().unwrap()
    };
    engine.commit(&write_pair(0)).unwrap();
    let checkpoint = engine.checkpoint().unwrap();
    let oldest = engine.snapshot(None).unwrap();
    for value in 1..=32 {
        let tx = write_pair(value);
        let receipt = engine.submit_row_commit(&tx).unwrap().unwrap();
        // This snapshot may precede or follow publication. Its two reads
        // straddle completion and must agree in either case.
        let view = engine.snapshot(None).unwrap();
        let first = read(&view, a);
        assert!(matches!(receipt.wait().unwrap(), Outcome::Committed { .. }));
        assert!(first == [value - 1] || first == [value]);
        assert_eq!(read(&view, b), first);
        let latest = engine.snapshot(None).unwrap();
        assert_eq!(read(&latest, a), [value]);
        assert_eq!(read(&latest, b), [value]);
    }
    engine.abort(&write_pair(33)).unwrap();
    assert_eq!(read(&oldest, a), [0]);
    assert_eq!(read(&oldest, b), [0]);
    drop((oldest, engine, wal));

    let engine = recover_from(Stream::open(dir.path()).unwrap(), Some(checkpoint.bytes()));
    let view = engine.snapshot(None).unwrap();
    assert_eq!(read(&view, a), [32]);
    assert_eq!(read(&view, b), [32]);
}

#[test]
fn concurrent_spills_publish_only_committed_rows() {
    let (_dir, wal) = new_wal();
    let engine = Arc::new(recover(wal.clone()));
    let tablet = TabletId(80);
    thread::scope(|scope| {
        for i in 0..16u8 {
            let engine = engine.clone();
            scope.spawn(move || {
                let value = vec![i; 40_000];
                for j in 0..18u8 {
                    let tx = engine.begin(Isolation::ReadCommitted, false).unwrap();
                    for n in 0..4 {
                        write(&engine, &tx, tablet, &[Mutation::put(&[i, j, n], &value)]).unwrap();
                    }
                    match j % 3 {
                        0 => {
                            engine.abort(&tx).unwrap();
                        }
                        1 => {
                            engine.commit(&tx).unwrap();
                        }
                        _ => {
                            let handle = engine.submit_row_commit(&tx).unwrap().unwrap();
                            assert!(matches!(handle.wait().unwrap(), Outcome::Committed { .. }));
                        }
                    }
                }
            });
        }
    });
    wal.applied_tail().unwrap();
    let snap = engine.snapshot(None).unwrap();
    for i in 0..16u8 {
        for j in 0..18u8 {
            for n in 0..4 {
                let row = snap.reader().read_batch(&snap, tablet, &[&[i, j, n]]).unwrap();
                assert_eq!(row, [if j % 3 == 0 { None } else { Some(vec![i; 40_000]) }]);
            }
        }
    }
}

#[test]
fn dropped_waiter_does_not_cancel_accepted_commit() {
    let (dir, wal) = new_wal();
    let engine = recover(wal.clone());
    let id = TabletId(85);
    for key in [b"first", b"other"] {
        let tx = engine.begin(Isolation::ReadCommitted, false).unwrap();
        write(&engine, &tx, id, &[Mutation::put(key, key)]).unwrap();
        let handle = engine.submit_row_commit(&tx).unwrap().unwrap();
        if key == b"first" {
            drop(handle);
        } else {
            handle.wait().unwrap();
        }
    }
    drop((engine, wal));
    let engine = recover(Stream::open(dir.path()).unwrap());
    let view = engine.snapshot(None).unwrap();
    assert_eq!(
        view.reader()
            .read_batch(&view, id, &[b"first", b"other"])
            .unwrap(),
        [Some(b"first".to_vec()), Some(b"other".to_vec())]
    );
}

#[test]
fn stop_during_wal_delay_wakes_the_waiter() {
    use std::sync::mpsc;
    let (_dir, wal) = new_wal();
    let engine = recover(wal.clone());
    let id = TabletId(86);
    let seed = engine.begin(Isolation::ReadCommitted, false).unwrap();
    write(&engine, &seed, id, &[Mutation::put(b"a", b"0")]).unwrap();
    let tx = engine.begin(Isolation::ReadCommitted, false).unwrap();
    write(&engine, &tx, id, &[Mutation::put(b"b", b"1")]).unwrap();
    let (arrived, ready) = mpsc::channel();
    let (resume, gate) = mpsc::channel();
    let gate = std::sync::Mutex::new(Some(gate));
    let min = wal.applied_tail().unwrap().prev_scn;
    wal.set_flush_callback(move |_, scn| {
        if scn <= min {
            return;
        }
        if let Some(stop) = gate.lock().unwrap().take() {
            arrived.send(()).unwrap();
            let _ = stop.recv_timeout(Duration::from_secs(5));
        }
    })
    .unwrap();
    engine.commit(&seed).unwrap();
    ready.recv_timeout(Duration::from_secs(3)).unwrap();
    let handle = engine.submit_row_commit(&tx).unwrap().unwrap();
    drop(engine);
    let (sent, wait) = mpsc::channel();
    let waiter = thread::spawn(move || sent.send(handle.wait()).unwrap());
    let result = wait.recv_timeout(Duration::from_secs(2));
    resume.send(()).unwrap();
    waiter.join().unwrap();
    assert!(matches!(
        result,
        Ok(Err(Error::Outcome(TxFailure::CommitUnknown)))
    ));
}

#[test]
fn concurrent_serializable_write_skew_still_rejects_one_writer() {
    let (_dir, wal) = new_wal();
    let engine = &recover(wal);
    for round in 0..24 {
        let table = TabletId(100 + round);
        let mut writers = Vec::new();
        for key in [b"a", b"b"] {
            let tx = engine.begin(Isolation::Serializable, false).unwrap();
            let stmt = engine.begin_statement(&tx).unwrap();
            let snap = engine.statement_snapshot(&stmt).unwrap();
            assert_eq!(
                engine.reader().read_batch(&snap, table, &[b"a", b"b"]).unwrap(),
                [None, None]
            );
            engine
                .write_statement_batch(&tx, &stmt, table, &[Mutation::put(key, b"yes")])
                .unwrap();
            engine.end_statement(&tx, &stmt, false).unwrap();
            writers.push(tx);
        }
        let gate = &std::sync::Barrier::new(2);
        let commits = thread::scope(|scope| {
            let works = writers
                .into_iter()
                .map(|tx| {
                    scope.spawn(move || {
                        gate.wait();
                        match engine.commit(&tx) {
                            Ok(_) => 1,
                            Err(Error::Outcome(TxFailure::Serialization)) => {
                                engine.abort(&tx).unwrap();
                                0
                            }
                            result => panic!("unexpected commit result {result:?}"),
                        }
                    })
                })
                .collect::<Vec<_>>();
            works.into_iter().map(|work| work.join().unwrap()).sum::<usize>()
        });
        assert_eq!(commits, 1);
        let view = engine.snapshot(None).unwrap();
        let rows = engine.reader().read_batch(&view, table, &[b"a", b"b"]).unwrap();
        assert_eq!(rows.iter().flatten().count(), 1);
    }
}

#[test]
fn uninstalled_ddl_fences_a_later_completed_batch() {
    let (_dir, wal) = new_wal();
    let engine = Arc::new(recover(wal.clone()));
    let ddl = engine.begin(Isolation::ReadCommitted, false).unwrap();
    engine.stage_tablet_creation(&ddl, &[TabletId(99)]).unwrap();
    let CommitProgress::Install(hold) = engine.commit_with_storage(&ddl).unwrap() else {
        panic!()
    };
    let tx = engine.begin(Isolation::ReadCommitted, false).unwrap();
    write(&engine, &tx, TabletId(80), &[Mutation::put(b"k", b"v")]).unwrap();
    let before = wal.recovery_bounds().unwrap().durable_end_lsn;
    let handle = engine.submit_row_commit(&tx).unwrap().unwrap();
    let limit = Instant::now() + Duration::from_secs(3);
    while wal.recovery_bounds().unwrap().durable_end_lsn <= before {
        assert!(Instant::now() < limit);
        thread::yield_now();
    }
    drop(hold);
    assert_eq!(handle.wait(), Err(Error::Outcome(TxFailure::CommitUnknown)));
    assert!(matches!(engine.snapshot(None), Err(Error::Fenced)));
}

#[test]
fn stalled_install_does_not_exhaust_redo_or_block_savepoint_and_abort() {
    use std::sync::mpsc;
    let (_dir, wal) = new_wal();
    let engine = Arc::new(recover(wal.clone()));
    let begin = || engine.begin(Isolation::ReadCommitted, false).unwrap();
    let ddl = begin();
    engine.stage_tablet_creation(&ddl, &[TabletId(72)]).unwrap();
    let CommitProgress::Install(hold) = engine.commit_with_storage(&ddl).unwrap() else {
        panic!()
    };
    let pinned = wal.applied_boundary().unwrap();
    let table = TabletId(80);
    let mut commits = Vec::new();
    for i in 0..65u8 {
        let tx = begin();
        write(&engine, &tx, table, &[Mutation::put(&[i], &[i])]).unwrap();
        commits.push(engine.submit_row_commit(&tx).unwrap().unwrap());
    }

    let other = engine.clone();
    let (send, recv) = mpsc::channel();
    let task = thread::spawn(move || {
        let tx = other.begin(Isolation::ReadCommitted, false).unwrap();
        write(&other, &tx, table, &[Mutation::put(b"prefix", b"keep")]).unwrap();
        let point = other.savepoint(&tx).unwrap();
        let value = vec![42; 70_000];
        for i in 0..150u8 {
            write(&other, &tx, table, &[Mutation::put(&[255, i], &value)]).unwrap();
        }
        other.rollback_to(&tx, &point).unwrap();
        write(&other, &tx, table, &[Mutation::put(b"tail", b"discard")]).unwrap();
        other.abort(&tx).unwrap();
        send.send(()).unwrap();
    });
    recv.recv_timeout(Duration::from_secs(8))
        .expect("redo stalled behind install");
    task.join().unwrap();
    assert_eq!(wal.applied_boundary().unwrap(), pinned);
    let view = engine.snapshot(None).unwrap();
    assert_eq!(
        view.reader().read_batch(&view, table, &[&[0], &[64]]).unwrap(),
        [None, None]
    );
    let mut version = hold.publish().unwrap();
    for handle in commits {
        let Outcome::Committed { version: current } = handle.wait().unwrap() else {
            panic!()
        };
        assert!(current > version);
        version = current;
    }
    assert!(!wal.apply_progress().unwrap().has_pending);
    let view = engine.snapshot(None).unwrap();
    let rows = view
        .reader()
        .read_batch(&view, table, &[&[0], &[64], b"prefix", &[255, 0], b"tail"])
        .unwrap();
    assert_eq!(rows, [Some(vec![0]), Some(vec![64]), None, None, None]);
}

#[test]
fn rejected_direct_redo_can_retry_then_fragment_and_recover() {
    let (dir, wal) = new_wal();
    let table = TabletId(87);
    let engine = recover(wal.clone());
    let tx = engine.begin(Isolation::ReadCommitted, false).unwrap();
    let value = vec![8; 95_000];
    let large = vec![9; wal.max_log_body_size() + 4096];
    wal.set_local_append_enabled(false).unwrap();
    assert_eq!(
        write(&engine, &tx, table, &[Mutation::put(b"a", &value)]),
        Err(Error::Wal(wal::Error::LocalAppendDisabled))
    );
    wal.set_local_append_enabled(true).unwrap();
    write(&engine, &tx, table, &[Mutation::put(b"a", &value)]).unwrap();
    write(&engine, &tx, table, &[Mutation::put(b"b", &large)]).unwrap();
    engine.commit(&tx).unwrap();
    drop((tx, engine, wal));
    let engine = recover(Stream::open(dir.path()).unwrap());
    let view = engine.snapshot(None).unwrap();
    let rows = view.reader().read_batch(&view, table, &[b"a", b"b"]).unwrap();
    assert!(rows == [Some(value), Some(large)]);
}

#[test]
fn a_stalled_writer_waits_only_for_its_own_redo_and_is_woken_by_fencing() {
    use std::sync::{mpsc, Mutex};
    let (_dir, wal) = new_wal();
    let engine = Arc::new(recover(wal.clone()));
    let begin = || engine.begin(Isolation::ReadCommitted, false).unwrap();
    let ddl = begin();
    let first = begin();
    let second = begin();
    let tablet = TabletId(83);
    engine.stage_tablet_creation(&ddl, &[TabletId(73)]).unwrap();
    let (release, paused) = mpsc::channel();
    let gate = Mutex::new(Some(paused));
    let (ready, entered) = mpsc::channel();
    let before = wal.applied_tail().unwrap().prev_scn;
    wal.set_flush_callback(move |_, scn| {
        if scn <= before {
            return;
        }
        if let Some(wait) = gate.lock().unwrap().take() {
            ready.send(()).unwrap();
            let _ = wait.recv_timeout(Duration::from_secs(10));
        }
    })
    .unwrap();
    let CommitProgress::Install(hold) = engine.commit_with_storage(&ddl).unwrap() else {
        panic!()
    };
    entered.recv_timeout(Duration::from_secs(3)).unwrap();
    let (full, fence) = mpsc::channel();
    let (done, result) = mpsc::channel();
    let a = engine.clone();
    let task = thread::spawn(move || {
        let bytes = vec![1; 96_000];
        for k in 0..4 {
            write(&a, &first, tablet, &[Mutation::put(&[k], &bytes)]).unwrap();
        }
        full.send(()).unwrap();
        done.send(write(&a, &first, tablet, &[Mutation::put(b"fifth", &bytes)]))
            .unwrap();
    });
    fence.recv_timeout(Duration::from_secs(3)).unwrap();
    assert!(matches!(
        result.recv_timeout(Duration::from_millis(100)),
        Err(mpsc::RecvTimeoutError::Timeout)
    ));
    let (sent, received) = mpsc::channel();
    let b = engine.clone();
    let sibling = thread::spawn(move || {
        sent.send(write(
            &b,
            &second,
            tablet,
            &[Mutation::put(b"other", &vec![2; 96_000])],
        ))
        .unwrap();
    });
    received
        .recv_timeout(Duration::from_secs(2))
        .expect("unrelated writer stalled")
        .unwrap();
    drop(hold);
    let stopped = result.recv_timeout(Duration::from_secs(2));
    release.send(()).unwrap();
    assert_eq!(stopped.unwrap(), Err(Error::Fenced));
    task.join().unwrap();
    sibling.join().unwrap();
}

#[test]
fn simultaneous_row_waits_abort_one_writer_and_wake_the_other() {
    let (_dir, engine) = new_engine();
    let table = TabletId(7);
    let left = engine.begin(Isolation::ReadCommitted, false).unwrap();
    let right = engine.begin(Isolation::ReadCommitted, false).unwrap();
    write(&engine, &left, table, &[Mutation::put(b"a", b"left")]).unwrap();
    write(&engine, &right, table, &[Mutation::put(b"b", b"right")]).unwrap();
    let a = engine.begin_statement(&left).unwrap();
    let b = engine.begin_statement(&right).unwrap();
    let start = std::sync::Barrier::new(2);
    let pair = std::thread::scope(|scope| {
        let first = scope.spawn(|| {
            start.wait();
            engine.watch_statement_write_blocker(&left, &a, table, &[b"b"])
        });
        start.wait();
        let second = engine.watch_statement_write_blocker(&right, &b, table, &[b"a"]);
        (first.join().unwrap(), second)
    });
    let (victim, winner, statement, signal) = match pair {
        (Err(Error::Outcome(TxFailure::Deadlock)), Ok(Some(signal))) => {
            (&left, &right, &b, signal)
        }
        (Ok(Some(signal)), Err(Error::Outcome(TxFailure::Deadlock))) => {
            (&right, &left, &a, signal)
        }
        _ => panic!("expected one victim and one waiting writer"),
    };
    assert!(signal.is_ready());
    assert_eq!(engine.transaction_outcome(victim), Ok(Outcome::Aborted));
    engine.end_statement(winner, statement, false).unwrap();
    engine.commit(winner).unwrap();
}

#[test]
fn checkpoint_selection_rejects_stale_cuts_and_keeps_later_changes_dirty() {
    let (_dir, engine) = new_engine();
    let (_other_dir, other) = new_engine();
    let first = engine.capture_checkpoint_records(&Default::default()).unwrap();
    let competing = engine.capture_checkpoint_records(&Default::default()).unwrap();
    assert_eq!(other.acknowledge_checkpoint_records(&first), Err(Error::InvalidHandle));
    let writer = engine.begin(Isolation::ReadCommitted, false).unwrap();
    write(&engine, &writer, TabletId(7), &[Mutation::put(b"a", b"late")]).unwrap();
    engine.commit(&writer).unwrap();

    engine.acknowledge_checkpoint_records(&first).unwrap();
    engine.acknowledge_checkpoint_records(&first).unwrap();
    assert!(engine.has_checkpoint_changes());
    assert_eq!(engine.acknowledge_checkpoint_records(&competing), Err(Error::InvalidCheckpoint));
    let next = engine.capture_checkpoint_records(&Default::default()).unwrap();
    engine.acknowledge_checkpoint_records(&next).unwrap();
    assert_eq!(engine.acknowledge_checkpoint_records(&first), Err(Error::InvalidCheckpoint));
    let snapshot = engine.snapshot(None).unwrap();
    assert_eq!(
        engine.reader().read_batch(&snapshot, TabletId(7), &[b"a"]).unwrap(),
        [Some(b"late".to_vec())],
    );
}

#[test]
fn read_only_commit_wakes_concurrent_ddl_waiting_for_previous_holders() {
    use transaction::{LockObject, ObjectLockKind, ObjectLockMode, ObjectLockOwner};

    let (_dir, engine) = new_engine();
    let engine = Arc::new(engine);
    let begin = |client| engine.begin_for_client(Isolation::ReadCommitted, false, None, client, true).unwrap();
    let reader = begin(1);
    let mut ddl = begin(2);
    ddl.set_wait_limits(None, Some(Duration::from_secs(3)));
    let table = LockObject { kind: ObjectLockKind::Table, id: NonZeroU64::new(1).unwrap() };
    engine.wait_for_object_locks(
        &reader, vec![(table, ObjectLockMode::AccessShare)],
        ObjectLockOwner { category: 0, id: 0 }, false, None, 0, Duration::ZERO,
    ).unwrap();
    thread::scope(|scope| {
        let waiter = scope.spawn(|| {
            engine.wait_for_relation_holders(&ddl, table.id, ObjectLockMode::AccessExclusive)
        });
        let deadline = Instant::now() + Duration::from_secs(3);
        while !engine.lock_waiting_clients().contains_key(&2) {
            assert!(Instant::now() < deadline);
            thread::yield_now();
        }
        assert!(matches!(engine.commit_with_storage(&reader).unwrap(), CommitProgress::Published(_)));
        waiter.join().unwrap().unwrap();
    });
    engine.commit(&ddl).unwrap();
}

#[test]
fn checkpoint_selection_retains_prior_pages_for_readers_across_install() {
    let (_dir, wal) = new_wal();
    let tablet = TabletId(20);
    let pages = Arc::new(std::sync::Mutex::new(std::collections::BTreeMap::<Vec<u8>, Vec<u8>>::new()));
    let source = pages.clone();
    let mut recovery = Recovery::open_paged(
        wal.clone(), None,
        Arc::new(move |key| source.lock().unwrap().get(key).cloned().ok_or(Error::InvalidCheckpoint)),
        tablet,
    ).unwrap();
    recovery.validate_physical_coverage(&[]).unwrap();
    recovery.seal(wal.applied_tail().unwrap().curr_lsn).unwrap();
    let engine = Arc::new(recovery.promote().unwrap());
    // Spread the directory over more pages than the recent-page cache.
    let ids: Vec<_> = (1..=300).map(|n| TabletId(n << 12)).collect();
    let ddl = engine.begin(Isolation::ReadCommitted, false).unwrap();
    engine.stage_tablet_creation(&ddl, &ids).unwrap();
    let CommitProgress::Install(receipt) = engine.commit_with_storage(&ddl).unwrap() else {
        panic!("expected a durable receipt");
    };
    receipt.publish().unwrap();

    let publish = |key: &[u8]| {
        let tx = engine.begin(Isolation::ReadCommitted, false).unwrap();
        write(&engine, &tx, tablet, &[Mutation::put(key, b"v")]).unwrap();
        engine.commit(&tx).unwrap();
        let tail = wal.applied_tail().unwrap();
        TabletPublication { tablet, from_exclusive: 0, through: tail.prev_scn, replay_lsn: tail.curr_lsn }
    };
    let root = publish(b"a");
    let initial = engine.capture_checkpoint_records(&[(tablet, root)].into()).unwrap();
    pages.lock().unwrap().extend(initial.entries().map(|(k, v)| (k.to_vec(), v.to_vec())));
    assert_eq!(initial.required_publications(), &[root]);
    engine.acknowledge_checkpoint_records(&initial).unwrap();
    assert!(matches!(engine.snapshot(None).unwrap().pin_physical(tablet, None), Err(Error::PhysicalMergeRequired)));
    let lease = engine.snapshot(None).unwrap().pin_physical(tablet, Some(root)).unwrap();

    let newer = publish(b"b");
    let roots = [(tablet, newer)].into();
    let next = engine.capture_checkpoint_records(&roots).unwrap();
    assert_eq!(next.required_publications(), &[newer]);
    let live = engine.live_tablets().unwrap();
    assert!(ids.iter().all(|id| live.contains(id)));
    // Publication can replace the backing pages before acknowledgment.
    // The captured records must retain enough information for the old lease.
    pages.lock().unwrap().clear();
    engine.acknowledge_checkpoint_records(&next).unwrap();
    assert!(lease.read_changes(&[b"b"]).unwrap()[0].is_none());
    let latest = engine.snapshot(None).unwrap().pin_physical(tablet, Some(root)).unwrap();
    assert!(latest.read_changes(&[b"b"]).unwrap()[0].is_some());
}
