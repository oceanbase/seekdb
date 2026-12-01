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
    fs,
    num::{NonZeroU64, NonZeroUsize},
    ops::Bound::{Excluded, Unbounded},
    path::PathBuf,
    process::{self, Command},
    sync::Arc,
    thread,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use transaction::{
    BaseRow, ChangeCheckpoint, ChangeCheckpointKey, ChangeEvent, ChangePoll, ChangeStream, ChangedRow, CommitProgress, Dml, EffectKind, Engine, Error,
    InsertBase, Isolation, Mutation, Outcome, PointChange, ReadTransaction, RowData, ScanChange, ScanRange,
    Recovery, Snapshot, SnapshotId, StorageEffect, TabletId, TabletPublication, TxId, VisibleVersion, WriteReservationId, WriteTarget,
};
use wal::{BaseInfo, Next, Stream};

struct WalDirectory(PathBuf);

impl Drop for WalDirectory {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn new_engine() -> (WalDirectory, Engine) {
    let (directory, wal) = new_wal();
    (directory, Engine::recover(wal).unwrap())
}

fn new_wal() -> (WalDirectory, Stream) {
    let nonce = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let dir = WalDirectory(std::env::temp_dir().join(format!(
        "transaction-native-wal-{}-{nonce}",
        std::process::id()
    )));
    fs::create_dir(&dir.0).unwrap();
    let wal = Stream::create(
        dir.0.to_str().unwrap(),
        BaseInfo {
            curr_lsn: 0,
            prev_lsn: 0,
            prev_scn: 0,
            prev_log_id: 0,
            prev_accumulated_checksum: 0,
        },
        0,
    );
    (dir, wal)
}

#[test]
fn count_uncovered_rows_respects_visibility_and_charges_historical_versions() {
    let (_dir, engine) = new_engine();
    let tablet = TabletId(9);
    let whole_tablet = || ScanRange {
        lower: Unbounded,
        upper: Unbounded,
        reverse: false,
        limit: 0,
    };
    let first = engine.begin(Isolation::ReadCommitted).unwrap();
    engine.insert_batch(&first, tablet, &[Mutation::insert(b"key", b"value")]).unwrap();
    engine.commit(&first).unwrap();
    let held = engine.snapshot(None).unwrap();

    let writer = engine.begin(Isolation::ReadCommitted).unwrap();
    engine.write_batch(&writer, tablet, &[Mutation::delete(b"key")]).unwrap();
    let view = engine.snapshot(None).unwrap().pin_physical(tablet, None).unwrap();
    assert_eq!(view.count_uncovered_rows(whole_tablet(), 1), Ok(None));
    assert_eq!(view.count_uncovered_rows(whole_tablet(), 2), Ok(Some(1)));
    let own = engine.snapshot(Some(&writer)).unwrap().pin_physical(tablet, None).unwrap();
    assert_eq!(own.count_uncovered_rows(whole_tablet(), 2), Ok(Some(0)));
    engine.commit(&writer).unwrap();

    let current = engine.snapshot(None).unwrap().pin_physical(tablet, None).unwrap();
    assert_eq!(current.count_uncovered_rows(whole_tablet(), 2), Ok(Some(0)));
    let held = held.pin_physical(tablet, None).unwrap();
    assert_eq!(held.count_uncovered_rows(whole_tablet(), 2), Ok(Some(1)));
}

#[test]
fn checkpoint_and_change_stream_cross_a_buffered_statement_redo() {
    let (dir, wal) = new_wal();
    let engine = Engine::recover(wal.clone()).unwrap();
    let tablet = TabletId(9);
    let seed = engine.begin(Isolation::ReadCommitted).unwrap();
    engine.write_batch(&seed, tablet, &[Mutation::put(b"row", b"old")]).unwrap();
    engine.commit(&seed).unwrap();
    let old = engine.snapshot(None).unwrap();
    let writer = engine.begin(Isolation::ReadCommitted).unwrap();
    let id = writer.id();
    let statement = engine.begin_statement(&writer).unwrap();
    let before_redo = wal.progress().unwrap().end_lsn;
    engine.write_statement_batch(
        &writer, &statement, tablet, &[Mutation::update(b"row", b"new", b"old")],
    ).unwrap();
    engine.end_statement(&writer, &statement, false).unwrap();
    assert_eq!(wal.progress().unwrap().end_lsn, before_redo);
    let own = engine.snapshot(Some(&writer)).unwrap();
    assert_eq!(own.reader().read_batch(&own, tablet, &[b"row"]).unwrap(), [Some(b"new".to_vec())]);
    assert_eq!(old.reader().read_batch(&old, tablet, &[b"row"]).unwrap(), [Some(b"old".to_vec())]);
    let checkpoint = engine.checkpoint().unwrap();
    assert_eq!(checkpoint.replay_lsn(), before_redo);

    wal.set_local_append_enabled(false).unwrap();
    assert_eq!(engine.commit(&writer), Err(Error::Wal(wal::Error::LocalAppendDisabled)));
    assert_eq!(wal.progress().unwrap().end_lsn, before_redo);
    wal.set_local_append_enabled(true).unwrap();
    let version = engine.commit(&writer).unwrap();
    assert_eq!(old.reader().read_batch(&old, tablet, &[b"row"]).unwrap(), [Some(b"old".to_vec())]);
    drop((own, old, writer, engine, wal));

    let wal = Stream::open(dir.0.to_str().unwrap());
    let engine = Engine::recover_from_checkpoint(wal.clone(), checkpoint.bytes()).unwrap();
    let read = engine.snapshot(None).unwrap();
    assert_eq!(read.reader().read_batch(&read, tablet, &[b"row"]).unwrap(), [Some(b"new".to_vec())]);
    assert_eq!(engine.outcome(id).unwrap(), Some(Outcome::Committed { version }));
    let mut stream = ChangeStream::open(wal, ChangeCheckpoint {
        replay_lsn: before_redo,
        delivered_through_lsn: before_redo,
        catalog_version: 0,
    }).unwrap();
    let ChangePoll::Ready(ChangeEvent::Commit(commit)) = stream.poll(version, NonZeroUsize::new(8).unwrap()).unwrap() else {
        panic!("missing buffered change");
    };
    assert_eq!(commit.transaction, id);
    let changes = stream.changes().unwrap().next().unwrap().unwrap();
    assert_eq!(changes.rows[0].data, RowData::Value(b"new".to_vec()));
    assert_eq!(changes.rows[0].dml, Some(Dml::Update { before: b"old".to_vec() }));
}

#[test]
fn savepoint_undo_and_subsequent_write_follow_the_buffered_redo() {
    let (dir, engine) = new_engine();
    let tablet = TabletId(9);
    let writer = engine.begin(Isolation::ReadCommitted).unwrap();
    let point = engine.savepoint(&writer).unwrap();
    let statement = engine.begin_statement(&writer).unwrap();
    engine.write_statement_batch(
        &writer, &statement, tablet, &[Mutation::put(b"row", b"rolled back")],
    ).unwrap();
    engine.end_statement(&writer, &statement, false).unwrap();
    engine.rollback_to(&writer, &point).unwrap();
    engine.write_batch(&writer, tablet, &[Mutation::put(b"row", b"kept")]).unwrap();
    engine.commit(&writer).unwrap();
    drop((writer, engine));

    let engine = Engine::recover(Stream::open(dir.0.to_str().unwrap())).unwrap();
    let view = engine.snapshot(None).unwrap();
    assert_eq!(view.reader().read_batch(&view, tablet, &[b"row"]).unwrap(), [Some(b"kept".to_vec())]);
}

#[test]
fn buffered_inserts_keep_a_durable_prefix_across_checkpoint_and_rollback() {
    let (dir, wal) = new_wal();
    let engine = Engine::recover(wal.clone()).unwrap();
    let tx = engine.begin(Isolation::ReadCommitted).unwrap();
    let tablet = TabletId(9);
    let other = TabletId(10);
    let statement = engine.begin_statement(&tx).unwrap();
    let start = wal.progress().unwrap().end_lsn;

    for key in [b"a", b"b"] {
        engine.insert_statement_batch(&tx, &statement, tablet, &[Mutation::insert(key, b"value")], None).unwrap();
    }
    assert_eq!(wal.progress().unwrap().end_lsn, start);
    // Changing Tablets closes the first redo record and leaves a volatile tail.
    engine.insert_statement_batch(&tx, &statement, other, &[Mutation::insert(b"c", b"value")], None).unwrap();
    engine.end_statement(&tx, &statement, false).unwrap();

    let progress = wal.progress().unwrap();
    let mut cursor = wal.cursor(start, false);
    assert_eq!(cursor.next(progress.end_scn).unwrap(), Next::Entry);
    assert_eq!(cursor.next(progress.end_scn).unwrap(), Next::End);
    drop(cursor);
    let own = engine.snapshot(Some(&tx)).unwrap();
    assert_eq!(engine.read_batch(&own, other, &[b"c"]).unwrap(), [Some(b"value".to_vec())]);
    let checkpoint = engine.checkpoint().unwrap();
    assert_eq!(checkpoint.replay_lsn(), progress.end_lsn);

    let point = engine.savepoint(&tx).unwrap();
    let statement = engine.begin_statement(&tx).unwrap();
    engine.insert_statement_batch(&tx, &statement, other, &[Mutation::insert(b"d", b"discard")], None).unwrap();
    engine.end_statement(&tx, &statement, false).unwrap();
    engine.rollback_to(&tx, &point).unwrap();
    engine.commit(&tx).unwrap();
    drop((own, tx, engine, wal));

    let restored = Engine::recover_from_checkpoint(Stream::open(dir.0.to_str().unwrap()), checkpoint.bytes()).unwrap();
    let read = restored.snapshot(None).unwrap();
    assert_eq!(restored.read_batch(&read, tablet, &[b"a", b"b"]).unwrap(), [Some(b"value".to_vec()), Some(b"value".to_vec())]);
    assert_eq!(restored.read_batch(&read, other, &[b"c", b"d"]).unwrap(), [Some(b"value".to_vec()), None]);
}

#[test]
fn buffered_redo_capacity_returns_on_commit() {
    let (_dir, wal) = new_wal();
    let engine = Engine::recover(wal.clone()).unwrap();
    engine.set_memory_budget(4 * 1024 * 1024);
    let tablet = TabletId(9);
    let owner = engine.begin(Isolation::ReadCommitted).unwrap();
    let other = engine.begin(Isolation::ReadCommitted).unwrap();
    let owner_stmt = engine.begin_statement(&owner).unwrap();
    let other_stmt = engine.begin_statement(&other).unwrap();
    let start = wal.progress().unwrap().end_lsn;

    engine.insert_statement_batch(&owner, &owner_stmt, tablet, &[Mutation::insert(b"owner", b"value")], None).unwrap();
    assert_eq!(wal.progress().unwrap().end_lsn, start);
    engine.insert_statement_batch(&other, &other_stmt, tablet, &[Mutation::insert(b"sync", b"value")], None).unwrap();
    assert!(wal.progress().unwrap().end_lsn > start);

    engine.end_statement(&owner, &owner_stmt, false).unwrap();
    engine.commit(&owner).unwrap();
    let committed = wal.progress().unwrap().end_lsn;
    engine.insert_statement_batch(&other, &other_stmt, tablet, &[Mutation::insert(b"buffered", b"value")], None).unwrap();
    assert_eq!(wal.progress().unwrap().end_lsn, committed);
    engine.end_statement(&other, &other_stmt, false).unwrap();
    engine.commit(&other).unwrap();
}

#[test]
fn autonomous_child_detects_its_suspended_parent_in_a_lock_cycle() {
    let (_dir, engine) = new_engine();
    let tablet = TabletId(9);
    let parent = engine.begin(Isolation::ReadCommitted).unwrap();
    engine.write_batch(&parent, tablet, &[Mutation::put(b"key", b"parent")]).unwrap();
    let child = engine.begin(Isolation::ReadCommitted).unwrap();
    engine.register_suspended_parent(&child, parent.id()).unwrap();
    let nested = engine.begin(Isolation::ReadCommitted).unwrap();
    engine.register_suspended_parent(&nested, child.id()).unwrap();

    assert_eq!(
        engine.watch_write_blocker(&nested, tablet, &[b"key"]).err(),
        Some(Error::Deadlock),
    );
    assert_eq!(engine.outcome(nested.id()), Ok(Some(Outcome::Aborted)));
    assert_eq!(engine.outcome(parent.id()), Ok(Some(Outcome::Active)));

    assert_eq!(
        engine.watch_write_blocker(&child, tablet, &[b"key"]).err(),
        Some(Error::Deadlock),
    );
    let successor = engine.begin(Isolation::ReadCommitted).unwrap();
    engine.register_suspended_parent(&successor, parent.id()).unwrap();
    engine.abort(&successor).unwrap();
    engine.commit(&parent).unwrap();
}

#[test]
fn committed_subsnapshot_respects_the_retained_history_and_ignores_own_writes() {
    let (_dir, engine) = new_engine();
    let tablet = TabletId(7);
    let seed = engine.begin(Isolation::ReadCommitted).unwrap();
    engine.insert_batch(&seed, tablet, &[Mutation::insert(b"old", b"value")]).unwrap();
    let first = engine.commit(&seed).unwrap();
    let retained = engine.snapshot(None).unwrap();
    let writer = engine.begin(Isolation::ReadCommitted).unwrap();
    engine.insert_batch(&writer, tablet, &[Mutation::insert(b"new", b"committed")]).unwrap();
    let second = engine.commit(&writer).unwrap();
    let own = engine.begin(Isolation::ReadCommitted).unwrap();
    engine.insert_batch(&own, tablet, &[Mutation::insert(b"pending", b"own")]).unwrap();
    let latest = engine.snapshot(Some(&own)).unwrap();
    assert_eq!(latest.version(), second);
    {
        let prior = latest.committed_at(first).unwrap();
        let rows = prior.reader().read_batch(&prior, tablet, &[b"old", b"new", b"pending"]).unwrap();
        assert_eq!(rows, [Some(b"value".to_vec()), None, None]);
    }
    let current = latest.committed_at(second).unwrap();
    assert_eq!(current.reader().read_batch(&current, tablet, &[b"pending"]).unwrap(), [None]);
    drop(retained);
    assert_eq!(latest.committed_at(first).err(), Some(Error::SnapshotExpired));
    assert_eq!(latest.committed_at(second + 1).err(), Some(Error::SnapshotNotYetReadable));
}

#[test]
fn expired_transaction_cannot_publish_rows_or_keep_row_locks() {
    let (dir, engine) = new_engine();
    let tablet = TabletId(7);
    let deadline = Instant::now() + Duration::from_secs(1);
    let engine = Arc::new(engine);
    let expired = engine
        .begin_until(Isolation::RepeatableRead, false, deadline)
        .unwrap();
    engine
        .insert_batch(&expired, tablet, &[Mutation::insert(b"row", b"expired")])
        .unwrap();

    let committed = engine
        .begin_until(Isolation::ReadCommitted, false, deadline)
        .unwrap();
    engine
        .insert_batch(&committed, tablet, &[Mutation::insert(b"intent", b"kept")])
        .unwrap();
    engine.prepare_commit(&committed).unwrap();

    let with_effect = engine
        .begin_until(Isolation::ReadCommitted, false, deadline)
        .unwrap();
    let held = SnapshotId(NonZeroU64::new(41).unwrap());
    engine.stage_hold_snapshot(&with_effect, held).unwrap();

    let replacement = engine.begin(Isolation::ReadCommitted).unwrap();
    let attempt = [Mutation::insert(b"row", b"replacement")];
    assert_eq!(engine.insert_batch(&replacement, tablet, &attempt), Err(Error::Conflict));
    let release = engine
        .watch_write_blocker(&replacement, tablet, &[b"row"])
        .unwrap()
        .unwrap();
    assert!(release.wait_timeout(Duration::from_secs(5)));
    // The owner has not called any operation since staging its writes.
    assert_eq!(engine.transaction_outcome(&expired), Ok(Outcome::Aborted));
    assert_eq!(engine.commit(&expired), Err(Error::TimedOut));
    assert!(engine.abort(&expired).is_ok());
    engine.commit(&committed).unwrap();
    assert!(matches!(engine.commit_with_storage(&with_effect), Err(Error::TimedOut)));
    assert!(engine.open_held_snapshot(held).unwrap().is_none());

    let reader = engine
        .begin_until(Isolation::ReadCommitted, true, deadline)
        .unwrap();
    assert!(matches!(engine.snapshot(Some(&reader)), Err(Error::TimedOut)));
    assert_eq!(engine.transaction_outcome(&reader), Ok(Outcome::Aborted));
    engine.insert_batch(&replacement, tablet, &attempt).unwrap();
    engine.commit(&replacement).unwrap();

    drop(engine);
    let engine = Engine::recover(Stream::open(dir.0.to_str().unwrap())).unwrap();
    let snapshot = engine.snapshot(None).unwrap();
    let rows = engine.read_batch(&snapshot, tablet, &[b"row", b"intent"]).unwrap();
    assert_eq!(rows[0], Some(b"replacement".to_vec()));
    assert_eq!(rows[1], Some(b"kept".to_vec()));
    assert!(engine.open_held_snapshot(held).unwrap().is_none());
}

#[test]
fn expired_read_transaction_releases_its_view_after_the_last_statement() {
    let (_dir, engine) = new_engine();
    let tablet = TabletId(7);
    let first = engine.begin(Isolation::ReadCommitted).unwrap();
    engine.insert_batch(&first, tablet, &[Mutation::insert(b"row", b"old")]).unwrap();
    let first_version = engine.commit(&first).unwrap();

    let initial = engine.snapshot(None).unwrap();
    let reader = initial.reader().clone();
    let deadline = Instant::now() + Duration::from_secs(1);
    let mut tx = ReadTransaction::begin_until(reader.clone(), Isolation::RepeatableRead, deadline)
        .unwrap();
    tx.refresh(&initial).unwrap();
    drop(initial);
    tx.savepoint(b"early").unwrap();

    let second = engine.begin(Isolation::ReadCommitted).unwrap();
    engine.write_batch(&second, tablet, &[Mutation::update(b"row", b"new", b"old")]).unwrap();
    let second_version = engine.commit(&second).unwrap();

    assert_eq!(reader.oldest_readable_version(), Ok(first_version));
    let admitted = tx.snapshot().unwrap();
    while Instant::now() < deadline {
        thread::sleep(deadline.saturating_duration_since(Instant::now()));
    }
    assert!(matches!(tx.snapshot(), Err(Error::TimedOut)));
    assert_eq!(tx.savepoint(b"late"), Err(Error::TimedOut));
    assert_eq!(tx.rollback_to(b"early"), Err(Error::TimedOut));
    assert_eq!(reader.oldest_readable_version(), Ok(first_version));
    assert_eq!(reader.read_batch(&admitted, tablet, &[b"row"]), Ok(vec![Some(b"old".to_vec())]));
    drop(admitted);
    assert_eq!(reader.oldest_readable_version(), Ok(second_version));
    // Dropping the now-expired transaction must leave the shared floor intact.
    drop(tx);
    assert_eq!(reader.oldest_readable_version(), Ok(second_version));
}

#[test]
fn durable_write_reservation_excludes_writes_until_the_owner_releases_it() {
    let (dir, engine) = new_engine();
    let engine = Arc::new(engine);
    let source = TabletId(7);
    let other = TabletId(8);
    let rows = [Mutation::insert(b"row", b"value")];
    let owner = WriteReservationId(NonZeroU64::new(71).unwrap());
    let wrong_owner = WriteReservationId(NonZeroU64::new(72).unwrap());

    let writer = engine.begin(Isolation::ReadCommitted).unwrap();
    engine.insert_batch(&writer, source, &rows).unwrap();
    let setup = engine.begin(Isolation::ReadCommitted).unwrap();
    assert_eq!(engine.stage_hold_tablet_writes(&setup, owner, &[other, source]), Err(Error::Conflict));
    engine.insert_batch(&writer, other, &rows).unwrap();
    engine.commit(&writer).unwrap();

    let boundary = engine.savepoint(&setup).unwrap();
    engine.stage_hold_tablet_writes(&setup, owner, &[source, other]).unwrap();
    engine.rollback_to(&setup, &boundary).unwrap();
    let writer = engine.begin(Isolation::ReadCommitted).unwrap();
    engine.write_batch(&writer, source, &[Mutation::update(b"row", b"later", b"value")]).unwrap();
    engine.abort(&writer).unwrap();
    engine.stage_hold_tablet_writes(&setup, owner, &[source, other]).unwrap();
    assert_eq!(engine.stage_hold_tablet_writes(&setup, wrong_owner, &[source]), Err(Error::Conflict));
    assert!(matches!(engine.commit_with_storage(&setup), Ok(CommitProgress::Published(_))));

    drop(engine);

    let engine = Arc::new(Engine::recover(Stream::open(dir.0.to_str().unwrap())).unwrap());
    let rolled_back = engine.begin(Isolation::ReadCommitted).unwrap();
    assert_eq!(engine.write_batch(&rolled_back, source, &rows), Err(Error::Conflict));
    engine.stage_release_tablet_writes(&rolled_back, owner).unwrap();
    engine.abort(&rolled_back).unwrap();

    let newer_schema = NonZeroU64::new(100).unwrap();
    let fence = engine.begin(Isolation::ReadCommitted).unwrap();
    engine.stage_write_schema(&fence, &[source], newer_schema).unwrap();
    let CommitProgress::Install(receipt) = engine.commit_with_storage(&fence).unwrap() else {
        panic!("expected a write schema receipt");
    };
    receipt.publish().unwrap();
    let image = engine.checkpoint().unwrap().into_bytes();
    drop(engine);
    let engine = Arc::new(Engine::recover_from_checkpoint(
        Stream::open(dir.0.to_str().unwrap()), &image,
    ).unwrap());

    let reader = engine.snapshot(None).unwrap();
    assert_eq!(engine.read_batch(&reader, source, &[b"row"]), Ok(vec![Some(b"value".to_vec())]));
    let writer = engine.begin(Isolation::ReadCommitted).unwrap();
    assert_eq!(engine.insert_batch(&writer, source, &[Mutation::insert(b"new", b"value")]), Err(Error::Conflict));
    let statement = engine.begin_statement(&writer).unwrap();
    assert_eq!(engine.lock_statement_batch(&writer, &statement, other, &[b"row"]), Err(Error::Conflict));
    engine.end_statement(&writer, &statement, false).unwrap();
    engine.abort(&writer).unwrap();

    let release = engine.begin(Isolation::ReadCommitted).unwrap();
    engine.stage_release_tablet_writes(&release, wrong_owner).unwrap();
    assert!(matches!(engine.commit_with_storage(&release), Ok(CommitProgress::Published(_))));
    let writer = engine.begin(Isolation::ReadCommitted).unwrap();
    assert_eq!(engine.write_batch(&writer, source, &rows), Err(Error::Conflict));
    engine.abort(&writer).unwrap();
    let release = engine.begin(Isolation::ReadCommitted).unwrap();
    engine.stage_release_tablet_writes(&release, owner).unwrap();
    assert!(matches!(engine.commit_with_storage(&release), Ok(CommitProgress::Published(_))));
    drop(engine);

    let engine = Engine::recover_from_checkpoint(Stream::open(dir.0.to_str().unwrap()), &image).unwrap();
    let writer = engine.begin(Isolation::ReadCommitted).unwrap();
    assert_eq!(engine.insert_batch(&writer, source, &rows), Err(Error::StaleSchema));
    let target = WriteTarget { tablet: source, schema_version: Some(newer_schema) };
    engine.insert_batch(&writer, target, &[Mutation::insert(b"new", b"value")]).unwrap();
    engine.commit(&writer).unwrap();
}

#[test]
fn freeze_pressure_counts_only_unpublished_committed_rows() {
    let (_dir, engine) = new_engine();
    let tablet = TabletId(7);
    let old_reader = engine.snapshot(None).unwrap();
    let writer = engine.begin(Isolation::ReadCommitted).unwrap();
    engine.insert_batch(&writer, tablet, &[Mutation::insert(b"a", b"one")]).unwrap();
    engine.savepoint_named(&writer, b"keep").unwrap();
    let discarded = vec![b'x'; 4096];
    engine.insert_batch(&writer, tablet, &[Mutation::insert(b"discard", &discarded)]).unwrap();
    assert_eq!(engine.unpublished_committed_bytes(tablet, 0, 4096), 0);
    engine.rollback_to_named(&writer, b"keep").unwrap();
    let first = engine.commit(&writer).unwrap();
    let bytes = engine.unpublished_committed_bytes(tablet, 0, usize::MAX);
    assert!((4..4096).contains(&bytes));
    assert_eq!(engine.unpublished_committed_bytes(tablet, 0, 1), 1);

    let writer = engine.begin(Isolation::ReadCommitted).unwrap();
    engine.insert_batch(&writer, tablet, &[Mutation::insert(b"b", b"two")]).unwrap();
    assert_eq!(engine.unpublished_committed_bytes(tablet, first, usize::MAX), 0);
    engine.commit(&writer).unwrap();
    assert_eq!(engine.unpublished_committed_bytes(tablet, first, usize::MAX), bytes);
    assert!(engine.retained_row_bytes() > bytes);
    assert!(engine.read_batch(&old_reader, tablet, &[b"a", b"b"]).unwrap().iter().all(Option::is_none));
}

#[test]
fn evict_published_rows_and_recover_with_the_physical_base() {
    let (dir, wal) = new_wal();
    let mut recovery = Recovery::open(wal, None).unwrap();
    recovery.enable_history_retention();
    recovery.seal(0).unwrap();
    let engine = recovery.promote().unwrap();
    let tablet = TabletId(7);
    let writer = engine.begin(Isolation::ReadCommitted).unwrap();
    engine.insert_batch(&writer, tablet, &[
        Mutation::insert(b"a", b"one"),
        Mutation::insert(b"b", b"two"),
    ]).unwrap();
    let version = engine.commit(&writer).unwrap();
    let export = engine.freeze_tablet(tablet, 0).unwrap();
    let position = export.applied_position();
    let coverage = TabletPublication {
        tablet,
        from_exclusive: 0,
        through: position.prev_scn,
        replay_lsn: position.curr_lsn,
    };
    let mut physical = std::collections::BTreeMap::new();
    for row in export.remaining_rows() {
        let transaction::FrozenTabletData::Value(value) = &row.data else {
            panic!("expected a committed value");
        };
        physical.insert(row.key.to_vec(), value.to_vec());
    }
    let stale = TabletPublication { replay_lsn: coverage.replay_lsn - 1, ..coverage };
    let snapshot = engine.snapshot(None).unwrap();
    let budget = NonZeroUsize::MIN;
    let old_physical = snapshot.pin_physical(tablet, None).unwrap();
    assert_eq!(old_physical.check_physical_scan(), Err(Error::PhysicalMergeRequired));
    assert_eq!(engine.evict_published_tablet_rows(export.publication_boundary(), coverage, budget), Ok((0, false)));
    assert_eq!(
        old_physical.read_changes(&[b"a"]).unwrap()[0].as_ref().unwrap().value.as_deref(),
        Some(b"one".as_slice()),
    );
    drop(old_physical);
    let current_physical = snapshot.pin_physical(tablet, Some(coverage)).unwrap();
    assert_eq!(current_physical.check_physical_scan(), Ok(()));
    assert_eq!(current_physical.read_changes(&[b"a", b"b"]), Ok(vec![None, None]));
    assert!(current_physical.scan_changes(ScanRange {
        lower: Unbounded, upper: Unbounded, reverse: true, limit: 1,
    }).unwrap().is_empty());


    assert_eq!(engine.evict_published_tablet_rows(export.publication_boundary(), coverage, budget), Ok((1, true)));
    assert!(engine.retained_row_bytes() > 0);
    assert_eq!(engine.evict_published_tablet_rows(export.publication_boundary(), coverage, budget), Ok((1, false)));
    assert_eq!(engine.retained_row_bytes(), 0);
    assert_eq!(engine.oldest_readable_version(), Ok(0));

    assert_eq!(engine.read_batch(&snapshot, tablet, &[b"a"]), Err(Error::PhysicalMergeRequired));
    assert!(matches!(snapshot.pin_physical(tablet, Some(stale)), Err(Error::PhysicalMergeRequired)));
    assert_eq!(current_physical.read_changes(&[b"a", b"b"]), Ok(vec![None, None]));

    let writer = engine.begin(Isolation::ReadCommitted).unwrap();
    let rows = [Mutation::insert(b"a", b"new")];
    assert_eq!(engine.insert_batch(&writer, tablet, &rows), Err(Error::PhysicalMergeRequired));
    let base = InsertBase {
        upper_version: version,
        physical_after: coverage.from_exclusive,
        physical_through: version,
        rows: &[BaseRow::Present],
    };
    assert_eq!(engine.insert_batch_with_base(&writer, tablet, &rows, base), Err(Error::DuplicateKey { row: 0 }));
    engine.abort(&writer).unwrap();

    let checkpoint = engine.checkpoint().unwrap();
    let checkpoint_scn = checkpoint.replay_scn();
    let image = checkpoint.into_bytes();
    let writer = engine.begin(Isolation::ReadCommitted).unwrap();
    engine.write_batch(&writer, tablet, &[Mutation::update(b"a", b"later", b"one")]).unwrap();
    let later = engine.commit(&writer).unwrap();
    assert!(later > version);
    assert_eq!(current_physical.check_physical_scan(), Ok(()));
    let current_snapshot = engine.snapshot(None).unwrap();
    let with_update = current_snapshot.pin_physical(tablet, Some(coverage)).unwrap();
    assert_eq!(with_update.check_physical_scan(), Err(Error::PhysicalMergeRequired));
    drop(with_update);
    drop(current_snapshot);
    assert_eq!(current_physical.read_changes(&[b"a"]), Ok(vec![None]));
    drop(current_physical);
    drop(snapshot);
    drop(engine);
    let path = dir.0.to_str().unwrap();
    assert!(matches!(
        Engine::recover_from_checkpoint(Stream::open(path), &image),
        Err(Error::PhysicalMergeRequired),
    ));
    assert!(matches!(
        Recovery::open_with_physical(Stream::open(path), &image, &[stale]),
        Err(Error::PhysicalMergeRequired),
    ));
    let wal = Stream::open(path);
    let end = wal.progress().unwrap().end_lsn;
    let mut standby = Recovery::open_for_import(wal, Some(&image)).unwrap();
    assert_eq!(standby.required_physical_coverage(), vec![coverage]);
    assert!(matches!(standby.admit_read(checkpoint_scn), Err(Error::PhysicalMergeRequired)));
    assert_eq!(standby.seal(end), Err(Error::PhysicalMergeRequired));
    assert_eq!(standby.validate_physical_coverage(&[stale]), Err(Error::PhysicalMergeRequired));
    standby.validate_physical_coverage(&[coverage]).unwrap();
    assert_eq!(standby.admit_read(checkpoint_scn).unwrap().reader().retained_row_bytes(), 0);
    drop(standby);

    let engine = Engine::recover_from_checkpoint_with_physical(Stream::open(path), &image, &[coverage]).unwrap();
    let snapshot = engine.snapshot(None).unwrap();
    assert_eq!(snapshot.version(), later);
    let overlay = snapshot.pin_physical(tablet, Some(coverage)).unwrap();
    let rows = overlay.scan_changes(ScanRange {
        lower: Unbounded, upper: Unbounded, reverse: false, limit: 1,
    }).unwrap();
    assert_eq!(rows.len(), 1);
    for row in rows {
        physical.insert(row.key, row.value.unwrap());
    }
    assert_eq!(physical.get(b"a".as_slice()).unwrap(), b"later");
    assert_eq!(physical.get(b"b".as_slice()).unwrap(), b"two");
}

#[test]
fn tablet_release_waits_for_checkpoint_selection_and_old_readers() {
    let (_dir, engine) = new_engine();
    let engine = Arc::new(engine);
    let tablet = TabletId(73);
    let writer = engine.begin(Isolation::ReadCommitted).unwrap();
    engine.insert_batch(&writer, tablet, &[Mutation::insert(b"key", b"row")]).unwrap();
    engine.commit(&writer).unwrap();

    let export = engine.freeze_tablet(tablet, 0).unwrap();
    let position = export.applied_position();
    let coverage = TabletPublication {
        tablet,
        from_exclusive: 0,
        through: position.prev_scn,
        replay_lsn: position.curr_lsn,
    };
    assert_eq!(engine.evict_published_tablet_rows(export.publication_boundary(), coverage, NonZeroUsize::MAX), Ok((1, false)));
    let first_checkpoint = engine.checkpoint().unwrap();
    engine.acknowledge_checkpoint(&first_checkpoint).unwrap();

    let old = engine.admit_read().unwrap();
    let drop_tx = engine.begin(Isolation::ReadCommitted).unwrap();
    engine.stage_tablet_removal(&drop_tx, &[tablet]).unwrap();
    let CommitProgress::Install(effect) = engine.commit_with_storage(&drop_tx).unwrap() else {
        panic!("missing Tablet removal effect");
    };
    effect.publish().unwrap();
    let replacement = engine.checkpoint().unwrap();
    assert_eq!(engine.can_release_tablet(tablet), Ok(false));
    engine.acknowledge_checkpoint(&replacement).unwrap();
    assert_eq!(engine.can_release_tablet(tablet), Ok(false));
    drop(old);
    assert_eq!(engine.can_release_tablet(tablet), Ok(true));
    assert_eq!(engine.acknowledge_checkpoint(&first_checkpoint), Err(Error::InvalidCheckpoint));
    assert_eq!(engine.evict_published_tablet_rows(export.publication_boundary(), coverage, NonZeroUsize::MAX), Ok((0, false)));
}

#[test]
fn physical_eviction_retains_the_write_conflict_for_an_older_statement() {
    let (_dir, engine) = new_engine();
    let tablet = TabletId(7);
    let first = engine.begin(Isolation::ReadCommitted).unwrap();
    engine.insert_batch(&first, tablet, &[Mutation::insert(b"row", b"old")]).unwrap();
    engine.commit(&first).unwrap();

    let stale = engine.begin(Isolation::ReadCommitted).unwrap();
    let statement = engine.begin_statement(&stale).unwrap();
    let next = engine.begin(Isolation::ReadCommitted).unwrap();
    engine.write_batch(&next, tablet, &[Mutation::update(b"row", b"new", b"old")]).unwrap();
    engine.commit(&next).unwrap();

    let export = engine.freeze_tablet(tablet, 0).unwrap();
    let position = export.applied_position();
    let installed = TabletPublication {
        tablet,
        from_exclusive: 0,
        through: position.prev_scn,
        replay_lsn: position.curr_lsn,
    };
    assert_eq!(
        engine.evict_published_tablet_rows(export.publication_boundary(), installed, NonZeroUsize::MAX),
        Ok((1, false)),
    );
    assert_eq!(
        engine.write_statement_batch(&stale, &statement, tablet, &[Mutation::update(b"row", b"wrong", b"old")]),
        Err(Error::StaleWrite),
    );
    assert_eq!(engine.evict_installed_tablet_rows(installed, NonZeroUsize::MAX), Ok((0, false)));
    engine.abort(&stale).unwrap();
    drop(statement);
    let future = TabletPublication { replay_lsn: u64::MAX, ..installed };
    assert_eq!(engine.evict_installed_tablet_rows(future, NonZeroUsize::MAX), Err(Error::InvalidVersion));
    assert_eq!(engine.evict_installed_tablet_rows(installed, NonZeroUsize::MAX), Ok((1, false)));
    assert_eq!(engine.retained_row_bytes(), 0);
}

#[test]
fn reclaiming_published_history_validates_the_export() {
    let (_dir, engine) = new_engine();
    let tablet = TabletId(7);
    let first = engine.begin(Isolation::ReadCommitted).unwrap();
    engine.insert_batch(&first, tablet, &[Mutation::insert(b"row", b"old")]).unwrap();
    engine.commit(&first).unwrap();
    let old_view = engine.snapshot(None).unwrap();

    let second = engine.begin(Isolation::ReadCommitted).unwrap();
    engine.write_batch(&second, tablet, &[Mutation::update(b"row", b"new", b"old")]).unwrap();
    engine.commit(&second).unwrap();

    let export = engine.freeze_tablet(tablet, 0).unwrap();
    let boundary = export.publication_boundary();
    let position = export.applied_position();
    let installed = TabletPublication {
        tablet,
        from_exclusive: 0,
        through: position.prev_scn,
        replay_lsn: position.curr_lsn,
    };
    let budget = NonZeroUsize::new(4).unwrap();
    let (_other_dir, other) = new_engine();
    assert_eq!(
        other.reclaim_published_tablet_history(boundary, installed, budget),
        Err(Error::InvalidHandle),
    );
    for wrong in [
        TabletPublication { tablet: TabletId(8), ..installed },
        TabletPublication { from_exclusive: 1, ..installed },
        TabletPublication { through: installed.through + 1, ..installed },
        TabletPublication { replay_lsn: installed.replay_lsn + 1, ..installed },
    ] {
        assert_eq!(
            engine.reclaim_published_tablet_history(boundary, wrong, budget),
            Err(Error::InvalidVersion),
        );
    }

    assert_eq!(engine.reclaim_published_tablet_history(boundary, installed, budget), Ok(0));
    assert_eq!(engine.read_batch(&old_view, tablet, &[b"row"]), Ok(vec![Some(b"old".to_vec())]));
    drop(old_view);

    let continuation = engine.freeze_tablet(tablet, installed.through).unwrap();
    assert_eq!(
        engine.reclaim_published_tablet_history(continuation.publication_boundary(), installed, budget),
        Ok(1),
    );
    assert_eq!(engine.reclaim_published_tablet_history(boundary, installed, budget), Ok(0));
    let latest = engine.snapshot(None).unwrap();
    assert_eq!(engine.read_batch(&latest, tablet, &[b"row"]), Ok(vec![Some(b"new".to_vec())]));
}

#[test]
fn native_checkpoint_reclaims_only_unreferenced_outcomes() {
    let (dir, engine) = new_engine();
    let tablet = TabletId(7);
    let writer = engine.begin(Isolation::ReadCommitted).unwrap();
    let writer_id = writer.id();
    engine.insert_batch(&writer, tablet, &[Mutation::insert(b"row", b"value")]).unwrap();
    let version = engine.commit(&writer).unwrap();
    drop(writer);

    let released = engine.begin(Isolation::ReadCommitted).unwrap();
    let released_id = released.id();
    engine.abort(&released).unwrap();
    drop(released);

    let retained = engine.begin(Isolation::ReadCommitted).unwrap();
    let retained_id = retained.id();
    engine.abort(&retained).unwrap();

    let image = engine.checkpoint_reclaiming_outcomes().unwrap();
    assert_eq!(engine.outcome(released_id), Ok(None));
    assert_eq!(engine.transaction_outcome(&retained), Ok(Outcome::Aborted));
    assert_eq!(engine.outcome(writer_id), Ok(Some(Outcome::Committed { version })));
    drop(retained);
    drop(engine);

    let wal = Stream::open(dir.0.to_str().unwrap());
    let restored = Engine::recover_from_checkpoint(wal, image.bytes()).unwrap();
    assert_eq!(restored.outcome(released_id), Ok(None));
    assert_eq!(restored.outcome(retained_id), Ok(Some(Outcome::Aborted)));
    assert_eq!(restored.outcome(writer_id), Ok(Some(Outcome::Committed { version })));
    let view = restored.snapshot(None).unwrap();
    assert_eq!(restored.read_batch(&view, tablet, &[b"row"]), Ok(vec![Some(b"value".to_vec())]));
}

#[test]
fn rust_caller_writes_reads_and_recovers() {
    let (dir, engine) = new_engine();
    let path = dir.0.to_str().unwrap();
    let tablet = TabletId(7);
    let key = b"row";
    let seed = engine.begin(Isolation::ReadCommitted).unwrap();
    engine
        .insert_batch(
            &seed,
            tablet,
            &[
                Mutation::insert(key, b"before"),
                Mutation::insert(b"removed", b"old row"),
            ],
        )
        .unwrap();
    let seed_version = engine.commit(&seed).unwrap();

    let reader = engine.begin_read_only(Isolation::RepeatableRead).unwrap();
    let writer = engine.begin(Isolation::ReadCommitted).unwrap();
    engine
        .write_batch(
            &writer,
            tablet,
            &[
                Mutation::update(key, b"after", b"before"),
                Mutation::delete_row(b"removed", Some(b"stored key"), b"old row"),
            ],
        )
        .unwrap();
    engine.savepoint_named(&writer, b"keep").unwrap();
    engine
        .write_batch(
            &writer,
            tablet,
            &[Mutation::update(key, b"undone", b"after")],
        )
        .unwrap();
    engine.rollback_to_named(&writer, b"keep").unwrap();

    let read_row = |engine: &Engine, snapshot: &Snapshot| {
        engine
            .read_batch(snapshot, tablet, &[key, b"discard"])
            .unwrap()
    };
    let old_values = vec![Some(b"before".to_vec()), None];
    let new_values = vec![Some(b"after".to_vec()), None];
    assert_eq!(
        read_row(&engine, &engine.snapshot(Some(&writer)).unwrap()),
        new_values
    );
    assert_eq!(
        read_row(&engine, &engine.snapshot(Some(&reader)).unwrap()),
        old_values
    );
    let first_page = || ScanRange {
        lower: Unbounded,
        upper: Unbounded,
        reverse: false,
        limit: 1,
    };
    let old_scan = engine
        .scan_changes(
            &engine.snapshot(Some(&reader)).unwrap(),
            tablet,
            first_page(),
        )
        .unwrap();
    assert_eq!(old_scan[0].key, b"removed");
    assert_eq!(old_scan[0].value.as_deref(), Some(b"old row".as_slice()));
    assert_eq!(
        engine
            .scan_changes(
                &engine.snapshot(Some(&writer)).unwrap(),
                tablet,
                first_page(),
            )
            .unwrap(),
        vec![ScanChange {
            key: b"removed".to_vec(),
            value: None,
            version: VisibleVersion::OwnWrite,
        }]
    );

    let writer_id = writer.id();
    let version = engine.commit(&writer).unwrap();
    assert_eq!(
        read_row(&engine, &engine.snapshot(Some(&reader)).unwrap()),
        old_values
    );
    assert_eq!(read_row(&engine, &engine.admit_read().unwrap()), new_values);
    engine.abort(&reader).unwrap();
    drop(engine);

    let wal = Stream::open(path);
    let recovered = Engine::recover(wal.clone()).unwrap();
    let mut stream = ChangeStream::open(wal, ChangeCheckpoint::default()).unwrap();
    let budget = NonZeroUsize::new(32).unwrap();
    let ChangePoll::Ready(ChangeEvent::Commit(first)) = stream.poll(version, budget).unwrap() else {
        panic!("missing first commit after restart");
    };
    assert_eq!(first.version, seed_version);
    let batch = stream.changes().unwrap().next().unwrap().unwrap();
    assert_eq!(batch.rows.len(), 2);
    for row in batch.rows {
        assert_eq!(row.dml, Some(Dml::Insert));
    }
    let consumed = stream.checkpoint_after(ChangeEvent::Commit(first)).unwrap();
    stream.acknowledge(ChangeEvent::Commit(first)).unwrap();
    assert_eq!(stream.checkpoint().unwrap(), consumed);

    let ChangePoll::Ready(ChangeEvent::Commit(second)) = stream.poll(version, budget).unwrap() else {
        panic!("missing second commit after restart");
    };
    assert_eq!((second.transaction, second.version), (writer_id, version));
    let changes = stream
        .changes()
        .unwrap()
        .collect::<Result<Vec<_>, _>>()
        .unwrap();
    assert_eq!(changes.len(), 1);
    assert_eq!(changes[0].tablet, tablet);
    assert_eq!(
        changes[0].rows,
        vec![
            ChangedRow {
                sequence: 1,
                key: key.to_vec(),
                data: RowData::Value(b"after".to_vec()),
                dml: Some(Dml::Update {
                    before: b"before".to_vec()
                }),
            },
            ChangedRow {
                sequence: 2,
                key: b"removed".to_vec(),
                data: RowData::Delete(Some(b"stored key".to_vec())),
                dml: Some(Dml::Delete {
                    before: b"old row".to_vec()
                }),
            },
        ]
    );
    stream.acknowledge(ChangeEvent::Commit(second)).unwrap();
    assert_eq!(stream.poll(version, budget), Ok(ChangePoll::CaughtUp));
    assert_eq!(
        read_row(&recovered, &recovered.admit_read().unwrap()),
        new_values
    );
    assert_eq!(
        recovered.outcome(writer_id).unwrap(),
        Some(Outcome::Committed { version })
    );
    let new_snapshot = recovered.admit_read().unwrap();
    let changed = || {
        Some(PointChange {
            value: Some(b"after".to_vec()),
            version: VisibleVersion::Committed { version },
        })
    };
    assert_eq!(
        recovered
            .read_changes(&new_snapshot, tablet, &[b"discard", key, b"removed", key])
            .unwrap(),
        vec![
            None,
            changed(),
            Some(PointChange {
                value: None,
                version: VisibleVersion::Committed { version },
            }),
            changed(),
        ]
    );
    let first = recovered
        .scan_changes(&new_snapshot, tablet, first_page())
        .unwrap();
    assert_eq!(
        first,
        vec![ScanChange {
            key: b"removed".to_vec(),
            value: None,
            version: VisibleVersion::Committed { version },
        }]
    );
    let second = recovered
        .scan_changes(
            &new_snapshot,
            tablet,
            ScanRange {
                lower: Excluded(&first[0].key),
                ..first_page()
            },
        )
        .unwrap();
    assert_eq!(
        second,
        vec![ScanChange {
            key: key.to_vec(),
            value: Some(b"after".to_vec()),
            version: VisibleVersion::Committed { version },
        }]
    );
    assert_eq!(
        recovered.scan(&new_snapshot, tablet, first_page()).unwrap()[0].key,
        key
    );
    assert_eq!(
        recovered
            .scan_changes(
                &new_snapshot,
                tablet,
                ScanRange {
                    upper: Excluded(&second[0].key),
                    reverse: true,
                    ..first_page()
                },
            )
            .unwrap(),
        first
    );
}

#[test]
fn rust_caller_checks_committed_base_before_inserting() {
    let (dir, engine) = new_engine();
    let tablet = TabletId(17);
    let key = b"physical";
    let other_key = b"new";
    let rejected_key = b"rejected";
    let baseline = engine.begin(Isolation::ReadCommitted).unwrap();
    let upper_version = engine.commit(&baseline).unwrap();
    let base = InsertBase {
        upper_version,
        physical_after: 0,
        physical_through: 0,
        rows: &[BaseRow::Absent, BaseRow::Present],
    };
    let batch = [
        Mutation::put(other_key, b"second row"),
        Mutation::put(key, b"replacement"),
    ];

    let writer = engine.begin(Isolation::ReadCommitted).unwrap();
    let rejected = [Mutation::put(rejected_key, b"must not be staged"), batch[1]];
    assert_eq!(
        engine.insert_batch_with_base(&writer, tablet, &rejected, base),
        Err(Error::DuplicateKey { row: 1 })
    );
    let own = engine.snapshot(Some(&writer)).unwrap();
    assert_eq!(
        engine
            .read_changes(&own, tablet, &[rejected_key, key])
            .unwrap(),
        vec![None, None]
    );

    let statement = engine.begin_statement(&writer).unwrap();
    let deletion = [Mutation::delete(key)];
    engine.write_batch(&writer, tablet, &deletion).unwrap();
    engine
        .insert_batch_with_base(&writer, tablet, &batch, base)
        .unwrap();
    engine.end_statement(&writer, &statement, true).unwrap();
    assert_eq!(
        engine.insert_batch_with_base(&writer, tablet, &batch, base),
        Err(Error::DuplicateKey { row: 1 })
    );

    let reader = engine.begin_read_only(Isolation::RepeatableRead).unwrap();
    let stale_writer = engine.begin(Isolation::RepeatableRead).unwrap();
    let owner = engine.begin(Isolation::ReadCommitted).unwrap();
    engine.write_batch(&owner, tablet, &deletion).unwrap();
    assert_eq!(
        engine.insert_batch_with_base(&writer, tablet, &batch, base),
        Err(Error::Conflict)
    );
    let deleted_at = engine.commit(&owner).unwrap();
    assert_eq!(
        engine.insert_batch_with_base(
            &stale_writer,
            tablet,
            &batch[..1],
            InsertBase {
                upper_version: deleted_at,
                physical_after: 0,
                physical_through: 0,
                rows: &[BaseRow::Absent],
            },
        ),
        Err(Error::PhysicalMergeRequired)
    );
    engine.abort(&stale_writer).unwrap();
    assert_eq!(
        engine.insert_batch_with_base(
            &writer,
            tablet,
            &batch,
            InsertBase {
                upper_version: deleted_at,
                ..base
            },
        ),
        Err(Error::PhysicalMergeRequired)
    );

    engine
        .insert_batch_with_base(&writer, tablet, &batch, base)
        .unwrap();
    let writer_id = writer.id();
    let version = engine.commit(&writer).unwrap();
    let snapshot = engine.snapshot(Some(&reader)).unwrap();
    assert_eq!(
        engine
            .read_changes(&snapshot, tablet, &[other_key, key])
            .unwrap(),
        vec![None, None]
    );
    engine.abort(&reader).unwrap();
    drop(engine);

    let recovered = Engine::recover(Stream::open(dir.0.to_str().unwrap())).unwrap();
    let snapshot = recovered.admit_read().unwrap();
    assert_eq!(
        recovered
            .read_batch(&snapshot, tablet, &[other_key, key, rejected_key])
            .unwrap(),
        vec![
            Some(b"second row".to_vec()),
            Some(b"replacement".to_vec()),
            None
        ]
    );
    assert_eq!(
        recovered.outcome(writer_id).unwrap(),
        Some(Outcome::Committed { version })
    );
}

#[test]
fn rust_statement_rolls_back_all_tablets_on_duplicate() {
    let (dir, engine) = new_engine();
    let table = TabletId(20);
    let index = TabletId(21);
    let row = Mutation::insert(b"id", b"record");
    let index_row = Mutation::insert(b"unique", b"id");
    let writer = engine.begin(Isolation::ReadCommitted).unwrap();
    let abandoned = engine.begin_statement(&writer).unwrap();
    let base = InsertBase {
        upper_version: 0,
        physical_after: 0,
        physical_through: 0,
        rows: &[BaseRow::Present],
    };
    engine
        .insert_statement_batch(&writer, &abandoned, table, &[row], None)
        .unwrap();
    assert_eq!(
        engine.insert_statement_batch(&writer, &abandoned, index, &[index_row], Some(base)),
        Err(Error::DuplicateKey { row: 0 })
    );
    engine.end_statement(&writer, &abandoned, true).unwrap();
    assert_eq!(
        engine.insert_statement_batch(&writer, &abandoned, table, &[row], None),
        Err(Error::InvalidStatement)
    );
    let own = engine.snapshot(Some(&writer)).unwrap();
    assert_eq!(
        engine.read_batch(&own, table, &[b"id"]).unwrap(),
        vec![None]
    );

    let accepted = engine.begin_statement(&writer).unwrap();
    engine
        .insert_statement_batch(&writer, &accepted, table, &[row], None)
        .unwrap();
    engine
        .insert_statement_batch(&writer, &accepted, index, &[index_row], None)
        .unwrap();
    engine.end_statement(&writer, &accepted, false).unwrap();
    assert_eq!(
        engine.insert_statement_batch(&writer, &accepted, table, &[row], None),
        Err(Error::InvalidStatement)
    );
    let before = engine.admit_read().unwrap();
    engine.commit(&writer).unwrap();
    for (tablet, key) in [(table, b"id".as_slice()), (index, b"unique".as_slice())] {
        assert_eq!(
            engine.read_batch(&before, tablet, &[key]).unwrap(),
            vec![None]
        );
    }
    drop(engine);
    let recovered = Engine::recover(Stream::open(dir.0.to_str().unwrap())).unwrap();
    let after = recovered.admit_read().unwrap();
    assert_eq!(
        recovered.read_batch(&after, table, &[b"id"]).unwrap(),
        vec![Some(b"record".to_vec())]
    );
    assert_eq!(
        recovered.read_batch(&after, index, &[b"unique"]).unwrap(),
        vec![Some(b"id".to_vec())]
    );
}

#[test]
fn rust_outcome_reclamation_preserves_rows_live_handles_and_recovery() {
    let (dir, engine) = new_engine();
    let tablet = TabletId(30);
    let held = engine.begin(Isolation::ReadCommitted).unwrap();
    let stale = engine.snapshot(Some(&held)).unwrap();
    let held_version = engine.commit(&held).unwrap();

    let visible = engine.begin(Isolation::ReadCommitted).unwrap();
    engine
        .write_batch(&visible, tablet, &[Mutation::put(b"keep", b"value")])
        .unwrap();
    let visible_id = visible.id();
    let visible_version = engine.commit(&visible).unwrap();
    drop(visible);
    let read = engine.admit_read().unwrap();

    let aborted = engine.begin(Isolation::ReadCommitted).unwrap();
    let aborted_id = aborted.id();
    engine
        .write_batch(&aborted, tablet, &[Mutation::put(b"aborted", b"value")])
        .unwrap();
    engine.abort(&aborted).unwrap();
    drop(aborted);
    let active = engine.begin(Isolation::ReadCommitted).unwrap();
    let active_id = active.id();
    drop(active);

    let held_id = held.id();
    let before = TxId(active_id.0 + 1);
    let step = engine
        .reclaim_outcomes(held_id..before, NonZeroUsize::MIN)
        .unwrap();
    assert_eq!(step.removed, 0);
    assert_eq!(step.next, Some(visible_id));
    assert_eq!(engine.commit(&held), Ok(held_version));
    assert_eq!(
        engine.transaction_outcome(&held),
        Ok(Outcome::Committed {
            version: held_version
        })
    );
    drop(held);

    let budget = NonZeroUsize::new(8).unwrap();
    let step = engine.reclaim_outcomes(held_id..before, budget).unwrap();
    assert_eq!(step.removed, 1);
    assert_eq!(step.next, None);
    assert_eq!(engine.outcome(held_id), Ok(None));
    assert_eq!(engine.outcome(aborted_id), Ok(Some(Outcome::Aborted)));
    assert_eq!(engine.outcome(active_id), Ok(Some(Outcome::Active)));
    assert_eq!(
        engine.read_batch(&stale, tablet, &[b"keep"]),
        Err(Error::InvalidSnapshot)
    );

    engine.checkpoint().unwrap();
    let step = engine.reclaim_outcomes(held_id..before, budget).unwrap();
    assert_eq!(step.removed, 1);
    assert_eq!(engine.outcome(aborted_id), Ok(None));
    assert_eq!(
        engine.outcome(visible_id),
        Ok(Some(Outcome::Committed {
            version: visible_version
        }))
    );
    assert_eq!(
        engine.read_batch(&read, tablet, &[b"keep", b"aborted"]),
        Ok(vec![Some(b"value".to_vec()), None])
    );

    let checkpoint = engine.checkpoint().unwrap();
    drop(engine);
    let reopened =
        Engine::recover_from_checkpoint(Stream::open(dir.0.to_str().unwrap()), checkpoint.bytes())
            .unwrap();
    assert_eq!(reopened.outcome(held_id), Ok(None));
    assert_eq!(reopened.outcome(aborted_id), Ok(None));
    assert_eq!(reopened.outcome(active_id), Ok(Some(Outcome::Aborted)));
    assert_eq!(
        reopened
            .reclaim_outcomes(visible_id..active_id, budget)
            .unwrap()
            .removed,
        0
    );
    assert_eq!(
        reopened.read_batch(&reopened.admit_read().unwrap(), tablet, &[b"keep"]),
        Ok(vec![Some(b"value".to_vec())])
    );
    let next = reopened.begin(Isolation::ReadCommitted).unwrap();
    assert!(next.id() >= before);
    reopened.abort(&next).unwrap();
    drop(next);
    drop(reopened);

    let from_wal = Engine::recover(Stream::open(dir.0.to_str().unwrap())).unwrap();
    assert_eq!(
        from_wal
            .reclaim_outcomes(visible_id..active_id, budget)
            .unwrap()
            .removed,
        0
    );
    assert_eq!(
        from_wal.read_batch(&from_wal.admit_read().unwrap(), tablet, &[b"keep"]),
        Ok(vec![Some(b"value".to_vec())])
    );
}

#[test]
fn rust_savepoint_and_statement_rollback_discard_staged_tablet_effects() {
    let (_dir, engine) = new_engine();
    let engine = Arc::new(engine);
    let tablet = TabletId(7);
    let tx = engine.begin(Isolation::ReadCommitted).unwrap();
    let stage = |payload: &[u8]| {
        engine.stage_storage_effect(
            &tx,
            StorageEffect {
                kind: EffectKind::CreateTablets,
                payload,
            },
        )
    };
    let discarded = vec![42; wal::MAX_LOG_BODY_SIZE / 2];
    stage(b"first").unwrap();
    engine.savepoint_named(&tx, b"keep").unwrap();
    stage(&discarded).unwrap();
    assert_eq!(stage(&discarded), Err(Error::InvalidBatch));
    engine.rollback_to_named(&tx, b"keep").unwrap();

    let statement = engine.begin_statement(&tx).unwrap();
    stage(&discarded).unwrap();
    engine
        .write_statement_batch(
            &tx,
            &statement,
            tablet,
            &[Mutation::insert(b"rolled-back", b"discard")],
        )
        .unwrap();
    engine.end_statement(&tx, &statement, true).unwrap();
    stage(&discarded).unwrap();
    engine.rollback_to_named(&tx, b"keep").unwrap();
    stage(b"second").unwrap();
    engine
        .insert_batch(&tx, tablet, &[Mutation::insert(b"published", b"catalog")])
        .unwrap();

    let CommitProgress::Install(receipt) = engine.commit_with_storage(&tx).unwrap() else {
        panic!("missing Tablet installation receipt");
    };
    let effects: Vec<_> = receipt
        .effects()
        .iter()
        .map(|effect| effect.payload.as_ref())
        .collect();
    assert_eq!(effects, [b"first".as_slice(), b"second".as_slice()]);
    receipt.publish().unwrap();
    let snapshot = engine.admit_read().unwrap();
    assert_eq!(
        engine
            .read_batch(&snapshot, tablet, &[b"rolled-back", b"published"])
            .unwrap(),
        vec![None, Some(b"catalog".to_vec())],
    );

    let row_only = engine.begin(Isolation::ReadCommitted).unwrap();
    let statement = engine.begin_statement(&row_only).unwrap();
    engine
        .stage_storage_effect(
            &row_only,
            StorageEffect {
                kind: EffectKind::CreateTablets,
                payload: b"abandoned",
            },
        )
        .unwrap();
    engine.end_statement(&row_only, &statement, true).unwrap();
    assert!(matches!(
        engine.commit_with_storage(&row_only),
        Ok(CommitProgress::Published(_))
    ));
}

#[test]
fn restart_aborts_catalog_writes_with_only_staged_tablet_effects() {
    let (dir, engine) = new_engine();
    let tx = engine.begin(Isolation::ReadCommitted).unwrap();
    let tablet = TabletId(7);
    engine
        .insert_batch(&tx, tablet, &[Mutation::insert(b"catalog", b"new schema")])
        .unwrap();
    engine
        .stage_storage_effect(
            &tx,
            StorageEffect {
                kind: EffectKind::CreateTablets,
                payload: b"new tablet",
            },
        )
        .unwrap();
    let checkpoint = engine.checkpoint().unwrap();
    drop(engine);

    let wal = Stream::open(dir.0.to_str().unwrap());
    let reopened = Engine::recover_from_checkpoint(wal, checkpoint.bytes()).unwrap();
    assert_eq!(reopened.outcome(tx.id()).unwrap(), Some(Outcome::Aborted));
    let snapshot = reopened.admit_read().unwrap();
    assert_eq!(
        reopened.read_batch(&snapshot, tablet, &[b"catalog"]).unwrap(),
        vec![None],
    );
}

#[test]
fn tablet_removal_serializes_with_writes_and_survives_replay_and_checkpoint() {
    let (dir, engine) = new_engine();
    let engine = Arc::new(engine);
    let tablet = TabletId(73);
    let writer = engine.begin(Isolation::ReadCommitted).unwrap();
    engine
        .insert_batch(&writer, tablet, &[Mutation::insert(b"key", b"before")])
        .unwrap();
    let drop_tx = engine.begin(Isolation::ReadCommitted).unwrap();
    assert_eq!(
        engine.stage_tablet_removal(&drop_tx, &[tablet]),
        Err(Error::Conflict)
    );
    let inserted_at = engine.commit(&writer).unwrap();
    let old = engine.admit_read().unwrap();
    engine.stage_tablet_removal(&drop_tx, &[tablet]).unwrap();
    let other = engine.begin(Isolation::ReadCommitted).unwrap();
    assert_eq!(
        engine.insert_batch(&other, tablet, &[Mutation::insert(b"other", b"blocked")]),
        Err(Error::Conflict)
    );
    engine.abort(&other).unwrap();

    let CommitProgress::Install(receipt) = engine.commit_with_storage(&drop_tx).unwrap() else {
        panic!("missing Tablet removal receipt");
    };
    assert_eq!(
        receipt.effects()[0]
            .removed_tablets()
            .unwrap()
            .collect::<Vec<_>>(),
        vec![tablet],
    );
    let removed_at = receipt.publish().unwrap();
    assert_eq!(
        engine.read_batch(&old, tablet, &[b"key"]).unwrap(),
        vec![Some(b"before".to_vec())],
    );
    assert_eq!(engine.oldest_readable_version(), Ok(inserted_at));
    let current = engine.admit_read().unwrap();
    assert_eq!(
        engine.read_batch(&current, tablet, &[b"key"]).unwrap(),
        vec![None]
    );
    let following = engine.begin(Isolation::ReadCommitted).unwrap();
    assert_eq!(
        engine.insert_batch(&following, tablet, &[Mutation::insert(b"key", b"after")]),
        Err(Error::StaleWrite),
    );
    engine.abort(&following).unwrap();
    drop(current);
    drop(old);
    drop(engine);

    let wal = Stream::open(dir.0.to_str().unwrap());
    let mut recovery = Recovery::open(wal.clone(), None).unwrap();
    let progress = wal.progress().unwrap();
    let mut cursor = wal.cursor(progress.base_lsn, false);
    while cursor.next(progress.end_scn).unwrap() == Next::Entry {
        let applied = recovery.apply_record(cursor.lsn(), cursor.scn(), cursor.payload());
        if cursor.scn() == removed_at {
            assert_eq!(applied, Err(Error::EffectsPending));
            recovery.acknowledge_effect_commit(cursor.lsn()).unwrap();
        } else {
            applied.unwrap();
        }
    }
    recovery.seal(progress.end_lsn).unwrap();
    let engine = recovery.promote().unwrap();
    let checkpoint = engine.checkpoint().unwrap();
    drop(engine);
    let engine = Engine::recover_from_checkpoint(wal, checkpoint.bytes()).unwrap();
    let tx = engine.begin(Isolation::ReadCommitted).unwrap();
    assert_eq!(
        engine.insert_batch(&tx, tablet, &[Mutation::insert(b"key", b"after")]),
        Err(Error::StaleWrite),
    );
    let snapshot = engine.admit_read().unwrap();
    assert_eq!(
        engine.read_batch(&snapshot, tablet, &[b"key"]).unwrap(),
        vec![None]
    );
}

#[test]
fn change_destination_and_checkpoint_share_a_wal_decision() {
    const PATH_ENV: &str = "TRANSACTION_TEST_CHANGE_DESTINATION_WAL";
    const COMMIT_ENV: &str = "TRANSACTION_TEST_CHANGE_DESTINATION_COMMIT";
    const INTERRUPTED: i32 = 42;
    let source = TabletId(20);
    let index = TabletId(21);
    let progress = ChangeCheckpointKey { tablet: TabletId(22), key: b"index" };
    let open = |path: &str| {
        let wal = Stream::open(path);
        let engine = Engine::recover(wal.clone()).unwrap();
        (engine, wal)
    };
    let read_index = |snapshot: &Snapshot| {
        snapshot.reader().read_batch(snapshot, index, &[b"index row"]).unwrap().pop().unwrap()
    };

    if let Ok(path) = std::env::var(PATH_ENV) {
        let (engine, wal) = open(&path);
        let old = engine.snapshot(None).unwrap();
        let stale_tx = engine.begin(Isolation::ReadCommitted).unwrap();
        let stale_statement = engine.begin_statement(&stale_tx).unwrap();
        let mut feed = ChangeStream::open(wal, ChangeCheckpoint::default()).unwrap();
        let budget = NonZeroUsize::new(32).unwrap();
        let ChangePoll::Ready(ChangeEvent::Commit(commit)) = feed.poll(u64::MAX, budget).unwrap() else {
            panic!("source commit disappeared");
        };
        let changes = feed.dispatch_commit(commit).unwrap();
        let batch = changes.changes().next().unwrap().unwrap();
        assert_eq!(batch.tablet, source);
        let RowData::Value(value) = &batch.rows[0].data else {
            panic!("source row disappeared");
        };
        let position = feed.checkpoint_after_batch(NonZeroUsize::MIN, commit).unwrap();

        let tx = engine.begin(Isolation::ReadCommitted).unwrap();
        let statement = engine.begin_statement(&tx).unwrap();
        engine.insert_statement_batch(
            &tx, &statement, index, &[Mutation::insert(b"index row", value)], None,
        ).unwrap();
        progress.stage(&engine, &tx, &statement, None, &position).unwrap();
        engine.end_statement(&tx, &statement, false).unwrap();
        if std::env::var_os(COMMIT_ENV).is_some() {
            engine.commit(&tx).unwrap();
            let current = engine.snapshot(None).unwrap();
            assert_eq!(progress.load(&current), Ok(Some(position.position())));
            assert_eq!(read_index(&current).as_deref(), Some(value.as_slice()));
            assert_eq!(
                progress.stage(&engine, &stale_tx, &stale_statement, None, &position),
                Err(Error::StaleWrite)
            );
        }
        assert_eq!(progress.load(&old), Ok(None));
        assert_eq!(read_index(&old), None);
        // Exit with no cleanup and no source acknowledgement. Redo is already
        // durable in both branches, and only one branch has a durable decision.
        process::exit(INTERRUPTED);
    }

    let (directory, engine) = new_engine();
    let path = directory.0.to_str().unwrap();
    let tx = engine.begin(Isolation::ReadCommitted).unwrap();
    engine.insert_batch(&tx, source, &[Mutation::insert(b"data row", b"vector")]).unwrap();
    let source_version = engine.commit(&tx).unwrap();
    drop((tx, engine));

    let interrupt = |commit| {
        let mut child = Command::new(std::env::current_exe().unwrap());
        child.args(["--exact", "change_destination_and_checkpoint_share_a_wal_decision"])
            .env(PATH_ENV, path)
            .env_remove(COMMIT_ENV);
        if commit {
            child.env(COMMIT_ENV, "1");
        }
        assert_eq!(child.status().unwrap().code(), Some(INTERRUPTED));
    };

    interrupt(false);
    let (engine, _) = open(path);
    let snapshot = engine.snapshot(None).unwrap();
    assert_eq!(progress.load(&snapshot), Ok(None));
    assert_eq!(read_index(&snapshot), None);
    drop((snapshot, engine));

    interrupt(true);
    let (engine, wal) = open(path);
    let snapshot = engine.snapshot(None).unwrap();
    let saved = progress.load(&snapshot).unwrap().unwrap();
    assert_eq!(read_index(&snapshot).as_deref(), Some(b"vector".as_slice()));
    let mut resumed = ChangeStream::open(wal, saved).unwrap();
    let ChangePoll::Ready(ChangeEvent::Commit(next)) =
        resumed.poll(u64::MAX, NonZeroUsize::new(32).unwrap()).unwrap()
    else {
        panic!("destination commit disappeared");
    };
    assert!(next.version > source_version);
    assert_eq!(resumed.changes().unwrap().next().unwrap().unwrap().tablet, index);
    let applied = resumed.dispatch_commit(next).unwrap();
    let proposal = resumed.checkpoint_after_batch(NonZeroUsize::MIN, applied.commit()).unwrap();

    let tx = engine.begin(Isolation::ReadCommitted).unwrap();
    let statement = engine.begin_statement(&tx).unwrap();
    assert_eq!(progress.stage(&engine, &tx, &statement, None, &proposal), Err(Error::Conflict));
    engine.end_statement(&tx, &statement, true).unwrap();
    engine.abort(&tx).unwrap();

    let image = engine.checkpoint().unwrap();
    drop((snapshot, proposal, applied, resumed, engine));
    let engine = Engine::recover_from_checkpoint(Stream::open(path), image.bytes()).unwrap();
    let snapshot = engine.snapshot(None).unwrap();
    assert_eq!(progress.load(&snapshot), Ok(Some(saved)));
    assert_eq!(read_index(&snapshot).as_deref(), Some(b"vector".as_slice()));
}

#[test]
fn change_bootstrap_seeds_visible_rows_and_preserves_the_open_writer() {
    let (directory, engine) = new_engine();
    let source = TabletId(30);
    let target = TabletId(31);
    let progress = ChangeCheckpointKey { tablet: TabletId(32), key: b"bootstrap" };

    let seed = engine.begin(Isolation::ReadCommitted).unwrap();
    engine.insert_batch(&seed, source, &[Mutation::insert(b"row", b"before")]).unwrap();
    engine.commit(&seed).unwrap();
    let historical = engine.begin(Isolation::ReadCommitted).unwrap();
    engine.insert_batch(&historical, source, &[Mutation::insert(b"seed-only", b"published")]).unwrap();
    let open_writer = engine.begin(Isolation::ReadCommitted).unwrap();
    engine.write_batch(
        &open_writer, source, &[Mutation::update(b"row", b"after", b"before")],
    ).unwrap();

    engine.commit(&historical).unwrap();
    let bootstrap = engine.bootstrap_change_stream(&[]).unwrap();
    let start = bootstrap.checkpoint();
    assert!(start.replay_lsn < start.delivered_through_lsn);
    let source_row = engine.read_batch(bootstrap.snapshot(), source, &[b"row", b"seed-only"]).unwrap();
    assert_eq!(source_row[0].as_deref(), Some(b"before".as_slice()));
    assert_eq!(source_row[1].as_deref(), Some(b"published".as_slice()));

    let copy = engine.begin(Isolation::ReadCommitted).unwrap();
    let statement = engine.begin_statement(&copy).unwrap();
    engine.insert_statement_batch(
        &copy,
        &statement,
        target,
        &[
            Mutation::insert(b"row", source_row[0].as_deref().unwrap()),
            Mutation::insert(b"seed-only", source_row[1].as_deref().unwrap()),
        ],
        None,
    ).unwrap();
    progress.initialize(&engine, &copy, &statement, &bootstrap).unwrap();
    engine.end_statement(&copy, &statement, false).unwrap();
    engine.commit(&copy).unwrap();
    let live = bootstrap.into_stream();
    let source_version = engine.commit(&open_writer).unwrap();
    drop((live, seed, open_writer, copy, engine));

    let wal = Stream::open(directory.0.to_str().unwrap());
    let engine = Engine::recover(wal.clone()).unwrap();
    let snapshot = engine.snapshot(None).unwrap();
    assert_eq!(progress.load(&snapshot), Ok(Some(start)));
    let copied = engine.read_batch(&snapshot, target, &[b"row"]).unwrap();
    assert_eq!(copied[0].as_deref(), Some(b"before".as_slice()));

    let mut stream = ChangeStream::open(wal, start).unwrap();
    let budget = NonZeroUsize::new(128).unwrap();
    let ChangePoll::Ready(copy_event @ ChangeEvent::Commit(_)) = stream.poll(u64::MAX, budget).unwrap() else {
        panic!("destination seed commit disappeared");
    };
    assert_eq!(stream.changes().unwrap().next().unwrap().unwrap().tablet, target);
    stream.acknowledge(copy_event).unwrap();
    let ChangePoll::Ready(ChangeEvent::Commit(late)) = stream.poll(u64::MAX, budget).unwrap() else {
        panic!("commit after the bootstrap disappeared");
    };
    assert_eq!(late.version, source_version);
    let row = stream.changes().unwrap().next().unwrap().unwrap().rows.remove(0);
    assert_eq!(row.dml, Some(Dml::Update { before: b"before".to_vec() }));
    assert_eq!(row.data, RowData::Value(b"after".to_vec()));
}

#[test]
fn ordered_workers_stage_progress_after_the_prior_batch_commits() {
    let (directory, engine) = new_engine();
    let source = TabletId(40);
    let target = TabletId(41);
    let progress = ChangeCheckpointKey { tablet: TabletId(42), key: b"ordered-workers" };
    for key in [b"first".as_slice(), b"second".as_slice()] {
        let tx = engine.begin(Isolation::ReadCommitted).unwrap();
        engine.insert_batch(&tx, source, &[Mutation::insert(key, key)]).unwrap();
        engine.commit(&tx).unwrap();
    }
    let wal = Stream::open(directory.0.to_str().unwrap());
    let mut feed = ChangeStream::open(wal, ChangeCheckpoint::default()).unwrap();
    let budget = NonZeroUsize::new(128).unwrap();
    let mut dispatched = Vec::new();
    for _ in 0..2 {
        let ChangePoll::Ready(ChangeEvent::Commit(commit)) = feed.poll(u64::MAX, budget).unwrap() else {
            panic!("missing committed source batch");
        };
        dispatched.push(feed.dispatch_commit(commit).unwrap());
    }

    let stage_rows = |changes: &transaction::CommittedChanges| {
        let rows = changes.changes().next().unwrap().unwrap();
        let row = &rows.rows[0];
        let RowData::Value(value) = &row.data else { panic!("missing value") };
        let tx = engine.begin(Isolation::ReadCommitted).unwrap();
        let statement = engine.begin_statement(&tx).unwrap();
        engine.insert_statement_batch(
            &tx, &statement, target, &[Mutation::insert(&row.key, value)], None,
        ).unwrap();
        (tx, statement)
    };
    let (first, first_rows) = stage_rows(&dispatched[0]);
    let (second, second_rows) = stage_rows(&dispatched[1]);

    engine.end_statement(&first, &first_rows, false).unwrap();
    let first_progress = engine.begin_statement(&first).unwrap();
    let first_batch = feed.checkpoint_after_batch(NonZeroUsize::MIN, dispatched[0].commit()).unwrap();
    progress.stage(&engine, &first, &first_progress, None, &first_batch).unwrap();
    engine.end_statement(&first, &first_progress, false).unwrap();
    engine.commit(&first).unwrap();
    feed.acknowledge_batch(&first_batch).unwrap();

    let saved = Some(first_batch.position());
    let second_batch = feed.checkpoint_after_batch(NonZeroUsize::MIN, dispatched[1].commit()).unwrap();
    assert_eq!(
        progress.stage(&engine, &second, &second_rows, saved, &second_batch),
        Err(Error::Conflict)
    );
    engine.end_statement(&second, &second_rows, false).unwrap();
    let second_progress = engine.begin_statement(&second).unwrap();
    progress.stage(&engine, &second, &second_progress, saved, &second_batch).unwrap();
    engine.end_statement(&second, &second_progress, false).unwrap();
    engine.commit(&second).unwrap();

    let snapshot = engine.snapshot(None).unwrap();
    assert_eq!(
        engine.read_batch(&snapshot, target, &[b"first", b"second"]).unwrap(),
        vec![Some(b"first".to_vec()), Some(b"second".to_vec())]
    );
    assert_eq!(progress.load(&snapshot), Ok(Some(second_batch.position())));
    feed.acknowledge_batch(&second_batch).unwrap();
}

#[test]
fn net_changes_keep_transaction_boundaries_and_original_before_images() {
    let (directory, engine) = new_engine();
    let tablet = TabletId(50);
    let other = TabletId(51);
    let seed = engine.begin(Isolation::ReadCommitted).unwrap();
    engine.insert_batch(&seed, tablet, &[
        Mutation::insert(b"edit", b"original"),
        Mutation::insert(b"remove", b"old"),
        Mutation::insert(b"replace", b"first"),
    ]).unwrap();
    engine.commit(&seed).unwrap();
    let bootstrap = engine.bootstrap_change_stream(&[]).unwrap();
    let start = bootstrap.checkpoint();

    let tx = engine.begin(Isolation::ReadCommitted).unwrap();
    engine.insert_batch(&tx, tablet, &[
        Mutation::insert(b"new", b"first"),
        Mutation::insert(b"temporary", b"transient"),
    ]).unwrap();
    engine.write_batch(&tx, tablet, &[
        Mutation::update(b"edit", b"intermediate", b"original"),
        Mutation::update(b"new", b"final new", b"first"),
        Mutation::update(b"remove", b"transient", b"old"),
        Mutation::delete_row(b"replace", Some(b"key"), b"first"),
        Mutation::delete_row(b"temporary", None, b"transient"),
        Mutation::put(b"untyped", b"unknown before-image"),
    ]).unwrap();
    engine.insert_batch(&tx, tablet, &[Mutation::insert(b"replace", b"last")]).unwrap();
    engine.savepoint_named(&tx, b"discard").unwrap();
    engine.write_batch(&tx, tablet, &[
        Mutation::update(b"edit", b"rolled back", b"intermediate"),
    ]).unwrap();
    engine.rollback_to_named(&tx, b"discard").unwrap();
    engine.write_batch(&tx, tablet, &[
        Mutation::update(b"edit", b"last", b"intermediate"),
        Mutation::delete_row(b"remove", Some(b"physical key"), b"transient"),
        Mutation::update(b"untyped", b"last", b"unknown before-image"),
    ]).unwrap();
    engine.insert_batch(&tx, other, &[Mutation::insert(b"edit", b"other tablet")]).unwrap();
    let version = engine.commit(&tx).unwrap();
    drop((bootstrap, engine));

    let wal = Stream::open(directory.0.to_str().unwrap());
    let mut stream = ChangeStream::open(wal, start).unwrap();
    let ChangePoll::Ready(ChangeEvent::Commit(commit)) = stream.poll(u64::MAX, NonZeroUsize::new(128).unwrap()).unwrap() else {
        panic!("missing committed changes");
    };
    assert_eq!(commit.version, version);
    let changes = stream.dispatch_commit(commit).unwrap();
    let raw: Vec<_> = changes.changes().flat_map(|batch| batch.unwrap().rows).collect();
    assert!(raw.len() > 6);
    assert!(!raw.iter().any(|row| row.data == RowData::Value(b"rolled back".to_vec())));

    let net: Vec<_> = changes.net_changes().unwrap().collect();
    assert_eq!(net, changes.net_changes().unwrap().collect::<Vec<_>>());
    let output: Vec<_> = net
        .into_iter()
        .map(|(tablet, row)| (tablet, row.key, row.dml, row.data))
        .collect();
    assert_eq!(output, vec![
        (tablet, b"edit".to_vec(), Some(Dml::Update { before: b"original".to_vec() }), RowData::Value(b"last".to_vec())),
        (tablet, b"new".to_vec(), Some(Dml::Insert), RowData::Value(b"final new".to_vec())),
        (tablet, b"remove".to_vec(), Some(Dml::Delete { before: b"old".to_vec() }), RowData::Delete(Some(b"physical key".to_vec()))),
        (tablet, b"replace".to_vec(), Some(Dml::Update { before: b"first".to_vec() }), RowData::Value(b"last".to_vec())),
        (tablet, b"untyped".to_vec(), None, RowData::Value(b"last".to_vec())),
        (other, b"edit".to_vec(), Some(Dml::Insert), RowData::Value(b"other tablet".to_vec())),
    ]);
}

#[test]
fn native_sink_reopens_the_durable_position_after_skipping_unrelated_commits() {
    let (directory, engine) = new_engine();
    let source = TabletId(60);
    let destination = TabletId(61);
    let progress = ChangeCheckpointKey {
        tablet: TabletId(62),
        key: b"index",
    };
    let budget = NonZeroUsize::new(128).unwrap();
    let poll_commit = |stream: &mut ChangeStream| {
        let ChangePoll::Ready(ChangeEvent::Commit(commit)) = stream.poll(u64::MAX, budget).unwrap()
        else {
            panic!("expected a commit");
        };
        commit
    };
    let write = |engine: &Engine, tablet, key: &[u8]| {
        let tx = engine.begin(Isolation::ReadCommitted).unwrap();
        engine
            .insert_batch(&tx, tablet, &[Mutation::insert(key, key)])
            .unwrap();
        tx
    };
    assert!(engine.resume_change_stream(progress, &[]).unwrap().is_none());

    let (mut stream, expected) = engine.open_seeded_change_stream(progress, &[]).unwrap();
    let (duplicate, loaded) = engine.open_seeded_change_stream(progress, &[]).unwrap();
    assert_eq!(loaded, expected);
    drop(duplicate);
    let first = write(&engine, source, b"first");
    let late = write(&engine, source, b"late");
    let first_version = engine.commit(&first).unwrap();

    let bootstrap_record = poll_commit(&mut stream);
    assert_eq!(stream.touched_tablets().unwrap().collect::<Vec<_>>(), [progress.tablet]);
    assert_eq!(stream.skip(ChangeEvent::Commit(bootstrap_record)), Ok(()));
    assert_eq!(
        stream.skip(ChangeEvent::Commit(bootstrap_record)),
        Err(Error::InvalidHandle),
    );
    let commit = poll_commit(&mut stream);
    assert_eq!(commit.version, first_version);
    assert_eq!(stream.touched_tablets().unwrap().collect::<Vec<_>>(), [source]);
    let lease = stream.dispatch_commit(commit).unwrap();

    let unrelated = write(&engine, destination, b"manual");
    let unrelated_version = engine.commit(&unrelated).unwrap();
    let ignored = poll_commit(&mut stream);
    assert_eq!(ignored.version, unrelated_version);
    stream.skip(ChangeEvent::Commit(ignored)).unwrap();
    let checkpoint = stream.checkpoint_after_batch(NonZeroUsize::MIN, commit).unwrap();
    assert!(checkpoint.covers_only(&lease));
    let (mut parallel, _) = engine.open_seeded_change_stream(progress, &[]).unwrap();
    let boot = poll_commit(&mut parallel);
    parallel.skip(ChangeEvent::Commit(boot)).unwrap();
    let same = poll_commit(&mut parallel);
    assert_eq!(commit, same);
    assert!(!checkpoint.covers_only(&parallel.dispatch_commit(same).unwrap()));
    drop(parallel);
    assert!(checkpoint.position().replay_lsn < checkpoint.position().delivered_through_lsn);
    assert_eq!(
        progress.load(&engine.snapshot(None).unwrap()).unwrap(),
        Some(expected),
    );

    let tx = engine.begin(Isolation::ReadCommitted).unwrap();
    let statement = engine.begin_statement(&tx).unwrap();
    for (_, row) in lease.net_changes().unwrap() {
        let RowData::Value(value) = row.data else {
            panic!("expected a row value");
        };
        engine
            .insert_statement_batch(
                &tx, &statement, destination, &[Mutation::insert(&row.key, &value)], None,
            )
            .unwrap();
    }
    progress.stage(&engine, &tx, &statement, Some(expected), &checkpoint).unwrap();
    engine.end_statement(&tx, &statement, false).unwrap();
    let destination_version = engine.commit(&tx).unwrap();
    let stored = checkpoint.position();
    let late_version = engine.commit(&late).unwrap();
    drop((checkpoint, lease, stream, engine));

    let wal = Stream::open(directory.0.to_str().unwrap());
    let engine = Engine::recover(wal).unwrap();
    let (mut resumed, actual) = engine.open_seeded_change_stream(progress, &[]).unwrap();
    assert_eq!(actual, stored);
    assert_eq!(
        engine.read_batch(&engine.snapshot(None).unwrap(), destination, &[b"first"]).unwrap(),
        vec![Some(b"first".to_vec())],
    );

    let self_write = poll_commit(&mut resumed);
    assert_eq!(self_write.version, destination_version);
    assert_eq!(
        resumed.touched_tablets().unwrap().collect::<Vec<_>>(),
        [destination, progress.tablet],
    );
    resumed.skip(ChangeEvent::Commit(self_write)).unwrap();
    let discovered_late = poll_commit(&mut resumed);
    assert_eq!(discovered_late.version, late_version);
    assert_eq!(resumed.changes().unwrap().next().unwrap().unwrap().rows[0].key, b"late");
    drop(resumed);

    engine.forget_change_stream(progress).unwrap();
    assert!(engine.resume_change_stream(progress, &[]).unwrap().is_none());
    engine.forget_change_stream(progress).unwrap();
    let (_, new_generation) = engine.open_seeded_change_stream(progress, &[]).unwrap();
    assert!(new_generation.delivered_through_lsn > stored.delivered_through_lsn);
}

#[test]
fn skipped_commits_release_wal_only_after_durable_scan_progress() {
    let (directory, wal) = new_wal();
    let engine = Engine::recover(wal.clone()).unwrap();
    let unrelated = TabletId(70);
    let source = TabletId(71);
    let progress = ChangeCheckpointKey {
        tablet: TabletId(72),
        key: b"scan",
    };
    let (mut stream, initial) = engine.open_seeded_change_stream(progress, &[]).unwrap();
    let pending = engine.begin(Isolation::ReadCommitted).unwrap();
    engine
        .insert_batch(&pending, source, &[Mutation::insert(b"retained", b"value")])
        .unwrap();
    let payload = vec![1; 3 * 1024 * 1024];
    for _ in 0..6 {
        let tx = engine.begin(Isolation::ReadCommitted).unwrap();
        engine
            .write_batch(&tx, unrelated, &[Mutation::put(b"unrelated", &payload)])
            .unwrap();
        engine.commit(&tx).unwrap();
    }

    let budget = NonZeroUsize::new(128).unwrap();
    loop {
        match stream.poll(u64::MAX, budget).unwrap() {
            ChangePoll::Ready(event @ ChangeEvent::Commit(_)) => {
                assert!(stream.touched_tablets().unwrap().all(|tablet| tablet != source));
                assert_eq!(
                    engine.checkpoint_change_scan(progress, &mut stream, initial),
                    Err(Error::InvalidHandle),
                );
                stream.skip(event).unwrap();
            }
            ChangePoll::Yielded => (),
            ChangePoll::CaughtUp => break,
            other => panic!("unexpected delivery: {other:?}"),
        }
    }
    assert!(stream.checkpoint().unwrap().delivered_through_lsn > wal::BLOCK_SIZE);
    assert_eq!(engine.checkpoint_change_scan(progress, &mut stream, initial), Ok(initial));
    assert_eq!(wal.set_base_lsn(wal::BLOCK_SIZE).unwrap().base_lsn, 0);

    let committed = engine.commit(&pending).unwrap();
    let ChangePoll::Ready(event @ ChangeEvent::Commit(commit)) =
        stream.poll(u64::MAX, budget).unwrap()
    else {
        panic!("the old redo must still be available");
    };
    assert_eq!(commit.version, committed);
    assert_eq!(stream.touched_tablets().unwrap().collect::<Vec<_>>(), [source]);
    assert_eq!(
        stream.changes().unwrap().next().unwrap().unwrap().rows[0].key,
        b"retained",
    );
    stream.skip(event).unwrap();
    let durable = engine.checkpoint_change_scan(progress, &mut stream, initial).unwrap();
    assert!(durable.replay_lsn >= wal::BLOCK_SIZE);
    assert_eq!(
        engine.checkpoint_change_scan(progress, &mut stream, initial),
        Err(Error::Conflict),
    );
    assert_eq!(progress.load(&engine.admit_read().unwrap()).unwrap(), Some(durable));
    let image = engine.checkpoint().unwrap();
    assert_eq!(wal.set_base_lsn(wal::BLOCK_SIZE).unwrap().base_lsn, wal::BLOCK_SIZE);

    drop((stream, engine, wal));
    let wal = Stream::open(directory.0.to_str().unwrap());
    let engine = Engine::recover_from_checkpoint(wal, image.bytes()).unwrap();
    let (mut stream, resumed) = engine.resume_change_stream(progress, &[]).unwrap().unwrap();
    assert_eq!(resumed, durable);
    let ChangePoll::Ready(event @ ChangeEvent::Commit(_)) = stream.poll(u64::MAX, budget).unwrap() else {
        panic!("expected only the metadata write that persisted the position");
    };
    assert_eq!(stream.touched_tablets().unwrap().collect::<Vec<_>>(), [progress.tablet]);
    stream.skip(event).unwrap();
    assert_eq!(stream.poll(u64::MAX, budget), Ok(ChangePoll::CaughtUp));
    assert_eq!(engine.checkpoint_change_scan(progress, &mut stream, durable), Ok(durable));
}

#[test]
fn seeded_change_stream_recovers_the_catalog_at_the_delivery_boundary() {
    use std::num::NonZeroU64;

    let (directory, engine) = new_engine();
    let engine = Arc::new(engine);
    let tablet = TabletId(73);
    let progress = ChangeCheckpointKey {
        tablet: TabletId(74),
        key: b"catalog",
    };
    let publish_catalog = |version| {
        let tx = engine.begin(Isolation::ReadCommitted).unwrap();
        let change = StorageEffect::schema_change(NonZeroU64::new(version).unwrap());
        engine.stage_storage_effect(
            &tx,
            StorageEffect { kind: change.kind, payload: change.payload.as_slice() },
        ).unwrap();
        let CommitProgress::Install(receipt) = engine.commit_with_storage(&tx).unwrap() else {
            panic!("expected an effect receipt");
        };
        receipt.publish().unwrap()
    };
    publish_catalog(100);

    let (mut stream, seed) = engine.open_seeded_change_stream(progress, &[]).unwrap();
    assert_eq!(seed.catalog_version, 100);
    let budget = NonZeroUsize::new(32).unwrap();
    let poll_commit = |stream: &mut ChangeStream| {
        let ChangePoll::Ready(ChangeEvent::Commit(commit)) = stream.poll(u64::MAX, budget).unwrap()
        else {
            panic!("expected a commit");
        };
        commit
    };
    let seed_write = poll_commit(&mut stream);
    stream.skip(ChangeEvent::Commit(seed_write)).unwrap();
    let row = engine.begin(Isolation::ReadCommitted).unwrap();
    engine.insert_batch(&row, tablet, &[Mutation::insert(b"row", b"first")]).unwrap();
    let first_version = engine.commit(&row).unwrap();
    let ddl_version = publish_catalog(200);

    let first = poll_commit(&mut stream);
    assert_eq!(first.version, first_version);
    let first_lease = stream.dispatch_commit(first).unwrap();
    let ddl = poll_commit(&mut stream);
    assert_eq!(ddl.version, ddl_version);
    assert_eq!(stream.schema_version().unwrap().map(NonZeroU64::get), Some(200));
    let before_ddl = stream.checkpoint_after_batch(NonZeroUsize::MIN, first).unwrap();
    assert_eq!(before_ddl.position().catalog_version, 100);
    stream.skip(ChangeEvent::Commit(ddl)).unwrap();
    let after_ddl = stream.checkpoint_after_batch(NonZeroUsize::MIN, first).unwrap();
    let position = after_ddl.position();
    assert_eq!(position.catalog_version, 200);

    let tx = engine.begin(Isolation::ReadCommitted).unwrap();
    let statement = engine.begin_statement(&tx).unwrap();
    progress.stage(&engine, &tx, &statement, Some(seed), &after_ddl).unwrap();
    engine.end_statement(&tx, &statement, false).unwrap();
    engine.commit(&tx).unwrap();
    stream.acknowledge_batch(&after_ddl).unwrap();
    let image = engine.checkpoint().unwrap();
    drop((before_ddl, after_ddl, first_lease, stream, engine));

    let wal = Stream::open(directory.0.to_str().unwrap());
    let engine = Engine::recover_from_checkpoint(wal, image.bytes()).unwrap();
    let (mut resumed, recovered_position) = engine.resume_change_stream(progress, &[]).unwrap().unwrap();
    assert_eq!(recovered_position, position);
    assert_eq!(engine.bootstrap_change_stream(&[]).unwrap().checkpoint().catalog_version, 200);
    let own_checkpoint = poll_commit(&mut resumed);
    assert_eq!(resumed.touched_tablets().unwrap().collect::<Vec<_>>(), [progress.tablet]);
    resumed.skip(ChangeEvent::Commit(own_checkpoint)).unwrap();
    assert_eq!(resumed.poll(u64::MAX, budget), Ok(ChangePoll::CaughtUp));
}

#[test]
fn storage_coverage_only_controls_the_index_versions_it_contains() {
    let (_dir, engine) = new_engine();
    let tablet = TabletId(21);
    let key = b"unique";
    let initial = engine.begin(Isolation::ReadCommitted).unwrap();
    engine.write_batch(&initial, tablet, &[Mutation::insert(key, b"removed")]).unwrap();
    let covered = engine.commit(&initial).unwrap();
    let candidate = [Mutation::insert(key, b"replacement")];
    let probe = InsertBase {
        upper_version: 0,
        physical_after: 0,
        physical_through: covered,
        rows: &[BaseRow::Absent],
    };

    let writer = engine.begin(Isolation::ReadCommitted).unwrap();
    engine.insert_batch_with_base(&writer, tablet, &candidate, probe).unwrap();
    engine.commit(&writer).unwrap();

    let other = engine.begin(Isolation::ReadCommitted).unwrap();
    assert_eq!(
        engine.insert_batch_with_base(&other, tablet, &candidate, probe),
        Err(Error::DuplicateKey { row: 0 })
    );
    engine.abort(&other).unwrap();
}
