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
    ops::Bound::{Excluded, Included, Unbounded},
    path::{Path, PathBuf},
    sync::{Arc, atomic::{AtomicU64, Ordering}},
};

#[path = "test_support.rs"]
mod test_support;
use crate::{Checkpoint, TabletPublication};
use test_support::{empty_base, fixture_insert, fixture_write, replay_wal};

use wal::{BaseInfo, ImportedGroup, Next, Stream};

use crate::{
    BaseRow, InsertBase, Transaction, WriteTarget, log, txn::Decision, Engine, Error, Isolation, Mutation, Outcome, PhysicalRowVersion, Recovery, RowSource,
    ScanRange, SchemaLockMode, TabletId, TxId, VisibleVersion,
};

struct Fixture(PathBuf);

impl Fixture {
    fn new() -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let path = loop {
            let path = std::env::temp_dir().join(format!(
                "transaction-{}-{}",
                std::process::id(),
                NEXT.fetch_add(1, Ordering::Relaxed)
            ));
            match fs::create_dir(&path) {
                Ok(()) => break path,
                Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => continue,
                Err(error) => panic!("create transaction fixture: {error}"),
            }
        };
        Self(path)
    }

    fn create_wal(&self) -> Stream {
        Stream::create(
            &self.0,
            BaseInfo {
                curr_lsn: 0,
                prev_lsn: 0,
                prev_scn: 0,
                prev_log_id: 0,
                prev_accumulated_checksum: 0,
            },
            0,
        ).unwrap()
    }

    fn reopen(&self) -> Engine {
        recovery(&self.0)
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        fs::remove_dir_all(&self.0).unwrap();
    }
}

fn recovery(path: &Path) -> Engine {
    replay_wal(Stream::open(&path).unwrap(), None, &[]).unwrap()
}


fn read_deadline() -> std::time::Instant {
    std::time::Instant::now() + std::time::Duration::from_secs(60)
}

const KEY: &[u8] = b"k";
const TEST_TABLET: TabletId = TabletId(1);

fn put<'a>(key: &'a [u8], value: &'a [u8]) -> Mutation<'a> {
    Mutation::put(key, value)
}

fn read(engine: &Engine, snapshot: &crate::Snapshot) -> Option<Vec<u8>> {
    engine
        .reader().read_batch(snapshot, TEST_TABLET, &[KEY])
        .unwrap()
        .pop()
        .unwrap()
}

#[test]
fn tablet_write_barrier_waits_for_earlier_writers_and_ignores_other_tablets() {
    use crate::{TabletWriteBarrier, WriteTarget};

    let fixture = Fixture::new();
    let engine = replay_wal(fixture.create_wal(), None, &[]).unwrap();
    // The version barrier compares against the SCN of the first durable write.
    engine.set_memory_budget(0);
    let schema = |version| TabletWriteBarrier::Schema(NonZeroU64::new(version).unwrap());
    let tx = engine.begin(Isolation::ReadCommitted, false).unwrap();
    let target = WriteTarget { tablet: TEST_TABLET, schema_version: NonZeroU64::new(7) };
    assert_eq!(engine.tablet_write_blocker(TEST_TABLET, schema(8)).unwrap(), None);
    fixture_write(&engine, &tx, target, &[put(KEY, b"value")]).unwrap();
    assert_eq!(engine.tablet_write_blocker(TEST_TABLET, schema(8)).unwrap(), Some(tx.id()));
    assert_eq!(engine.tablet_write_blocker(TEST_TABLET, schema(7)).unwrap(), None);
    assert_eq!(engine.tablet_write_blocker(TabletId(2), schema(8)).unwrap(), None);
    assert_eq!(engine.tablet_write_blocker(TEST_TABLET, TabletWriteBarrier::Version(u64::MAX)).unwrap(), Some(tx.id()));
    assert_eq!(engine.tablet_write_blocker(TEST_TABLET, TabletWriteBarrier::Version(0)).unwrap(), None);
    engine.abort(&tx).unwrap();
    assert_eq!(engine.tablet_write_blocker(TEST_TABLET, schema(8)).unwrap(), None);
}

#[test]
fn parallel_update_and_delete_use_one_statement_and_recover_in_one_decision() {
    use std::sync::Arc;

    let fixture = Fixture::new();
    let engine = Arc::new(replay_wal(fixture.create_wal(), None, &[]).unwrap());
    let seed = engine.begin(Isolation::ReadCommitted, false).unwrap();
    fixture_write(&engine, &seed, TEST_TABLET, &[put(b"a", b"before"), put(b"b", b"keep")]).unwrap();
    engine.commit(&seed).unwrap();

    let tx = engine.begin(Isolation::ReadCommitted, false).unwrap();
    let input = engine.snapshot(None).unwrap();
    for rollback in [true, false] {
        let statement = engine.begin_statement(&tx).unwrap();
        let scope = engine.enable_parallel(&tx, &statement).unwrap();
        let launch = scope.register_launch(true).unwrap();
        let update = launch.open_writer().unwrap();
        let delete = launch.open_writer().unwrap();
        std::thread::scope(|threads| {
            threads.spawn(|| {
                update.write_batch(TEST_TABLET, &[put(b"a", b"after")]).unwrap();
                update.finish();
            });
            threads.spawn(|| {
                assert_eq!(delete.write_batch_count(TEST_TABLET, &[Mutation::delete(b"b")]), Ok(1));
                assert_eq!(delete.write_batch_count(TEST_TABLET, &[Mutation::delete(b"b")]), Ok(0));
                delete.finish();
            });
        });
        launch.finish();

        let read_keys = |snapshot: &crate::Snapshot| {
            engine.reader().read_batch(snapshot, TEST_TABLET, &[b"a", b"b"]).unwrap()
        };
        let before = vec![Some(b"before".to_vec()), Some(b"keep".to_vec())];
        assert_eq!(read_keys(&input), before);
        assert_eq!(read_keys(&engine.snapshot(None).unwrap()), before);
        scope.finish(rollback).unwrap();
        let expected = if rollback { before } else { vec![Some(b"after".to_vec()), None] };
        assert_eq!(read_keys(&engine.snapshot(Some(&tx)).unwrap()), expected);
    }
    engine.commit(&tx).unwrap();
    drop(input);
    drop(engine);
    let recovered = fixture.reopen();
    let view = recovered.snapshot(None).unwrap();
    assert_eq!(recovered.reader().read_batch(&view, TEST_TABLET, &[b"a", b"b"]).unwrap(),
               vec![Some(b"after".to_vec()), None]);
}

#[test]
fn parallel_writers_share_rollback_and_commit_authority() {
    use std::sync::{Arc, Barrier};

    let fixture = Fixture::new();
    let engine = Arc::new(replay_wal(fixture.create_wal(), None, &[]).unwrap());
    let tx = engine.begin(Isolation::ReadCommitted, false).unwrap();
    fixture_write(&engine, &tx, TEST_TABLET, &[put(KEY, b"prior")]).unwrap();
    let statement = engine.begin_statement(&tx).unwrap();
    let scope = engine.enable_parallel(&tx, &statement).unwrap();
    let pinned_input = engine.statement_snapshot(&statement).unwrap();
    assert_eq!(read(&engine, &pinned_input).as_deref(), Some(b"prior".as_slice()));

    let source = scope.register_launch(false).unwrap();
    assert!(matches!(source.open_writer(), Err(Error::InvalidStatement)));
    source.finish();
    let launch = scope.register_launch(true).unwrap();
    let left = launch.open_writer().unwrap();
    let right = launch.open_writer().unwrap();
    assert_eq!(engine.commit(&tx), Err(Error::InvalidStatement));
    assert_eq!(engine.end_statement(&tx, &statement, false), Err(Error::InvalidStatement));
    assert_eq!(
        engine.write_statement_batch(&tx, &statement, TEST_TABLET, &[put(b"bypass", b"forbidden")]),
        Err(Error::InvalidStatement)
    );
    let barrier = Barrier::new(2);
    std::thread::scope(|threads| {
        threads.spawn(|| {
            barrier.wait();
            left.insert_batch(TEST_TABLET, &[Mutation::insert(b"a", b"red")], empty_base(&[BaseRow::Absent])).unwrap();
            left.finish();
        });
        threads.spawn(|| {
            barrier.wait();
            right.insert_batch(TabletId(2), &[Mutation::insert(b"b", b"blue")], empty_base(&[BaseRow::Absent])).unwrap();
            right.finish();
        });
    });
    launch.finish();
    let values = |snapshot| engine.reader().read_batch(snapshot, TEST_TABLET, &[KEY, b"a"]).unwrap();
    assert_eq!(values(&pinned_input), vec![Some(b"prior".to_vec()), None]);
    assert_eq!(values(&engine.snapshot(None).unwrap()), vec![None, None]);
    scope.finish(true).unwrap();

    let statement = engine.begin_statement(&tx).unwrap();
    let scope = engine.enable_parallel(&tx, &statement).unwrap();
    let launch = scope.register_launch(true).unwrap();
    let first = launch.open_writer().unwrap();
    let second = launch.open_writer().unwrap();
    first.insert_batch(TEST_TABLET, &[Mutation::insert(b"a", b"won")], empty_base(&[BaseRow::Absent])).unwrap();
    assert_eq!(
        second.insert_batch(TEST_TABLET, &[Mutation::insert(b"a", b"lost")], empty_base(&[BaseRow::Absent])),
        Err(Error::DuplicateKey { row: 0 })
    );
    assert!(matches!(launch.open_writer(), Err(Error::InvalidStatement)));
    assert_eq!(
        first.insert_batch(TEST_TABLET, &[Mutation::insert(b"late", b"forbidden")], empty_base(&[BaseRow::Absent])),
        Err(Error::InvalidStatement)
    );
    first.finish();
    second.finish();
    launch.finish();
    assert_eq!(scope.finish(false), Err(Error::InvalidStatement));

    let statement = engine.begin_statement(&tx).unwrap();
    let scope = engine.enable_parallel(&tx, &statement).unwrap();
    let launch = scope.register_launch(true).unwrap();
    let writer = launch.open_writer().unwrap();
    writer.insert_batch(TEST_TABLET, &[Mutation::insert(b"a", b"done")], empty_base(&[BaseRow::Absent])).unwrap();
    writer.finish();
    launch.finish();
    scope.finish(false).unwrap();
    engine.commit(&tx).unwrap();
    drop(pinned_input);
    drop(engine);

    let reopened = fixture.reopen();
    let view = reopened.snapshot(None).unwrap();
    assert_eq!(
        reopened.reader().read_batch(&view, TEST_TABLET, &[KEY, b"a", b"late"]).unwrap(),
        vec![Some(b"prior".to_vec()), Some(b"done".to_vec()), None]
    );
    assert_eq!(reopened.reader().read_batch(&view, TabletId(2), &[b"b"]).unwrap(), vec![None]);
}

#[test]
fn partition_savepoint_replays_only_the_writers_interleaved_changes() {
    use std::sync::Arc;

    use crate::{ChangeCheckpoint, ChangePoll, ChangeStream};

    let fixture = Fixture::new();
    let wal = fixture.create_wal();
    let engine = Arc::new(replay_wal(wal.clone(), None, &[]).unwrap());
    let mut changes = ChangeStream::open(wal, ChangeCheckpoint::default()).unwrap();
    let txn = engine.begin(Isolation::ReadCommitted, false).unwrap();
    let statement = engine.begin_statement(&txn).unwrap();
    let parallel = engine.enable_parallel(&txn, &statement).unwrap();
    let launch = parallel.register_launch(true).unwrap();
    let mut left = launch.open_partition_writer().unwrap();
    let mut right = launch.open_partition_writer().unwrap();
    let other = TabletId(2);

    left.begin_savepoint().unwrap();
    left.insert_batch(TEST_TABLET, &[Mutation::insert(b"l1", b"trial")], empty_base(&[BaseRow::Absent])).unwrap();
    left.lock_keys(TEST_TABLET, &[b"left-lock"]).unwrap();
    right.insert_batch(other, &[Mutation::insert(b"r", b"keep")], empty_base(&[BaseRow::Absent])).unwrap();
    right.lock_keys(other, &[b"right-lock"]).unwrap();
    left.insert_batch(TEST_TABLET, &[Mutation::insert(b"l2", b"trial")], empty_base(&[BaseRow::Absent])).unwrap();
    assert_eq!(
        left.insert_batch(TEST_TABLET, &[Mutation::insert(b"l1", b"duplicate")], empty_base(&[BaseRow::Absent])),
        Err(Error::DuplicateKey { row: 0 })
    );
    let left_view = left.current_snapshot().unwrap();
    let right_view = right.current_snapshot().unwrap();
    assert_eq!(engine.reader().read_batch(&left_view, other, &[b"r"]).unwrap(), vec![None]);
    assert_eq!(engine.reader().read_batch(&right_view, TEST_TABLET, &[b"l1"]).unwrap(), vec![None]);

    let contender = engine.begin(Isolation::ReadCommitted, false).unwrap();
    let contender_stmt = engine.begin_statement(&contender).unwrap();
    assert_eq!(
        engine.lock_statement_batch(&contender, &contender_stmt, TEST_TABLET, &[b"left-lock"]),
        Err(Error::Conflict)
    );
    left.finish_savepoint(true).unwrap();
    assert_eq!(
        engine.reader().read_batch(&left_view, TEST_TABLET, &[b"l1"]),
        Err(Error::InvalidSnapshot)
    );
    assert_eq!(
        engine.reader().read_batch(&right_view, other, &[b"r"]).unwrap(),
        vec![Some(b"keep".to_vec())]
    );
    engine.lock_statement_batch(&contender, &contender_stmt, TEST_TABLET, &[b"left-lock"]).unwrap();
    assert_eq!(
        engine.lock_statement_batch(&contender, &contender_stmt, other, &[b"right-lock"]),
        Err(Error::Conflict)
    );
    engine.abort(&contender).unwrap();

    left.insert_batch(TEST_TABLET, &[Mutation::insert(b"l1", b"replacement")], empty_base(&[BaseRow::Absent])).unwrap();
    left.finish();
    right.finish();
    launch.finish();
    parallel.finish(false).unwrap();
    let version = engine.commit(&txn).unwrap();
    let ChangePoll::Ready(delivery) =
        changes.poll(version, NonZeroUsize::new(128).unwrap()).unwrap()
    else {
        panic!("missing partition writer changes");
    };
    assert_eq!(delivery.transaction, txn.id());
    let lease = changes.dispatch_commit(delivery).unwrap();
    let keys: Vec<_> = lease.net_changes().unwrap().map(|(tablet, row)| (tablet, row.key)).collect();
    assert_eq!(keys, [(TEST_TABLET, b"l1".to_vec()), (other, b"r".to_vec())]);
    drop(changes);
    drop(engine);

    let reopened = fixture.reopen();
    let view = reopened.snapshot(None).unwrap();
    assert_eq!(
        reopened.reader().read_batch(&view, TEST_TABLET, &[b"l1", b"l2"]).unwrap(),
        vec![Some(b"replacement".to_vec()), None]
    );
    assert_eq!(reopened.reader().read_batch(&view, other, &[b"r"]).unwrap(), vec![Some(b"keep".to_vec())]);
}

#[test]
fn nested_savepoint_names_are_local_to_their_scope() {
    let fixture = Fixture::new();
    let engine = replay_wal(fixture.create_wal(), None, &[]).unwrap();
    let txn = engine.begin(Isolation::ReadCommitted, false).unwrap();
    let name = b"same-name";
    engine.savepoint_named(&txn, name).unwrap();
    fixture_write(&engine, &txn, TEST_TABLET, &[put(KEY, b"outer")]).unwrap();

    let outer = engine.begin_savepoint_scope(&txn).unwrap();
    assert_eq!(engine.rollback_to_named(&txn, name), Err(Error::InvalidSavepoint));
    engine.savepoint_named(&txn, name).unwrap();
    fixture_write(&engine, &txn, TEST_TABLET, &[put(KEY, b"inner")]).unwrap();

    let inner = engine.begin_savepoint_scope(&txn).unwrap();
    assert_eq!(engine.rollback_to_named(&txn, name), Err(Error::InvalidSavepoint));
    assert_eq!(engine.end_savepoint_scope(&txn, &outer), Err(Error::InvalidSavepoint));
    engine.savepoint_named(&txn, b"discarded").unwrap();
    fixture_write(&engine, &txn, TEST_TABLET, &[put(KEY, b"nested")]).unwrap();
    engine.end_savepoint_scope(&txn, &inner).unwrap();
    assert_eq!(engine.rollback_to_named(&txn, b"discarded"), Err(Error::InvalidSavepoint));
    assert_eq!(read(&engine, &engine.snapshot(Some(&txn)).unwrap()), Some(b"nested".to_vec()));

    engine.rollback_to_named(&txn, name).unwrap();
    assert_eq!(read(&engine, &engine.snapshot(Some(&txn)).unwrap()), Some(b"outer".to_vec()));
    engine.end_savepoint_scope(&txn, &outer).unwrap();
    engine.rollback_to_named(&txn, name).unwrap();
    engine.commit(&txn).unwrap();
    assert_eq!(read(&engine, &engine.snapshot(None).unwrap()), None);
}

#[test]
fn joining_writers_keeps_the_outer_statement_rollback_boundary() {
    use std::sync::Arc;

    let fixture = Fixture::new();
    let engine = Arc::new(replay_wal(fixture.create_wal(), None, &[]).unwrap());
    let tx = engine.begin(Isolation::ReadCommitted, false).unwrap();
    fixture_write(&engine, &tx, TEST_TABLET, &[put(KEY, b"prior")]).unwrap();

    let outer = engine.begin_statement(&tx).unwrap();
    let parallel = engine.enable_parallel(&tx, &outer).unwrap();
    let launch = parallel.register_launch(true).unwrap();
    let writer = launch.open_writer().unwrap();
    writer
        .insert_batch(TEST_TABLET, &[Mutation::insert(b"worker", b"row")], empty_base(&[BaseRow::Absent]))
        .unwrap();
    writer.finish();
    launch.finish();
    parallel.join().unwrap();
    assert!(matches!(parallel.register_launch(true), Err(Error::InvalidStatement)));
    drop(parallel);

    let nested = engine.begin_statement(&tx).unwrap();
    let view = engine.statement_snapshot(&nested).unwrap();
    assert_eq!(
        engine.reader().read_batch(&view, TEST_TABLET, &[b"worker"]).unwrap(),
        vec![Some(b"row".to_vec())]
    );
    engine
        .write_statement_batch(&tx, &nested, TEST_TABLET, &[put(b"nested", b"row")])
        .unwrap();
    engine.end_statement(&tx, &nested, false).unwrap();
    engine.end_statement(&tx, &outer, true).unwrap();
    engine.commit(&tx).unwrap();
    drop(view);
    drop(engine);

    let reopened = fixture.reopen();
    let view = reopened.snapshot(None).unwrap();
    assert_eq!(
        reopened.reader().read_batch(&view, TEST_TABLET, &[KEY, b"worker", b"nested"]).unwrap(),
        vec![Some(b"prior".to_vec()), None, None]
    );
}

#[test]
fn activity_observes_native_transactions_until_their_decision() {
    use std::sync::Arc;
    use std::time::{Duration, Instant};

    let fixture = Fixture::new();
    let engine = Arc::new(replay_wal(fixture.create_wal(), None, &[]).unwrap());
    let deadline = Instant::now() + Duration::from_secs(10);
    let writer = engine.begin_for_client_until(Isolation::ReadCommitted, false, deadline, 42, true).unwrap();
    let aborted = engine.begin(Isolation::ReadCommitted, false).unwrap();
    fixture_write(&engine, &writer, TEST_TABLET, &[put(KEY, b"value")]).unwrap();
    engine.abort(&aborted).unwrap();

    let activity = engine.active_transactions().unwrap();
    assert_eq!(activity, [crate::TransactionActivity {
        id: writer.id(),
        client_id: 42,
        explicit: true,
        read_only: false,
        sequence: 1,
        has_writes: true,
        read_version: None,
    }]);
    let version = engine.commit(&writer).unwrap();
    assert!(engine.active_transactions().unwrap().is_empty());
    assert_eq!(engine.outcome(writer.id()).unwrap(), Some(Outcome::Committed { version }));
}

#[test]
fn idle_isolation_changes_apply_until_a_write_statement_starts() {
    let fixture = Fixture::new();
    let engine = replay_wal(fixture.create_wal(), None, &[]).unwrap();
    let mut reader = engine.begin(Isolation::ReadCommitted, false).unwrap();
    let initial = engine.snapshot(Some(&reader)).unwrap();
    engine.update_idle_isolation(&mut reader, Isolation::RepeatableRead).unwrap();

    let commit = |value| {
        let writer = engine.begin(Isolation::ReadCommitted, false).unwrap();
        fixture_write(&engine, &writer, TEST_TABLET, &[put(KEY, value)]).unwrap();
        engine.commit(&writer).unwrap()
    };
    let first_version = commit(b"first");
    let pinned = engine.snapshot(Some(&reader)).unwrap();
    assert_eq!(pinned.version(), first_version);
    let second_version = commit(b"second");
    assert_eq!(engine.snapshot(Some(&reader)).unwrap().version(), first_version);
    assert_eq!(read(&engine, &initial), None);

    engine.update_idle_isolation(&mut reader, Isolation::ReadCommitted).unwrap();
    assert_eq!(engine.snapshot(Some(&reader)).unwrap().version(), second_version);
    assert_eq!(read(&engine, &pinned).as_deref(), Some(b"first".as_slice()));

    let statement = engine.begin_statement(&reader).unwrap();
    engine.end_statement(&reader, &statement, false).unwrap();
    engine.update_idle_isolation(&mut reader, Isolation::RepeatableRead).unwrap();
    let before = engine.snapshot(Some(&reader)).unwrap();
    assert_eq!(before.version(), second_version);
    let third_version = commit(b"third");
    assert_eq!(engine.snapshot(Some(&reader)).unwrap().version(), third_version);
    engine.abort(&reader).unwrap();
}

#[test]
fn chooses_visible_row_source_from_committed_physical_evidence() {
    use PhysicalRowVersion::{AtMost, Exact};

    let committed = VisibleVersion::Committed { version: 20 };
    for (physical, expected) in [
        (AtMost(0), Ok(RowSource::Transaction)),
        (AtMost(19), Ok(RowSource::Transaction)),
        (Exact(19), Ok(RowSource::Transaction)),
        (Exact(21), Ok(RowSource::Physical)),
        (Exact(20), Err(Error::PhysicalMergeRequired)),
        (AtMost(20), Err(Error::PhysicalMergeRequired)),
        (AtMost(21), Err(Error::PhysicalMergeRequired)),
    ] {
        assert_eq!(
            committed.select_row_source(physical),
            expected,
            "{physical:?}"
        );
        assert_eq!(
            VisibleVersion::OwnWrite.select_row_source(physical),
            Ok(RowSource::Transaction)
        );
    }
}

#[test]
fn column_update_logs_the_wide_field_once_and_replays_without_a_resident_base() {
    use crate::{ChangeCheckpoint, ChangePoll, ChangeStream, Dml, RowData};

    fn columns(fields: &[(u32, &[u8])]) -> Vec<u8> {
        let mut row = (-1i32).to_be_bytes().to_vec();
        row.extend((fields.len() as i32).to_be_bytes());
        for &(id, value) in fields {
            row.extend(id.to_be_bytes());
            row.extend((1 + value.len() as i32).to_be_bytes());
            row.extend(value);
        }
        row
    }

    let pad = [0xab; 4096];
    let before = columns(&[(16, b"old"), (17, &pad)]);
    let after = columns(&[(16, b"new"), (17, &pad)]);
    let delta = columns(&[(16, b"new")]);
    let encode = |mutation| log::encode(wal::MAX_LOG_BODY_SIZE, TxId(1), 1, log::Event::Redo {
        tablet: TEST_TABLET, first: 1, rows: &[mutation],
    });
    let mutation = Mutation::update_columns(KEY, &delta, &before);
    let sparse = encode(mutation).unwrap();
    let full = encode(Mutation::update(KEY, &after, &before)).unwrap();
    assert_eq!(full.len() - sparse.len(), after.len() - delta.len());
    let (_, _, log::Decoded::Redo { rows, .. }) = log::decode(wal::MAX_LOG_BODY_SIZE, &sparse).unwrap() else {
        panic!("expected column update redo");
    };
    assert_eq!(rows[0].data, RowData::Value(delta.as_slice()));
    assert_eq!(rows[0].dml, Some(Dml::UpdateColumns { before: before.as_slice() }));
    let mut corrupt = sparse;
    // The field count is at bytes 4..8 of the complete before-image at the tail.
    let start = corrupt.len() - before.len() + 4;
    corrupt[start..start + 4].copy_from_slice(&0i32.to_be_bytes());
    assert!(matches!(log::decode(wal::MAX_LOG_BODY_SIZE, &corrupt), Err(Error::InvalidLog)));

    let fixture = Fixture::new();
    {
        let engine = replay_wal(fixture.create_wal(), None, &[]).unwrap();
        let writer = engine.begin(Isolation::ReadCommitted, false).unwrap();
        fixture_write(&engine, &writer, TEST_TABLET, &[mutation]).unwrap();
        let savepoint = engine.savepoint(&writer).unwrap();
        let undone = columns(&[(17, b"undone")]);
        fixture_write(&engine, &writer, TEST_TABLET, &[
            Mutation::update_columns(KEY, &undone, &after),
        ]).unwrap();
        engine.rollback_to(&writer, &savepoint).unwrap();
        engine.commit(&writer).unwrap();
    }
    let wal = Stream::open(&fixture.0).unwrap();
    let mut stream = ChangeStream::open(wal, ChangeCheckpoint::default()).unwrap();
    let ChangePoll::Ready(commit) = stream.poll(u64::MAX, NonZeroUsize::new(32).unwrap()).unwrap() else {
        panic!("missing column update");
    };
    let rows: Vec<_> = stream.dispatch_commit(commit).unwrap().net_changes().unwrap().collect();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].1.dml, Some(Dml::Update { before }));
    assert_eq!(rows[0].1.data.as_deref(), RowData::Value(after.as_slice()));
    let engine = fixture.reopen();
    let snapshot = engine.snapshot(None).unwrap();
    let recovered = read(&engine, &snapshot).unwrap();
    assert_eq!(recovered.len(), after.len());
    assert_eq!(recovered, after);

    let mut read = snapshot.pin_physical(TEST_TABLET, None).unwrap();
    let point = |read: &crate::PhysicalReadLease| {
        read.read_changes(&[KEY]).unwrap().pop().unwrap().unwrap().value.unwrap()
    };
    assert_eq!(point(&read), after);
    read.set_projection(&[16]);
    assert_eq!(point(&read), delta);
    read.set_projection(&[17, 16, 17]);
    assert_eq!(point(&read), after);
}

#[test]
fn native_delta_stays_sparse_across_wal_and_checkpoint_recovery() {
    use crate::{ChangeCheckpoint, ChangePoll, ChangeStream, Dml, PointChange, RowData, VisibleVersion};

    const PHYSICAL_BASE_TABLET: TabletId = TabletId(TEST_TABLET.0 + 1);

    fn columns(fields: &[(u32, &[u8])]) -> Vec<u8> {
        let mut row = (-1i32).to_be_bytes().to_vec();
        row.extend((fields.len() as i32).to_be_bytes());
        for &(id, value) in fields {
            row.extend(id.to_be_bytes());
            row.extend((1 + value.len() as i32).to_be_bytes());
            row.extend(value);
        }
        row
    }

    let original = columns(&[(16, b"old"), (17, &[0xab; 4096]), (18, b"first")]);
    let first = columns(&[(16, b"new"), (17, &[0xab; 4096]), (18, b"first")]);
    let updated = columns(&[(16, b"new"), (17, &[0xab; 4096]), (18, b"second")]);
    let before = columns(&[(16, b"old")]);
    let delta = columns(&[(16, b"new")]);
    let second_before = columns(&[(18, b"first")]);
    let second_delta = columns(&[(18, b"second")]);
    let fixture = Fixture::new();
    let check = |engine: &Engine, version| {
        let snapshot = engine.snapshot(None).unwrap();
        let lease = snapshot.pin_physical(TEST_TABLET, None).unwrap();
        assert_eq!(lease.read_changes(&[KEY]).unwrap(), [Some(PointChange {
            value: Some(updated.clone()),
            is_delta: false,
            base_version: 0,
            base_sequence: 0,
            version: VisibleVersion::Committed { version },
        })]);
        assert_eq!(engine.reader().read_batch(&snapshot, TEST_TABLET, &[KEY]), Ok(vec![Some(updated.clone())]));
        let range = || ScanRange { lower: Included(KEY), upper: Unbounded, reverse: false, limit: 1 };
        assert_eq!(lease.scan_changes(range()).unwrap()[0].value.as_deref(), Some(updated.as_slice()));
        let mut frozen = engine.freeze_tablet(TEST_TABLET, 0).unwrap();
        let row = frozen.rows.next().unwrap();
        assert_eq!(row.data, crate::FrozenTabletData::Value(Arc::from(updated.clone())));
        let compact = engine.freeze_tablet_at_applied_cutoff(TEST_TABLET, 0, true, true).unwrap();
        let rows: Vec<_> = compact.rows.collect();
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0].data, crate::FrozenTabletData::Sparse(
            Arc::from(columns(&[(16, b"new"), (18, b"second")]))));
        assert_eq!(rows[0].shadow, Some(crate::FrozenTabletData::Value(Arc::from(updated.clone()))));
        assert_eq!(rows[1].data, crate::FrozenTabletData::Value(Arc::from(original.clone())));
        assert_eq!(rows[1].shadow, None);
        let mut physical = snapshot.pin_physical(PHYSICAL_BASE_TABLET, None).unwrap();
        let partial = physical.read_changes(&[KEY]).unwrap().pop().unwrap().unwrap();
        assert_eq!(partial.value, Some(columns(&[(16, b"new"), (18, b"second")])));
        assert!(partial.is_delta);
        assert_eq!(partial.base_version, version);
        assert_ne!(partial.base_sequence, 0);
        assert_eq!(partial.version, VisibleVersion::Committed { version });
        physical.set_projection(&[16]);
        assert_eq!(physical.read_changes(&[KEY]).unwrap(), [Some(PointChange {
            value: Some(delta.clone()),
            is_delta: false,
            base_version: 0,
            base_sequence: 0,
            version: VisibleVersion::Committed { version },
        })]);
        let physical_scan = physical.scan_borrowed_page(range()).unwrap();
        assert_eq!(physical_scan.rows[0].value(), Some(delta.as_slice()));
        drop(physical_scan);
        physical.set_projection(&[16, 17]);
        let physical_scan = physical.scan_borrowed_page(range()).unwrap();
        let row = &physical_scan.rows[0];
        assert_eq!(row.value(), Some(delta.as_slice()));
        assert_eq!(row.delta_base.unwrap().version, version);
        assert_eq!(row.delta_base.unwrap().sequence, partial.base_sequence);
        let row = engine.freeze_tablet(PHYSICAL_BASE_TABLET, 0).unwrap().rows.next().unwrap();
        assert_eq!(row.data, crate::FrozenTabletData::Delta(Arc::from(partial.value.unwrap())));
    };
    let (version, checkpoint) = {
        let engine = replay_wal(fixture.create_wal(), None, &[]).unwrap();
        let seed = engine.begin(Isolation::ReadCommitted, false).unwrap();
        fixture_write(&engine, &seed, TEST_TABLET, &[Mutation::insert(KEY, &original)]).unwrap();
        engine.commit(&seed).unwrap();
        let old = engine.snapshot(None).unwrap();

        engine.set_memory_budget(0);
        let writer = engine.begin(Isolation::ReadCommitted, false).unwrap();
        let previous_bytes = engine.reader().retained_row_bytes();
        fixture_write(&engine, &writer, TEST_TABLET, &[Mutation::patch_columns(KEY, &delta, &before)]).unwrap();
        let savepoint = engine.savepoint(&writer).unwrap();
        let discarded = columns(&[(18, b"discarded")]);
        fixture_write(&engine, &writer, TEST_TABLET, &[
            Mutation::patch_columns(KEY, &discarded, &second_before),
        ]).unwrap();
        engine.rollback_to(&writer, &savepoint).unwrap();
        fixture_write(&engine, &writer, TEST_TABLET, &[
            Mutation::patch_columns(KEY, &second_delta, &second_before),
        ]).unwrap();
        let frozen = engine.freeze_tablet_with_pending(TEST_TABLET, 0).unwrap();
        let pending: Vec<_> = frozen.rows.filter_map(|row| {
            matches!(row.version, crate::FrozenRowVersion::Pending { .. }).then_some(row.data)
        }).collect();
        assert_eq!(pending.len(), 2);
        assert!(pending == [
            crate::FrozenTabletData::Value(Arc::from(updated.clone())),
            crate::FrozenTabletData::Value(Arc::from(first)),
        ]);
        fixture_write(&engine, &writer, PHYSICAL_BASE_TABLET, &[
            Mutation::patch_columns(KEY, &delta, &before),
        ]).unwrap();
        fixture_write(&engine, &writer, PHYSICAL_BASE_TABLET, &[
            Mutation::patch_columns(KEY, &second_delta, &second_before),
        ]).unwrap();
        fixture_write(&engine, &writer, PHYSICAL_BASE_TABLET, &[
            Mutation::insert(b"second key", &before),
        ]).unwrap();
        assert!(engine.freeze_tablet_with_pending(PHYSICAL_BASE_TABLET, 0).unwrap().rows.next().is_none());
        let version = engine.commit(&writer).unwrap();
        assert!(engine.reader().retained_row_bytes() - previous_bytes < original.len());
        assert_eq!(read(&engine, &old), Some(original.clone()));
        check(&engine, version);
        (version, engine.checkpoint().unwrap())
    };
    {
        let engine = fixture.reopen();
        check(&engine, version);
    }
    let wal = Stream::open(&fixture.0).unwrap();
    let mut changes = ChangeStream::open(wal, ChangeCheckpoint::default()).unwrap();
    let budget = NonZeroUsize::new(32).unwrap();
    let ChangePoll::Ready(insert) = changes.poll(u64::MAX, budget).unwrap() else {
        panic!("missing initial row");
    };
    changes.skip(insert).unwrap();
    let ChangePoll::Ready(commit) = changes.poll(u64::MAX, budget).unwrap() else {
        panic!("missing sparse update");
    };
    let delivered = changes.dispatch_commit(commit).unwrap();
    let (_, change) = delivered.net_changes().unwrap().find(|(tablet, _)| *tablet == TEST_TABLET).unwrap();
    assert_eq!(change.data, RowData::Delta(columns(&[(16, b"new"), (18, b"second")])));
    assert_eq!(change.dml, Some(Dml::Update {
        before: columns(&[(16, b"old"), (18, b"first")]),
    }));

    let wal = Stream::open(&fixture.0).unwrap();
    let engine = replay_wal(wal, Some(checkpoint.bytes()), &[]).unwrap();
    check(&engine, version);
}

#[test]
fn installed_tablet_becomes_reclaimable_after_an_old_snapshot_drops() {
    let fixture = Fixture::new();
    let wal = fixture.create_wal();
    let engine = replay_wal(wal.clone(), None, &[]).unwrap();
    let old = engine.snapshot(None).unwrap();
    let writer = engine.begin(Isolation::ReadCommitted, false).unwrap();
    fixture_write(&engine, &writer, TEST_TABLET, &[put(KEY, b"value"), put(b"other", b"value")]).unwrap();
    engine.commit(&writer).unwrap();
    let frozen = engine.freeze_tablet(TEST_TABLET, 0).unwrap();
    let position = frozen.applied_position();
    let coverage = crate::TabletPublication {
        tablet: TEST_TABLET, from_exclusive: 0, through: position.prev_scn, replay_lsn: position.curr_lsn,
    };
    let budget = NonZeroUsize::new(1).unwrap();
    assert_eq!(engine.evict_published_tablet_rows(&frozen.boundary, coverage, budget), Ok((0, false)));
    assert!(engine.tablets_for_eviction().is_empty());
    assert_eq!(read(&engine, &old), None);
    drop(old);
    assert_eq!(engine.tablets_for_eviction(), [TEST_TABLET]);
    let record = crate::log::encode(wal::MAX_LOG_BODY_SIZE, TxId(0), 0, crate::log::Event::FreezeBoundary).unwrap();
    let later = wal.submit_for_apply(&record, 0).unwrap().wait().unwrap();
    let different_root = crate::TabletPublication { replay_lsn: coverage.replay_lsn + 1, ..coverage };
    assert_eq!(engine.evict_installed_tablet_rows(different_root, budget), Err(Error::Wal(wal::Error::ApplyPending)));
    assert_eq!(engine.evict_installed_tablet_rows(coverage, budget), Ok((1, true)));
    assert_eq!(engine.evict_installed_tablet_rows(coverage, budget), Ok((1, false)));
    assert!(engine.tablets_for_eviction().is_empty());
    later.mark_applied().unwrap();
}

#[test]
fn committed_tablet_export_uses_the_exact_applied_prefix_with_a_pending_tail() {
    let fixture = Fixture::new();
    let wal = fixture.create_wal();
    let engine = replay_wal(wal.clone(), None, &[]).unwrap();
    let writer = engine.begin(Isolation::ReadCommitted, false).unwrap();
    fixture_write(&engine, &writer, TEST_TABLET, &[put(KEY, b"value")]).unwrap();
    engine.commit(&writer).unwrap();
    let root = engine.freeze_tablet(TEST_TABLET, 0).unwrap().applied_position();

    let writer = engine.begin(Isolation::ReadCommitted, false).unwrap();
    fixture_write(&engine, &writer, TEST_TABLET, &[put(b"new", b"next")]).unwrap();
    engine.commit(&writer).unwrap();
    let through = wal.applied_tail().unwrap();
    let record = crate::log::encode(wal::MAX_LOG_BODY_SIZE, TxId(0), 0, crate::log::Event::FreezeBoundary).unwrap();
    let pending = wal.submit_for_apply(&record, 0).unwrap().wait().unwrap();
    assert!(wal.applied_segment_boundary().unwrap().prev_scn < root.prev_scn);
    let (boundary, rows) = engine.freeze_committed_tablet(TEST_TABLET, root.prev_scn).unwrap().into_rows();
    assert_eq!(boundary.applied_position(), through);
    let rows = rows.collect::<Result<Vec<_>, _>>().unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(&*rows[0].key, b"new");
    let minimum = pending.position().scn;
    assert!(matches!(
        engine.freeze_committed_tablet(TEST_TABLET, minimum),
        Err(Error::Wal(wal::Error::ApplyPending)),
    ));
    assert_eq!(
        engine.wait_for_applied_wal_position(minimum, std::time::Instant::now()),
        Err(Error::TimedOut),
    );
    pending.mark_applied().unwrap();
    assert!(engine.freeze_committed_tablet(TEST_TABLET, minimum).is_ok());
}

#[test]
fn writeback_samples_observe_activity_on_the_measured_tablet() {
    let fixture = Fixture::new();
    let engine = replay_wal(fixture.create_wal(), None, &[]).unwrap();
    let write = |tablet| {
        let tx = engine.begin(Isolation::ReadCommitted, false).unwrap();
        fixture_write(&engine, &tx, tablet, &[put(KEY, b"value")]).unwrap();
        engine.commit(&tx).unwrap();
    };
    let sample = || engine.measure_unpublished_bytes(TEST_TABLET, 0, usize::MAX, true);
    write(TEST_TABLET);
    assert!(engine.unpublished_tablet_bytes(TEST_TABLET, 0, usize::MAX) > 0);
    let (bytes, idle) = sample();
    assert!(bytes > 0 && !idle);
    write(TabletId(TEST_TABLET.0 + 1));
    assert_eq!(sample(), (bytes, true));
    write(TEST_TABLET);
    assert!(!sample().1);
}

#[test]
fn old_physical_lease_defers_reclamation_until_release() {
    let fixture = Fixture::new();
    let engine = replay_wal(fixture.create_wal(), None, &[]).unwrap();
    let writer = engine.begin(Isolation::ReadCommitted, false).unwrap();
    fixture_write(&engine, &writer, TEST_TABLET, &[put(KEY, b"value")]).unwrap();
    engine.commit(&writer).unwrap();
    let lease = engine.snapshot(None).unwrap().pin_physical(TEST_TABLET, None).unwrap();
    let frozen = engine.freeze_tablet(TEST_TABLET, 0).unwrap();
    let position = frozen.applied_position();
    let coverage = crate::TabletPublication {
        tablet: TEST_TABLET, from_exclusive: 0, through: position.prev_scn, replay_lsn: position.curr_lsn,
    };
    let budget = NonZeroUsize::new(1).unwrap();
    assert_eq!(engine.evict_published_tablet_rows(&frozen.boundary, coverage, budget), Ok((0, false)));
    assert!(engine.tablets_for_eviction().is_empty());
    drop(lease);
    assert_eq!(engine.tablets_for_eviction(), [TEST_TABLET]);
    assert_eq!(engine.evict_installed_tablet_rows(coverage, budget), Ok((1, false)));
    assert!(engine.tablets_for_eviction().is_empty());
}

#[test]
fn eviction_revisits_earlier_keys_when_the_snapshot_drops_mid_pass() {
    let fixture = Fixture::new();
    let engine = replay_wal(fixture.create_wal(), None, &[]).unwrap();
    let write = |value: &[u8]| {
        let tx = engine.begin(Isolation::ReadCommitted, false).unwrap();
        fixture_write(&engine, &tx, TEST_TABLET, &[put(b"a", value), put(b"b", value)]).unwrap();
        engine.commit(&tx).unwrap();
    };
    write(b"initial");
    let old = engine.snapshot(None).unwrap();
    write(b"replacement");
    let frozen = engine.freeze_tablet(TEST_TABLET, 0).unwrap();
    let position = frozen.applied_position();
    let installed = crate::TabletPublication {
        tablet: TEST_TABLET, from_exclusive: 0, through: position.prev_scn, replay_lsn: position.curr_lsn,
    };
    let budget = NonZeroUsize::new(1).unwrap();
    assert_eq!(engine.evict_published_tablet_rows(&frozen.boundary, installed, budget), Ok((1, true)));
    drop(old);
    assert_eq!(engine.evict_installed_tablet_rows(installed, budget), Ok((2, false)));
    assert_eq!(engine.tablets_for_eviction(), [TEST_TABLET]);
    assert_eq!(engine.evict_installed_tablet_rows(installed, budget), Ok((1, false)));
    assert!(engine.tablets_for_eviction().is_empty());
}

#[test]
fn native_delta_can_project_after_its_base_is_published_and_evicted() {
    let row = |fields: &[(u32, u8)]| {
        let mut bytes = (-1_i32).to_be_bytes().to_vec();
        bytes.extend_from_slice(&(fields.len() as u32).to_be_bytes());
        for &(id, value) in fields {
            bytes.extend_from_slice(&id.to_be_bytes());
            bytes.extend_from_slice(&2_u32.to_be_bytes());
            bytes.push(value);
        }
        bytes
    };
    let original = row(&[(16, 10), (17, 42)]);
    let before = row(&[(16, 10)]);
    let delta = row(&[(16, 11)]);
    let fixture = Fixture::new();
    let wal = fixture.create_wal();
    let engine = replay_wal(wal.clone(), None, &[]).unwrap();
    let seed = engine.begin(Isolation::ReadCommitted, false).unwrap();
    fixture_write(&engine, &seed, TEST_TABLET, &[Mutation::insert(KEY, &original)]).unwrap();
    engine.commit(&seed).unwrap();
    let frozen = engine.freeze_tablet(TEST_TABLET, 0).unwrap();
    let position = frozen.applied_position();
    let coverage = crate::TabletPublication {
        tablet: TEST_TABLET, from_exclusive: 0, through: position.prev_scn, replay_lsn: position.curr_lsn,
    };
    let budget = NonZeroUsize::new(128).unwrap();
    let record = crate::log::encode(wal::MAX_LOG_BODY_SIZE, TxId(0), 0, crate::log::Event::FreezeBoundary).unwrap();
    let later = wal.submit_for_apply(&record, 0).unwrap().wait().unwrap();
    assert!(matches!(wal.applied_tail(), Err(wal::Error::ApplyPending)));
    assert_eq!(engine.tablets_for_freeze(0).unwrap(), [TEST_TABLET]);
    assert_eq!(engine.evict_published_tablet_rows(&frozen.boundary, coverage, budget), Ok((1, false)));
    later.mark_applied().unwrap();

    let writer = engine.begin(Isolation::ReadCommitted, false).unwrap();
    fixture_write(&engine, &writer, TEST_TABLET, &[Mutation::patch_columns(KEY, &delta, &before)]).unwrap();
    engine.commit(&writer).unwrap();
    let snapshot = engine.snapshot(None).unwrap();
    let mut lease = snapshot.pin_physical(TEST_TABLET, Some(coverage)).unwrap();
    let unfilled = lease.read_changes(&[KEY]).unwrap();
    assert!(unfilled[0].as_ref().unwrap().is_delta);
    lease.set_projection(&[16]);
    let projected = lease.read_changes(&[KEY]).unwrap();
    let projected = projected[0].as_ref().unwrap();
    assert!(!projected.is_delta);
    assert_eq!(projected.value.as_deref(), Some(delta.as_slice()));
}

#[test]
fn fragmented_redo_is_one_visible_row_after_restart_and_in_change_stream() {
    use crate::{ChangeCheckpoint, ChangePoll, ChangeStream, RowData};

    let fixture = Fixture::new();
    let value = vec![0x5a; 2 * wal::MAX_LOG_BODY_SIZE];
    {
        let engine = replay_wal(fixture.create_wal(), None, &[]).unwrap();
        let before = engine.snapshot(None).unwrap();
        let writer = engine.begin(Isolation::RepeatableRead, false).unwrap();
        fixture_write(&engine, &writer, TEST_TABLET, &[Mutation::insert(KEY, &value)]).unwrap();
        assert_eq!(read(&engine, &before), None);
        engine.commit(&writer).unwrap();
    }

    let engine = fixture.reopen();
    assert_eq!(read(&engine, &engine.snapshot(None).unwrap()).as_deref(), Some(value.as_slice()));
    let wal = Stream::open(&fixture.0).unwrap();
    let mut changes = ChangeStream::open(wal, ChangeCheckpoint::default()).unwrap();
    let ChangePoll::Ready(commit) = changes.poll(u64::MAX, NonZeroUsize::new(32).unwrap()).unwrap() else {
        panic!("missing fragmented commit");
    };
    let lease = changes.dispatch_commit(commit).unwrap();
    let rows: Vec<_> = lease.net_changes().unwrap().collect();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].0, TEST_TABLET);
    assert_eq!(rows[0].1.data, RowData::Value(value.clone()));
    drop(changes);

    let checkpoint = engine.checkpoint().unwrap();
    drop(engine);
    let wal = Stream::open(&fixture.0).unwrap();
    let engine = replay_wal(wal, Some(checkpoint.bytes()), &[]).unwrap();
    assert_eq!(read(&engine, &engine.snapshot(None).unwrap()).as_deref(), Some(value.as_slice()));
}

#[test]
fn small_wal_recovers_and_streams_fragmented_multirow_redo_across_savepoint() {
    use crate::{ChangeCheckpoint, ChangePoll, ChangeStream, RowData};

    let fixture = Fixture::new();
    let wal = Stream::create_with_segment_size(&fixture.0, BaseInfo::ORIGIN, 0, wal::SegmentSize::Small).unwrap();
    let value = vec![0x5a; wal.max_log_body_size() / 2 + 1];
    {
        let engine = replay_wal(wal, None, &[]).unwrap();
        let tx = engine.begin(Isolation::ReadCommitted, false).unwrap();
        fixture_write(&engine, &tx, TEST_TABLET, &[put(b"a", &value), put(b"b", &value)]).unwrap();
        let keep = engine.savepoint(&tx).unwrap();
        fixture_write(&engine, &tx, TEST_TABLET, &[put(b"x", &value), put(b"y", &value)]).unwrap();
        engine.rollback_to(&tx, &keep).unwrap();
        fixture_write(&engine, &tx, TEST_TABLET, &[put(b"z", b"done")]).unwrap();
        engine.commit(&tx).unwrap();
    }
    let engine = fixture.reopen();
    let snapshot = engine.snapshot(None).unwrap();
    let rows = engine.reader().read_batch(&snapshot, TEST_TABLET, &[b"a", b"b", b"x", b"y", b"z"]).unwrap();
    assert_eq!(rows, [Some(value.clone()), Some(value.clone()), None, None, Some(b"done".to_vec())]);

    let wal = Stream::open(&fixture.0).unwrap();
    let mut changes = ChangeStream::open(wal, ChangeCheckpoint::default()).unwrap();
    let ChangePoll::Ready(commit) = changes.poll(u64::MAX, NonZeroUsize::new(32).unwrap()).unwrap() else {
        panic!("missing multi-row commit");
    };
    let lease = changes.dispatch_commit(commit).unwrap();
    let rows: Vec<_> = lease.net_changes().unwrap().map(|(_, row)| (row.key, row.data)).collect();
    assert_eq!(rows, [
        (b"a".to_vec(), RowData::Value(value.clone())),
        (b"b".to_vec(), RowData::Value(value)),
        (b"z".to_vec(), RowData::Value(b"done".to_vec())),
    ]);
}

#[test]
fn recovery_discards_a_durable_prefix_of_fragmented_redo() {
    use crate::{ChangeCheckpoint, ChangePoll, ChangeStream};

    for segment_size in [wal::SegmentSize::Small, wal::SegmentSize::Standard] {
        let fixture = Fixture::new();
        let wal = Stream::create_with_segment_size(&fixture.0, BaseInfo::ORIGIN, 0, segment_size).unwrap();
        let max_body = wal.max_log_body_size();
        let id = TxId(1);
        let value = vec![0x5a; max_body];
        let rows = [Mutation::insert(KEY, &value)];
        let redo = log::encode(max_body, id, 1, log::Event::Redo { tablet: TEST_TABLET, first: 1, rows: &rows }).unwrap();
        {
            wal.append(&log::encode(max_body, TxId(0), 0, log::Event::ReserveIds(1024)).unwrap(), 0).unwrap();
            let chunk = log::RedoChunk {
                tablet: TEST_TABLET, first: 1, total: redo.len(), offset: 0,
                bytes: &redo[..log::redo_chunk_size(max_body)],
            };
            wal.append(&log::encode(max_body, id, 1, log::Event::RedoChunk(chunk)).unwrap(), 0).unwrap();
        }

        drop(wal);
        let engine = fixture.reopen();
        assert_eq!(engine.outcome(id), Ok(Some(Outcome::Aborted)));
        assert_eq!(read(&engine, &engine.snapshot(None).unwrap()), None);
        let wal = Stream::open(&fixture.0).unwrap();
        let mut changes = ChangeStream::open(wal, ChangeCheckpoint::default()).unwrap();
        assert_eq!(changes.poll(u64::MAX, NonZeroUsize::new(32).unwrap()).unwrap(), ChangePoll::CaughtUp);
    }
}

#[test]
fn dml_stats_include_committed_batches_and_exclude_rolled_back_batches() {
    let fixture = Fixture::new();
    let engine = replay_wal(fixture.create_wal(), None, &[]).unwrap();
    let writer = engine.begin(Isolation::RepeatableRead, false).unwrap();
    fixture_write(&engine, &writer, TEST_TABLET, &[Mutation::insert(b"a", b"1")]).unwrap();
    let undo = engine.savepoint(&writer).unwrap();
    fixture_write(&engine, &writer, TEST_TABLET, &[Mutation::insert(b"b", b"2")]).unwrap();
    engine.rollback_to(&writer, &undo).unwrap();
    fixture_write(&engine, &writer, TEST_TABLET, &[Mutation::update(b"a", b"3", b"1")]).unwrap();

    let aborted = engine.begin(Isolation::RepeatableRead, false).unwrap();
    fixture_write(&engine, &aborted, TEST_TABLET, &[Mutation::insert(b"c", b"4")]).unwrap();
    engine.abort(&aborted).unwrap();

    assert!(engine.take_dml_stats().unwrap().is_empty());
    engine.commit(&writer).unwrap();
    let expected = vec![(TEST_TABLET, crate::DmlCounts { inserted: 1, updated: 1, deleted: 0 })];
    let drained = engine.take_dml_stats().unwrap();
    assert_eq!(drained, expected);
    assert!(engine.take_dml_stats().unwrap().is_empty());
    engine.restore_dml_stats(drained).unwrap();
    assert_eq!(engine.take_dml_stats().unwrap(), expected);
}

#[test]
fn counts_only_visible_rows_within_a_pinned_range_and_version_budget() {
    let fixture = Fixture::new();
    let engine = replay_wal(fixture.create_wal(), None, &[]).unwrap();
    let writer = engine.begin(Isolation::RepeatableRead, false).unwrap();
    fixture_write(&engine, &writer, TEST_TABLET, &[put(b"a", b"1"), put(b"b", b"2"), put(b"c", b"3")])
        .unwrap();
    engine.commit(&writer).unwrap();
    let before = engine.snapshot(None).unwrap().pin_physical(TEST_TABLET, None).unwrap();
    let writer = engine.begin(Isolation::RepeatableRead, false).unwrap();
    fixture_write(&engine, &writer, TEST_TABLET, &[Mutation::delete(b"b")]).unwrap();
    engine.commit(&writer).unwrap();
    let after = engine.snapshot(None).unwrap().pin_physical(TEST_TABLET, None).unwrap();

    let range = || ScanRange { lower: Excluded(b"a"), upper: Excluded(b"c"), reverse: false, limit: 0 };
    assert_eq!(before.bounded_uncovered_rows(range(), 2), Ok((1, true)));
    assert_eq!(after.bounded_uncovered_rows(range(), 2), Ok((0, true)));
    assert!(!after.bounded_uncovered_rows(range(), 1).unwrap().1);
    let wide_range = || ScanRange {
        lower: Included(b"a"), upper: Included(b"c"), reverse: false, limit: 0,
    };
    assert_eq!(before.bounded_uncovered_rows(wide_range(), 2), Ok((1, false)));
    assert_eq!(before.bounded_uncovered_rows(wide_range(), 3), Ok((2, false)));

    let empty = ScanRange { lower: Excluded(b"b"), upper: Included(b"b"), reverse: false, limit: 0 };
    assert_eq!(after.bounded_uncovered_rows(empty, 0), Ok((0, true)));
}

#[test]
fn estimates_large_resident_tablets_using_the_pinned_visibility() {
    let fixture = Fixture::new();
    let engine = replay_wal(fixture.create_wal(), None, &[]).unwrap();
    let writer = engine.begin(Isolation::ReadCommitted, false).unwrap();
    let keys: Vec<_> = (0u8..16).map(|key| [key]).collect();
    let rows: Vec<_> = keys.iter().map(|key| put(key, b"value")).collect();
    fixture_write(&engine, &writer, TEST_TABLET, &rows).unwrap();
    engine.commit(&writer).unwrap();
    let before = engine.snapshot(None).unwrap().pin_physical(TEST_TABLET, None).unwrap();

    let writer = engine.begin(Isolation::ReadCommitted, false).unwrap();
    fixture_write(&engine, &writer, TEST_TABLET, &[Mutation::delete(&keys[0])]).unwrap();
    engine.commit(&writer).unwrap();
    let after = engine.snapshot(None).unwrap().pin_physical(TEST_TABLET, None).unwrap();

    let range = || ScanRange { lower: Unbounded, upper: Unbounded, reverse: false, limit: 0 };
    assert!(!before.bounded_uncovered_rows(range(), 4).unwrap().1);
    assert_eq!(before.estimate_resident_rows(4), Ok(Some(16)));
    // A four-key sample can include or miss the one deleted key.
    assert!(matches!(after.estimate_resident_rows(4), Ok(Some(12 | 16))));
    assert_eq!(after.estimate_resident_rows(1), Ok(None));
    assert!(!after.bounded_uncovered_rows(range(), 16).unwrap().1);
    assert_eq!(after.estimate_resident_rows(16), Ok(Some(15)));
}

#[test]
fn resident_estimates_cover_clustered_and_periodic_deletes_at_the_pinned_snapshot() {
    let fixture = Fixture::new();
    let engine = replay_wal(fixture.create_wal(), None, &[]).unwrap();
    let keys: Vec<_> = (0u32..2048).map(u32::to_be_bytes).collect();
    for (layout, tablet) in [TabletId(1), TabletId(2), TabletId(3)].into_iter().enumerate() {
        let writer = engine.begin(Isolation::ReadCommitted, false).unwrap();
        let inserts: Vec<_> = keys.iter().map(|key| put(key, b"x")).collect();
        fixture_write(&engine, &writer, tablet, &inserts).unwrap();
        engine.commit(&writer).unwrap();
        let before = engine.snapshot(None).unwrap().pin_physical(tablet, None).unwrap();
        let writer = engine.begin(Isolation::ReadCommitted, false).unwrap();
        let deletes: Vec<_> = keys.iter().enumerate().filter(|(i, _)| match layout {
            0 => !(768..1280).contains(i),
            1 => (256..1792).contains(i),
            _ => i % 4 != 0,
        }).map(|(_, key)| Mutation::delete(key)).collect();
        fixture_write(&engine, &writer, tablet, &deletes).unwrap();
        engine.commit(&writer).unwrap();
        let after = engine.snapshot(None).unwrap().pin_physical(tablet, None).unwrap();
        assert_eq!(before.estimate_resident_rows(1024), Ok(Some(2048)));
        let estimate = after.estimate_resident_rows(1024).unwrap().unwrap();
        // 512 live keys. Allow sampling error without prescribing the sample.
        assert!(estimate.abs_diff(512) <= 64, "layout {layout}, estimate {estimate}");
    }
}

#[test]
fn unresolved_version_chain_does_not_count_as_a_deleted_key() {
    let fixture = Fixture::new();
    let engine = replay_wal(fixture.create_wal(), None, &[]).unwrap();
    let writer = engine.begin(Isolation::ReadCommitted, false).unwrap();
    fixture_write(&engine, &writer, TEST_TABLET, &[put(KEY, b"first")]).unwrap();
    engine.commit(&writer).unwrap();
    let old = engine.snapshot(None).unwrap().pin_physical(TEST_TABLET, None).unwrap();
    let writer = engine.begin(Isolation::ReadCommitted, false).unwrap();
    for _ in 0..4 {
        fixture_write(&engine, &writer, TEST_TABLET, &[put(KEY, b"newer")]).unwrap();
    }
    engine.commit(&writer).unwrap();
    let new = engine.snapshot(None).unwrap().pin_physical(TEST_TABLET, None).unwrap();
    assert_eq!(old.estimate_resident_rows(2), Ok(None));
    assert_eq!(old.estimate_resident_rows(5), Ok(Some(1)));
    assert_eq!(new.estimate_resident_rows(2), Ok(Some(1)));
}

#[test]
fn admitted_physical_scan_requires_a_merge_even_for_a_tombstone() {
    let fixture = Fixture::new();
    let engine = replay_wal(fixture.create_wal(), None, &[]).unwrap();
    let before = engine.snapshot(None).unwrap();
    assert_eq!(before.version(), 0);
    assert_eq!(before.can_read_physical_only(TEST_TABLET, None), Ok(true));
    assert_eq!(before.pin_physical(TEST_TABLET, None).unwrap().check_no_resident_rows(), Ok(()));

    let tx = engine.begin(Isolation::RepeatableRead, false).unwrap();
    fixture_write(&engine, &tx, TEST_TABLET, &[Mutation::delete(KEY)]).unwrap();
    assert_eq!(before.can_read_physical_only(TEST_TABLET, None), Ok(true));
    let own = engine.snapshot(Some(&tx)).unwrap();
    assert_eq!(own.can_read_physical_only(TEST_TABLET, None), Ok(false));
    let version = engine.commit(&tx).unwrap();
    let after = engine.snapshot(None).unwrap();
    assert_eq!(after.version(), version);
    assert_eq!(after.can_read_physical_only(TEST_TABLET, None), Ok(false));
    assert_eq!(read(&engine, &after), None);
    let changes = after.pin_physical(TEST_TABLET, None).and_then(|lease| lease.read_changes(&[KEY])).unwrap();
    let tombstone = changes[0].as_ref().unwrap();
    assert_eq!(tombstone.value, None);
    assert_eq!(
        tombstone
            .version
            .select_row_source(PhysicalRowVersion::AtMost(version - 1)),
        Ok(RowSource::Transaction)
    );
    assert_eq!(
        after.pin_physical(TEST_TABLET, None).unwrap().check_no_resident_rows(),
        Err(Error::PhysicalMergeRequired)
    );
    let range = |lower| ScanRange {
        lower,
        upper: Unbounded,
        reverse: false,
        limit: 0,
    };
    assert_eq!(
        before.pin_physical(TEST_TABLET, None).unwrap().check_physical_scan_range(range(Included(KEY))),
        Ok(())
    );
    let lease = after.pin_physical(TEST_TABLET, None).unwrap();
    assert_eq!(lease.check_physical_scan_range(range(Excluded(KEY))), Ok(()));
    assert_eq!(
        lease.check_physical_scan_range(range(Included(KEY))), Err(Error::PhysicalMergeRequired)
    );
    assert_eq!(before.pin_physical(TabletId(2), None).unwrap().check_no_resident_rows(), Ok(()));
    engine.close_admission().unwrap();
    assert!(matches!(engine.begin(Isolation::ReadCommitted, true), Err(Error::AdmissionClosed)));
    let current = engine.snapshot(None).unwrap();
    assert_eq!(current.version(), after.version());
    assert_eq!(current.pin_physical(TabletId(2), None).unwrap().check_no_resident_rows(), Ok(()));
    assert_eq!(after.pin_physical(TabletId(2), None).unwrap().check_no_resident_rows(), Ok(()));
    assert_eq!(current.can_read_physical_only(TabletId(2), None), Ok(true));
    engine.retire();
    assert_eq!(current.can_read_physical_only(TabletId(2), None), Err(Error::Fenced));
}

#[test]
fn physical_only_read_at_the_same_version_is_scoped_to_its_engine() {
    let first = Fixture::new();
    let second = Fixture::new();
    let first_engine = replay_wal(first.create_wal(), None, &[]).unwrap();
    let second_engine = replay_wal(second.create_wal(), None, &[]).unwrap();
    for (engine, tablet) in [(&first_engine, TabletId(2)), (&second_engine, TEST_TABLET)] {
        let tx = engine.begin(Isolation::ReadCommitted, false).unwrap();
        fixture_write(engine, &tx, tablet, &[put(KEY, b"visible")]).unwrap();
        engine.commit(&tx).unwrap();
    }
    let empty = first_engine.snapshot(None).unwrap();
    let populated = second_engine.snapshot(None).unwrap();
    assert_eq!(empty.version(), populated.version());
    assert_eq!(empty.can_read_physical_only(TEST_TABLET, None), Ok(true));
    assert_eq!(populated.can_read_physical_only(TEST_TABLET, None), Ok(false));
    assert_eq!(read(&second_engine, &populated), Some(b"visible".to_vec()));
}

#[test]
fn completed_read_handle_does_not_retain_the_storage_instance() {
    let fixture = Fixture::new();
    let engine = Arc::new(replay_wal(fixture.create_wal(), None, &[]).unwrap());
    let view = engine.snapshot(None).unwrap();
    let storage = Arc::downgrade(view.reader());
    let tx = engine.begin(Isolation::ReadCommitted, false).unwrap();
    drop(engine.snapshot(Some(&tx)).unwrap());
    engine.commit_with_storage(&tx).unwrap();
    let expired = engine.begin_for_client_until(
        Isolation::ReadCommitted, false, std::time::Instant::now(), 7, true,
    ).unwrap();
    let limit = std::time::Instant::now() + std::time::Duration::from_secs(2);
    while engine.transaction_outcome(&expired) == Ok(Outcome::Active) && std::time::Instant::now() < limit {
        std::thread::sleep(std::time::Duration::from_millis(1));
    }
    assert_eq!(engine.transaction_outcome(&expired), Ok(Outcome::Aborted));
    drop(view);
    drop(engine);

    // The publication thread releases its reader when it consumes the stop signal.
    let limit = std::time::Instant::now() + std::time::Duration::from_secs(2);
    while storage.strong_count() > 0 && std::time::Instant::now() < limit {
        std::thread::sleep(std::time::Duration::from_millis(1));
    }
    assert!(storage.upgrade().is_none());
    drop((tx, expired));
}

#[test]
fn clean_commit_survives_admission_rotation_and_releases_its_snapshot() {
    let fixture = Fixture::new();
    let wal = fixture.create_wal();
    let engine = Arc::new(replay_wal(wal.clone(), None, &[]).unwrap());
    let tx = engine.begin(Isolation::ReadCommitted, false).unwrap();
    let earlier = engine.snapshot(Some(&tx)).unwrap();

    let late_reader = engine.begin(Isolation::ReadCommitted, false).unwrap();
    let writer = engine.begin(Isolation::ReadCommitted, false).unwrap();
    fixture_write(&engine, &writer, TEST_TABLET, &[put(KEY, b"new")]).unwrap();
    let committed = engine.commit(&writer).unwrap();
    assert_eq!(read(&engine, &engine.snapshot(Some(&late_reader)).unwrap()), Some(b"new".to_vec()));
    engine.commit_with_storage(&late_reader).unwrap();
    assert_eq!(read(&engine, &earlier), None);
    assert_eq!(read(&engine, &engine.snapshot(Some(&tx)).unwrap()), Some(b"new".to_vec()));

    for _ in 0..1024 {
        let other = engine.begin(Isolation::ReadCommitted, false).unwrap();
        assert!(matches!(engine.commit_with_storage(&other).unwrap(), crate::CommitProgress::Published(_)));
    }
    let cutoff = wal.applied_tail().unwrap();
    for _ in 0..2 {
        assert!(matches!(engine.commit_with_storage(&tx).unwrap(),
                         crate::CommitProgress::Published(version) if version == committed));
    }
    assert_eq!(wal.applied_tail().unwrap(), cutoff);
    assert_eq!(earlier.can_read_physical_only(TabletId(2), None), Err(Error::InvalidSnapshot));
    let id = tx.id();
    engine.checkpoint().unwrap();
    assert_eq!(engine.transaction_outcome(&tx), Ok(Outcome::Committed { version: committed }));
    drop(tx);
    engine.checkpoint().unwrap();
    assert_eq!(engine.outcome(id), Ok(None));
}

#[test]
fn published_rows_release_decisions_only_when_storage_and_handles_allow_it() {
    for no_pending_sstables in [false, true] {
        let fixture = Fixture::new();
        let engine = replay_wal(fixture.create_wal(), None, &[]).unwrap();
        let write = |key| {
            let tx = engine.begin(Isolation::ReadCommitted, false).unwrap();
            fixture_write(&engine, &tx, TEST_TABLET, &[Mutation::insert(key, b"row")]).unwrap();
            engine.commit(&tx).unwrap();
            tx
        };
        let held = write(b"a");
        let released = write(b"b").id();
        let frozen = engine.freeze_tablet(TEST_TABLET, 0).unwrap();
        let position = frozen.applied_position();
        let installed = crate::TabletPublication {
            tablet: TEST_TABLET, from_exclusive: 0,
            through: position.prev_scn, replay_lsn: position.curr_lsn,
        };
        let budget = NonZeroUsize::new(8).unwrap();
        assert_eq!(engine.evict_published_rows(&frozen.boundary, installed, budget, no_pending_sstables),
                   Ok((2, false)));
        assert!(engine.outcome(held.id()).unwrap().is_some());
        assert_eq!(engine.outcome(released).unwrap().is_none(), no_pending_sstables);
    }
}

#[test]
fn one_checkpoint_reclaims_outcomes_beyond_a_full_batch_of_live_handles() {
    let fixture = Fixture::new();
    let engine = replay_wal(fixture.create_wal(), None, &[]).unwrap();
    let mut handles = Vec::new();
    for _ in 0..8_200 {
        let tx = engine.begin(Isolation::ReadCommitted, false).unwrap();
        engine.commit(&tx).unwrap();
        handles.push(tx);
    }
    let released = handles.split_off(4_096);
    let last = released.last().unwrap().id();
    drop(released);
    assert!(engine.outcome(last).unwrap().is_some());
    engine.checkpoint().unwrap();
    assert!(engine.outcome(handles[0].id()).unwrap().is_some());
    assert_eq!(engine.outcome(last), Ok(None));
}

#[test]
fn read_only_transaction_rejects_mutations_without_publishing_rows() {
    let fixture = Fixture::new();
    let wal = fixture.create_wal();
    let engine = replay_wal(wal.clone(), None, &[]).unwrap();
    let tx = engine.begin(Isolation::RepeatableRead, true).unwrap();
    let snapshot = engine.snapshot(Some(&tx)).unwrap();

    assert_eq!(
        fixture_write(&engine, &tx, TEST_TABLET, &[put(KEY, b"update")]),
        Err(Error::ReadOnly)
    );
    assert_eq!(
        fixture_insert(&engine, &tx, TEST_TABLET, &[put(KEY, b"insert")]),
        Err(Error::ReadOnly)
    );
    assert_eq!(read(&engine, &snapshot), None);
    engine.savepoint_named(&tx, b"readonly").unwrap();
    engine.rollback_to_named(&tx, b"readonly").unwrap();
    let id = tx.id();
    let tail = wal.applied_tail().unwrap();
    let version = engine.commit(&tx).unwrap();
    assert_eq!(engine.commit(&tx), Ok(version));
    assert_eq!(engine.outcome(id), Ok(Some(Outcome::Committed { version })));
    assert_eq!(wal.applied_tail().unwrap(), tail);
    let checkpoint = engine.checkpoint().unwrap();
    drop(engine);

    let engine = replay_wal(wal, Some(checkpoint.bytes()), &[]).unwrap();
    assert_eq!(engine.outcome(id), Ok(None));
    assert_eq!(read(&engine, &engine.snapshot(None).unwrap()), None);
}

#[test]
fn point_overlay_preserves_own_writes_undo_and_replayed_commits() {
    let fixture = Fixture::new();
    let engine = replay_wal(fixture.create_wal(), None, &[]).unwrap();
    let old = engine.snapshot(None).unwrap();
    let writer = engine.begin(Isolation::ReadCommitted, false).unwrap();
    fixture_write(&engine, &writer, TEST_TABLET, &[put(KEY, b"keep")]).unwrap();
    let point = engine.savepoint(&writer).unwrap();
    fixture_write(&engine, &writer, TEST_TABLET, &[put(KEY, b"discard")]).unwrap();

    let changes = |snapshot: &crate::Snapshot| {
        snapshot.pin_physical(TEST_TABLET, None).unwrap().read_changes(&[KEY]).unwrap().pop().unwrap()
    };
    assert_eq!(changes(&old), None);
    let own = engine.snapshot(Some(&writer)).unwrap();
    assert_eq!(changes(&own), Some(crate::PointChange {
        is_delta: false,
        base_version: 0,
        base_sequence: 0,
        value: Some(b"discard".to_vec()),
        version: VisibleVersion::OwnWrite,
    }));

    engine.rollback_to(&writer, &point).unwrap();
    let own = engine.snapshot(Some(&writer)).unwrap();
    assert_eq!(changes(&own), Some(crate::PointChange {
        is_delta: false,
        base_version: 0,
        base_sequence: 0,
        value: Some(b"keep".to_vec()),
        version: VisibleVersion::OwnWrite,
    }));

    let version = engine.commit(&writer).unwrap();
    assert_eq!(changes(&old), None);
    drop(engine);
    let engine = fixture.reopen();
    let new = engine.snapshot(None).unwrap();
    assert_eq!(changes(&new), Some(crate::PointChange {
        is_delta: false,
        base_version: 0,
        base_sequence: 0,
        value: Some(b"keep".to_vec()),
        version: VisibleVersion::Committed { version },
    }));
}

#[test]
fn pending_changes_are_relative_to_the_savepoint_and_exclude_undone_rows() {
    let fixture = Fixture::new();
    let engine = replay_wal(fixture.create_wal(), None, &[]).unwrap();
    let writer = engine.begin(Isolation::ReadCommitted, false).unwrap();
    assert!(!engine.has_pending_changes(&writer, None).unwrap());
    fixture_write(&engine, &writer, TEST_TABLET, &[put(KEY, b"outer")]).unwrap();
    engine.savepoint_named(&writer, b"outer").unwrap();
    assert!(engine.has_pending_changes(&writer, None).unwrap());
    assert!(!engine.has_pending_changes(&writer, Some(b"outer")).unwrap());

    for value in [b"first", b"again"] {
        fixture_write(&engine, &writer, TEST_TABLET, &[put(KEY, value)]).unwrap();
        assert!(engine.has_pending_changes(&writer, Some(b"outer")).unwrap());
        engine.rollback_to_named(&writer, b"outer").unwrap();
        assert!(!engine.has_pending_changes(&writer, Some(b"outer")).unwrap());
    }
    assert!(engine.has_pending_changes(&writer, None).unwrap());
    engine.commit(&writer).unwrap();
}

#[test]
fn named_savepoints_move_release_and_undo_survives_replay() {
    let fixture = Fixture::new();
    let wal = fixture.create_wal();
    let engine = replay_wal(wal.clone(), None, &[]).unwrap();
    let writer = engine.begin(Isolation::ReadCommitted, false).unwrap();
    fixture_write(&engine, &writer, TEST_TABLET, &[put(KEY, b"first")]).unwrap();
    engine.savepoint_named(&writer, b"retry").unwrap();
    fixture_write(&engine, &writer, TEST_TABLET, &[put(KEY, b"keep")]).unwrap();
    engine.savepoint_named(&writer, b"anchor").unwrap();
    let earlier_statement = engine.begin_statement(&writer).unwrap();
    let earlier_view = engine.statement_snapshot(&earlier_statement).unwrap();
    engine.savepoint_named(&writer, b"retry").unwrap();
    fixture_write(&engine, &writer, TEST_TABLET, &[put(KEY, b"discard")]).unwrap();
    engine.savepoint_named(&writer, b"discard").unwrap();
    engine.ensure_named_savepoint(&writer, b"retry").unwrap();
    let later_view = engine.snapshot(Some(&writer)).unwrap();
    assert_eq!(
        engine.savepoint_named(&writer, &[b'x'; 128]),
        Err(Error::InvalidSavepointName)
    );
    engine.rollback_to_named(&writer, b"retry").unwrap();
    assert_eq!(read(&engine, &earlier_view), Some(b"keep".to_vec()));
    assert_eq!(
        engine.reader().read_batch(&later_view, TEST_TABLET, &[KEY]),
        Err(Error::InvalidSnapshot)
    );
    engine
        .end_statement(&writer, &earlier_statement, false)
        .unwrap();
    assert_eq!(
        engine.release_savepoint_named(&writer, b"discard"),
        Err(Error::InvalidSavepoint)
    );
    let statement = engine.begin_statement(&writer).unwrap();
    let view = engine.statement_snapshot(&statement).unwrap();
    assert_eq!(read(&engine, &view), Some(b"keep".to_vec()));
    engine.savepoint_named(&writer, b"idle").unwrap();
    let idle_view = engine.snapshot(Some(&writer)).unwrap();
    engine.rollback_to_named(&writer, b"idle").unwrap();
    assert_eq!(
        engine.reader().read_batch(&idle_view, TEST_TABLET, &[KEY]),
        Err(Error::InvalidSnapshot)
    );
    let fresh_view = engine.snapshot(Some(&writer)).unwrap();
    assert_eq!(read(&engine, &fresh_view), Some(b"keep".to_vec()));
    engine.release_savepoint_named(&writer, b"anchor").unwrap();
    assert_eq!(
        engine.rollback_to_named(&writer, b"retry"),
        Err(Error::InvalidSavepoint)
    );
    assert_eq!(read(&engine, &view), Some(b"keep".to_vec()));
    engine.end_statement(&writer, &statement, false).unwrap();
    engine.commit(&writer).unwrap();
    drop(engine);

    let recovered = replay_wal(wal, None, &[]).unwrap();
    let view = recovered.snapshot(None).unwrap();
    assert_eq!(read(&recovered, &view), Some(b"keep".to_vec()));
}

#[test]
fn statement_snapshot_and_rollback_share_one_transaction_boundary() {
    let fixture = Fixture::new();
    let engine = replay_wal(fixture.create_wal(), None, &[]).unwrap();
    let index = TabletId(2);
    let unique = engine.begin(Isolation::ReadCommitted, false).unwrap();
    fixture_insert(&engine, &unique, index, &[put(b"duplicate", b"existing")]).unwrap();
    engine.commit(&unique).unwrap();
    let writer = engine.begin(Isolation::ReadCommitted, false).unwrap();
    let earlier = engine.savepoint(&writer).unwrap();
    fixture_write(&engine, &writer, TEST_TABLET, &[put(KEY, b"prior")]).unwrap();
    let statement = engine.begin_statement(&writer).unwrap();
    let view = engine.statement_snapshot(&statement).unwrap();

    let other = engine.begin(Isolation::ReadCommitted, false).unwrap();
    assert_eq!(
        engine.end_statement(&other, &statement, false),
        Err(Error::InvalidStatement)
    );
    fixture_write(
        &engine,
        &writer,
        TEST_TABLET,
        &[put(KEY, b"new"), put(b"extra", b"new")],
    )
        .unwrap();
    fixture_insert(&engine, &writer, index, &[put(b"new", b"new")]).unwrap();
    assert_eq!(read(&engine, &view), Some(b"prior".to_vec()));
    assert_eq!(
        fixture_insert(&engine, &writer, index, &[put(b"duplicate", b"new")]),
        Err(Error::DuplicateKey { row: 0 })
    );
    engine.end_statement(&writer, &statement, true).unwrap();

    let view = engine.snapshot(Some(&writer)).unwrap();
    assert_eq!(
        engine
            .reader().read_batch(&view, TEST_TABLET, &[KEY, b"extra"])
            .unwrap(),
        vec![Some(b"prior".to_vec()), None]
    );
    assert_eq!(
        engine.reader().read_batch(&view, index, &[b"new"]).unwrap(),
        vec![None]
    );
    assert_eq!(
        engine.end_statement(&writer, &statement, false),
        Err(Error::InvalidStatement)
    );
    engine.rollback_to(&writer, &earlier).unwrap();
    let successful = engine.begin_statement(&writer).unwrap();
    let statement_view = engine.statement_snapshot(&successful).unwrap();
    fixture_write(&engine, &writer, TEST_TABLET, &[put(KEY, b"final")]).unwrap();
    engine.end_statement(&writer, &successful, false).unwrap();
    assert_eq!(
        engine.reader().read_batch(&statement_view, TEST_TABLET, &[KEY]),
        Err(Error::InvalidStatement)
    );
    engine.commit(&writer).unwrap();
    let view = engine.snapshot(None).unwrap();
    assert_eq!(read(&engine, &view), Some(b"final".to_vec()));
}

#[test]
fn renewing_catalog_retry_snapshot_preserves_statement_rollback() {
    let fixture = Fixture::new();
    let engine = replay_wal(fixture.create_wal(), None, &[]).unwrap();
    let writer = engine.begin(Isolation::ReadCommitted, false).unwrap();
    let mut statement = engine.begin_statement(&writer).unwrap();
    let original = engine.statement_snapshot(&statement).unwrap();

    let other = engine.begin(Isolation::ReadCommitted, false).unwrap();
    fixture_write(&engine, &other, TEST_TABLET, &[put(KEY, b"committed")]).unwrap();
    engine.commit(&other).unwrap();

    let attempt = engine.savepoint(&writer).unwrap();
    assert_eq!(
        engine.write_statement_batch(&writer, &statement, TEST_TABLET, &[put(KEY, b"stale")]),
        Err(Error::StaleWrite)
    );
    engine.rollback_to(&writer, &attempt).unwrap();
    engine.release_savepoint(&writer, &attempt).unwrap();

    let renewed = engine.renew_statement_snapshot(&writer, &mut statement).unwrap();
    assert_eq!(read(&engine, &original), None);
    assert_eq!(read(&engine, &renewed), Some(b"committed".to_vec()));
    engine.write_statement_batch(&writer, &statement, TEST_TABLET, &[put(KEY, b"retry")]).unwrap();
    engine.end_statement(&writer, &statement, true).unwrap();
    engine.commit(&writer).unwrap();
    assert_eq!(read(&engine, &engine.snapshot(None).unwrap()), Some(b"committed".to_vec()));
}

#[test]
fn refreshing_own_statement_writes_keeps_the_commit_cutoff_across_nested_undo() {
    let fixture = Fixture::new();
    let wal = fixture.create_wal();
    let engine = replay_wal(wal.clone(), None, &[]).unwrap();
    let writer = engine.begin(Isolation::ReadCommitted, false).unwrap();
    let statement = engine.begin_statement(&writer).unwrap();
    let original = engine.statement_snapshot(&statement).unwrap();

    let other = engine.begin(Isolation::ReadCommitted, false).unwrap();
    fixture_write(&engine, &other, TEST_TABLET, &[put(b"later", b"committed")]).unwrap();
    engine.commit(&other).unwrap();
    assert!(matches!(
        engine.statement_current_snapshot(&other, &statement),
        Err(Error::InvalidStatement)
    ));

    let retry = engine.savepoint(&writer).unwrap();
    assert_eq!(
        engine.write_statement_batch(
            &writer,
            &statement,
            TEST_TABLET,
            &[put(b"later", b"stale")]
        ),
        Err(Error::StaleWrite)
    );
    engine
        .insert_statement_batch(&writer, &statement, TEST_TABLET, &[put(KEY, b"probe")], empty_base(&[BaseRow::Absent]))
        .unwrap();
    let speculative = engine.statement_current_snapshot(&writer, &statement).unwrap();
    assert_eq!(speculative.version(), original.version());
    assert_eq!(
        engine
            .reader().read_batch(&speculative, TEST_TABLET, &[KEY, b"later"])
            .unwrap(),
        vec![Some(b"probe".to_vec()), None]
    );
    assert_eq!(read(&engine, &original), None);

    engine.rollback_to(&writer, &retry).unwrap();
    assert_eq!(
        engine.reader().read_batch(&speculative, TEST_TABLET, &[KEY]),
        Err(Error::InvalidSnapshot)
    );
    let lookup = engine.statement_current_snapshot(&writer, &statement).unwrap();
    assert_eq!(lookup.version(), original.version());
    assert_eq!(
        engine.reader().read_batch(&lookup, TEST_TABLET, &[KEY, b"later"]).unwrap(),
        vec![None, None]
    );

    engine
        .insert_statement_batch(&writer, &statement, TEST_TABLET, &[put(KEY, b"final")], empty_base(&[BaseRow::Absent]))
        .unwrap();
    engine.release_savepoint(&writer, &retry).unwrap();
    assert_eq!(
        engine.rollback_to(&writer, &retry),
        Err(Error::InvalidSavepoint)
    );
    engine.end_statement(&writer, &statement, false).unwrap();
    assert!(matches!(
        engine.statement_current_snapshot(&writer, &statement),
        Err(Error::InvalidStatement)
    ));
    engine.commit(&writer).unwrap();
    drop(engine);

    let recovered = replay_wal(wal, None, &[]).unwrap();
    let view = recovered.snapshot(None).unwrap();
    assert_eq!(
        recovered
            .reader().read_batch(&view, TEST_TABLET, &[KEY, b"later"])
            .unwrap(),
        vec![Some(b"final".to_vec()), Some(b"committed".to_vec())]
    );
}

#[test]
fn statement_write_count_excludes_rows_already_deleted_by_the_transaction() {
    let fixture = Fixture::new();
    let engine = replay_wal(fixture.create_wal(), None, &[]).unwrap();
    let seed = engine.begin(Isolation::ReadCommitted, false).unwrap();
    fixture_write(&engine, &seed, TEST_TABLET, &[put(KEY, b"before")]).unwrap();
    engine.commit(&seed).unwrap();

    let writer = engine.begin(Isolation::ReadCommitted, false).unwrap();
    let statement = engine.begin_statement(&writer).unwrap();
    let delete = Mutation::delete_row(KEY, Some(KEY), b"before");
    assert_eq!(
        engine.write_statement_batch_count(&writer, &statement, TEST_TABLET, &[delete]),
        Ok(1)
    );
    engine.end_statement(&writer, &statement, false).unwrap();
    let statement = engine.begin_statement(&writer).unwrap();
    assert_eq!(
        engine.write_statement_batch_count(&writer, &statement, TEST_TABLET, &[delete]),
        Ok(0)
    );
    let update = Mutation::update(KEY, b"after", b"before");
    assert_eq!(
        engine.write_statement_batch_count(&writer, &statement, TEST_TABLET, &[update]),
        Ok(0)
    );
    engine.end_statement(&writer, &statement, true).unwrap();
    engine.commit(&writer).unwrap();
    assert_eq!(read(&engine, &engine.snapshot(None).unwrap()), None);
}

#[test]
fn statement_write_count_observes_earlier_mutations_in_the_same_batch() {
    let fixture = Fixture::new();
    let engine = replay_wal(fixture.create_wal(), None, &[]).unwrap();
    let seed = engine.begin(Isolation::ReadCommitted, false).unwrap();
    fixture_write(&engine, &seed, TEST_TABLET, &[put(KEY, b"before")]).unwrap();
    engine.commit(&seed).unwrap();

    let writer = engine.begin(Isolation::ReadCommitted, false).unwrap();
    let statement = engine.begin_statement(&writer).unwrap();
    let delete = Mutation::delete_row(KEY, Some(KEY), b"before");
    assert_eq!(
        engine.write_statement_batch_count(&writer, &statement, TEST_TABLET, &[delete, delete]),
        Ok(1)
    );
    let update = Mutation::update(KEY, b"after", b"before");
    assert_eq!(
        engine.write_statement_batch_count(&writer, &statement, TEST_TABLET, &[update]),
        Ok(0)
    );
    engine.end_statement(&writer, &statement, true).unwrap();
    engine.commit(&writer).unwrap();
    assert_eq!(read(&engine, &engine.snapshot(None).unwrap()), Some(b"before".to_vec()));
}

#[test]
fn statement_write_conflicts_with_commits_after_a_read_committed_snapshot() {
    let fixture = Fixture::new();
    let engine = replay_wal(fixture.create_wal(), None, &[]).unwrap();
    let seed = engine.begin(Isolation::ReadCommitted, false).unwrap();
    fixture_write(&engine, &seed, TEST_TABLET, &[put(KEY, b"before")]).unwrap();
    engine.commit(&seed).unwrap();

    let writer = engine.begin(Isolation::ReadCommitted, false).unwrap();
    let statement = engine.begin_statement(&writer).unwrap();
    let snapshot = engine.statement_snapshot(&statement).unwrap();
    assert_eq!(read(&engine, &snapshot), Some(b"before".to_vec()));

    let rival = engine.begin(Isolation::ReadCommitted, false).unwrap();
    fixture_write(&engine, &rival, TEST_TABLET, &[put(KEY, b"rival")]).unwrap();
    let delete = Mutation::delete(KEY);
    let batch = [put(b"prefix", b"staged"), delete];
    assert_eq!(
        engine.write_statement_batch(&writer, &statement, TEST_TABLET, &batch),
        Err(Error::Conflict)
    );
    engine.commit(&rival).unwrap();
    assert_eq!(
        engine.write_statement_batch(&writer, &statement, TEST_TABLET, &batch),
        Err(Error::StaleWrite)
    );

    // An independent write in the same transaction can legitimately start
    // from the later value. It does not make the old statement current.
    fixture_write(&engine, &writer, TEST_TABLET, &[put(KEY, b"later")]).unwrap();
    assert_eq!(
        engine.write_statement_batch(&writer, &statement, TEST_TABLET, &batch),
        Err(Error::StaleWrite)
    );
    let view = engine.snapshot(Some(&writer)).unwrap();
    assert_eq!(
        engine
            .reader().read_batch(&view, TEST_TABLET, &[KEY, b"prefix"])
            .unwrap(),
        vec![Some(b"later".to_vec()), None]
    );
    engine.abort(&writer).unwrap();
}

#[test]
fn repeatable_read_insert_distinguishes_active_and_committed_writers() {
    let fixture = Fixture::new();
    let engine = replay_wal(fixture.create_wal(), None, &[]).unwrap();
    let reader = engine.begin(Isolation::RepeatableRead, false).unwrap();
    let statement = engine.begin_statement(&reader).unwrap();
    let rival = engine.begin(Isolation::ReadCommitted, false).unwrap();
    let batch = [put(KEY, b"value")];
    fixture_write(&engine, &rival, TEST_TABLET, &batch).unwrap();

    assert_eq!(
        engine.insert_statement_batch(&reader, &statement, TEST_TABLET, &batch, empty_base(&[BaseRow::Absent])),
        Err(Error::Conflict)
    );
    engine.commit(&rival).unwrap();
    assert_eq!(
        engine.insert_statement_batch(&reader, &statement, TEST_TABLET, &batch, empty_base(&[BaseRow::Absent])),
        Err(Error::StaleWrite)
    );
    engine.abort(&reader).unwrap();
}

#[test]
fn statement_write_batches_share_snapshot_and_rollback() {
    let fixture = Fixture::new();
    let engine = replay_wal(fixture.create_wal(), None, &[]).unwrap();
    let writer = engine.begin(Isolation::ReadCommitted, false).unwrap();
    fixture_write(&engine, &writer, TEST_TABLET, &[put(KEY, b"before")]).unwrap();
    let statement = engine.begin_statement(&writer).unwrap();
    let snapshot = engine.statement_snapshot(&statement).unwrap();
    let other = engine.begin(Isolation::ReadCommitted, false).unwrap();
    let update = [put(KEY, b"after")];
    assert_eq!(
        engine.write_statement_batch(&other, &statement, TEST_TABLET, &update),
        Err(Error::InvalidStatement)
    );

    engine
        .write_statement_batch(&writer, &statement, TEST_TABLET, &update)
        .unwrap();
    let delete = Mutation::delete(KEY);
    engine
        .write_statement_batch(&writer, &statement, TEST_TABLET, &[delete])
        .unwrap();
    assert_eq!(read(&engine, &snapshot), Some(b"before".to_vec()));
    assert_eq!(read(&engine, &engine.snapshot(Some(&writer)).unwrap()), None);

    engine.end_statement(&writer, &statement, true).unwrap();
    assert_eq!(
        engine.write_statement_batch(&writer, &statement, TEST_TABLET, &update),
        Err(Error::InvalidStatement)
    );
    let completed = engine.begin_statement(&writer).unwrap();
    engine.end_statement(&writer, &completed, false).unwrap();
    assert_eq!(
        engine.write_statement_batch(&writer, &completed, TEST_TABLET, &update),
        Err(Error::InvalidStatement)
    );
    engine.abort(&other).unwrap();
    engine.commit(&writer).unwrap();
    drop(engine);

    let recovered = fixture.reopen();
    assert_eq!(
        read(&recovered, &recovered.snapshot(None).unwrap()),
        Some(b"before".to_vec())
    );
}

#[test]
fn one_transaction_writes_two_tablets_and_scans_at_a_statement_snapshot() {
    let fixture = Fixture::new();
    let engine = replay_wal(fixture.create_wal(), None, &[]).unwrap();
    let table = TabletId(41);
    let index = TabletId(42);
    let writer = engine.begin(Isolation::ReadCommitted, false).unwrap();
    fixture_write(&engine, &writer, table, &[put(b"a", b"row-a"), put(b"b", b"row-b")]).unwrap();
    fixture_write(
        &engine,
        &writer,
        index,
        &[put(b"a", b"index-a"), put(b"b", b"index-b")],
    )
        .unwrap();
    let point = engine.savepoint(&writer).unwrap();
    let older = engine.snapshot(None).unwrap();
    let own = engine.snapshot(Some(&writer)).unwrap();

    fixture_write(&engine, &writer, table, &[Mutation::delete(b"b")]).unwrap();
    fixture_write(&engine, &writer, index, &[put(b"b", b"discarded")]).unwrap();
    let page = own
        .pin_physical(table, None)
        .and_then(|lease| lease.scan_changes(ScanRange {
                lower: Included(b"a"),
                upper: Included(b"b"),
                reverse: true,
                limit: 1,
            }))
        .unwrap();
    assert_eq!(page[0].key, b"b");
    assert_eq!(page[0].value.as_deref(), Some(b"row-b".as_slice()));
    let newest = engine.snapshot(Some(&writer)).unwrap();
    let deleted = newest.pin_physical(table, None).unwrap().scan_changes(ScanRange {
        lower: Excluded(b"a"),
        upper: Unbounded,
        reverse: false,
        limit: 10,
    }).unwrap();
    assert_eq!(deleted.len(), 1);
    assert_eq!(deleted[0].key, b"b");
    assert_eq!(deleted[0].value, None);
    engine.rollback_to(&writer, &point).unwrap();
    engine.commit(&writer).unwrap();
    assert_eq!(
        engine.reader().read_batch(&older, index, &[b"b"]).unwrap(),
        vec![None]
    );
    drop(engine);

    let engine = fixture.reopen();
    let snapshot = engine.snapshot(None).unwrap();
    assert_eq!(
        engine.reader().read_batch(&snapshot, table, &[b"b"]).unwrap(),
        vec![Some(b"row-b".to_vec())]
    );
    assert_eq!(
        engine.reader().read_batch(&snapshot, index, &[b"b"]).unwrap(),
        vec![Some(b"index-b".to_vec())]
    );
    assert!(snapshot
        .pin_physical(table, None)
        .and_then(|lease| lease.scan_changes(ScanRange {
                lower: Excluded(b"a"),
                upper: Excluded(b"a"),
                reverse: false,
                limit: 10,
            }))
        .unwrap()
        .is_empty());
    assert_eq!(
        snapshot
            .pin_physical(table, None)
            .and_then(|lease| lease.scan_changes(ScanRange {
                lower: Included(b"b"),
                upper: Included(b"a"),
                reverse: false,
                limit: 10,
            })),
        Err(Error::InvalidBatch)
    );
}

#[test]
fn scan_pages_own_packed_rows_across_snapshots_and_resume_keys() {
    type ExpectedRow<'a> = (&'a [u8], Option<&'a [u8]>, VisibleVersion);

    let fixture = Fixture::new();
    let engine = replay_wal(fixture.create_wal(), None, &[]).unwrap();
    let tablet = TabletId(41);
    let initial = engine.begin(Isolation::ReadCommitted, false).unwrap();
    fixture_write(&engine, &initial, tablet, &[
        put(b"a", b"a1"), put(b"b", b"b1"), put(b"c", b"c1"),
    ]).unwrap();
    let first_version = engine.commit(&initial).unwrap();
    let old = engine.snapshot(None).unwrap();

    let writer = engine.begin(Isolation::ReadCommitted, false).unwrap();
    fixture_write(&engine, &writer, tablet, &[
        put(b"a", b"a2"), Mutation::delete(b"b"), put(b"d", b"d2"),
    ]).unwrap();
    let savepoint = engine.savepoint(&writer).unwrap();
    fixture_write(&engine, &writer, tablet, &[put(b"e", b"discard")]).unwrap();
    engine.rollback_to(&writer, &savepoint).unwrap();

    let check_page = |page: &crate::mvcc::ScanPage, expected: &[ExpectedRow]| {
        assert_eq!(page.rows.len(), expected.len());
        let mut offset = 0;
        for (row, (key, value, version)) in page.rows.iter().zip(expected) {
            assert_eq!(row.key.start, offset);
            assert_eq!(&page.bytes[row.key.clone()], *key);
            offset = row.key.end;
            assert_eq!(row.value.as_ref().map(|range| &page.bytes[range.clone()]), *value);
            if let Some(range) = &row.value {
                assert_eq!(range.start, offset);
                offset = range.end;
            }
            assert_eq!(row.version, *version);
        }
        assert_eq!(offset, page.bytes.len());
    };

    let own = engine.snapshot(Some(&writer)).unwrap();
    let own_page = own.pin_physical(tablet, None).unwrap().scan_page(ScanRange {
        lower: Included(b"a"), upper: Unbounded, reverse: false, limit: 2,
    }).unwrap();
    check_page(&own_page, &[
        (b"a", Some(b"a2"), VisibleVersion::OwnWrite),
        (b"b", None, VisibleVersion::OwnWrite),
    ]);

    let second_version = engine.commit(&writer).unwrap();
    let newest = engine.snapshot(None).unwrap();
    let lease = newest.pin_physical(tablet, None).unwrap();
    let first = lease.scan_page(ScanRange {
        lower: Included(b"a"), upper: Unbounded, reverse: false, limit: 2,
    }).unwrap();
    check_page(&first, &[
        (b"a", Some(b"a2"), VisibleVersion::Committed { version: second_version }),
        (b"b", None, VisibleVersion::Committed { version: second_version }),
    ]);
    let resume = first.rows.last().unwrap().key.clone();
    let resume_key = first.bytes[resume].to_vec();
    let second = lease.scan_page(ScanRange {
        lower: Excluded(&resume_key), upper: Unbounded, reverse: false, limit: 2,
    }).unwrap();
    check_page(&second, &[
        (b"c", Some(b"c1"), VisibleVersion::Committed { version: first_version }),
        (b"d", Some(b"d2"), VisibleVersion::Committed { version: second_version }),
    ]);
    let reverse = lease.scan_page(ScanRange {
        lower: Unbounded, upper: Unbounded, reverse: true, limit: 2,
    }).unwrap();
    check_page(&reverse, &[
        (b"d", Some(b"d2"), VisibleVersion::Committed { version: second_version }),
        (b"c", Some(b"c1"), VisibleVersion::Committed { version: first_version }),
    ]);
    let reverse_resume = reverse.rows.last().unwrap().key.clone();
    let reverse_key = reverse.bytes[reverse_resume].to_vec();
    let reverse_second = lease.scan_page(ScanRange {
        lower: Unbounded, upper: Excluded(&reverse_key), reverse: true, limit: 2,
    }).unwrap();
    check_page(&reverse_second, &[
        (b"b", None, VisibleVersion::Committed { version: second_version }),
        (b"a", Some(b"a2"), VisibleVersion::Committed { version: second_version }),
    ]);
    drop(lease);
    assert_eq!(&first.bytes[first.rows[0].key.clone()], b"a");

    let old_page = old.pin_physical(tablet, None).unwrap().scan_page(ScanRange {
        lower: Included(b"a"), upper: Unbounded, reverse: false, limit: 4,
    }).unwrap();
    check_page(&old_page, &[
        (b"a", Some(b"a1"), VisibleVersion::Committed { version: first_version }),
        (b"b", Some(b"b1"), VisibleVersion::Committed { version: first_version }),
        (b"c", Some(b"c1"), VisibleVersion::Committed { version: first_version }),
    ]);
}

#[test]
fn borrowed_scan_rows_outlive_rollback_of_staged_versions() {
    let fixture = Fixture::new();
    let engine = replay_wal(fixture.create_wal(), None, &[]).unwrap();
    let writer = engine.begin(Isolation::ReadCommitted, false).unwrap();
    fixture_write(&engine, &writer, TEST_TABLET, &[put(KEY, b"staged")]).unwrap();

    let snapshot = engine.snapshot(Some(&writer)).unwrap();
    let page = snapshot
        .pin_physical(TEST_TABLET, None)
        .unwrap()
        .scan_borrowed_page(ScanRange {
            lower: Included(KEY),
            upper: Unbounded,
            reverse: false,
            limit: 1,
        })
        .unwrap();
    assert_eq!(page.rows.len(), 1);
    assert_eq!(page.rows[0].key(), KEY);
    assert_eq!(page.rows[0].value(), Some(b"staged".as_slice()));

    drop(snapshot);
    engine.abort(&writer).unwrap();
    assert_eq!(page.rows[0].key(), KEY);
    assert_eq!(page.rows[0].value(), Some(b"staged".as_slice()));
    drop(page);
    assert_eq!(read(&engine, &engine.snapshot(None).unwrap()), None);
}

#[test]
fn projected_borrowed_pages_keep_null_empty_and_absent_columns_distinct() {
    fn fields(columns: &[(u32, Option<&[u8]>)]) -> Vec<u8> {
        let mut bytes = (-1_i32).to_be_bytes().to_vec();
        bytes.extend((columns.len() as u32).to_be_bytes());
        for &(id, value) in columns {
            bytes.extend(id.to_be_bytes());
            bytes.extend(value.map_or(0, |v| v.len() as u32 + 1).to_be_bytes());
            bytes.extend(value.unwrap_or_default());
        }
        bytes
    }
    let pad = [9; 4096];
    let before = fields(&[(1, Some(&pad)), (2, Some(b"old")), (3, Some(b"")), (4, Some(b"base"))]);
    let delta = fields(&[(2, None), (4, Some(b"new"))]);
    let fixture = Fixture::new();
    let engine = replay_wal(fixture.create_wal(), None, &[]).unwrap();
    let writer = engine.begin(Isolation::ReadCommitted, false).unwrap();
    fixture_write(&engine, &writer, TEST_TABLET, &[Mutation::update_columns(KEY, &delta, &before)]).unwrap();
    let snapshot = engine.snapshot(Some(&writer)).unwrap();
    let mut lease = snapshot.pin_physical(TEST_TABLET, None).unwrap();
    let range = || ScanRange { lower: Included(KEY), upper: Unbounded, reverse: false, limit: 1 };
    for (ids, expected) in [
        (vec![4, 3, 2, 4, 5], fields(&[(2, None), (3, Some(b"")), (4, Some(b"new"))])),
        (vec![5], fields(&[])),
        (vec![1], fields(&[(1, Some(&pad))])),
        (vec![], fields(&[(1, Some(&pad)), (2, None), (3, Some(b"")), (4, Some(b"new"))])),
    ] {
        lease.set_projection(&ids);
        let point = lease.read_changes(&[KEY]).unwrap();
        let point = point[0].as_ref().unwrap();
        assert_eq!(point.value.as_deref(), Some(expected.as_slice()));
        assert_eq!(lease.check_physical_scan_range(range()), Err(Error::PhysicalMergeRequired));
        // First use the prefetched page, then request the same range directly.
        for _ in 0..2 {
            let page = lease.scan_borrowed_page(range()).unwrap();
            assert_eq!(page.rows.len(), 1);
            assert_eq!(page.rows[0].value(), Some(expected.as_slice()));
        }
    }
}

#[test]
fn prefetched_borrowed_rows_outlive_rollback_of_staged_versions() {
    let fixture = Fixture::new();
    let engine = replay_wal(fixture.create_wal(), None, &[]).unwrap();
    let writer = engine.begin(Isolation::ReadCommitted, false).unwrap();
    fixture_write(&engine, &writer, TEST_TABLET, &[put(KEY, b"staged")]).unwrap();

    let snapshot = engine.snapshot(Some(&writer)).unwrap();
    let lease = snapshot.pin_physical(TEST_TABLET, None).unwrap();
    let range = || ScanRange {
        lower: Included(KEY),
        upper: Unbounded,
        reverse: false,
        limit: 1,
    };
    assert_eq!(lease.check_physical_scan_range(range()), Err(Error::PhysicalMergeRequired));
    drop(snapshot);
    engine.abort(&writer).unwrap();

    let page = lease.scan_borrowed_page(range()).unwrap();
    assert_eq!(page.rows.len(), 1);
    assert_eq!(page.rows[0].key(), KEY);
    assert_eq!(page.rows[0].value(), Some(b"staged".as_slice()));
    drop(page);
    drop(lease);
    assert_eq!(read(&engine, &engine.snapshot(None).unwrap()), None);
}

#[test]
fn disjoint_keys_in_one_tablet_can_finish_while_one_version_chain_is_locked() {
    use std::{sync::{mpsc, Mutex}, thread, time::Duration};

    let fixture = Fixture::new();
    let engine = replay_wal(fixture.create_wal(), None, &[]).unwrap();
    let first = engine.begin(Isolation::ReadCommitted, false).unwrap();
    let second = engine.begin(Isolation::ReadCommitted, false).unwrap();
    let blocked = engine.begin(Isolation::ReadCommitted, false).unwrap();
    let first_id = first.id();
    let (entered, ready) = mpsc::channel();
    let (resume, wait) = mpsc::channel();
    let wait = Mutex::new(wait);
    let timeout = Duration::from_secs(5);
    *engine.before_row_install.lock().unwrap() = Some(Arc::new(move |id| {
        if id == first_id {
            entered.send(()).unwrap();
            wait.lock().unwrap().recv_timeout(timeout).unwrap();
        }
    }));
    let (waiting, observed_wait) = mpsc::channel();
    let blocked_id = blocked.id();
    *engine.before_row_wait.lock().unwrap() = Some(Arc::new(move |id| {
        if id == blocked_id { let _ = waiting.send(()); }
    }));
    thread::scope(|threads| {
        let a = threads.spawn(|| fixture_insert(&engine, &first, TEST_TABLET, &[put(b"a", b"1")]));
        ready.recv_timeout(timeout).unwrap();
        let contender = threads.spawn(|| fixture_insert(&engine, &blocked, TEST_TABLET, &[put(b"a", b"other")]));
        observed_wait.recv_timeout(timeout).unwrap();
        fixture_insert(&engine, &second, TEST_TABLET, &[put(b"b", b"2")]).unwrap();
        engine.commit(&second).unwrap();
        resume.send(()).unwrap();
        a.join().unwrap().unwrap();
        assert_eq!(contender.join().unwrap(), Err(Error::Conflict));
    });
    engine.abort(&blocked).unwrap();
    engine.commit(&first).unwrap();
    let view = engine.snapshot(None).unwrap();
    assert_eq!(engine.reader().read_batch(&view, TEST_TABLET, &[b"a", b"b"]).unwrap(),
               [Some(b"1".to_vec()), Some(b"2".to_vec())]);
}

#[test]
fn waiting_for_one_tablet_index_allows_another_tablet_to_commit() {
    use std::{sync::mpsc, thread, time::{Duration, Instant}};

    let fixture = Fixture::new();
    let engine = replay_wal(fixture.create_wal(), None, &[]).unwrap();
    let first = engine.begin(Isolation::ReadCommitted, false).unwrap();
    fixture_insert(&engine, &first, TEST_TABLET, &[put(b"a", b"1")]).unwrap();
    engine.commit(&first).unwrap();
    let blocked = engine.begin(Isolation::ReadCommitted, false).unwrap();
    let other = engine.begin(Isolation::ReadCommitted, false).unwrap();
    fixture_insert(&engine, &other, TabletId(TEST_TABLET.0 + 1), &[put(b"c", b"3")]).unwrap();

    let index = engine.reader().state.write().unwrap().rows.reclaim_index(TEST_TABLET).unwrap();
    let owners = Arc::strong_count(&index);
    let timeout = Duration::from_secs(5);
    let (published, done) = mpsc::channel();
    thread::scope(|threads| {
        let latch = index.write().unwrap();
        let waiter = threads.spawn(|| fixture_insert(&engine, &blocked, TEST_TABLET, &[put(b"b", b"2")]));
        let deadline = Instant::now() + timeout;
        while Arc::strong_count(&index) == owners && Instant::now() < deadline {
            thread::yield_now();
        }
        let waiting = Arc::strong_count(&index) > owners;
        threads.spawn(|| published.send(engine.commit(&other)).unwrap());
        let committed = done.recv_timeout(timeout);
        drop(latch);
        assert!(waiting);
        committed.unwrap().unwrap();
        waiter.join().unwrap().unwrap();
    });
    engine.commit(&blocked).unwrap();
}

#[test]
fn concurrent_first_inserts_of_one_key_reserve_one_version_chain() {
    use std::{sync::Barrier, thread};

    let fixture = Fixture::new();
    let engine = replay_wal(fixture.create_wal(), None, &[]).unwrap();
    let writers: Vec<_> = (0..8).map(|_| engine.begin(Isolation::ReadCommitted, false).unwrap()).collect();
    let start = Barrier::new(writers.len());
    let results = thread::scope(|threads| {
        writers.iter().map(|writer| threads.spawn(|| {
            start.wait();
            fixture_insert(&engine, writer, TEST_TABLET, &[put(KEY, b"winner")])
        })).collect::<Vec<_>>().into_iter().map(|t| t.join().unwrap()).collect::<Vec<_>>()
    });
    let mut winners = 0;
    for (writer, result) in writers.iter().zip(results) {
        match result {
            Ok(()) => { engine.commit(writer).unwrap(); winners += 1; }
            Err(Error::Conflict) => engine.abort(writer).unwrap(),
            other => panic!("unexpected insert result {other:?}"),
        }
    }
    assert_eq!(winners, 1);
    assert_eq!(read(&engine, &engine.snapshot(None).unwrap()), Some(b"winner".to_vec()));
}

#[test]
fn unique_insert_checks_conflicts_without_staging_a_partial_batch() {
    let fixture = Fixture::new();
    let engine = replay_wal(fixture.create_wal(), None, &[]).unwrap();
    let tablet = TabletId(41);
    let first = engine.begin(Isolation::ReadCommitted, false).unwrap();
    let second = engine.begin(Isolation::ReadCommitted, false).unwrap();
    fixture_insert(&engine, &first, tablet, &[put(b"b", b"owner")]).unwrap();

    let candidate = [put(b"a", b"prefix"), put(b"b", b"duplicate")];
    assert_eq!(
        fixture_insert(&engine, &second, tablet, &candidate),
        Err(Error::Conflict)
    );
    engine.commit(&first).unwrap();
    assert_eq!(
        fixture_insert(&engine, &second, tablet, &candidate),
        Err(Error::DuplicateKey { row: 1 })
    );
    assert_eq!(
        fixture_insert(
            &engine,
            &second,
            tablet,
            &[put(b"b", b"already committed"), put(b"a", b"first"), put(b"a", b"second")]
        ),
        Err(Error::DuplicateKey { row: 0 })
    );
    let own = engine.snapshot(Some(&second)).unwrap();
    assert_eq!(
        engine.reader().read_batch(&own, tablet, &[b"a", b"b"]).unwrap(),
        vec![None, Some(b"owner".to_vec())]
    );
    assert_eq!(
        fixture_insert(
            &engine,
            &second,
            tablet,
            &[put(b"a", b"first"), put(b"a", b"second")]
        ),
        Err(Error::DuplicateKey { row: 1 })
    );
    fixture_insert(&engine, &second, tablet, &[put(b"a", b"first")]).unwrap();
    engine.commit(&second).unwrap();
}

#[test]
fn deferred_reads_pin_the_first_observed_version() {
    let dir = Fixture::new();
    let engine = replay_wal(dir.create_wal(), None, &[]).unwrap();
    let tx = engine.begin(Isolation::RepeatableRead, false).unwrap();
    let view = engine.snapshot(None).unwrap();
    let mut reader = crate::ReadTransaction::begin_until(
        view.reader().clone(), Isolation::RepeatableRead, read_deadline(),
    ).unwrap();
    drop(view);
    engine.savepoint_named(&tx, b"before_read").unwrap();
    let writer = engine.begin(Isolation::ReadCommitted, false).unwrap();
    fixture_write(&engine, &writer, TEST_TABLET, &[put(KEY, b"first")]).unwrap();
    let first = engine.commit(&writer).unwrap();
    assert_eq!(engine.reader().oldest_readable_version().unwrap(), first);

    let view = engine.snapshot(Some(&tx)).unwrap();
    assert_eq!(view.version(), first);
    assert_eq!(read(&engine, &view), Some(b"first".to_vec()));
    reader.refresh(&engine.snapshot(None).unwrap()).unwrap();
    drop(view);

    let writer = engine.begin(Isolation::ReadCommitted, false).unwrap();
    fixture_write(&engine, &writer, TEST_TABLET, &[put(KEY, b"second")]).unwrap();
    let second = engine.commit(&writer).unwrap();
    assert!(second > first);
    assert_eq!(engine.reader().oldest_readable_version().unwrap(), first);
    engine.rollback_to_named(&tx, b"before_read").unwrap();
    assert_eq!(engine.snapshot(Some(&tx)).unwrap().version(), first);
    reader.refresh(&engine.snapshot(None).unwrap()).unwrap();
    assert_eq!(reader.snapshot().unwrap().version(), first);

    engine.abort(&tx).unwrap();
    drop(reader);
    assert_eq!(engine.reader().oldest_readable_version().unwrap(), second);
}

#[test]
fn old_snapshot_survives_concurrent_commit_and_undo_survives_reopen() {
    let fixture = Fixture::new();
    let engine = replay_wal(fixture.create_wal(), None, &[]).unwrap();
    let seed = engine.begin(Isolation::ReadCommitted, false).unwrap();
    fixture_write(&engine, &seed, TEST_TABLET, &[put(KEY, b"old")]).unwrap();
    engine.commit(&seed).unwrap();

    let reader = engine.begin(Isolation::RepeatableRead, false).unwrap();
    let writer = engine.begin(Isolation::ReadCommitted, false).unwrap();
    let older_snapshot = engine.snapshot(Some(&reader)).unwrap();

    fixture_write(&engine, &writer, TEST_TABLET, &[put(KEY, b"new")]).unwrap();
    let earlier = engine.savepoint(&writer).unwrap();
    fixture_write(&engine, &writer, TEST_TABLET, &[put(KEY, b"undone")]).unwrap();
    let later = engine.savepoint(&writer).unwrap();
    engine.rollback_to(&writer, &earlier).unwrap();
    assert_eq!(
        engine.rollback_to(&writer, &later),
        Err(Error::InvalidSavepoint)
    );
    assert_eq!(
        read(&engine, &engine.snapshot(Some(&writer)).unwrap()),
        Some(b"new".to_vec())
    );
    assert_eq!(read(&engine, &older_snapshot), Some(b"old".to_vec()));

    let version = std::thread::scope(|scope| {
        let decision = scope.spawn(|| engine.commit(&writer).unwrap());
        assert_eq!(read(&engine, &older_snapshot), Some(b"old".to_vec()));
        decision.join().unwrap()
    });
    assert_eq!(engine.commit(&writer), Ok(version));
    assert_eq!(
        engine.outcome(writer.id()),
        Ok(Some(Outcome::Committed { version }))
    );
    assert_eq!(
        read(&engine, &engine.snapshot(Some(&reader)).unwrap()),
        Some(b"old".to_vec())
    );
    assert_eq!(
        read(&engine, &engine.snapshot(None).unwrap()),
        Some(b"new".to_vec())
    );
    assert_eq!(
        fixture_write(&engine, &reader, TEST_TABLET, &[put(KEY, b"stale")]),
        Err(Error::StaleWrite)
    );
    engine.abort(&reader).unwrap();
    drop(engine);

    let reopened = fixture.reopen();
    assert_eq!(
        reopened.outcome(writer.id()),
        Ok(Some(Outcome::Committed { version }))
    );
    assert_eq!(
        read(&reopened, &reopened.snapshot(None).unwrap()),
        Some(b"new".to_vec())
    );
}

#[test]
fn failed_batch_leaves_no_versions_and_undo_releases_keys() {
    let fixture = Fixture::new();
    let engine = replay_wal(fixture.create_wal(), None, &[]).unwrap();
    let writer = engine.begin(Isolation::ReadCommitted, false).unwrap();
    let rival = engine.begin(Isolation::ReadCommitted, false).unwrap();
    let point = engine.savepoint(&writer).unwrap();
    fixture_write(&engine, &writer, TEST_TABLET, &[put(KEY, b"mine")]).unwrap();
    assert_eq!(
        fixture_write(
            &engine,
            &rival,
            TEST_TABLET,
            &[put(b"free", b"none"), put(KEY, b"conflict")]
        ),
        Err(Error::Conflict)
    );
    let rival_view = engine.snapshot(Some(&rival)).unwrap();
    assert_eq!(
        engine
            .reader().read_batch(&rival_view, TEST_TABLET, &[b"free", KEY])
            .unwrap(),
        vec![None, None]
    );
    assert_eq!(
        fixture_write(
            &engine,
            &rival,
            TEST_TABLET,
            &[put(b"free", b"none"), put(b"", b"invalid")]
        ),
        Err(Error::InvalidBatch)
    );
    engine.rollback_to(&writer, &point).unwrap();
    fixture_write(&engine, &rival, TEST_TABLET, &[put(KEY, b"theirs")]).unwrap();
    engine.commit(&rival).unwrap();
    engine.abort(&writer).unwrap();
    assert_eq!(
        read(&engine, &engine.snapshot(None).unwrap()),
        Some(b"theirs".to_vec())
    );
}

#[test]
fn failed_nested_undo_and_abort_leave_only_full_rollback_available() {
    let fixture = Fixture::new();
    let wal = fixture.create_wal();
    let engine = std::sync::Arc::new(replay_wal(wal.clone(), None, &[]).unwrap());
    let tx = engine.begin(Isolation::ReadCommitted, false).unwrap();
    let outer = engine.begin_statement(&tx).unwrap();
    engine.write_statement_batch(&tx, &outer, TEST_TABLET, &[put(KEY, b"outer")]).unwrap();
    let inner = engine.begin_statement(&tx).unwrap();
    engine.write_statement_batch(&tx, &inner, TEST_TABLET, &[put(KEY, b"inner")]).unwrap();

    wal.set_local_append_enabled(false).unwrap();
    let refused = Error::Wal(wal::Error::LocalAppendDisabled);
    assert_eq!(engine.end_statement(&tx, &inner, true), Err(refused));
    assert_eq!(engine.abort(&tx), Err(refused));
    wal.set_local_append_enabled(true).unwrap();

    assert!(matches!(engine.begin_statement(&tx), Err(Error::RollbackRequired)));
    assert!(matches!(engine.commit_with_storage(&tx), Err(Error::RollbackRequired)));
    engine.abort(&tx).unwrap();
    assert_eq!(engine.outcome(tx.id()), Ok(Some(Outcome::Aborted)));
    assert_eq!(read(&engine, &engine.snapshot(None).unwrap()), None);
}

#[test]
fn wal_failure_fences_admission_without_publishing() {
    let fixture = Fixture::new();
    let wal = fixture.create_wal();
    let engine = replay_wal(wal.clone(), None, &[]).unwrap();
    // Persist redo before closing the WAL to exercise recovery of a known transaction.
    engine.set_memory_budget(0);
    let tx = engine.begin(Isolation::ReadCommitted, false).unwrap();
    fixture_write(&engine, &tx, TEST_TABLET, &[put(KEY, b"undecided")]).unwrap();
    wal.close().unwrap();
    assert_eq!(engine.commit(&tx), Err(Error::Wal(wal::Error::Closed)));
    assert!(matches!(
        engine.begin(Isolation::ReadCommitted, false),
        Err(Error::Fenced)
    ));
    assert_eq!(engine.outcome(tx.id()), Err(Error::Fenced));
    drop(engine);
    let reopened = fixture.reopen();
    assert_eq!(reopened.outcome(tx.id()), Ok(Some(Outcome::Aborted)));
    assert_eq!(read(&reopened, &reopened.snapshot(None).unwrap()), None);
}

#[test]
fn recovery_rejects_invalid_transaction_part() {
    let fixture = Fixture::new();
    let wal = fixture.create_wal();
    wal.append(
        &log::encode(wal::MAX_LOG_BODY_SIZE, TxId(0), 0, log::Event::ReserveIds(1024)).unwrap(),
        0,
    )
    .unwrap();
    let payload = log::encode(wal::MAX_LOG_BODY_SIZE, TxId(1), 2, log::Event::Decision(Decision::Commit)).unwrap();
    wal.append(&payload, 0).unwrap();
    assert!(matches!(replay_wal(wal, None, &[]), Err(Error::InvalidLog)));
}

#[test]
fn recovery_rejects_an_unrecognized_record_header() {
    let fixture = Fixture::new();
    let wal = fixture.create_wal();
    let mut payload = log::encode(wal::MAX_LOG_BODY_SIZE, TxId(0), 0, log::Event::ReserveIds(1024)).unwrap();
    payload[0] ^= 0xff;
    wal.append(&payload, 0).unwrap();
    assert!(matches!(replay_wal(wal, None, &[]), Err(Error::InvalidLog)));
}

#[test]
fn tombstones_preserve_storage_rowkeys_across_recovery() {
    use crate::FrozenTabletData;

    let fixture = Fixture::new();
    let wal = fixture.create_wal();
    let engine = replay_wal(wal.clone(), None, &[]).unwrap();
    let ordered = b"case-folded";
    let storage = b"Case-Folded\0signed-component";
    let writer = engine.begin(Isolation::ReadCommitted, false).unwrap();
    fixture_write(
        &engine,
        &writer,
        TEST_TABLET,
        &[
            Mutation::delete_row(ordered, Some(storage), storage),
        ],
    )
        .unwrap();
    let savepoint = engine.savepoint(&writer).unwrap();
    fixture_write(
        &engine,
        &writer,
        TEST_TABLET,
        &[Mutation::delete_row(ordered, Some(b"rolled back"), b"rolled back")],
    )
        .unwrap();
    engine.rollback_to(&writer, &savepoint).unwrap();
    let cutoff = engine.commit(&writer).unwrap();
    let checkpoint = engine.checkpoint().unwrap();

    let after_cutoff = engine.begin(Isolation::ReadCommitted, false).unwrap();
    fixture_write(
        &engine,
        &after_cutoff,
        TEST_TABLET,
        &[Mutation::delete_row(b"suffix", Some(b"Suffix"), b"Suffix")],
    )
        .unwrap();
    let suffix_version = engine.commit(&after_cutoff).unwrap();
    drop(engine);
    wal.close().unwrap();

    for from_checkpoint in [false, true] {
        let wal = Stream::open(&fixture.0).unwrap();
        let engine = if from_checkpoint {
            replay_wal(wal.clone(), Some(checkpoint.bytes()), &[]).unwrap()
        } else {
            replay_wal(wal.clone(), None, &[]).unwrap()
        };
        let snapshot = engine.snapshot(None).unwrap();
        assert_eq!(
            engine
                .reader().read_batch(&snapshot, TEST_TABLET, &[ordered, b"suffix"])
                .unwrap(),
            [None, None]
        );
        assert!(snapshot.pin_physical(TEST_TABLET, None).and_then(|lease| lease.read_changes(&[ordered, b"suffix"]))
            .unwrap()
            .iter()
            .all(|change| change.as_ref().is_some_and(|change| change.value.is_none())));

        let rows = engine.freeze_tablet(TEST_TABLET, 0).unwrap().rows;
        let tombstones: Vec<_> = rows.map(|row| {
            let FrozenTabletData::Delete(storage_key) = row.data else { panic!("expected a tombstone") };
            let crate::FrozenRowVersion::Committed { version } = row.version else { panic!("expected a commit") };
            (row.key.to_vec(), storage_key.to_vec(), version)
        }).collect();
        assert_eq!(tombstones, [
            (ordered.to_vec(), storage.to_vec(), cutoff),
            (b"suffix".to_vec(), b"Suffix".to_vec(), suffix_version),
        ]);
        drop(engine);
        wal.close().unwrap();
    }
}

#[test]
fn rejects_invalid_tombstone_sizes_before_staging_and_on_restore() {
    let fixture = Fixture::new();
    let wal = fixture.create_wal();
    let engine = replay_wal(wal.clone(), None, &[]).unwrap();
    let writer = engine.begin(Isolation::ReadCommitted, false).unwrap();
    let before = wal.progress().unwrap();

    let wide = vec![b'x'; wal::MAX_LOG_BODY_SIZE];
    for invalid in [
        Mutation::delete_row(b"empty", Some(b""), b""),
        Mutation::delete_row(b"wide", Some(&wide), &wide),
    ] {
        assert_eq!(
            fixture_write(&engine, &writer, TEST_TABLET, &[put(KEY, b"unused"), invalid]),
            Err(Error::InvalidBatch)
        );
    }
    assert_eq!(
        read(&engine, &engine.snapshot(Some(&writer)).unwrap()),
        None
    );
    assert_eq!(wal.progress().unwrap().end_lsn, before.end_lsn);

    let ordered = b"folded";
    let storage = b"Lossless";
    let rows = [Mutation::delete_row(ordered, Some(storage), storage)];
    let mut redo = log::encode(wal::MAX_LOG_BODY_SIZE,
        writer.id(),
        1,
        log::Event::Redo {
            tablet: TEST_TABLET,
            first: 1,
            rows: &rows,
        },
    )
    .unwrap();
    let len_at = redo.windows(ordered.len()).position(|bytes| bytes == ordered).unwrap() - size_of::<u32>();
    assert_eq!(
        &redo[len_at..len_at + size_of::<u32>()],
        &((1u32 << 31) | storage.len() as u32).to_le_bytes()
    );
    for invalid in [1u32 << 31, (1u32 << 31) | (storage.len() as u32 + 1)] {
        redo[len_at..len_at + size_of::<u32>()].copy_from_slice(&invalid.to_le_bytes());
        assert!(matches!(log::decode(wal::MAX_LOG_BODY_SIZE, &redo), Err(Error::InvalidLog)));
    }

    fixture_write(&engine, &writer, TEST_TABLET, &rows).unwrap();
    engine.commit(&writer).unwrap();
    let mut image = engine.checkpoint().unwrap().bytes().to_vec();
    let checksum_at = image.len() - size_of::<u64>();
    let key_at = image.windows(ordered.len()).position(|bytes| bytes == ordered).unwrap();
    let len_at = key_at - 1 - size_of::<u64>();
    assert_eq!(
        &image[len_at..len_at + size_of::<u64>()],
        &((1u64 << 63) | storage.len() as u64).to_le_bytes()
    );
    for invalid in [1u64 << 63, (1u64 << 63) | (storage.len() as u64 + 1)] {
        image[len_at..len_at + size_of::<u64>()].copy_from_slice(&invalid.to_le_bytes());
        let checksum = wal::crc64(&image[..checksum_at]);
        image[checksum_at..].copy_from_slice(&checksum.to_le_bytes());
        assert!(matches!(
            crate::Checkpoint::decode(&image),
            Err(Error::InvalidCheckpoint)
        ));
    }
}

#[test]
fn frozen_tablet_counts_presence_across_savepoints_and_recovery() {
    let fixture = Fixture::new();
    let engine = replay_wal(fixture.create_wal(), None, &[]).unwrap();
    let first = engine.begin(Isolation::ReadCommitted, false).unwrap();
    fixture_write(&engine, &first, TEST_TABLET, &[
        Mutation::insert(b"reinsert", b"old"),
        Mutation::insert(b"removed", b"old"),
    ]).unwrap();
    let lower = engine.commit(&first).unwrap();

    let second = engine.begin(Isolation::ReadCommitted, false).unwrap();
    fixture_write(&engine, &second, TEST_TABLET, &[
        Mutation::insert(b"new", b"initial"),
        Mutation::insert(b"cancelled", b"initial"),
        Mutation::delete_row(b"reinsert", Some(b"reinsert"), b"old"),
        Mutation::delete_row(b"removed", Some(b"removed"), b"old"),
    ]).unwrap();
    engine.savepoint_named(&second, b"kept").unwrap();
    fixture_write(&engine, &second, TEST_TABLET, &[
        Mutation::insert(b"rolled-back", b"other"),
        Mutation::delete_row(b"new", Some(b"new"), b"initial"),
    ]).unwrap();
    engine.rollback_to_named(&second, b"kept").unwrap();
    fixture_write(&engine, &second, TEST_TABLET, &[
        Mutation::update(b"new", b"final", b"initial"),
        Mutation::delete_row(b"cancelled", Some(b"cancelled"), b"initial"),
        Mutation::insert(b"reinsert", b"final"),
    ]).unwrap();
    engine.commit(&second).unwrap();

    let counts = |engine: &Engine| {
        assert_eq!(engine.freeze_tablet(TEST_TABLET, 0).unwrap().logical_row_delta(), Some(2));
        let change = engine.freeze_tablet(TEST_TABLET, lower).unwrap();
        assert_eq!(change.logical_row_delta(), Some(0));
        let deltas: Vec<_> = change.rows.as_slice().iter()
            .map(|row| (row.key.as_ref(), row.logical_row_delta))
            .collect();
        assert_eq!(deltas, [
            (b"cancelled".as_slice(), Some(0)),
            (b"new".as_slice(), Some(1)),
            (b"reinsert".as_slice(), Some(0)),
            (b"removed".as_slice(), Some(-1)),
        ]);
    };
    counts(&engine);
    let checkpoint = engine.checkpoint().unwrap();
    drop(engine);
    let engine = fixture.reopen();
    counts(&engine);
    drop(engine);

    let wal = Stream::open(&fixture.0).unwrap();
    let engine = replay_wal(wal, Some(checkpoint.bytes()), &[]).unwrap();
    counts(&engine);
    let unknown = engine.begin(Isolation::ReadCommitted, false).unwrap();
    fixture_write(&engine, &unknown, TEST_TABLET, &[put(b"unknown", b"value")]).unwrap();
    engine.commit(&unknown).unwrap();
    assert_eq!(engine.freeze_tablet(TEST_TABLET, 0).unwrap().logical_row_delta(), None);
}

#[test]
fn freeze_boundary_orders_later_commits_and_replays_without_changing_rows() {
    use crate::{ChangeCheckpoint, ChangePoll, ChangeStream};

    let fixture = Fixture::new();
    let wal = fixture.create_wal();
    let engine = replay_wal(wal.clone(), None, &[]).unwrap();
    let first = engine.begin(Isolation::ReadCommitted, false).unwrap();
    fixture_write(&engine, &first, TEST_TABLET, &[put(KEY, b"first")]).unwrap();
    let version = engine.commit(&first).unwrap();
    let old = engine.snapshot(None).unwrap();
    let writer = engine.begin(Isolation::ReadCommitted, false).unwrap();
    fixture_write(&engine, &writer, TEST_TABLET, &[put(KEY, b"second")]).unwrap();

    let cutoff = wal.applied_tail().unwrap().prev_scn + 100;
    assert!(matches!(engine.tablets_for_freeze(cutoff), Err(Error::Wal(wal::Error::ApplyPending))));
    engine.seal_freeze_boundary(cutoff).unwrap();
    assert_eq!(engine.tablets_for_freeze(cutoff).unwrap(), [TEST_TABLET]);
    let mut tablet = engine.freeze_tablet(TEST_TABLET, 0).unwrap();
    assert!(tablet.applied_position().prev_scn >= cutoff);
    assert_eq!(tablet.rows.next().unwrap().version, crate::FrozenRowVersion::Committed { version });
    assert!(tablet.rows.next().is_none());
    let frontier = engine.snapshot_at_applied_wal().unwrap();
    assert!(frontier.version() >= cutoff);
    assert_eq!(read(&engine, &frontier.committed_at(cutoff).unwrap()), Some(b"first".to_vec()));

    let position = wal.applied_tail().unwrap();
    engine.seal_freeze_boundary(cutoff).unwrap();
    assert_eq!(engine.tablets_for_freeze(cutoff).unwrap(), [TEST_TABLET]);
    assert_eq!(wal.applied_tail().unwrap(), position);
    let later = engine.commit(&writer).unwrap();
    assert!(later > cutoff);
    assert_eq!(read(&engine, &old), Some(b"first".to_vec()));
    let mut changes = ChangeStream::open(wal.clone(), ChangeCheckpoint::default()).unwrap();
    let budget = NonZeroUsize::new(32).unwrap();
    let ChangePoll::Ready(first) = changes.poll(cutoff, budget).unwrap() else {
        panic!("missing commit before freeze");
    };
    assert_eq!(first.version, version);
    let checkpoint = changes.checkpoint_after_batch(first).unwrap();
    changes.acknowledge_batch(&checkpoint).unwrap();
    assert_eq!(changes.poll(cutoff, budget), Ok(ChangePoll::CaughtUp));
    assert!(matches!(changes.poll(later, budget).unwrap(),
        ChangePoll::Ready(commit) if commit.version == later));
    drop(changes);
    drop(old);
    drop(engine);
    drop(wal);

    let reopened = fixture.reopen();
    assert_eq!(
        read(&reopened, &reopened.snapshot(None).unwrap()),
        Some(b"second".to_vec())
    );
}

#[test]
fn frozen_tablet_orders_committed_versions_and_validates_delete_payloads() {
    use crate::FrozenTabletData;

    let fixture = Fixture::new();
    let wal = fixture.create_wal();
    let engine = replay_wal(wal.clone(), None, &[]).unwrap();
    // Pending redo must advance the applied cutoff beyond the last commit.
    engine.set_memory_budget(0);
    let other = TabletId(TEST_TABLET.0 + 1);
    let plain = engine.begin(Isolation::ReadCommitted, false).unwrap();
    fixture_write(&engine, &plain, TEST_TABLET, &[Mutation::delete(b"old")]).unwrap();
    let lower = engine.commit(&plain).unwrap();

    let seed = engine.begin(Isolation::ReadCommitted, false).unwrap();
    fixture_write(&engine, &seed, other, &[Mutation::delete(KEY)]).unwrap();
    fixture_write(
        &engine,
        &seed,
        TEST_TABLET,
        &[Mutation::delete(KEY), put(KEY, b"seed")],
    )
        .unwrap();
    let seed_version = engine.commit(&seed).unwrap();

    let writer = engine.begin(Isolation::ReadCommitted, false).unwrap();
    fixture_write(
        &engine,
        &writer,
        TEST_TABLET,
        &[
            Mutation::delete_row(KEY, Some(b"original rowkey"), b"original rowkey"),
            put(b"a", b"first"),
        ],
    )
        .unwrap();
    let point = engine.savepoint(&writer).unwrap();
    fixture_write(&engine, &writer, TEST_TABLET, &[Mutation::delete(KEY)]).unwrap();
    engine.rollback_to(&writer, &point).unwrap();
    let version = engine.commit(&writer).unwrap();

    let pending = engine.begin(Isolation::ReadCommitted, false).unwrap();
    fixture_write(&engine, &pending, TEST_TABLET, &[Mutation::delete(KEY)]).unwrap();

    assert!(matches!(
        engine.freeze_tablet(TEST_TABLET, 0),
        Err(Error::PhysicalMergeRequired)
    ));
    assert!(matches!(
        engine.freeze_tablet(other, lower),
        Err(Error::PhysicalMergeRequired)
    ));
    let applied_scn = wal.applied_tail().unwrap().prev_scn;
    assert!(applied_scn > version);
    assert!(matches!(
        engine.freeze_tablet(TEST_TABLET, applied_scn + 1),
        Err(Error::InvalidVersion)
    ));
    assert!(engine
        .freeze_tablet(TEST_TABLET, applied_scn)
        .unwrap()
        .rows.as_slice()
        .is_empty());
    assert!(engine
        .freeze_tablet(TEST_TABLET, version)
        .unwrap()
        .rows.next()
        .is_none());

    let mut frozen = engine.freeze_tablet(TEST_TABLET, lower).unwrap();
    assert_eq!(frozen.applied_position(), wal.applied_tail().unwrap());
    assert_eq!(frozen.tablet_id(), TEST_TABLET);
    assert_eq!(frozen.lower_exclusive(), lower);
    assert_eq!(frozen.latest_version(), version);
    assert_eq!(frozen.rows.as_slice().len(), 3);
    let first = frozen.rows.next().unwrap();
    assert_eq!(first.key.as_ref(), b"a");
    assert_eq!(first.version, crate::FrozenRowVersion::Committed { version });
    assert_eq!(first.data.payload(), b"first");

    engine.commit(&pending).unwrap();
    let rest: Vec<_> = frozen.rows.collect();
    assert_eq!(rest[0].key.as_ref(), KEY);
    assert_eq!(rest[0].version, crate::FrozenRowVersion::Committed { version });
    assert!(matches!(
        &rest[0].data,
        FrozenTabletData::Delete(key) if key.as_ref() == b"original rowkey"
    ));
    assert_eq!(rest[1].key.as_ref(), KEY);
    assert_eq!(rest[1].version, crate::FrozenRowVersion::Committed { version: seed_version });
    assert!(matches!(
        &rest[1].data,
        FrozenTabletData::Value(value) if value.as_ref() == b"seed"
    ));
}

#[test]
fn mixed_tablet_freeze_resolves_durable_writes_against_read_snapshots() {
    use crate::FrozenRowVersion::{Committed, Pending};

    let fixture = Fixture::new();
    let engine = replay_wal(fixture.create_wal(), None, &[]).unwrap();
    engine.set_memory_budget(0);
    let seed = engine.begin(Isolation::ReadCommitted, false).unwrap();
    fixture_write(&engine, &seed, TEST_TABLET, &[Mutation::insert(KEY, b"seed")]).unwrap();
    let committed = engine.commit(&seed).unwrap();
    let reader = engine.snapshot(None).unwrap();

    let writer = engine.begin(Isolation::ReadCommitted, false).unwrap();
    let transaction = writer.id();
    fixture_write(&engine, &writer, TEST_TABLET, &[put(KEY, b"first")]).unwrap();
    let own_before_second_write = engine.snapshot(Some(&writer)).unwrap();
    let savepoint = engine.savepoint(&writer).unwrap();
    fixture_write(&engine, &writer, TEST_TABLET, &[put(KEY, b"second")]).unwrap();

    let frozen = engine.freeze_tablet_with_pending(TEST_TABLET, 0).unwrap();
    let cutoff = frozen.applied_position().prev_scn;
    assert_eq!(frozen.logical_row_delta(), Some(1));
    assert_eq!(frozen.rows.map(|row| row.version).collect::<Vec<_>>(), [
        Pending { transaction, sequence: 2 },
        Pending { transaction, sequence: 1 },
        Committed { version: committed },
    ]);
    let own = own_before_second_write.pin_physical(TEST_TABLET, None).unwrap();
    assert_eq!(own.resolve_pending_row(transaction, 1), Ok(Some(VisibleVersion::OwnWrite)));
    assert_eq!(own.resolve_pending_row(transaction, 2), Ok(None));
    let other = reader.pin_physical(TEST_TABLET, None).unwrap();
    assert_eq!(other.resolve_pending_row(transaction, 1), Ok(None));

    engine.rollback_to(&writer, &savepoint).unwrap();
    engine.set_memory_budget(1 << 30);
    fixture_write(&engine, &writer, TEST_TABLET, &[put(b"private", b"not durable")]).unwrap();
    let frozen = engine.freeze_tablet_with_pending(TEST_TABLET, cutoff).unwrap();
    assert_eq!(frozen.rows.map(|row| row.version).collect::<Vec<_>>(), [
        Pending { transaction, sequence: 1 },
    ]);
    let version = engine.commit(&writer).unwrap();
    assert!(version > cutoff);
    assert_eq!(other.resolve_pending_row(transaction, 1), Ok(None));
    let current = engine.snapshot(None).unwrap().pin_physical(TEST_TABLET, None).unwrap();
    assert_eq!(current.resolve_pending_row(transaction, 1), Ok(Some(VisibleVersion::Committed { version })));
    assert_eq!(current.resolve_pending_row(transaction, 2), Ok(None));
}

#[test]
fn published_pending_images_release_memory_and_keep_conflict_and_recovery_state() {
    let fixture = Fixture::new();
    let wal = fixture.create_wal();
    let engine = replay_wal(wal.clone(), None, &[]).unwrap();
    engine.set_memory_budget(0);
    let writer = engine.begin(Isolation::ReadCommitted, false).unwrap();
    let transaction = writer.id();
    let value = vec![b'x'; 8192];
    fixture_write(&engine, &writer, TEST_TABLET, &[put(KEY, &value)]).unwrap();
    let frozen = engine.freeze_tablet_with_pending(TEST_TABLET, 0).unwrap();
    let position = frozen.applied_position();
    let coverage = TabletPublication { tablet: TEST_TABLET, from_exclusive: 0,
        through: position.prev_scn, replay_lsn: position.curr_lsn };
    let before = engine.reader().retained_row_bytes();
    let budget = NonZeroUsize::new(1).unwrap();
    let prior = engine.snapshot(None).unwrap().pin_physical(TEST_TABLET, None).unwrap();
    assert_eq!(engine.evict_published_tablet_rows(&frozen.boundary, coverage, budget), Ok((0, false)));
    assert_eq!(engine.reader().retained_row_bytes(), before);
    assert_eq!(engine.freeze_tablet_with_pending(TEST_TABLET, coverage.through).unwrap().rows.len(), 0);
    drop(prior);
    drop(frozen);
    assert_eq!(engine.evict_installed_tablet_rows(coverage, budget), Ok((1, false)));
    assert_eq!(engine.reader().retained_row_bytes(), before - value.len());

    let snapshot = engine.snapshot(Some(&writer)).unwrap();
    assert_eq!(engine.reader().read_batch(&snapshot, TEST_TABLET, &[KEY]), Err(Error::PhysicalMergeRequired));
    let read = snapshot.pin_physical(TEST_TABLET, Some(coverage)).unwrap();
    assert_eq!(read.read_changes(&[KEY]), Ok(vec![None]));
    assert_eq!(read.resolve_pending_row(transaction, 1), Ok(Some(VisibleVersion::OwnWrite)));
    let other = engine.begin(Isolation::ReadCommitted, false).unwrap();
    assert_eq!(fixture_write(&engine, &other, TEST_TABLET, &[put(KEY, b"conflict")]), Err(Error::Conflict));
    engine.abort(&other).unwrap();
    let checkpoint = engine.checkpoint_with_pending_rows(Some(position.prev_scn)).unwrap();
    let version = engine.commit(&writer).unwrap();
    drop(read);
    drop(snapshot);
    drop(engine);

    let recovered = replay_wal(wal, Some(checkpoint.bytes()), &[coverage]).unwrap();
    let read = recovered.snapshot(None).unwrap().pin_physical(TEST_TABLET, Some(coverage)).unwrap();
    assert_eq!(read.resolve_pending_row(transaction, 1), Ok(Some(VisibleVersion::Committed { version })));
    assert_eq!(read.read_changes(&[KEY]), Ok(vec![None]));
    let writer = recovered.begin(Isolation::ReadCommitted, false).unwrap();
    let base = InsertBase { upper_version: version, physical_after: coverage.from_exclusive,
        physical_through: coverage.through, rows: &[BaseRow::Absent] };
    test_support::fixture_insert_with_base(&recovered, &writer, TEST_TABLET,
        &[Mutation::insert(b"other", b"new")], base).unwrap();
    recovered.commit(&writer).unwrap();
}

#[test]
fn checkpoint_retains_abort_past_the_oldest_pending_row_boundary() {
    let fixture = Fixture::new();
    let wal = fixture.create_wal();
    let engine = replay_wal(wal.clone(), None, &[]).unwrap();
    engine.set_memory_budget(0);
    let writer = engine.begin(Isolation::ReadCommitted, false).unwrap();
    let transaction = writer.id();
    fixture_write(&engine, &writer, TEST_TABLET, &[put(KEY, b"pending")]).unwrap();
    let frozen = engine.freeze_tablet_with_pending(TEST_TABLET, 0).unwrap();
    let cutoff = frozen.applied_position().prev_scn;
    engine.abort(&writer).unwrap();
    let end_scn = wal.applied_tail().unwrap().prev_scn;
    assert!(end_scn > cutoff);
    drop(writer);

    // The first pass can remove the aborted resident row independently.
    engine.checkpoint_with_pending_rows(Some(cutoff)).unwrap();
    let checkpoint = engine.checkpoint_with_pending_rows(Some(cutoff)).unwrap();
    drop(engine);
    let engine = replay_wal(wal, Some(checkpoint.bytes()), &[]).unwrap();
    assert_eq!(engine.outcome(transaction), Ok(Some(Outcome::Aborted)));
    let lease = engine.snapshot(None).unwrap().pin_physical(TEST_TABLET, None).unwrap();
    assert_eq!(lease.resolve_pending_row(transaction, 1), Ok(None));
    drop(lease);
    engine.checkpoint_with_pending_rows(Some(end_scn)).unwrap();
    assert_eq!(engine.outcome(transaction), Ok(None));
}

#[test]
fn checkpoint_replays_wal_suffix_across_tablets_and_savepoint_rollback() {
    let fixture = Fixture::new();
    let wal = fixture.create_wal();
    let engine = replay_wal(wal.clone(), None, &[]).unwrap();
    let table = TabletId(1);
    let other = TabletId(2);
    let seed = engine.begin(Isolation::ReadCommitted, false).unwrap();
    fixture_write(&engine, &seed, other, &[put(KEY, b"other tablet")]).unwrap();
    fixture_write(&engine, &seed, table, &[put(KEY, b"seed"), put(b"z", b"old")]).unwrap();
    engine.commit(&seed).unwrap();
    let old_snapshot = engine.snapshot(None).unwrap();

    let writer = engine.begin(Isolation::ReadCommitted, false).unwrap();
    fixture_write(&engine, &writer, table, &[put(KEY, b"first"), put(KEY, b"final")]).unwrap();
    let point = engine.savepoint(&writer).unwrap();
    fixture_write(&engine, &writer, table, &[put(KEY, b"undone"), put(b"u", b"undone")]).unwrap();
    engine.rollback_to(&writer, &point).unwrap();
    fixture_write(&engine, &writer, table, &[Mutation::delete(b"z")]).unwrap();
    engine.commit(&writer).unwrap();

    let aborted = engine.begin(Isolation::ReadCommitted, false).unwrap();
    fixture_write(&engine, &aborted, table, &[put(b"a", b"aborted")]).unwrap();
    engine.abort(&aborted).unwrap();
    let spanning = engine.begin(Isolation::ReadCommitted, false).unwrap();
    fixture_write(&engine, &spanning, table, &[put(KEY, b"across cutoff")]).unwrap();

    let wal_cutoff = wal.progress().unwrap();
    let checkpoint = engine.checkpoint().unwrap();
    fixture_write(&engine, &spanning, other, &[put(b"x", b"after cutoff")]).unwrap();
    let spanning_version = engine.commit(&spanning).unwrap();
    assert_eq!(
        engine
            .reader().read_batch(&old_snapshot, table, &[KEY, b"z"])
            .unwrap(),
        [Some(b"seed".to_vec()), Some(b"old".to_vec())]
    );

    drop(engine);
    assert_eq!(checkpoint.replay_lsn(), wal_cutoff.end_lsn);
    assert_eq!(checkpoint.replay_scn(), wal_cutoff.end_scn);
    for discarded in [b"aborted".as_slice(), b"undone"] {
        assert!(!checkpoint
            .bytes()
            .windows(discarded.len())
            .any(|bytes| bytes == discarded));
    }
    wal.close().unwrap();
    let engine = replay_wal(Stream::open(&fixture.0).unwrap(), Some(checkpoint.bytes()), &[])
    .unwrap();
    let reopened = engine.snapshot(None).unwrap();
    assert_eq!(engine.outcome(aborted.id()), Ok(Some(Outcome::Aborted)));
    assert_eq!(
        engine.outcome(spanning.id()),
        Ok(Some(Outcome::Committed {
            version: spanning_version
        }))
    );
    assert_eq!(
        engine
            .reader().read_batch(&reopened, table, &[KEY, b"z", b"u", b"a"])
            .unwrap(),
        [
            Some(b"across cutoff".to_vec()),
            None,
            None,
            None,
        ]
    );
    assert_eq!(
        engine.reader().read_batch(&reopened, other, &[b"x"]).unwrap(),
        [Some(b"after cutoff".to_vec())]
    );
}

#[test]
fn retained_row_bytes_follow_staging_and_reclamation() {
    let mut rows = crate::mvcc::Rows::default();
    let writes = [put(KEY, b"first"), put(KEY, b"second")];
    let visibility = Arc::new(crate::txn::TxVisibility::new(TxId(1)));
    rows.install(TEST_TABLET, 1, &writes[..1], &visibility);
    let first = rows.retained_bytes();
    assert!(first >= KEY.len() + b"first".len());
    rows.install(TEST_TABLET, 2, &writes[1..], &visibility);
    let second_version = rows.retained_bytes() - first;
    rows.install(TEST_TABLET, 3, &writes[..1], &visibility);
    assert_eq!(rows.retained_bytes() - first, 2 * second_version - b"second".len() + b"first".len());
    rows.remove_staged(TEST_TABLET, TxId(1), 2, &writes[1..]);
    assert_eq!(rows.retained_bytes(), first);
    rows.remove_staged(TEST_TABLET, TxId(1), 1, &writes[..1]);
    assert_eq!(rows.retained_bytes(), 0);

    let fixture = Fixture::new();
    let engine = replay_wal(fixture.create_wal(), None, &[]).unwrap();
    let tx = engine.begin(Isolation::ReadCommitted, false).unwrap();
    fixture_write(&engine, &tx, TEST_TABLET, &writes[..1]).unwrap();
    assert_eq!(engine.reader().retained_row_bytes(), first);
    engine.commit(&tx).unwrap();
    let aborted = engine.begin(Isolation::ReadCommitted, false).unwrap();
    fixture_write(&engine, &aborted, TEST_TABLET, &writes[1..]).unwrap();
    engine.abort(&aborted).unwrap();
    assert!(engine.reader().retained_row_bytes() > first);
    let image = engine.checkpoint().unwrap();
    assert_eq!(engine.reader().retained_row_bytes(), first);
    drop(engine);

    let wal = Stream::open(&fixture.0).unwrap();
    let restored = replay_wal(wal, Some(image.bytes()), &[]).unwrap();
    assert_eq!(restored.reader().retained_row_bytes(), first);
}

#[test]
fn row_versions_share_one_visibility_state_without_scan_clones() {
    let mut rows = crate::mvcc::Rows::default();
    let first = Arc::new(crate::txn::TxVisibility::new(TxId(1)));
    rows.install(TEST_TABLET, 1, &[put(b"a", b"a1"), put(KEY, b"v1")], &first);
    first.publish(crate::Outcome::Committed { version: 1 });

    let second = Arc::new(crate::txn::TxVisibility::new(TxId(2)));
    rows.install(TEST_TABLET, 1, &[put(b"a", b"undone"), put(KEY, b"v2")], &second);
    second.undo(0, 1);
    second.publish(crate::Outcome::Committed { version: 2 });

    let aborted = Arc::new(crate::txn::TxVisibility::new(TxId(3)));
    rows.install(TEST_TABLET, 1, &[put(KEY, b"aborted")], &aborted);
    aborted.publish(crate::Outcome::Aborted);

    let scan = |rows: &crate::mvcc::Rows, version| {
        rows.scan(
            TEST_TABLET,
            crate::txn::ReadView { version, transaction: None },
            ScanRange { lower: Unbounded, upper: Unbounded, reverse: false, limit: 10 },
            None,
            |key, value, _| Some((key.to_vec(), value.map(|value| value.to_vec()))),
        ).unwrap()
    };
    assert!(scan(&rows, 0).is_empty());
    assert_eq!(scan(&rows, 1), [(b"a".to_vec(), Some(b"a1".to_vec())), (KEY.to_vec(), Some(b"v1".to_vec()))]);
    assert_eq!(scan(&rows, 2), [(b"a".to_vec(), Some(b"a1".to_vec())), (KEY.to_vec(), Some(b"v2".to_vec()))]);
    assert_eq!(scan(&rows, 3), scan(&rows, 2));

    let references = Arc::strong_count(&second);
    assert_eq!(references, 3);
    for _ in 0..8 {
        assert_eq!(scan(&rows, 2).len(), 2);
        assert_eq!(Arc::strong_count(&second), references);
    }
    drop(rows);
    assert_eq!(Arc::strong_count(&first), 1);
    assert_eq!(Arc::strong_count(&second), 1);
    assert_eq!(Arc::strong_count(&aborted), 1);
}

#[test]
fn checkpoints_reclaim_rolled_back_rows_while_preserving_visibility() {
    let fixture = Fixture::new();
    let engine = replay_wal(fixture.create_wal(), None, &[]).unwrap();
    let aborted = engine.begin(Isolation::ReadCommitted, false).unwrap();
    let keys: Vec<_> = (0_u32..4_096).map(u32::to_be_bytes).collect();
    let mutations: Vec<_> = keys.iter().map(|key| put(key, b"aborted")).collect();
    fixture_write(&engine, &aborted, TEST_TABLET, &mutations).unwrap();
    engine.abort(&aborted).unwrap();

    let other = TabletId(2);
    let writer = engine.begin(Isolation::ReadCommitted, false).unwrap();
    let savepoint = engine.savepoint(&writer).unwrap();
    fixture_write(&engine, &writer, other, &[put(KEY, b"undone")]).unwrap();
    engine.rollback_to(&writer, &savepoint).unwrap();
    let snapshot = engine.snapshot(None).unwrap();

    assert_eq!(
        snapshot.pin_physical(TEST_TABLET, None).unwrap().check_no_resident_rows(),
        Err(Error::PhysicalMergeRequired)
    );
    engine.checkpoint().unwrap();
    assert_eq!(snapshot.pin_physical(TEST_TABLET, None).unwrap().check_no_resident_rows(), Ok(()));
    assert_eq!(
        snapshot.pin_physical(other, None).unwrap().check_no_resident_rows(),
        Err(Error::PhysicalMergeRequired)
    );
    let added = TabletId(3);
    let later_abort = engine.begin(Isolation::ReadCommitted, false).unwrap();
    fixture_write(&engine, &later_abort, added, &[put(KEY, b"later")]).unwrap();
    engine.abort(&later_abort).unwrap();

    engine.checkpoint().unwrap();
    assert_eq!(snapshot.pin_physical(other, None).unwrap().check_no_resident_rows(), Ok(()));
    assert_eq!(
        snapshot.pin_physical(added, None).unwrap().check_no_resident_rows(),
        Err(Error::PhysicalMergeRequired)
    );
    engine.checkpoint().unwrap();
    assert_eq!(snapshot.pin_physical(added, None).unwrap().check_no_resident_rows(), Ok(()));

    assert_eq!(engine.outcome(aborted.id()), Ok(Some(Outcome::Aborted)));
    fixture_write(&engine, &writer, other, &[put(KEY, b"replacement")]).unwrap();
    engine.commit(&writer).unwrap();
    assert_eq!(engine.reader().read_batch(&snapshot, other, &[KEY]).unwrap(), [None]);
    let latest = engine.snapshot(None).unwrap();
    assert_eq!(
        engine.reader().read_batch(&latest, other, &[KEY]).unwrap(),
        [Some(b"replacement".to_vec())]
    );
}

#[test]
fn checkpoint_covers_a_long_transaction_and_reopens_after_wal_recycling() {
    use std::io::Write;

    let fixture = Fixture::new();
    let wal = fixture.create_wal();
    let engine = replay_wal(wal.clone(), None, &[]).unwrap();
    let table = TabletId(41);
    let index = TabletId(42);

    let seed = engine.begin(Isolation::ReadCommitted, false).unwrap();
    fixture_write(&engine, &seed, table, &[put(KEY, b"original")]).unwrap();
    engine.commit(&seed).unwrap();
    let older = engine.snapshot(None).unwrap();

    let writer = engine.begin(Isolation::ReadCommitted, false).unwrap();
    let large = vec![7; 3 * 1024 * 1024];
    for batch in 0..6_u8 {
        fixture_write(&engine, &writer, table, &[put(&[batch], &large)]).unwrap();
    }
    let point = engine.savepoint(&writer).unwrap();
    fixture_write(&engine, &writer, table, &[put(KEY, b"discard")]).unwrap();

    let checkpoint = engine.checkpoint().unwrap();
    let recyclable = checkpoint.replay_lsn() / wal::BLOCK_SIZE * wal::BLOCK_SIZE;
    assert!(recyclable > 0);
    let before_publish = wal.progress().unwrap();
    assert_eq!(checkpoint.replay_scn(), before_publish.end_scn);
    assert_eq!(before_publish.base_lsn, 0);
    let checkpoint_path = fixture.0.join("checkpoint");
    let mut file = fs::File::create(&checkpoint_path).unwrap();
    file.write_all(checkpoint.bytes()).unwrap();
    file.sync_all().unwrap();
    fs::File::open(&fixture.0).unwrap().sync_all().unwrap();
    drop(file);
    let recycled = wal.set_base_lsn(recyclable).unwrap();
    assert!(recycled.used_disk < before_publish.used_disk);

    engine.rollback_to(&writer, &point).unwrap();
    fixture_write(&engine, &writer, index, &[put(KEY, b"after freeze")]).unwrap();
    let version = engine.commit(&writer).unwrap();
    assert_eq!(
        engine.reader().read_batch(&older, table, &[KEY]).unwrap(),
        vec![Some(b"original".to_vec())]
    );
    assert_eq!(
        engine.reader().read_batch(&older, index, &[KEY]).unwrap(),
        vec![None]
    );
    drop(engine);
    wal.close().unwrap();

    let bytes = fs::read(&checkpoint_path).unwrap();
    let wal = Stream::open(&fixture.0).unwrap();
    assert!(matches!(
        replay_wal(wal.clone(), None, &[]),
        Err(Error::InvalidLog)
    ));
    let mut corrupted = bytes.clone();
    corrupted[40] ^= 1;
    assert!(matches!(
        replay_wal(wal.clone(), Some(&corrupted), &[]),
        Err(Error::InvalidCheckpoint)
    ));
    let engine = replay_wal(wal, Some(&bytes), &[]).unwrap();
    let snapshot = engine.snapshot(None).unwrap();
    assert_eq!(
        engine.outcome(writer.id()),
        Ok(Some(Outcome::Committed { version }))
    );
    assert_eq!(
        engine.reader().read_batch(&snapshot, table, &[KEY, &[0]]).unwrap(),
        vec![Some(b"original".to_vec()), Some(large)]
    );
    assert_eq!(
        engine.reader().read_batch(&snapshot, index, &[KEY]).unwrap(),
        vec![Some(b"after freeze".to_vec())]
    );
}

#[test]
fn imported_transactions_remain_undecided_until_primary_recovery() {
    fn import(source: &Stream, target: &Stream, start: u64) -> u64 {
        let end = source.progress().unwrap();
        let mut cursor = source.cursor(start, true);
        while cursor.next(end.end_scn).unwrap() == Next::Entry {
            target
                .append_imported(&[ImportedGroup {
                    source_lsn: cursor.lsn(),
                    source_scn: cursor.scn(),
                    zero_padding_before: cursor.zero_padding_before(),
                    bytes: cursor.bytes(),
                }])
                .unwrap();
        }
        end.end_lsn
    }

    let primary = Fixture::new();
    let standby = Fixture::new();
    let primary_wal = primary.create_wal();
    let standby_wal = standby.create_wal();
    standby_wal.set_local_append_enabled(false).unwrap();
    let engine = replay_wal(primary_wal.clone(), None, &[]).unwrap();
    // Ship the open writer's redo to the standby before the primary changes role.
    engine.set_memory_budget(0);

    let committed = engine.begin(Isolation::ReadCommitted, false).unwrap();
    fixture_write(&engine, &committed, TEST_TABLET, &[put(b"committed", b"first")]).unwrap();
    let version = engine.commit(&committed).unwrap();
    let first_end = import(&primary_wal, &standby_wal, 0);
    let mut recovery = Recovery::open(standby_wal.clone(), None).unwrap();
    let mut cursor = standby_wal.cursor(0, false);
    assert_eq!(cursor.next(u64::MAX - 1), Ok(Next::Entry));
    assert_eq!(recovery.check_replay_start(0, cursor.scn()), Ok(()));
    assert_eq!(
        recovery.check_replay_start(0, cursor.scn() + 1),
        Err(Error::ReplayIncomplete)
    );
    cursor.reuse(0).unwrap();
    while cursor.next(u64::MAX - 1).unwrap() == Next::Entry {
        recovery
            .apply_record(cursor.lsn(), cursor.scn(), cursor.payload())
            .unwrap();
    }
    assert_eq!(
        recovery.outcome(committed.id()),
        Ok(Some(Outcome::Committed { version }))
    );

    let before_commit = recovery.admit_read(version - 1).unwrap();
    assert_eq!(
        before_commit.reader().read_batch(&before_commit, TEST_TABLET, &[b"committed"]),
        Ok(vec![None])
    );
    drop(before_commit);
    assert!(matches!(recovery.admit_read(version + 1), Err(Error::ReplayIncomplete)));
    let replica_snapshot = recovery.admit_read(version).unwrap();
    let reader = replica_snapshot.reader();
    let mut rr = crate::ReadTransaction::begin_until(
        reader.clone(), Isolation::RepeatableRead, read_deadline(),
    ).unwrap();
    rr.refresh(&replica_snapshot).unwrap();
    let mut rc = crate::ReadTransaction::begin_until(
        reader.clone(), Isolation::ReadCommitted, read_deadline(),
    ).unwrap();
    rc.refresh(&replica_snapshot).unwrap();
    assert_eq!(rc.refresh(&engine.snapshot(None).unwrap()), Err(Error::InvalidHandle));
    rr.savepoint(b"first").unwrap();
    rr.savepoint(b"second").unwrap();
    rr.rollback_to(b"first").unwrap();
    assert_eq!(rr.release_savepoint(b"second"), Err(Error::InvalidSavepoint));
    rr.release_savepoint(b"first").unwrap();
    assert_eq!(
        replica_snapshot.reader().read_batch(&replica_snapshot, TEST_TABLET, &[b"committed"]),
        Ok(vec![Some(b"first".to_vec())])
    );

    // The LS replay dispatcher skips the PADDING_LOG_BASE_TYPE service.
    let padding = [0, 1, 0, 25, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0];
    let other_service = primary_wal.append(&padding, 0).unwrap();
    let later = engine.begin(Isolation::ReadCommitted, false).unwrap();
    fixture_write(&engine, &later, TEST_TABLET, &[put(b"later", b"second")]).unwrap();
    let later_version = engine.commit(&later).unwrap();
    let redo_only = engine.begin(Isolation::ReadCommitted, false).unwrap();
    fixture_write(&engine, &redo_only, TEST_TABLET, &[put(b"redo_only", b"discarded")]).unwrap();
    let latest_end = import(&primary_wal, &standby_wal, first_end);
    assert_eq!(recovery.seal(first_end), Err(Error::ReplayIncomplete));
    while cursor.next(u64::MAX - 1).unwrap() == Next::Entry {
        if cursor.scn() != other_service.scn {
            recovery
                .apply_record(cursor.lsn(), cursor.scn(), cursor.payload())
                .unwrap();
        }
    }
    assert_eq!(
        recovery.outcome(later.id()),
        Ok(Some(Outcome::Committed { version: later_version }))
    );
    assert_eq!(recovery.outcome(redo_only.id()), Ok(Some(Outcome::Active)));
    assert_eq!(standby_wal.progress().unwrap().end_lsn, latest_end);
    recovery.seal(latest_end).unwrap();
    assert_eq!(
        recovery.check_promotion(),
        Err(Error::Wal(wal::Error::LocalAppendDisabled))
    );

    primary_wal.set_local_append_enabled(false).unwrap();
    assert!(matches!(
        engine.begin(Isolation::ReadCommitted, false),
        Err(Error::Wal(wal::Error::LocalAppendDisabled))
    ));
    standby_wal.set_local_append_enabled(true).unwrap();
    assert_eq!(standby_wal.progress().unwrap().end_lsn, latest_end);
    // Enabling local append leaves imported transactions undecided until promotion.
    assert_eq!(
        recovery.outcome(later.id()),
        Ok(Some(Outcome::Committed { version: later_version }))
    );
    assert_eq!(recovery.outcome(redo_only.id()), Ok(Some(Outcome::Active)));
    let new_primary = recovery.promote().unwrap();
    assert_eq!(new_primary.outcome(later.id()), Ok(Some(Outcome::Committed { version: later_version })));
    assert_eq!(
        new_primary.outcome(redo_only.id()),
        Ok(Some(Outcome::Aborted))
    );
    assert_eq!(new_primary.reader().oldest_readable_version(), Ok(version));
    assert_eq!(
        new_primary.reader().read_batch(&replica_snapshot, TEST_TABLET, &[b"committed", b"later", b"redo_only"]),
        Ok(vec![Some(b"first".to_vec()), None, None])
    );
    let snapshot = new_primary.snapshot(None).unwrap();
    rr.refresh(&snapshot).unwrap();
    rc.refresh(&snapshot).unwrap();
    rc.refresh(&replica_snapshot).unwrap();
    assert_eq!(rr.snapshot().unwrap().version(), version);
    assert_eq!(rc.snapshot().unwrap().version(), snapshot.version());

    assert_eq!(
        new_primary
            .reader().read_batch(
                &snapshot,
                TEST_TABLET,
                &[b"committed", b"later", b"redo_only"]
            )
            .unwrap(),
        vec![Some(b"first".to_vec()), Some(b"second".to_vec()), None],
    );
    assert!(new_primary.begin(Isolation::ReadCommitted, false).unwrap().id() > redo_only.id());
}

#[test]
fn standby_checkpoint_can_arrive_before_wal_but_requires_the_same_chain() {
    fn seed(wal: Stream, value: &[u8]) -> (TxId, u64, crate::Checkpoint) {
        let engine = replay_wal(wal, None, &[]).unwrap();
        let tx = engine.begin(Isolation::ReadCommitted, false).unwrap();
        fixture_write(&engine, &tx, TEST_TABLET, &[put(KEY, value)]).unwrap();
        let version = engine.commit(&tx).unwrap();
        (tx.id(), version, engine.checkpoint().unwrap())
    }

    let primary = Fixture::new();
    let source = primary.create_wal();
    let (id, version, checkpoint) = seed(source.clone(), b"correct");
    let unrelated = Fixture::new();
    let wrong = unrelated.create_wal();
    let (_, _, wrong_checkpoint) = seed(wrong.clone(), b"damaged");
    assert_eq!(wrong_checkpoint.replay_lsn(), checkpoint.replay_lsn());
    for (source, expected) in [(source, Ok(())), (wrong, Err(Error::InvalidCheckpoint))] {
        let standby = Fixture::new();
        let target = standby.create_wal();
        target.set_local_append_enabled(false).unwrap();
        assert!(matches!(
            Recovery::open(target.clone(), Some(checkpoint.bytes())),
            Err(Error::InvalidCheckpoint)
        ));
        let mut recovery =
            Recovery::open_for_import(target.clone(), Some(checkpoint.bytes())).unwrap();
        assert_eq!(recovery.outcome(id), Err(Error::ReplayIncomplete));
        assert!(matches!(
            recovery.admit_read(checkpoint.replay_scn()),
            Err(Error::ReplayIncomplete)
        ));
        assert_eq!(recovery.seal(0), Err(Error::ReplayIncomplete));

        let end = source.progress().unwrap();
        let mut groups = source.cursor(0, true);
        while groups.next(end.end_scn).unwrap() == Next::Entry {
            target
                .append_imported(&[ImportedGroup {
                    source_lsn: groups.lsn(),
                    source_scn: groups.scn(),
                    zero_padding_before: groups.zero_padding_before(),
                    bytes: groups.bytes(),
                }])
                .unwrap();
        }
        assert_eq!(recovery.seal(end.end_lsn), expected);
        if expected.is_ok() {
            assert!(matches!(
                recovery.admit_read(checkpoint.replay_scn() - 1),
                Err(Error::ReplayIncomplete)
            ));
            let snapshot = recovery.admit_read(checkpoint.replay_scn()).unwrap();
            assert_eq!(snapshot.reader().read_batch(&snapshot, TEST_TABLET, &[KEY]), Ok(vec![Some(b"correct".to_vec())]));
            assert_eq!(
                recovery.outcome(id),
                Ok(Some(Outcome::Committed { version }))
            );
        } else {
            assert_eq!(recovery.outcome(id), Err(Error::InvalidCheckpoint));
            assert!(matches!(
                recovery.admit_read(checkpoint.replay_scn()),
                Err(Error::InvalidCheckpoint)
            ));
        }
    }
}

#[test]
fn recovery_rejects_a_checkpoint_inside_a_wal_record() {
    let fixture = Fixture::new();
    let wal = fixture.create_wal();
    let engine = replay_wal(wal.clone(), None, &[]).unwrap();
    let writer = engine.begin(Isolation::ReadCommitted, false).unwrap();
    fixture_write(&engine, &writer, TEST_TABLET, &[put(KEY, b"first")]).unwrap();
    engine.commit(&writer).unwrap();
    let checkpoint = engine.checkpoint().unwrap();
    let tail = engine.begin(Isolation::ReadCommitted, false).unwrap();
    fixture_write(&engine, &tail, TEST_TABLET, &[put(b"tail", b"second")]).unwrap();
    engine.commit(&tail).unwrap();
    drop(engine);

    let mut invalid = checkpoint.bytes().to_vec();
    let inside_record = Checkpoint::inspect_position(checkpoint.bytes()).unwrap().curr_lsn - 1;
    invalid[8..16].copy_from_slice(&inside_record.to_le_bytes());
    let checksum_at = invalid.len() - size_of::<u64>();
    let checksum = wal::crc64(&invalid[..checksum_at]);
    invalid[checksum_at..].copy_from_slice(&checksum.to_le_bytes());
    assert!(matches!(
        Recovery::open(wal.clone(), Some(&invalid)),
        Err(Error::InvalidCheckpoint)
    ));

    let recovered = replay_wal(wal, Some(checkpoint.bytes()), &[]).unwrap();
    let snapshot = recovered.snapshot(None).unwrap();
    assert_eq!(
        recovered.reader().read_batch(&snapshot, TEST_TABLET, &[KEY, b"tail"]),
        Ok(vec![Some(b"first".to_vec()), Some(b"second".to_vec())])
    );
}

#[test]
fn sealed_recovery_rejects_unreplayed_records() {
    for payload in [
        crate::log::encode(wal::MAX_LOG_BODY_SIZE, TxId(0), 0, crate::log::Event::ReserveIds(1024)).unwrap(),
        b"non-transaction record".to_vec(),
    ] {
        let fixture = Fixture::new();
        let wal = fixture.create_wal();
        let mut recovery = Recovery::open(wal.clone(), None).unwrap();
        assert_eq!(recovery.check_promotion(), Err(Error::ReplayIncomplete));
        recovery.seal(0).unwrap();
        let record = wal.append(&payload, 0).unwrap();
        assert_eq!(recovery.seal(record.end_lsn), Err(Error::ReplayIncomplete));
        assert_eq!(
            recovery.apply_record(record.lsn, record.scn, &payload),
            Err(Error::ReplayIncomplete)
        );
        assert!(matches!(recovery.promote(), Err(Error::ReplayIncomplete)));
        assert_eq!(wal.progress().unwrap().end_lsn, record.end_lsn);
    }
}

#[test]
fn invalid_replay_cannot_be_promoted() {
    let fixture = Fixture::new();
    let wal = fixture.create_wal();
    let record = wal.append(b"unexpected payload", 0).unwrap();
    let mut cursor = wal.cursor(0, false);
    assert_eq!(cursor.next(u64::MAX - 1), Ok(Next::Entry));
    let mut recovery = Recovery::open(wal, None).unwrap();
    assert_eq!(
        recovery.apply_record(cursor.lsn(), cursor.scn(), cursor.payload()),
        Err(Error::InvalidLog)
    );
    assert_eq!(recovery.seal(record.end_lsn), Err(Error::InvalidLog));
}

const CRASH_PATH: &str = "SEEKDB_TRANSACTION_TEST_CRASH_PATH";
const CRASH_AT: &str = "SEEKDB_TRANSACTION_TEST_CRASH_AT";

fn await_crash() -> ! {
    let path = PathBuf::from(std::env::var_os(CRASH_PATH).unwrap());
    fs::write(path.join("crash-ready"), b"ready").unwrap();
    loop {
        std::thread::park();
    }
}

pub(crate) fn crash_after_durable_commit() {
    if std::env::var(CRASH_AT).as_deref() == Ok("commit") {
        await_crash();
    }
}

#[test]
fn crash_fixture_child() {
    let Some(path) = std::env::var_os(CRASH_PATH) else {
        return;
    };
    let engine = recovery(Path::new(&path));
    let stage = std::env::var(CRASH_AT).unwrap();
    engine.set_memory_budget(0);
    let writer = engine.begin(Isolation::ReadCommitted, false).unwrap();
    fs::write(Path::new(&path).join("tx-id"), writer.id().0.to_string()).unwrap();
    fixture_write(
        &engine,
        &writer,
        TEST_TABLET,
        &[put(KEY, b"after"), put(b"part", b"present")],
    )
        .unwrap();
    // Capture the identity a physical SSTable would have kept before the decision.
    let frozen = engine.freeze_tablet_with_pending(TEST_TABLET, 0).unwrap();
    assert!(frozen.rows.into_iter().any(|row| row.key.as_ref() == KEY
        && row.version == crate::FrozenRowVersion::Pending { transaction: writer.id(), sequence: 1 }));
    match stage.as_str() {
        "redo" => await_crash(),
        "commit" => {
            engine.commit(&writer).unwrap();
            panic!("commit returned before test terminated child");
        }
        stage => panic!("unknown crash stage: {stage}"),
    }
}

#[cfg(not(target_family = "wasm"))]
#[test]
fn process_crash_aborts_redo_only_and_preserves_durable_commit() {
    use std::{
        process::Command,
        thread,
        time::{Duration, Instant},
    };

    for stage in ["redo", "commit"] {
        let fixture = Fixture::new();
        let engine = replay_wal(fixture.create_wal(), None, &[]).unwrap();
        let seed = engine.begin(Isolation::ReadCommitted, false).unwrap();
        fixture_write(&engine, &seed, TEST_TABLET, &[put(KEY, b"before")]).unwrap();
        engine.commit(&seed).unwrap();
        drop(engine);

        let mut child = Command::new(std::env::current_exe().unwrap())
            .env(CRASH_PATH, &fixture.0)
            .env(CRASH_AT, stage)
            .args(["--exact", "tests::crash_fixture_child", "--nocapture"])
            .spawn()
            .unwrap();
        let deadline = Instant::now() + Duration::from_secs(30);
        let marker = fixture.0.join("crash-ready");
        while !marker.exists() && Instant::now() < deadline {
            assert!(
                child.try_wait().unwrap().is_none(),
                "child exited before reaching {stage}"
            );
            thread::sleep(Duration::from_millis(10));
        }
        child.kill().unwrap();
        assert!(!child.wait().unwrap().success());
        assert!(marker.exists(), "child did not reach {stage}");

        let id = TxId(
            fs::read_to_string(fixture.0.join("tx-id"))
                .unwrap()
                .parse()
                .unwrap(),
        );
        let engine = fixture.reopen();
        let snapshot = engine.snapshot(None).unwrap();
        let rows = engine
            .reader().read_batch(&snapshot, TEST_TABLET, &[KEY, b"part"])
            .unwrap();
        let physical = snapshot.pin_physical(TEST_TABLET, None).unwrap();
        if stage == "redo" {
            assert_eq!(rows, vec![Some(b"before".to_vec()), None]);
            assert_eq!(engine.outcome(id), Ok(Some(Outcome::Aborted)));
            assert_eq!(physical.resolve_pending_row(id, 1), Ok(None));
        } else {
            assert_eq!(
                rows,
                vec![Some(b"after".to_vec()), Some(b"present".to_vec())]
            );
            let Ok(Some(Outcome::Committed { version })) = engine.outcome(id) else {
                panic!("recovery lost a durable decision");
            };
            assert_eq!(physical.resolve_pending_row(id, 1), Ok(Some(VisibleVersion::Committed { version })));
        }
        let new = engine.begin(Isolation::ReadCommitted, false).unwrap();
        assert!(new.id() > id);
        engine.abort(&new).unwrap();
        drop(engine);

        let reopened = fixture.reopen();
        assert_eq!(
            reopened
                .reader().read_batch(
                    &reopened.snapshot(None).unwrap(),
                    TEST_TABLET,
                    &[KEY, b"part"]
                )
                .unwrap(),
            rows
        );
    }
}

#[test]
fn admission_closes_before_durable_transactions_are_drained() {
    use std::{
        sync::{mpsc, Arc, Mutex},
        thread,
        time::Duration,
    };

    let fixture = Fixture::new();
    let wal = fixture.create_wal();
    let engine = replay_wal(wal.clone(), None, &[]).unwrap();
    let writer = engine.begin(Isolation::ReadCommitted, false).unwrap();
    let rollback = engine.begin(Isolation::ReadCommitted, false).unwrap();
    fixture_write(&engine, &writer, TEST_TABLET, &[put(KEY, b"committed")]).unwrap();
    let (durable, receipt) = mpsc::channel();
    let (release, wait) = mpsc::channel();
    let (decision_published, published) = mpsc::channel();
    let (apply, wait_apply) = mpsc::channel();
    let wait = Mutex::new(wait);
    let wait_apply = Mutex::new(wait_apply);
    let timeout = Duration::from_secs(10);
    *engine.before_publish.lock().unwrap() = Some(Arc::new(move |_| {
        durable.send(()).unwrap();
        wait.lock().unwrap().recv_timeout(timeout).unwrap();
    }));
    *engine.before_mark_applied.lock().unwrap() = Some(Arc::new(move |_| {
        decision_published.send(()).unwrap();
        wait_apply.lock().unwrap().recv_timeout(timeout).unwrap();
    }));

    thread::scope(|workers| {
        let commit = workers.spawn(|| engine.commit(&writer).unwrap());
        receipt.recv_timeout(timeout).unwrap();
        engine.close_admission().unwrap();
        assert!(matches!(
            engine.begin(Isolation::ReadCommitted, false),
            Err(Error::AdmissionClosed)
        ));
        engine.abort(&rollback).unwrap();
        assert_eq!(engine.transactions_drained(), Ok(false));
        assert!(wal.apply_progress().unwrap().has_pending);
        let snapshot = engine.snapshot(None).unwrap();
        assert_eq!(read(&engine, &snapshot), None);

        release.send(()).unwrap();
        published.recv_timeout(timeout).unwrap();
        assert!(matches!(
            engine.outcome(writer.id()),
            Ok(Some(Outcome::Committed { .. }))
        ));
        assert!(wal.apply_progress().unwrap().has_pending);
        assert_eq!(engine.transactions_drained(), Ok(false));
        apply.send(()).unwrap();
        commit.join().unwrap();
        assert_eq!(engine.transactions_drained(), Ok(true));
        assert_eq!(
            read(&engine, &engine.snapshot(None).unwrap()),
            Some(b"committed".to_vec())
        );
        engine.retire();
        assert!(matches!(engine.snapshot(None), Err(Error::Fenced)));
        assert_eq!(
            engine.reader().read_batch(&snapshot, TEST_TABLET, &[KEY]),
            Err(Error::Fenced)
        );
    });
}

#[test]
fn submitted_commit_completes_only_after_wal_application() {
    use std::{sync::{Arc, Mutex, mpsc}, time::Duration};

    let fixture = Fixture::new();
    let wal = fixture.create_wal();
    let engine = replay_wal(wal.clone(), None, &[]).unwrap();
    let transaction = engine.begin(Isolation::ReadCommitted, false).unwrap();
    fixture_write(&engine, &transaction, TEST_TABLET, &[put(KEY, b"async")]).unwrap();

    let (published_tx, published) = mpsc::channel();
    let (apply_tx, apply) = mpsc::channel();
    let (finished_tx, finished) = mpsc::channel();
    let apply = Mutex::new(apply);
    let timeout = Duration::from_secs(10);
    *engine.before_mark_applied.lock().unwrap() = Some(Arc::new(move |_| {
        published_tx.send(()).unwrap();
        apply.lock().unwrap().recv_timeout(timeout).unwrap();
    }));

    assert!(engine.submit_row_commit(&transaction, move |outcome| {
        finished_tx.send(outcome).unwrap();
    }).unwrap());
    published.recv_timeout(timeout).unwrap();
    assert_eq!(engine.abort(&transaction), Err(Error::Finished));
    assert!(matches!(finished.try_recv(), Err(mpsc::TryRecvError::Empty)));
    assert!(wal.apply_progress().unwrap().has_pending);
    apply_tx.send(()).unwrap();
    let outcome = finished.recv_timeout(timeout).unwrap().unwrap();
    assert_eq!(engine.transaction_outcome(&transaction), Ok(outcome));
    assert!(matches!(outcome, Outcome::Committed { .. }));
    assert!(!wal.apply_progress().unwrap().has_pending);
}

#[test]
fn admission_drains_an_id_reservation_before_reporting_idle() {
    use std::{
        sync::{mpsc, Arc, Mutex},
        thread,
        time::Duration,
    };

    let fixture = Fixture::new();
    let wal = fixture.create_wal();
    let engine = replay_wal(wal.clone(), None, &[]).unwrap();
    let (reserving, started) = mpsc::channel();
    let (release, wait) = mpsc::channel();
    let wait = Mutex::new(wait);
    let timeout = Duration::from_secs(10);
    *engine.before_enqueue.lock().unwrap() = Some(Arc::new(move || {
        reserving.send(()).unwrap();
        wait.lock().unwrap().recv_timeout(timeout).unwrap();
    }));

    thread::scope(|workers| {
        let begin = workers.spawn(|| engine.begin(Isolation::ReadCommitted, false));
        started.recv_timeout(timeout).unwrap();
        engine.close_admission().unwrap();
        assert_eq!(wal.progress().unwrap().end_lsn, 0);
        assert_eq!(engine.transactions_drained(), Ok(false));
        release.send(()).unwrap();
        assert!(matches!(begin.join().unwrap(), Err(Error::AdmissionClosed)));
        assert!(wal.progress().unwrap().end_lsn > 0);
        assert_eq!(engine.transactions_drained(), Ok(true));
    });
}

#[test]
fn retired_engine_cannot_append_to_a_reopened_wal() {
    use std::{
        sync::{mpsc, Arc, Mutex},
        thread,
        time::Duration,
    };

    for commit in [false, true] {
        let fixture = Fixture::new();
        let wal = fixture.create_wal();
        let old = replay_wal(wal.clone(), None, &[]).unwrap();
        // Pause the actual WAL append while retiring the engine.
        old.set_memory_budget(0);
        let writer = old.begin(Isolation::ReadCommitted, false).unwrap();
        fixture_write(&old, &writer, TEST_TABLET, &[put(KEY, b"old")]).unwrap();
        let (staged, wait_staged) = mpsc::channel();
        let (release, wait_release) = mpsc::channel();
        let wait_release = Mutex::new(wait_release);
        let timeout = Duration::from_secs(10);
        *old.before_enqueue.lock().unwrap() = Some(Arc::new(move || {
            staged.send(()).unwrap();
            wait_release.lock().unwrap().recv_timeout(timeout).unwrap();
        }));

        thread::scope(|workers| {
            let delayed = workers.spawn(|| {
                if commit {
                    old.commit(&writer).map(|_| ())
                } else {
                    fixture_write(&old, &writer, TEST_TABLET, &[put(KEY, b"stale")])
                }
            });
            wait_staged.recv_timeout(timeout).unwrap();
            wal.set_local_append_enabled(false).unwrap();
            wal.wait_fenced_local_append(timeout).unwrap();
            old.retire();
            wal.set_local_append_enabled(true).unwrap();
            let new = replay_wal(wal.clone(), None, &[]).unwrap();
            assert_eq!(new.outcome(writer.id()), Ok(Some(Outcome::Aborted)));
            let before = wal.progress().unwrap().end_lsn;
            release.send(()).unwrap();
            assert_eq!(delayed.join().unwrap(), Err(Error::Fenced));
            assert_eq!(wal.progress().unwrap().end_lsn, before);
            assert!(!wal.apply_progress().unwrap().has_pending);
        });
    }
}

#[test]
fn a_later_durable_commit_cannot_publish_across_a_gap() {
    use std::{
        sync::{mpsc, Arc, Mutex},
        thread,
        time::Duration,
    };

    let fixture = Fixture::new();
    let wal = fixture.create_wal();
    let engine = replay_wal(wal.clone(), None, &[]).unwrap();
    // Write all redo first so only the two commit records can advance the applied SCN.
    engine.set_memory_budget(0);
    let first = engine.begin(Isolation::ReadCommitted, false).unwrap();
    let second = engine.begin(Isolation::ReadCommitted, false).unwrap();
    fixture_write(&engine, &first, TEST_TABLET, &[put(b"first", b"a")]).unwrap();
    fixture_write(&engine, &second, TEST_TABLET, &[put(b"second", b"b")]).unwrap();

    let rejected = engine.begin(Isolation::ReadCommitted, false).unwrap();
    let applied_before_commits = wal.apply_progress().unwrap().end_scn;
    let (durable, receipts) = mpsc::channel();
    let (release, wait_for_release) = mpsc::channel();
    let first_id = first.id();
    let wait_for_release = Mutex::new(wait_for_release);
    let timeout = Duration::from_secs(10);
    *engine.before_publish.lock().unwrap() = Some(Arc::new(move |id| {
        durable.send(id).unwrap();
        if id == first_id {
            wait_for_release
                .lock()
                .unwrap()
                .recv_timeout(timeout)
                .unwrap();
        }
    }));

    thread::scope(|workers| {
        let first_worker = workers.spawn(|| engine.commit(&first).unwrap());
        assert_eq!(receipts.recv_timeout(timeout).unwrap(), first.id());
        let second_worker = workers.spawn(|| engine.commit(&second).unwrap());
        assert_eq!(receipts.recv_timeout(timeout).unwrap(), second.id());
        let old = engine.snapshot(None).unwrap();
        assert_eq!(
            wal.apply_progress().unwrap().end_scn,
            applied_before_commits
        );
        assert!(wal.apply_progress().unwrap().has_pending);
        assert!(matches!(
            engine.checkpoint(),
            Err(Error::Wal(wal::Error::ApplyPending))
        ));
        assert!(wal.progress().unwrap().end_scn > applied_before_commits);

        assert_eq!(engine.outcome(second.id()), Ok(Some(Outcome::Active)));
        assert_eq!(
            engine
                .reader().read_batch(&old, TEST_TABLET, &[b"first", b"second"])
                .unwrap(),
            vec![None, None]
        );
        wal.set_local_append_enabled(false).unwrap();
        assert_eq!(
            fixture_write(
                &engine,
                &rejected,
                TEST_TABLET,
                &[put(KEY, b"not admitted"), put(KEY, b"also rejected")]
            ),
            Err(Error::Wal(wal::Error::LocalAppendDisabled))
        );
        assert_eq!(
            engine.commit(&rejected),
            Err(Error::Wal(wal::Error::LocalAppendDisabled))
        );
        release.send(()).unwrap();

        let first_scn = first_worker.join().unwrap();
        let second_scn = second_worker.join().unwrap();
        assert!(first_scn < second_scn);
        assert_eq!(wal.apply_progress().unwrap().end_scn, second_scn);
        assert!(!wal.apply_progress().unwrap().has_pending);
        wal.set_local_append_enabled(true).unwrap();
        let retry = engine.begin(Isolation::ReadCommitted, false).unwrap();
        fixture_write(&engine, &retry, TEST_TABLET, &[put(KEY, b"retry")]).unwrap();
        engine.abort(&retry).unwrap();
        engine.abort(&rejected).unwrap();
        assert_eq!(
            engine
                .reader().read_batch(&old, TEST_TABLET, &[b"first", b"second"])
                .unwrap(),
            vec![None, None]
        );
        let new = engine.snapshot(None).unwrap();
        assert_eq!(
            engine
                .reader().read_batch(&new, TEST_TABLET, &[b"first", b"second"])
                .unwrap(),
            vec![Some(b"a".to_vec()), Some(b"b".to_vec())]
        );
    });
}

#[test]
fn restart_preserves_empty_abort_and_does_not_reuse_an_unlogged_id() {
    let fixture = Fixture::new();
    let engine = replay_wal(fixture.create_wal(), None, &[]).unwrap();
    let aborted = engine.begin(Isolation::ReadCommitted, false).unwrap();
    engine.abort(&aborted).unwrap();
    let unlogged = engine.begin(Isolation::ReadCommitted, false).unwrap();
    drop(engine);

    let reopened = fixture.reopen();
    let current = reopened.begin(Isolation::ReadCommitted, false).unwrap();
    assert!(current.id() > unlogged.id());
    assert_eq!(reopened.outcome(aborted.id()), Ok(Some(Outcome::Aborted)));
    assert_eq!(reopened.outcome(unlogged.id()), Ok(None));
    reopened.abort(&current).unwrap();
}

#[test]
fn rollback_invalidates_only_the_writers_issued_snapshots() {
    let fixture = Fixture::new();
    let engine = replay_wal(fixture.create_wal(), None, &[]).unwrap();
    let writer = engine.begin(Isolation::ReadCommitted, false).unwrap();
    let reader = engine.snapshot(None).unwrap();
    let point = engine.savepoint(&writer).unwrap();
    fixture_write(&engine, &writer, TEST_TABLET, &[put(KEY, b"provisional")]).unwrap();
    let write_view = engine.snapshot(Some(&writer)).unwrap();
    assert_eq!(read(&engine, &write_view), Some(b"provisional".to_vec()));
    engine.rollback_to(&writer, &point).unwrap();
    assert_eq!(
        engine.reader().read_batch(&write_view, TEST_TABLET, &[KEY]),
        Err(Error::InvalidSnapshot)
    );
    assert_eq!(read(&engine, &reader), None);
    let after_undo = engine.snapshot(Some(&writer)).unwrap();
    assert_eq!(read(&engine, &after_undo), None);
    engine.abort(&writer).unwrap();
    assert_eq!(
        engine.reader().read_batch(&after_undo, TEST_TABLET, &[KEY]),
        Err(Error::InvalidSnapshot)
    );
}

#[test]
fn encoded_redo_prefix_is_maximal_for_wide_rows() {
    let value = vec![b'x'; 16 * 1024];
    let keys: Vec<_> = (0u32..256).map(|id| id.to_be_bytes()).collect();
    let rows: Vec<_> = keys
        .iter()
        .enumerate()
        .map(|(index, key)| {
            match index % 3 {
                0 => put(key, &value),
                1 => Mutation::update(key, &value, &value),
                _ => Mutation::delete_row(key, Some(&value), &value),
            }
        })
        .collect();
    let prefix = log::redo_prefix(&rows);
    assert!(prefix > 0 && prefix < rows.len());
    let encode = |rows| {
        log::encode(wal::MAX_LOG_BODY_SIZE,
            TxId(1),
            1,
            log::Event::Redo {
                tablet: TEST_TABLET,
                first: 1,
                rows,
            },
        )
    };
    assert!(encode(&rows[..prefix]).is_ok());
    assert_eq!(encode(&rows[..=prefix]), Err(Error::InvalidBatch));
    let mut remaining = &rows[prefix..];
    while !remaining.is_empty() {
        let count = log::redo_prefix(remaining);
        assert!(count > 0);
        let encoded = encode(&remaining[..count]).unwrap();
        let (_, _, log::Decoded::Redo { rows, .. }) = log::decode(wal::MAX_LOG_BODY_SIZE, &encoded).unwrap() else {
            panic!("expected redo");
        };
        for (decoded, original) in rows.iter().zip(remaining) {
            assert_eq!(decoded.key, original.key);
            assert_eq!(decoded.data, original.data);
            assert_eq!(decoded.dml, original.dml);
        }
        remaining = &remaining[count..];
    }
}

#[test]
fn row_lock_blocks_writes_but_creates_no_version_or_redo() {
    let fixture = Fixture::new();
    let wal = fixture.create_wal();
    let engine = replay_wal(wal.clone(), None, &[]).unwrap();
    let seed = engine.begin(Isolation::ReadCommitted, false).unwrap();
    fixture_write(&engine, &seed, TEST_TABLET, &[put(KEY, b"original")]).unwrap();
    engine.commit(&seed).unwrap();

    let owner = engine.begin(Isolation::ReadCommitted, false).unwrap();
    let rival = engine.begin(Isolation::ReadCommitted, false).unwrap();
    let owner_statement = engine.begin_statement(&owner).unwrap();
    let rival_statement = engine.begin_statement(&rival).unwrap();
    let observer = engine.snapshot(None).unwrap();
    let original = observer.pin_physical(TEST_TABLET, None).and_then(|lease| lease.read_changes(&[KEY])).unwrap();
    let before = wal.progress().unwrap().end_lsn;

    engine
        .lock_statement_batch(&owner, &owner_statement, TEST_TABLET, &[KEY, KEY])
        .unwrap();
    engine
        .end_statement(&owner, &owner_statement, false)
        .unwrap();

    assert_eq!(wal.progress().unwrap().end_lsn, before);
    let current = engine.snapshot(None).unwrap();
    assert_eq!(
        current.pin_physical(TEST_TABLET, None).and_then(|lease| lease.read_changes(&[KEY])).unwrap(),
        original
    );
    assert_eq!(
        engine.lock_statement_batch(&rival, &rival_statement, TEST_TABLET, &[b"prefix", KEY]),
        Err(Error::Conflict)
    );
    assert_eq!(
        fixture_insert(&engine, &rival, TEST_TABLET, &[put(KEY, b"insert")]),
        Err(Error::Conflict)
    );
    assert_eq!(
        fixture_write(&engine, &rival, TEST_TABLET, &[put(KEY, b"replace")]),
        Err(Error::Conflict)
    );
    assert_eq!(
        engine.write_statement_batch(
            &rival,
            &rival_statement,
            TEST_TABLET,
            &[Mutation::delete(KEY)],
        ),
        Err(Error::Conflict)
    );
    // If the rejected reservation batch had kept its prefix, this would conflict.
    let probe = engine.begin(Isolation::ReadCommitted, false).unwrap();
    fixture_insert(&engine, &probe, TEST_TABLET, &[put(b"prefix", b"probe")]).unwrap();
    engine.abort(&probe).unwrap();

    assert_eq!(
        engine.lock_statement_batch(&rival, &rival_statement, TEST_TABLET, &[KEY]),
        Err(Error::Conflict)
    );
    engine.commit(&owner).unwrap();
    engine
        .lock_statement_batch(&rival, &rival_statement, TEST_TABLET, &[KEY])
        .unwrap();
    engine
        .write_statement_batch(&rival, &rival_statement, TEST_TABLET, &[put(KEY, b"after")])
        .unwrap();
    engine
        .end_statement(&rival, &rival_statement, false)
        .unwrap();
    engine.commit(&rival).unwrap();
    assert_eq!(read(&engine, &observer), Some(b"original".to_vec()));
    assert_eq!(
        read(&engine, &engine.snapshot(None).unwrap()),
        Some(b"after".to_vec())
    );
}

#[test]
fn locking_read_watches_invisible_writes_and_rejects_newer_commits() {
    let fixture = Fixture::new();
    let engine = replay_wal(fixture.create_wal(), None, &[]).unwrap();
    let reader = engine.begin(Isolation::RepeatableRead, false).unwrap();
    let statement = engine.begin_statement(&reader).unwrap();
    let writer = engine.begin(Isolation::ReadCommitted, false).unwrap();
    fixture_write(&engine, &writer, TEST_TABLET, &[put(KEY, b"value")]).unwrap();

    let range = || ScanRange {
        lower: Included(KEY),
        upper: Included(KEY),
        reverse: false,
        limit: 1,
    };
    let empty = ScanRange { upper: Excluded(KEY), ..range() };
    assert!(engine.watch_locking_read(&reader, &statement, TEST_TABLET, empty).unwrap().is_none());
    let watch = engine.watch_locking_read(&reader, &statement, TEST_TABLET, range())
        .unwrap().unwrap();
    assert_eq!(watch.holder(), writer.id());
    assert_eq!(read(&engine, &engine.statement_snapshot(&statement).unwrap()), None);
    engine.commit(&writer).unwrap();
    assert!(watch.is_ready());
    assert!(matches!(
        engine.watch_locking_read(&reader, &statement, TEST_TABLET, range()),
        Err(Error::StaleWrite)
    ));
    engine.end_statement(&reader, &statement, false).unwrap();
    engine.abort(&reader).unwrap();
}

#[test]
fn parallel_lock_conflict_is_rechecked_after_workers_drain() {
    use std::{sync::Arc, time::{Duration, Instant}};

    let fixture = Fixture::new();
    let engine = Arc::new(replay_wal(fixture.create_wal(), None, &[]).unwrap());
    let holder = engine.begin(Isolation::ReadCommitted, false).unwrap();
    let waiter = engine.begin(Isolation::ReadCommitted, false).unwrap();
    fixture_write(&engine, &holder, TEST_TABLET, &[put(KEY, b"hidden")]).unwrap();
    let statement = engine.begin_statement(&waiter).unwrap();
    let parallel = engine.enable_parallel(&waiter, &statement).unwrap();
    let launch = parallel.register_launch(true).unwrap();
    let worker = launch.open_writer().unwrap();
    worker.lock_keys(TEST_TABLET, &[b"held by worker"]).unwrap();
    let deadline = Instant::now() + Duration::from_secs(5);
    assert_eq!(worker.lock_keys_until(TEST_TABLET, &[KEY], deadline), Err(Error::Conflict));
    drop(worker);
    drop(launch);

    let wait = parallel.finish_and_watch(true).unwrap().unwrap();
    assert_eq!(wait.tablet, TEST_TABLET);
    assert_eq!(wait.deadline, deadline);
    assert_eq!(wait.release.holder(), holder.id());
    let rival_statement = engine.begin_statement(&holder).unwrap();
    engine.lock_statement_batch(&holder, &rival_statement, TEST_TABLET, &[b"held by worker"]).unwrap();
    engine.end_statement(&holder, &rival_statement, false).unwrap();
    engine.abort(&holder).unwrap();
    assert!(wait.release.is_ready());
    engine.abort(&waiter).unwrap();
}

#[test]
fn older_waiter_can_resolve_a_cycle_without_aborting_itself() {
    let fixture = Fixture::new();
    let wal = fixture.create_wal();
    let engine = replay_wal(wal.clone(), None, &[]).unwrap();
    let older = engine.begin(Isolation::ReadCommitted, false).unwrap();
    let younger = engine.begin(Isolation::ReadCommitted, false).unwrap();
    fixture_write(&engine, &older, TEST_TABLET, &[put(b"older", b"original")]).unwrap();
    fixture_write(&engine, &younger, TEST_TABLET, &[put(b"younger", b"discard")]).unwrap();

    let parked = engine.watch_write_blocker(&younger, TEST_TABLET, &[b"older"])
        .unwrap().unwrap();
    assert!(engine.watch_write_blocker(&older, TEST_TABLET, &[b"younger"]).unwrap().is_none());
    assert!(parked.is_ready());
    assert_eq!(engine.transaction_outcome(&younger), Ok(Outcome::Aborted));
    assert!(matches!(engine.begin_statement(&younger), Err(Error::Deadlock)));
    engine.abort(&younger).unwrap();
    fixture_write(&engine, &older, TEST_TABLET, &[put(b"younger", b"replacement")]).unwrap();
    engine.commit(&older).unwrap();
    drop(engine);

    let recovered = replay_wal(wal, None, &[]).unwrap();
    assert_eq!(recovered.outcome(younger.id()), Ok(Some(Outcome::Aborted)));
    assert_eq!(
        recovered.reader().read_batch(&recovered.snapshot(None).unwrap(), TEST_TABLET, &[b"older", b"younger"]),
        Ok(vec![Some(b"original".to_vec()), Some(b"replacement".to_vec())])
    );
}

#[test]
fn deadlock_aborts_the_transaction_that_closes_a_cycle_and_recovers() {
    let fixture = Fixture::new();
    let wal = fixture.create_wal();
    let engine = replay_wal(wal.clone(), None, &[]).unwrap();
    let first = engine.begin(Isolation::ReadCommitted, false).unwrap();
    let second = engine.begin(Isolation::ReadCommitted, false).unwrap();
    let third = engine.begin(Isolation::ReadCommitted, false).unwrap();
    let victim = third.id();

    for (tx, key) in [(&first, b"a"), (&second, b"b"), (&third, b"c")] {
        fixture_write(&engine, tx, TEST_TABLET, &[put(key, b"uncommitted")]).unwrap();
    }
    let first_wait = engine.watch_write_blocker(&first, TEST_TABLET, &[b"b"]).unwrap().unwrap();
    let second_wait = engine.watch_write_blocker(&second, TEST_TABLET, &[b"c"]).unwrap().unwrap();
    assert!(matches!(
        engine.watch_write_blocker(&third, TEST_TABLET, &[b"a"]),
        Err(Error::Deadlock)
    ));
    assert_eq!(engine.transaction_outcome(&third), Ok(Outcome::Aborted));
    assert!(!first_wait.is_ready());
    assert!(second_wait.is_ready());
    assert_eq!(engine.commit(&third), Err(Error::Finished));

    drop(second_wait);
    fixture_write(&engine, &second, TEST_TABLET, &[put(b"c", b"survived")]).unwrap();
    engine.commit(&second).unwrap();
    assert!(first_wait.is_ready());
    drop(first_wait);
    engine.abort(&first).unwrap();
    drop(engine);

    let recovered = replay_wal(wal, None, &[]).unwrap();
    assert_eq!(recovered.outcome(victim), Ok(Some(Outcome::Aborted)));
    assert_eq!(
        recovered.reader().read_batch(&recovered.snapshot(None).unwrap(), TEST_TABLET, &[b"a", b"b", b"c"]).unwrap(),
        vec![None, Some(b"uncommitted".to_vec()), Some(b"survived".to_vec())]
    );
}

#[test]
fn cancelled_and_released_watch_edges_do_not_create_deadlocks() {
    let fixture = Fixture::new();
    let engine = replay_wal(fixture.create_wal(), None, &[]).unwrap();
    let first = engine.begin(Isolation::ReadCommitted, false).unwrap();
    let second = engine.begin(Isolation::ReadCommitted, false).unwrap();
    let third = engine.begin(Isolation::ReadCommitted, false).unwrap();
    fixture_write(&engine, &first, TEST_TABLET, &[put(b"a", b"1")]).unwrap();
    engine.savepoint_named(&second, b"before").unwrap();
    fixture_write(&engine, &second, TEST_TABLET, &[put(b"b", b"2")]).unwrap();
    let cancelled = engine.watch_write_blocker(&first, TEST_TABLET, &[b"b"]).unwrap().unwrap();
    drop(cancelled);

    let reverse = engine.watch_write_blocker(&second, TEST_TABLET, &[b"a"]).unwrap().unwrap();
    drop(reverse);
    let released = engine.watch_write_blocker(&first, TEST_TABLET, &[b"b"]).unwrap().unwrap();
    engine.rollback_to_named(&second, b"before").unwrap();
    assert!(released.is_ready());
    let next = engine.watch_write_blocker(&second, TEST_TABLET, &[b"a"]).unwrap().unwrap();
    fixture_write(&engine, &third, TEST_TABLET, &[put(b"c", b"3")]).unwrap();
    assert!(matches!(
        engine.watch_write_blocker(&second, TEST_TABLET, &[b"c"]),
        Err(Error::Conflict)
    ));
    engine.abort(&first).unwrap();
    assert!(next.is_ready());
    engine.abort(&second).unwrap();
    engine.abort(&third).unwrap();
}

#[test]
fn aborting_one_waiter_wakes_only_that_waiter() {
    let fixture = Fixture::new();
    let engine = replay_wal(fixture.create_wal(), None, &[]).unwrap();
    let holder = engine.begin(Isolation::ReadCommitted, false).unwrap();
    let first = engine.begin(Isolation::ReadCommitted, false).unwrap();
    let second = engine.begin(Isolation::ReadCommitted, false).unwrap();
    fixture_write(&engine, &holder, TEST_TABLET, &[put(KEY, b"held")]).unwrap();
    let cancelled = engine.watch_write_blocker(&first, TEST_TABLET, &[KEY]).unwrap().unwrap();
    let remaining = engine.watch_write_blocker(&second, TEST_TABLET, &[KEY]).unwrap().unwrap();

    engine.abort(&first).unwrap();
    assert!(cancelled.wait(std::time::Duration::ZERO));
    assert!(!remaining.wait(std::time::Duration::ZERO));
    engine.abort(&holder).unwrap();
    assert!(remaining.wait(std::time::Duration::ZERO));
    engine.abort(&second).unwrap();
}

#[test]
fn statement_conflict_rechecks_the_read_version_after_the_holder_finishes() {
    let fixture = Fixture::new();
    let engine = replay_wal(fixture.create_wal(), None, &[]).unwrap();
    let owner = engine.begin(Isolation::ReadCommitted, false).unwrap();
    let rival = engine.begin(Isolation::ReadCommitted, false).unwrap();
    let statement = engine.begin_statement(&rival).unwrap();

    fixture_write(&engine, &owner, TEST_TABLET, &[put(KEY, b"next")]).unwrap();
    assert_eq!(
        engine.write_statement_batch(&rival, &statement, TEST_TABLET, &[put(KEY, b"stale")]),
        Err(Error::Conflict),
    );
    let watch = engine.watch_statement_write_blocker(&rival, &statement, TEST_TABLET, &[KEY])
        .unwrap().unwrap();
    assert_eq!(watch.holder(), owner.id());

    engine.commit(&owner).unwrap();
    assert!(watch.wait(std::time::Duration::ZERO));
    assert!(matches!(
        engine.watch_statement_write_blocker(&rival, &statement, TEST_TABLET, &[KEY]),
        Err(Error::StaleWrite),
    ));
    engine.end_statement(&rival, &statement, true).unwrap();
    let retry = engine.begin_statement(&rival).unwrap();
    let aborted = engine.begin(Isolation::ReadCommitted, false).unwrap();
    fixture_write(&engine, &aborted, TEST_TABLET, &[put(KEY, b"aborted")]).unwrap();
    assert_eq!(
        engine.write_statement_batch(&rival, &retry, TEST_TABLET, &[put(KEY, b"fresh")]),
        Err(Error::Conflict),
    );
    engine.abort(&aborted).unwrap();
    assert!(engine.watch_statement_write_blocker(&rival, &retry, TEST_TABLET, &[KEY])
        .unwrap().is_none());
    engine.abort(&rival).unwrap();
}

#[test]
fn release_watch_observes_rollback_and_commit_without_missing_a_release() {
    let fixture = Fixture::new();
    let engine = replay_wal(fixture.create_wal(), None, &[]).unwrap();
    let owner = engine.begin(Isolation::ReadCommitted, false).unwrap();
    let rival = engine.begin(Isolation::ReadCommitted, false).unwrap();
    let earlier = engine.begin_statement(&owner).unwrap();
    engine
        .lock_statement_batch(&owner, &earlier, TEST_TABLET, &[KEY])
        .unwrap();
    engine.end_statement(&owner, &earlier, false).unwrap();
    engine.savepoint_named(&owner, b"retained").unwrap();
    fixture_write(&engine, &owner, TEST_TABLET, &[put(b"later", b"uncommitted")]).unwrap();

    let watch = engine
        .watch_write_blocker(&rival, TEST_TABLET, &[b"absent", b"later"])
        .unwrap()
        .unwrap();
    assert_eq!(watch.holder(), owner.id());
    assert!(!watch.is_ready());
    engine.rollback_to_named(&owner, b"retained").unwrap();
    assert!(watch.is_ready());
    assert!(engine
        .watch_write_blocker(&rival, TEST_TABLET, &[b"later"])
        .unwrap()
        .is_none());

    let retained = engine
        .watch_write_blocker(&rival, TEST_TABLET, &[KEY])
        .unwrap()
        .unwrap();
    assert!(!retained.is_ready());
    engine.commit(&owner).unwrap();
    assert!(retained.is_ready());
    assert!(engine
        .watch_write_blocker(&rival, TEST_TABLET, &[KEY])
        .unwrap()
        .is_none());
    engine.abort(&rival).unwrap();
}

#[test]
fn release_watch_observes_tablet_reservation_removal_and_engine_retirement() {
    let fixture = Fixture::new();
    let engine = replay_wal(fixture.create_wal(), None, &[]).unwrap();
    let owner = engine.begin(Isolation::ReadCommitted, false).unwrap();
    let rival = engine.begin(Isolation::ReadCommitted, false).unwrap();
    let statement = engine.begin_statement(&owner).unwrap();
    engine.stage_tablet_removal(&owner, &[TEST_TABLET]).unwrap();
    let watch = engine
        .watch_write_blocker(&rival, TEST_TABLET, &[KEY])
        .unwrap()
        .unwrap();
    assert!(!watch.is_ready());
    engine.end_statement(&owner, &statement, true).unwrap();
    assert!(watch.is_ready());

    engine.stage_tablet_removal(&owner, &[TEST_TABLET]).unwrap();
    let watch = engine
        .watch_write_blocker(&rival, TEST_TABLET, &[KEY])
        .unwrap()
        .unwrap();
    assert!(!watch.is_ready());
    engine.retire();
    assert!(watch.is_ready());
    assert!(matches!(
        engine.watch_write_blocker(&rival, TEST_TABLET, &[KEY]),
        Err(Error::Fenced)
    ));
}

#[test]
fn row_lock_rollback_keeps_only_reservations_before_its_boundary() {
    let fixture = Fixture::new();
    let wal = fixture.create_wal();
    let engine = replay_wal(wal.clone(), None, &[]).unwrap();
    let owner = engine.begin(Isolation::ReadCommitted, false).unwrap();
    let rival = engine.begin(Isolation::ReadCommitted, false).unwrap();
    let rival_statement = engine.begin_statement(&rival).unwrap();
    let first = engine.begin_statement(&owner).unwrap();
    engine
        .lock_statement_batch(&owner, &first, TEST_TABLET, &[KEY])
        .unwrap();
    engine.end_statement(&owner, &first, false).unwrap();
    engine.savepoint_named(&owner, b"before").unwrap();

    let undone = engine.begin_statement(&owner).unwrap();
    engine
        .lock_statement_batch(&owner, &undone, TEST_TABLET, &[KEY, b"temporary"])
        .unwrap();
    assert_eq!(
        engine.lock_statement_batch(&rival, &rival_statement, TEST_TABLET, &[b"temporary"]),
        Err(Error::Conflict)
    );
    let before = wal.progress().unwrap().end_lsn;
    engine.end_statement(&owner, &undone, true).unwrap();
    assert_eq!(wal.progress().unwrap().end_lsn, before);

    let probe = engine.begin_statement(&rival).unwrap();
    engine
        .lock_statement_batch(&rival, &probe, TEST_TABLET, &[b"temporary"])
        .unwrap();
    engine.end_statement(&rival, &probe, true).unwrap();
    assert_eq!(
        engine.lock_statement_batch(&rival, &rival_statement, TEST_TABLET, &[KEY]),
        Err(Error::Conflict)
    );

    let mixed = engine.begin_statement(&owner).unwrap();
    engine
        .lock_statement_batch(&owner, &mixed, TEST_TABLET, &[KEY, b"temporary"])
        .unwrap();
    engine
        .write_statement_batch(&owner, &mixed, TEST_TABLET, &[put(b"row", b"undo me")])
        .unwrap();
    engine.end_statement(&owner, &mixed, false).unwrap();

    wal.set_local_append_enabled(false).unwrap();
    assert_eq!(
        engine.rollback_to_named(&owner, b"before"),
        Err(Error::Wal(wal::Error::LocalAppendDisabled))
    );
    wal.set_local_append_enabled(true).unwrap();
    assert_eq!(
        engine.lock_statement_batch(&rival, &rival_statement, TEST_TABLET, &[b"temporary"]),
        Err(Error::Conflict)
    );

    let before = wal.progress().unwrap().end_lsn;
    engine.rollback_to_named(&owner, b"before").unwrap();
    assert!(wal.progress().unwrap().end_lsn > before);
    engine
        .lock_statement_batch(&rival, &rival_statement, TEST_TABLET, &[b"temporary"])
        .unwrap();
    assert_eq!(
        engine.lock_statement_batch(&rival, &rival_statement, TEST_TABLET, &[KEY]),
        Err(Error::Conflict)
    );
    let view = engine.snapshot(Some(&owner)).unwrap();
    assert_eq!(
        engine.reader().read_batch(&view, TEST_TABLET, &[b"row"]).unwrap(),
        vec![None]
    );
    engine.abort(&owner).unwrap();
    engine
        .lock_statement_batch(&rival, &rival_statement, TEST_TABLET, &[KEY])
        .unwrap();
    engine.abort(&rival).unwrap();
}

#[test]
fn admitted_reads_pin_the_physical_retention_floor() {
    let fixture = Fixture::new();
    let engine = replay_wal(fixture.create_wal(), None, &[]).unwrap();
    let publish = |value| {
        let writer = engine.begin(Isolation::ReadCommitted, false).unwrap();
        fixture_write(&engine, &writer, TEST_TABLET, &[put(KEY, value)]).unwrap();
        engine.commit(&writer).unwrap()
    };
    let initial = publish(b"initial");
    let repeatable = engine.begin(Isolation::RepeatableRead, true).unwrap();
    assert_eq!(engine.snapshot(Some(&repeatable)).unwrap().version(), initial);
    let next = publish(b"next");
    assert_eq!(engine.reader().oldest_readable_version(), Ok(initial));

    let view = engine.snapshot(Some(&repeatable)).unwrap();
    engine.abort(&repeatable).unwrap();
    let standalone = engine.snapshot(None).unwrap();
    let retained = standalone.clone();
    let last = publish(b"last");
    assert_eq!(engine.reader().oldest_readable_version(), Ok(initial));
    drop(view);
    assert_eq!(engine.reader().oldest_readable_version(), Ok(next));
    drop(standalone);
    assert_eq!(engine.reader().oldest_readable_version(), Ok(next));
    drop(retained);
    assert_eq!(engine.reader().oldest_readable_version(), Ok(last));

    let read_committed = engine.begin(Isolation::ReadCommitted, false).unwrap();
    let statement = engine.begin_statement(&read_committed).unwrap();
    let final_version = publish(b"final");
    assert_eq!(engine.reader().oldest_readable_version(), Ok(last));
    engine.end_statement(&read_committed, &statement, false).unwrap();
    drop(statement);
    assert_eq!(engine.reader().oldest_readable_version(), Ok(final_version));
    engine.abort(&read_committed).unwrap();
    drop(engine);
    assert_eq!(fixture.reopen().reader().oldest_readable_version(), Ok(final_version));
}

#[test]
fn schema_lock_serializes_exclusive_work_until_commit_or_abort() {
    use crate::SchemaResource::{Catalog, DatabaseName, ObjectName, ObjectId};
    use SchemaLockMode::{Exclusive, Shared};

    let fixture = Fixture::new();
    let engine = replay_wal(fixture.create_wal(), None, &[]).unwrap();
    let first = engine.begin(Isolation::ReadCommitted, false).unwrap();
    let second = engine.begin(Isolation::ReadCommitted, false).unwrap();
    let exclusive = engine.begin(Isolation::ReadCommitted, false).unwrap();

    engine.try_lock_schema(&first, Catalog, Shared).unwrap();
    engine.try_lock_schema(&second, Catalog, Shared).unwrap();
    assert_eq!(
        engine.try_lock_schema(&first, Catalog, Exclusive),
        Err(Error::Conflict)
    );
    assert_eq!(
        engine.try_lock_schema(&exclusive, Catalog, Exclusive),
        Err(Error::Conflict)
    );
    engine.try_lock_schema(&first, DatabaseName(7), Exclusive).unwrap();
    engine.try_lock_schema(&second, ObjectName(7), Exclusive).unwrap();
    engine.try_lock_schema(&exclusive, ObjectId(7), Exclusive).unwrap();
    assert_eq!(
        engine.try_lock_schema(&exclusive, ObjectName(7), Shared),
        Err(Error::Conflict)
    );
    engine.abort(&second).unwrap();
    engine.try_lock_schema(&exclusive, ObjectName(7), Shared).unwrap();
    engine.try_lock_schema(&first, Catalog, Exclusive).unwrap();
    engine.try_lock_schema(&first, Catalog, Shared).unwrap();
    assert_eq!(engine.try_lock_schema(&exclusive, Catalog, Shared), Err(Error::Conflict));
    engine.commit(&first).unwrap();
    assert_eq!(engine.try_lock_schema(&first, Catalog, Shared), Err(Error::Finished));
    engine.try_lock_schema(&exclusive, Catalog, Exclusive).unwrap();
    engine.try_lock_schema(&exclusive, DatabaseName(7), Exclusive).unwrap();

    drop(engine);
    let reopened = fixture.reopen();
    let after_restart = reopened.begin(Isolation::ReadCommitted, false).unwrap();
    reopened.try_lock_schema(&after_restart, Catalog, Exclusive).unwrap();
    reopened.try_lock_schema(&after_restart, ObjectId(7), Exclusive).unwrap();
    reopened.abort(&after_restart).unwrap();
}

#[test]
fn schema_lock_wait_finishes_on_release_abort_or_timeout() {
    use crate::SchemaResource::Catalog;
    use SchemaLockMode::Exclusive;
    use std::{sync::mpsc, thread, time::Duration};

    let fixture = Fixture::new();
    let engine = replay_wal(fixture.create_wal(), None, &[]).unwrap();
    let first = engine.begin(Isolation::ReadCommitted, false).unwrap();
    let second = engine.begin(Isolation::ReadCommitted, false).unwrap();
    let third = engine.begin(Isolation::ReadCommitted, false).unwrap();
    let short_timeout = Duration::from_millis(30);
    let wait_timeout = Duration::from_secs(2);
    engine.try_lock_schema(&first, Catalog, Exclusive).unwrap();
    assert_eq!(engine.wait_for_schema_lock(&third, Catalog, Exclusive, short_timeout), Err(Error::Conflict));

    thread::scope(|scope| {
        let (done, result) = mpsc::channel();
        let engine_ref = &engine;
        let waiting = &second;
        scope.spawn(move || {
            done.send(engine_ref.wait_for_schema_lock(waiting, Catalog, Exclusive, wait_timeout)).unwrap();
        });
        assert_eq!(result.recv_timeout(short_timeout), Err(mpsc::RecvTimeoutError::Timeout));
        engine.commit(&first).unwrap();
        assert_eq!(result.recv_timeout(wait_timeout), Ok(Ok(())));
    });
    thread::scope(|scope| {
        let (done, result) = mpsc::channel();
        let engine_ref = &engine;
        let waiting = &third;
        scope.spawn(move || {
            done.send(engine_ref.wait_for_schema_lock(waiting, Catalog, Exclusive, wait_timeout)).unwrap();
        });
        assert_eq!(result.recv_timeout(short_timeout), Err(mpsc::RecvTimeoutError::Timeout));
        engine.abort(&third).unwrap();
        assert_eq!(result.recv_timeout(wait_timeout), Ok(Err(Error::Finished)));
    });
    engine.abort(&second).unwrap();
}

#[test]
fn row_lock_validates_statement_and_recovery_starts_without_transient_locks() {
    let fixture = Fixture::new();
    let wal = fixture.create_wal();
    let engine = replay_wal(wal.clone(), None, &[]).unwrap();
    let owner = engine.begin(Isolation::ReadCommitted, false).unwrap();
    let stale = engine.begin_statement(&owner).unwrap();
    let writer = engine.begin(Isolation::ReadCommitted, false).unwrap();
    fixture_write(&engine, &writer, TEST_TABLET, &[put(KEY, b"committed")]).unwrap();
    engine.commit(&writer).unwrap();

    assert_eq!(
        engine.lock_statement_batch(&owner, &stale, TEST_TABLET, &[KEY]),
        Err(Error::StaleWrite)
    );
    assert_eq!(
        engine.lock_statement_batch(&owner, &stale, TEST_TABLET, &[b""]),
        Err(Error::InvalidBatch)
    );
    assert_eq!(
        engine.lock_statement_batch(&owner, &stale, TEST_TABLET, &[]),
        Err(Error::InvalidBatch)
    );
    engine.end_statement(&owner, &stale, false).unwrap();
    assert_eq!(
        engine.lock_statement_batch(&owner, &stale, TEST_TABLET, &[KEY]),
        Err(Error::InvalidStatement)
    );

    let reader = engine.begin(Isolation::ReadCommitted, true).unwrap();
    let read_statement = engine.begin_statement(&reader).unwrap();
    assert_eq!(
        engine.lock_statement_batch(&reader, &read_statement, TEST_TABLET, &[KEY]),
        Err(Error::ReadOnly)
    );
    assert_eq!(
        engine.lock_statement_batch(&owner, &read_statement, TEST_TABLET, &[KEY]),
        Err(Error::InvalidStatement)
    );
    engine.abort(&reader).unwrap();
    let current = engine.begin_statement(&owner).unwrap();
    engine
        .lock_statement_batch(&owner, &current, TEST_TABLET, &[KEY, b"physical"])
        .unwrap();

    let waiter = engine.begin(Isolation::ReadCommitted, false).unwrap();
    let release = engine.watch_write_blocker(&waiter, TEST_TABLET, &[KEY]).unwrap().unwrap();
    assert_eq!(release.holder(), owner.id());
    let checkpoint = engine.checkpoint().unwrap();
    assert!(!release.is_ready());
    drop(engine);
    assert!(release.is_ready());

    let recovered = replay_wal(wal, Some(checkpoint.bytes()), &[]).unwrap();
    assert_eq!(
        recovered.outcome(owner.id()).unwrap(),
        None
    );
    assert_eq!(
        read(&recovered, &recovered.snapshot(None).unwrap()),
        Some(b"committed".to_vec())
    );
    let owner = recovered.begin(Isolation::ReadCommitted, false).unwrap();
    assert!(owner.id() > waiter.id());
    let statement = recovered.begin_statement(&owner).unwrap();
    recovered
        .lock_statement_batch(&owner, &statement, TEST_TABLET, &[KEY, b"physical"])
        .unwrap();
    recovered.end_statement(&owner, &statement, false).unwrap();
    recovered.commit(&owner).unwrap();
}

#[test]
fn change_stream_retries_and_restarts_with_an_open_transaction() {
    use crate::{ChangeCheckpoint, ChangePoll, ChangeStream, RowData};

    let fixture = Fixture::new();
    let wal = fixture.create_wal();
    let engine = replay_wal(wal.clone(), None, &[]).unwrap();
    // Both open writers must have WAL records for the change reader to observe.
    engine.set_memory_budget(0);
    let budget = std::num::NonZeroUsize::new(128).unwrap();
    let mut stream = ChangeStream::open(wal.clone(), ChangeCheckpoint::default()).unwrap();

    let quick = engine.begin(Isolation::ReadCommitted, false).unwrap();
    fixture_write(&engine, &quick, TEST_TABLET, &[put(b"quick", b"value")]).unwrap();
    let spanning = engine.begin(Isolation::ReadCommitted, false).unwrap();
    fixture_write(&engine, &spanning, TEST_TABLET, &[put(b"keep", b"value")]).unwrap();
    let savepoint = engine.savepoint(&spanning).unwrap();
    fixture_write(&engine, &spanning, TEST_TABLET, &[put(b"discard", b"value")]).unwrap();
    engine.rollback_to(&spanning, &savepoint).unwrap();
    fixture_write(
        &engine,
        &spanning,
        TabletId(2),
        &[Mutation::delete_row(b"key", Some(b"stored key"), b"stored key")],
    )
        .unwrap();
    assert_eq!(stream.poll(u64::MAX, budget), Ok(ChangePoll::CaughtUp));
    assert_eq!(stream.pending_row_transactions(|tablet| tablet == TEST_TABLET), 2);
    assert_eq!(stream.pending_row_transactions(|tablet| tablet == TabletId(2)), 1);
    assert_eq!(stream.pending_row_transactions(|tablet| tablet == TabletId(3)), 0);
    let durable = stream.checkpoint().unwrap();

    let aborted = engine.begin(Isolation::ReadCommitted, false).unwrap();
    fixture_write(&engine, &aborted, TEST_TABLET, &[put(b"abort", b"value")]).unwrap();
    engine.abort(&aborted).unwrap();
    wal.append(b"non-transaction record", 0).unwrap();

    fixture_write(&engine, &quick, TEST_TABLET, &[put(b"quick suffix", b"value")]).unwrap();
    let version = engine.commit(&quick).unwrap();
    assert_eq!(stream.poll(version - 1, budget), Ok(ChangePoll::CaughtUp));
    let ChangePoll::Ready(delivery) = stream.poll(version, budget).unwrap() else {
        panic!("missing acknowledged transaction");
    };
    assert_eq!(stream.pending_row_transactions(|tablet| tablet == TEST_TABLET), 1);
    assert_eq!(
        (delivery.transaction, delivery.version),
        (quick.id(), version)
    );
    let lease = stream.dispatch_commit(delivery).unwrap();
    let rows: Vec<_> = lease.net_changes().unwrap().collect();
    assert_eq!(rows[0].1.key, b"quick");
    assert_eq!(rows[1].1.key, b"quick suffix");
    assert_eq!(stream.poll(u64::MAX, budget), Ok(ChangePoll::Ready(delivery)));
    let mut restart = ChangeStream::open(wal.clone(), durable).unwrap();
    assert_eq!(restart.poll(u64::MAX, budget), Ok(ChangePoll::Ready(delivery)));
    assert_eq!(
        restart.dispatch_commit(delivery).unwrap().net_changes().unwrap().collect::<Vec<_>>(),
        rows
    );
    assert!(matches!(
        stream.checkpoint_after_batch(crate::ChangeCommit { version: version - 1, ..delivery }),
        Err(Error::InvalidHandle)
    ));
    let proposal = stream.checkpoint_after_batch(delivery).unwrap();
    let checkpoint = proposal.position();
    assert!(checkpoint.replay_lsn < delivery.lsn);
    assert!(checkpoint.delivered_through_lsn > delivery.lsn);

    // The destination committed this checkpoint and then exited before acknowledging.
    drop((stream, restart, proposal, lease));
    let spanning_version = engine.commit(&spanning).unwrap();
    let mut stream = ChangeStream::open(wal.clone(), checkpoint).unwrap();
    assert_eq!(stream.poll(version, budget), Ok(ChangePoll::CaughtUp));
    let ChangePoll::Ready(delivery) = stream.poll(u64::MAX, budget).unwrap() else {
        panic!("missing spanning transaction");
    };
    assert_eq!(
        (delivery.transaction, delivery.version),
        (spanning.id(), spanning_version)
    );
    let lease = stream.dispatch_commit(delivery).unwrap();
    let rows: Vec<_> = lease.net_changes().unwrap().collect();
    assert_eq!(rows.len(), 2);
    assert_eq!(rows[0].0, TEST_TABLET);
    assert_eq!(rows[0].1.key, b"keep");
    assert_eq!(rows[1].0, TabletId(2));
    assert_eq!(rows[1].1.data, RowData::Delete(Some(b"stored key".to_vec())));
    let proposal = stream.checkpoint_after_batch(delivery).unwrap();
    stream.acknowledge_batch(&proposal).unwrap();
    assert_eq!(stream.poll(u64::MAX, budget), Ok(ChangePoll::CaughtUp));
    assert_eq!(
        stream.checkpoint().unwrap().replay_lsn,
        wal.progress().unwrap().end_lsn
    );
}

#[test]
fn change_stream_pins_redo_until_commit_is_applied_and_acknowledged() {
    use crate::{log::Event, ChangeCheckpoint, ChangePoll, ChangeStream};

    let fixture = Fixture::new();
    let wal = fixture.create_wal();
    let budget = std::num::NonZeroUsize::new(128).unwrap();
    let mut stream = ChangeStream::open(wal.clone(), ChangeCheckpoint::default()).unwrap();
    let reserve = log::encode(wal::MAX_LOG_BODY_SIZE, TxId(0), 0, Event::ReserveIds(10)).unwrap();
    wal.append(&reserve, 0).unwrap();
    let id = TxId(1);
    let redo = log::encode(wal::MAX_LOG_BODY_SIZE,
        id,
        1,
        Event::Redo {
            tablet: TEST_TABLET,
            first: 1,
            rows: &[put(KEY, b"value")],
        },
    )
    .unwrap();
    wal.append(&redo, 0).unwrap();

    let filler = vec![0; 2 * 1024 * 1024];
    while wal.progress().unwrap().end_lsn < wal::BLOCK_SIZE {
        wal.append(&filler, 0).unwrap();
    }
    assert_eq!(
        stream.poll(u64::MAX, std::num::NonZeroUsize::MIN),
        Ok(ChangePoll::Yielded)
    );
    assert_eq!(stream.poll(u64::MAX, budget), Ok(ChangePoll::CaughtUp));
    let commit = log::encode(wal::MAX_LOG_BODY_SIZE, id, 2, Event::Decision(Decision::Commit)).unwrap();
    let receipt = wal.submit_for_apply(&commit, 0).unwrap().wait().unwrap();
    assert_eq!(stream.poll(u64::MAX, budget), Ok(ChangePoll::CaughtUp));
    receipt.mark_applied().unwrap();
    let ChangePoll::Ready(delivery) = stream.poll(u64::MAX, budget).unwrap() else {
        panic!("missing applied commit");
    };
    assert_eq!(delivery.transaction, id);
    assert_eq!(wal.set_base_lsn(wal::BLOCK_SIZE).unwrap().base_lsn, 0);
    let before_ack = ChangeCheckpoint::default();
    let mut retry = ChangeStream::open(wal.clone(), before_ack).unwrap();
    assert_eq!(
        retry.poll(u64::MAX, budget),
        Ok(ChangePoll::Ready(delivery))
    );
    drop(retry);
    let lease = stream.dispatch_commit(delivery).unwrap();
    assert_eq!(lease.commit(), delivery);
    assert!(lease.first_lsn() < wal::BLOCK_SIZE);
    let proposal = stream.checkpoint_after_batch(delivery).unwrap();
    let consumed = proposal.position();
    assert!(consumed.replay_lsn >= wal::BLOCK_SIZE);
    assert_eq!(wal.set_base_lsn(wal::BLOCK_SIZE).unwrap().base_lsn, 0);
    stream.acknowledge_batch(&proposal).unwrap();
    assert_eq!(stream.checkpoint().unwrap(), consumed);
    drop(stream);
    assert_eq!(wal.set_base_lsn(wal::BLOCK_SIZE).unwrap().base_lsn, 0);
    std::thread::spawn(move || {
        for _ in 0..2 {
            let mut rows = lease.net_changes().unwrap();
            let (tablet, row) = rows.next().unwrap();
            assert_eq!(tablet, TEST_TABLET);
            assert_eq!(row.key, KEY);
            assert!(rows.next().is_none());
        }
    })
    .join()
    .unwrap();
    let mut skipped = ChangeStream::open(wal.clone(), before_ack).unwrap();
    let event = delivery;
    assert_eq!(skipped.poll(u64::MAX, budget), Ok(ChangePoll::Ready(event)));
    skipped.skip(event).unwrap();
    assert_eq!(skipped.checkpoint().unwrap(), consumed);
    assert_eq!(wal.set_base_lsn(wal::BLOCK_SIZE).unwrap().base_lsn, 0);
    skipped.confirm_checkpoint(consumed).unwrap();
    assert_eq!(
        wal.set_base_lsn(wal::BLOCK_SIZE).unwrap().base_lsn,
        wal::BLOCK_SIZE
    );
    drop(wal);
    let wal = Stream::open(&fixture.0).unwrap();
    assert!(matches!(
        ChangeStream::open(wal.clone(), ChangeCheckpoint::default()),
        Err(Error::Wal(wal::Error::OutLower))
    ));
    let mut resumed = ChangeStream::open(wal, consumed).unwrap();
    assert_eq!(resumed.checkpoint(), Ok(consumed));
    assert_eq!(resumed.poll(u64::MAX, budget), Ok(ChangePoll::CaughtUp));
}

#[test]
fn change_stream_retains_durable_checkpoint_until_idle_progress_is_confirmed() {
    use crate::{ChangeCheckpoint, ChangePoll, ChangeStream};

    let fixture = Fixture::new();
    let wal = fixture.create_wal();
    let mut stream = ChangeStream::open(wal.clone(), ChangeCheckpoint::default()).unwrap();
    let budget = std::num::NonZeroUsize::new(128).unwrap();
    let filler = vec![0; 2 * 1024 * 1024];
    while wal.progress().unwrap().end_lsn < wal::BLOCK_SIZE {
        wal.append(&filler, 0).unwrap();
    }
    assert_eq!(stream.poll(u64::MAX, budget), Ok(ChangePoll::CaughtUp));
    let superseded = stream.checkpoint().unwrap();
    assert!(superseded.replay_lsn >= wal::BLOCK_SIZE);
    wal.append(b"non-transaction record", 0).unwrap();
    assert_eq!(stream.poll(u64::MAX, budget), Ok(ChangePoll::CaughtUp));
    assert_eq!(stream.confirm_checkpoint(superseded), Err(Error::InvalidCheckpoint));
    assert_eq!(wal.set_base_lsn(wal::BLOCK_SIZE).unwrap().base_lsn, 0);

    let checkpoint = stream.checkpoint().unwrap();
    stream.confirm_checkpoint(checkpoint).unwrap();
    assert_eq!(wal.set_base_lsn(wal::BLOCK_SIZE).unwrap().base_lsn, wal::BLOCK_SIZE);
    drop(stream);
    let mut resumed = ChangeStream::open(wal, checkpoint).unwrap();
    assert_eq!(resumed.poll(u64::MAX, budget), Ok(ChangePoll::CaughtUp));
}

#[test]
fn reads_only_committed_catalog_boundaries_from_validated_records() {
    use crate::StorageEffect;
    use std::num::NonZeroU64;

    let id = TxId(7);
    let redo = log::encode(wal::MAX_LOG_BODY_SIZE,
        id,
        1,
        log::Event::Redo { tablet: TEST_TABLET, first: 1, rows: &[put(KEY, b"value")] },
    )
    .unwrap();
    assert_eq!(log::committed_schema_version(wal::MAX_LOG_BODY_SIZE, &redo), Ok(None));
    let plain_commit = log::encode(wal::MAX_LOG_BODY_SIZE, id, 2, log::Event::Decision(Decision::Commit)).unwrap();
    assert_eq!(log::committed_schema_version(wal::MAX_LOG_BODY_SIZE, &plain_commit), Ok(None));

    let mut effects = log::EffectBatch::default();
    for version in [321, 123] {
        effects
            .push(wal::MAX_LOG_BODY_SIZE, StorageEffect { kind: crate::EffectKind::DdlSignal, payload: &u64::to_be_bytes(version) })
            .unwrap();
    }
    let mut commit = log::encode(wal::MAX_LOG_BODY_SIZE, id, 2, log::Event::CommitEffects(&effects)).unwrap();
    assert_eq!(log::committed_schema_version(wal::MAX_LOG_BODY_SIZE, &commit), Ok(Some((id, NonZeroU64::new(321).unwrap()))));
    commit.pop();
    assert_eq!(log::committed_schema_version(wal::MAX_LOG_BODY_SIZE, &commit), Err(Error::InvalidLog));
}

#[test]
fn catalog_subscription_ignores_non_transaction_records_and_reopens_past_recycled_redo() {
    use crate::{ChangeCheckpoint, ChangePoll, ChangeStream, StorageEffect};
    use std::num::{NonZeroU64, NonZeroUsize};

    let fixture = Fixture::new();
    let wal = fixture.create_wal();
    let budget = NonZeroUsize::new(128).unwrap();
    let id = TxId(3);
    let redo = log::encode(wal::MAX_LOG_BODY_SIZE,
        id,
        1,
        log::Event::Redo { tablet: TEST_TABLET, first: 1, rows: &[put(KEY, b"old redo")] },
    ).unwrap();
    wal.append(&redo, 0).unwrap();
    let filler = vec![0; 2 * 1024 * 1024];
    while wal.progress().unwrap().end_lsn < wal::BLOCK_SIZE {
        wal.append(&filler, 0).unwrap();
    }
    assert_eq!(wal.set_base_lsn(wal::BLOCK_SIZE).unwrap().base_lsn, wal::BLOCK_SIZE);
    let legacy = [0u8, 1, 0, 1, 22];
    let first = wal.append(&legacy, 0).unwrap();
    let mut effects = log::EffectBatch::default();
    let version = NonZeroU64::new(321).unwrap();
    effects.push(wal::MAX_LOG_BODY_SIZE, StorageEffect { kind: crate::EffectKind::DdlSignal, payload: &version.get().to_be_bytes() }).unwrap();
    let catalog = log::encode(wal::MAX_LOG_BODY_SIZE, id, 2, log::Event::CommitEffects(&effects)).unwrap();
    let local = wal.submit_for_apply(&catalog, 0).unwrap().wait().unwrap();
    let last = wal.append(&legacy, 0).unwrap();

    let mut stream = ChangeStream::open_catalog(wal.clone(), wal::BLOCK_SIZE).unwrap();
    assert_eq!(stream.poll(u64::MAX, budget), Ok(ChangePoll::CaughtUp));
    let (restart_lsn, scn) = stream.scanned_position();
    assert_eq!(scn, first.scn);

    local.mark_applied().unwrap();
    drop(stream);
    let mut stream = ChangeStream::open_catalog(wal.clone(), restart_lsn).unwrap();
    let ChangePoll::Ready(commit) =
        stream.poll(last.scn, budget).unwrap()
    else {
        panic!("missing committed schema version");
    };
    assert_eq!(commit.transaction, id);
    assert_eq!(stream.schema_version(), Ok(version));
    assert!(matches!(stream.dispatch_commit(commit), Err(Error::InvalidHandle)));
    stream.acknowledge_catalog(commit).unwrap();
    assert_eq!(stream.poll(last.scn, budget), Ok(ChangePoll::CaughtUp));
    assert_eq!(stream.scanned_position().1, last.scn);

    let mut rows = ChangeStream::open(
        wal, ChangeCheckpoint { replay_lsn: restart_lsn, delivered_through_lsn: restart_lsn, catalog_version: 0 },
    ).unwrap();
    assert_eq!(rows.poll(last.scn, budget), Err(Error::InvalidLog));
}

#[test]
fn effect_commit_holds_back_visibility_and_later_commits_until_publication() {
    use crate::{
        ChangeCheckpoint, ChangePoll, ChangeStream, EffectKind, StorageEffect,
    };
    use std::{
        num::{NonZeroU64, NonZeroUsize},
        sync::{Arc, mpsc},
        time::Duration,
    };

    let fixture = Fixture::new();
    let wal = fixture.create_wal();
    let engine = Arc::new(replay_wal(wal.clone(), None, &[]).unwrap());
    let catalog = engine.begin(Isolation::ReadCommitted, false).unwrap();
    let later = engine.begin(Isolation::ReadCommitted, false).unwrap();
    fixture_write(&engine, &catalog, TEST_TABLET, &[put(KEY, b"schema")]).unwrap();
    fixture_write(&engine, &later, TEST_TABLET, &[put(b"later", b"row")]).unwrap();
    for payload in [&[][..], &b"tablet"[..], &[0; 8][..]] {
        assert_eq!(
            engine.stage_storage_effect(
                &catalog,
                StorageEffect { kind: EffectKind::CreateTablets, payload },
            ),
            Err(Error::InvalidBatch)
        );
    }
    assert_eq!(
        engine.stage_storage_effect(
            &catalog,
            StorageEffect { kind: EffectKind::DdlSignal, payload: &[1] },
        ),
        Err(Error::InvalidBatch)
    );
    let schema_version = NonZeroU64::new(1234).unwrap();
    let schema_change = schema_version.get().to_be_bytes();
    let effects: [StorageEffect<&[u8]>; 2] = [
        StorageEffect {
            kind: EffectKind::CreateTablets,
            payload: &TabletId(2).0.to_le_bytes(),
        },
        StorageEffect {
            kind: EffectKind::DdlSignal,
            payload: schema_change.as_slice(),
        },
    ];
    for effect in effects {
        engine.stage_storage_effect(&catalog, effect).unwrap();
    }
    assert_eq!(engine.commit(&catalog), Err(Error::EffectsPending));
    let crate::CommitProgress::Install(receipt) = engine.commit_with_storage(&catalog).unwrap() else {
        panic!("missing storage effect receipt");
    };
    assert!(matches!(
        engine.seed_change_stream(),
        Err(Error::Wal(wal::Error::ApplyPending))
    ));
    let version = receipt.version();
    assert_eq!(engine.outcome(catalog.id()), Ok(Some(Outcome::Active)));
    assert_eq!(engine.abort(&catalog), Err(Error::EffectsPending));
    assert_eq!(engine.commit(&catalog), Err(Error::EffectsPending));
    assert_eq!(
        fixture_write(&engine, &catalog, TEST_TABLET, &[put(b"new", b"write")]),
        Err(Error::EffectsPending)
    );
    assert!(matches!(
        engine.checkpoint(),
        Err(Error::Wal(wal::Error::ApplyPending))
    ));

    let mut stream = ChangeStream::open(wal, ChangeCheckpoint::default()).unwrap();
    let budget = NonZeroUsize::new(128).unwrap();
    assert_eq!(stream.poll(u64::MAX, budget), Ok(ChangePoll::CaughtUp));
    let (done, durable) = mpsc::sync_channel(1);
    *engine.before_publish.lock().unwrap() = Some(Arc::new(move |_| {
        done.send(()).unwrap();
    }));
    let later_id = later.id();
    let second = {
        let engine = Arc::clone(&engine);
        std::thread::spawn(move || engine.commit(&later))
    };
    durable.recv_timeout(Duration::from_secs(5)).unwrap();
    assert_eq!(engine.outcome(later_id), Ok(Some(Outcome::Active)));
    let before = engine.snapshot(None).unwrap();
    assert_eq!(
        engine
            .reader().read_batch(&before, TEST_TABLET, &[KEY, b"later"])
            .unwrap(),
        [None, None]
    );

    assert_eq!(receipt.publish(), Ok(version));
    assert_eq!(engine.commit(&catalog), Ok(version));
    let later_version = second.join().unwrap().unwrap();
    assert!(later_version > version);
    assert_eq!(
        engine
            .reader().read_batch(&before, TEST_TABLET, &[KEY, b"later"])
            .unwrap(),
        [None, None]
    );
    let now = engine.snapshot(None).unwrap();
    assert_eq!(
        engine
            .reader().read_batch(&now, TEST_TABLET, &[KEY, b"later"])
            .unwrap(),
        [Some(b"schema".to_vec()), Some(b"row".to_vec())]
    );
    let ChangePoll::Ready(commit) =
        stream.poll(u64::MAX, budget).unwrap()
    else {
        panic!("missing effect commit");
    };
    assert_eq!(commit.version, version);
    assert_eq!(stream.catalog_version(), Some(schema_version));
    let changes = stream.dispatch_commit(commit).unwrap();
    let proposal = stream.checkpoint_after_batch(commit).unwrap();
    assert_eq!(
        changes.net_changes().unwrap().next().unwrap().1.data,
        crate::RowData::Value(b"schema".to_vec())
    );
    stream.acknowledge_batch(&proposal).unwrap();
    let ChangePoll::Ready(later) = stream.poll(u64::MAX, budget).unwrap() else {
        panic!("missing later commit");
    };
    assert_eq!(later.version, later_version);
    assert_eq!(stream.catalog_version(), Some(schema_version));
}

#[test]
fn storage_effect_uses_the_same_source_versions_on_commit_and_replay() {
    use crate::{CommitProgress, EffectKind, ExternalEffectId, StorageEffect};
    use std::sync::Arc;

    let fixture = Fixture::new();
    let wal = fixture.create_wal();
    let engine = Arc::new(replay_wal(wal.clone(), None, &[]).unwrap());
    let first = engine.begin(Isolation::ReadCommitted, false).unwrap();
    fixture_write(&engine, &first, TEST_TABLET, &[put(KEY, b"source")]).unwrap();
    let source_version = engine.commit(&first).unwrap();
    let outside = engine.begin(Isolation::ReadCommitted, false).unwrap();
    fixture_write(&engine, &outside, TEST_TABLET, &[put(KEY, b"later")]).unwrap();
    let latest_row_version = engine.commit(&outside).unwrap();
    let wal_snapshot = latest_row_version + 1;
    engine.seal_freeze_boundary(wal_snapshot).unwrap();

    let ddl = engine.begin(Isolation::ReadCommitted, false).unwrap();
    let effects = [
        StorageEffect { kind: EffectKind::External(ExternalEffectId::new(42).unwrap()), payload: &[][..] },
        StorageEffect { kind: EffectKind::External(ExternalEffectId::new(43).unwrap()), payload: &[0xff][..] },
    ];
    for effect in effects {
        engine.stage_storage_effect(&ddl, effect).unwrap();
    }
    let CommitProgress::Install(receipt) = engine.commit_with_storage(&ddl).unwrap() else {
        panic!("missing effect receipt");
    };
    assert!(receipt.effects().iter().map(|e| (e.kind, e.payload.as_ref()))
        .eq(effects.iter().map(|e| (e.kind, e.payload))));
    let cutoff = receipt.version();
    let rows = receipt.committed_source_rows(TEST_TABLET, 0, source_version).unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].data.payload(), b"source");
    assert_eq!(rows[0].version, crate::FrozenRowVersion::Committed { version: source_version });
    let wal_rows = receipt.committed_source_rows(TEST_TABLET, 0, wal_snapshot).unwrap();
    assert_eq!(wal_rows.len(), 2);
    assert_eq!(wal_rows[0].version, crate::FrozenRowVersion::Committed { version: latest_row_version });
    assert_eq!(receipt.committed_source_rows(TEST_TABLET, 0, cutoff), Err(Error::InvalidVersion));
    drop(receipt);
    drop(engine);
    drop(wal);

    let wal = Stream::open(&fixture.0).unwrap();
    let mut recovery = Recovery::open(wal.clone(), None).unwrap();
    let progress = wal.progress().unwrap();
    let mut cursor = wal.cursor(progress.base_lsn, false);
    while cursor.next(progress.end_scn).unwrap() == Next::Entry {
        let result = recovery.apply_record(cursor.lsn(), cursor.scn(), cursor.payload());
        if cursor.scn() == cutoff {
            assert_eq!(result, Err(Error::EffectsPending));
            break;
        }
        result.unwrap();
    }
    let lsn = recovery.pending_effect_commit().unwrap().lsn;
    assert_eq!(recovery.committed_source_rows(lsn, TEST_TABLET, 0, source_version), Ok(rows));
    assert_eq!(recovery.committed_source_rows(lsn, TEST_TABLET, 0, wal_snapshot), Ok(wal_rows));
    recovery.apply_record_with_effects(lsn, cutoff, cursor.payload(), |receipt| {
        assert!(receipt.effects.iter().map(|e| (e.kind, e.payload.as_slice()))
            .eq(effects.iter().map(|e| (e.kind, e.payload))));
        let rows: Vec<_> = receipt.stream_source_rows(TEST_TABLET, 0, source_version)?
            .collect::<crate::Result<_>>()?;
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].data.payload(), b"source");
        Ok::<_, Error>(())
    }).unwrap();
    assert_eq!(
        recovery.committed_source_rows(lsn, TEST_TABLET, 0, source_version),
        Err(Error::InvalidHandle)
    );
}

#[test]
fn retiring_wakes_commits_queued_behind_physical_installation() {
    use std::{sync::{Arc, mpsc}, thread, time::Duration};

    let fixture = Fixture::new();
    let wal = fixture.create_wal();
    let engine = Arc::new(replay_wal(wal.clone(), None, &[]).unwrap());
    let ddl = engine.begin(Isolation::ReadCommitted, false).unwrap();
    engine.stage_tablet_removal(&ddl, &[TEST_TABLET]).unwrap();
    let crate::CommitProgress::Install(receipt) = engine.commit_with_storage(&ddl).unwrap() else {
        panic!("expected tablet installation");
    };

    let writer = engine.begin(Isolation::ReadCommitted, false).unwrap();
    fixture_write(&engine, &writer, TabletId(2), &[put(KEY, b"queued")]).unwrap();
    let id = writer.id();
    let (durable, appended) = mpsc::sync_channel(1);
    *engine.before_publish.lock().unwrap() = Some(Arc::new(move |_| durable.send(()).unwrap()));
    let (completed, result) = mpsc::sync_channel(1);
    let owner = engine.clone();
    let worker = thread::spawn(move || completed.send(owner.commit(&writer)).unwrap());
    let timeout = Duration::from_secs(10);
    appended.recv_timeout(timeout).unwrap();
    assert!(matches!(result.recv_timeout(Duration::from_millis(20)), Err(mpsc::RecvTimeoutError::Timeout)));
    engine.retire();
    let returned = result.recv_timeout(timeout);
    drop(receipt);
    worker.join().unwrap();
    assert_eq!(returned.unwrap(), Err(Error::CommitUnknown));
    drop(engine);

    let mut recovery = Recovery::open(wal.clone(), None).unwrap();
    let mut cursor = wal.cursor(0, false);
    while cursor.next(u64::MAX - 1).unwrap() == Next::Entry {
        match recovery.apply_record(cursor.lsn(), cursor.scn(), cursor.payload()) {
            Err(Error::EffectsPending) => recovery.acknowledge_effect_commit(cursor.lsn()).unwrap(),
            result => result.unwrap(),
        }
    }
    assert!(matches!(recovery.outcome(id), Ok(Some(Outcome::Committed { .. }))));
}

#[test]
fn replay_restores_unpublished_effects_before_catalog_is_visible() {
    use crate::{EffectKind, StorageEffect};
    use std::sync::Arc;

    let fixture = Fixture::new();
    let wal = fixture.create_wal();
    let engine = Arc::new(replay_wal(wal.clone(), None, &[]).unwrap());
    let catalog = engine.begin(Isolation::ReadCommitted, false).unwrap();
    fixture_write(&engine, &catalog, TEST_TABLET, &[put(KEY, b"catalog")]).unwrap();
    let effects: [StorageEffect<&[u8]>; 2] = [
        StorageEffect {
            kind: EffectKind::CreateTablets,
            payload: &TabletId(2).0.to_le_bytes(),
        },
        StorageEffect {
            kind: EffectKind::CreateTablets,
            payload: &TabletId(3).0.to_le_bytes(),
        },
    ];
    for effect in effects {
        engine.stage_storage_effect(&catalog, effect).unwrap();
    }
    let crate::CommitProgress::Install(receipt) = engine.commit_with_storage(&catalog).unwrap() else {
        panic!("missing storage effect receipt");
    };
    let version = receipt.version();
    drop(receipt);
    assert!(matches!(engine.snapshot(None), Err(Error::Fenced)));
    drop(engine);
    drop(wal);

    let wal = Stream::open(&fixture.0).unwrap();
    assert!(matches!(
        replay_wal(wal.clone(), None, &[]),
        Err(Error::EffectsPending)
    ));
    let mut replay = Recovery::open(wal.clone(), None).unwrap();
    let position = wal.progress().unwrap();
    let mut cursor = wal.cursor(position.base_lsn, false);
    while cursor.next(position.end_scn).unwrap() == Next::Entry {
        let result = replay.apply_record(cursor.lsn(), cursor.scn(), cursor.payload());
        if cursor.scn() == version {
            assert_eq!(result, Err(Error::EffectsPending));
            break;
        }
        result.unwrap();
    }

    let pending = replay.pending_effect_commit().unwrap();
    let lsn = pending.lsn;
    assert_eq!(pending.transaction, catalog.id());
    assert_eq!(pending.version, version);
    assert_eq!(
        pending
            .effects
            .iter()
            .map(|effect| (effect.kind, effect.payload.as_slice()))
            .collect::<Vec<_>>(),
        effects.map(|effect| (effect.kind, effect.payload))
    );
    assert_eq!(replay.outcome(catalog.id()), Ok(Some(Outcome::Active)));
    assert_eq!(replay.seal(position.end_lsn), Err(Error::EffectsPending));
    assert!(matches!(
        replay.admit_read(version),
        Err(Error::EffectsPending)
    ));
    let before = replay.admit_read(version - 1).unwrap();
    assert_eq!(
        before.reader().read_batch(&before, TEST_TABLET, &[KEY]),
        Ok(vec![None])
    );
    assert_eq!(
        replay.acknowledge_effect_commit(lsn + 1),
        Err(Error::InvalidHandle)
    );
    assert_eq!(
        replay.apply_record(lsn, version, cursor.payload()),
        Err(Error::EffectsPending)
    );
    replay.acknowledge_effect_commit(lsn).unwrap();
    replay.seal(position.end_lsn).unwrap();
    let engine = replay.promote().unwrap();
    let snapshot = engine.snapshot(None).unwrap();
    assert_eq!(read(&engine, &snapshot), Some(b"catalog".to_vec()));
    assert_eq!(
        engine.outcome(catalog.id()),
        Ok(Some(Outcome::Committed { version }))
    );
    let checkpoint = engine.checkpoint().unwrap();
    drop(engine);

    let engine = replay_wal(wal, Some(checkpoint.bytes()), &[]).unwrap();
    assert_eq!(
        read(&engine, &engine.snapshot(None).unwrap()),
        Some(b"catalog".to_vec())
    );
}

#[test]
fn tablet_write_exclusion_is_atomic_and_preserves_catalog_only_changes() {
    let fixture = Fixture::new();
    let wal = fixture.create_wal();
    let engine = replay_wal(wal.clone(), None, &[]).unwrap();
    let second = TabletId(TEST_TABLET.0 + 1);
    let ddl = engine.begin(Isolation::ReadCommitted, false).unwrap();
    let writer = engine.begin(Isolation::ReadCommitted, false).unwrap();

    fixture_write(&engine, &writer, second, &[put(KEY, b"other")]).unwrap();
    assert_eq!(
        engine.reserve_tablet_writes(&ddl, &[TEST_TABLET, second]),
        Err(Error::Conflict)
    );
    fixture_write(&engine, &writer, TEST_TABLET, &[put(KEY, b"original")]).unwrap();
    engine.commit(&writer).unwrap();
    engine.reserve_tablet_writes(&ddl, &[TEST_TABLET, second]).unwrap();

    let rival = engine.begin(Isolation::ReadCommitted, false).unwrap();
    let statement = engine.begin_statement(&rival).unwrap();
    assert_eq!(
        engine.lock_statement_batch(&rival, &statement, second, &[KEY]),
        Err(Error::Conflict)
    );
    let watch = engine.watch_write_blocker(&rival, second, &[KEY]).unwrap().unwrap();
    let point = engine.savepoint(&ddl).unwrap();
    engine.stage_tablet_removal(&ddl, &[second]).unwrap();
    engine.rollback_to(&ddl, &point).unwrap();
    assert_eq!(
        fixture_write(&engine, &rival, second, &[put(KEY, b"blocked")]),
        Err(Error::Conflict)
    );
    let view = engine.snapshot(None).unwrap();
    assert_eq!(read(&engine, &view), Some(b"original".to_vec()));
    engine.commit(&ddl).unwrap();
    assert!(watch.is_ready());

    fixture_write(&engine, &rival, second, &[put(KEY, b"retained")]).unwrap();
    engine.end_statement(&rival, &statement, false).unwrap();
    engine.commit(&rival).unwrap();
    let aborting = engine.begin(Isolation::ReadCommitted, false).unwrap();
    engine.reserve_tablet_writes(&aborting, &[second]).unwrap();
    engine.abort(&aborting).unwrap();

    drop(engine);
    let recovered = replay_wal(wal, None, &[]).unwrap();
    let view = recovered.snapshot(None).unwrap();
    assert_eq!(
        recovered.reader().read_batch(&view, second, &[KEY]).unwrap(),
        vec![Some(b"retained".to_vec())]
    );
}

#[test]
fn tablet_removal_reservations_follow_rollback_boundaries() {
    let fixture = Fixture::new();
    let engine = replay_wal(fixture.create_wal(), None, &[]).unwrap();
    let retained = TabletId(TEST_TABLET.0 + 1);
    let removed = TabletId(TEST_TABLET.0 + 2);
    let ddl = engine.begin(Isolation::ReadCommitted, false).unwrap();
    let writer = engine.begin(Isolation::ReadCommitted, false).unwrap();

    engine.stage_tablet_removal(&ddl, &[retained]).unwrap();
    engine.savepoint_named(&ddl, b"before").unwrap();
    engine.stage_tablet_removal(&ddl, &[retained, removed]).unwrap();
    assert_eq!(
        fixture_write(&engine, &writer, removed, &[put(KEY, b"row")]),
        Err(Error::Conflict)
    );

    engine.rollback_to_named(&ddl, b"before").unwrap();
    fixture_write(&engine, &writer, removed, &[put(KEY, b"row")]).unwrap();
    assert_eq!(
        fixture_write(&engine, &writer, retained, &[put(KEY, b"row")]),
        Err(Error::Conflict)
    );

    let statement = engine.begin_statement(&ddl).unwrap();
    engine.stage_tablet_removal(&ddl, &[TEST_TABLET]).unwrap();
    engine.end_statement(&ddl, &statement, true).unwrap();
    fixture_write(&engine, &writer, TEST_TABLET, &[put(KEY, b"row")]).unwrap();

    engine.abort(&ddl).unwrap();
    fixture_write(&engine, &writer, retained, &[put(KEY, b"row")]).unwrap();
    engine.commit(&writer).unwrap();
}

#[test]
fn checkpoint_reclaims_retired_tablet_rows_only_after_snapshot_release() {
    use std::sync::Arc;

    let fixture = Fixture::new();
    let engine = Arc::new(replay_wal(fixture.create_wal(), None, &[]).unwrap());
    let keys: Vec<_> = (0_u32..4_097).map(u32::to_be_bytes).collect();
    let writer = engine.begin(Isolation::ReadCommitted, false).unwrap();
    let rows: Vec<_> = keys.iter().map(|key| put(key, b"old")).collect();
    fixture_write(&engine, &writer, TEST_TABLET, &rows).unwrap();
    engine.commit(&writer).unwrap();
    let writer_id = writer.id();
    drop(writer);
    let old = engine.snapshot(None).unwrap();
    let frozen_before = engine.freeze_tablet(TEST_TABLET, 0).unwrap();
    let ddl = engine.begin(Isolation::ReadCommitted, false).unwrap();
    engine.stage_tablet_removal(&ddl, &[TEST_TABLET]).unwrap();
    let crate::CommitProgress::Install(receipt) = engine.commit_with_storage(&ddl).unwrap() else {
        panic!("missing retirement receipt");
    };
    receipt.publish().unwrap();

    assert_eq!(frozen_before.rows.as_slice().len(), keys.len());
    assert!(
        engine
            .freeze_tablet(TEST_TABLET, 0)
            .unwrap()
            .rows.as_slice()
            .is_empty()
    );
    let image = engine.checkpoint().unwrap();
    assert!(engine.outcome(writer_id).unwrap().is_some());
    assert_eq!(
        engine
            .reader().read_batch(&old, TEST_TABLET, &[&keys[0], &keys[4096]])
            .unwrap(),
        [Some(b"old".to_vec()), Some(b"old".to_vec())]
    );
    engine.checkpoint().unwrap();
    drop(old);

    // Reclaim at most 4096 row versions per checkpoint. Their outcome is eligible
    // on the next sweep after the final version has been released.
    engine.checkpoint().unwrap();
    assert!(engine.outcome(writer_id).unwrap().is_some());
    engine.checkpoint().unwrap();
    engine.checkpoint().unwrap();
    assert_eq!(engine.outcome(writer_id), Ok(None));
    drop(engine);

    let restored =
        replay_wal(Stream::open(&fixture.0).unwrap(), Some(image.bytes()), &[])
            .unwrap();
    // The selected image retained all 4097 versions while the old snapshot was
    // live. Recovery applies the same 4096-version budget and outcome sweep.
    restored.checkpoint().unwrap();
    assert!(restored.outcome(writer_id).unwrap().is_some());
    restored.checkpoint().unwrap();
    restored.checkpoint().unwrap();
    assert_eq!(restored.outcome(writer_id), Ok(None));
    let writer = restored.begin(Isolation::ReadCommitted, false).unwrap();
    assert_eq!(
        fixture_write(&restored, &writer, TEST_TABLET, &[put(KEY, b"stale")]),
        Err(Error::StaleWrite)
    );
}

#[test]
fn single_statement_retry_releases_its_snapshot_but_keeps_its_identity_and_wait() {
    let fixture = Fixture::new();
    let engine = replay_wal(fixture.create_wal(), None, &[]).unwrap();
    let seed = engine.begin(Isolation::ReadCommitted, false).unwrap();
    fixture_write(&engine, &seed, TEST_TABLET, &[put(KEY, b"original")]).unwrap();
    engine.commit(&seed).unwrap();

    let tx = engine.begin(Isolation::RepeatableRead, false).unwrap();
    let tx_id = tx.id();
    let first = engine.begin_statement(&tx).unwrap();
    let first_view = engine.statement_snapshot(&first).unwrap();
    let holder = engine.begin(Isolation::ReadCommitted, false).unwrap();
    fixture_write(&engine, &holder, TEST_TABLET, &[put(b"blocked", b"new")]).unwrap();
    engine.write_statement_batch(&tx, &first, TEST_TABLET, &[put(KEY, b"attempt")]).unwrap();
    assert_eq!(
        engine.write_statement_batch(&tx, &first, TEST_TABLET, &[put(b"blocked", b"attempt")]),
        Err(Error::Conflict)
    );
    let watch = engine.watch_write_blocker(&tx, TEST_TABLET, &[b"blocked"]).unwrap().unwrap();
    assert_eq!(engine.refresh_retry_snapshot(&tx), Err(Error::InvalidStatement));
    engine.end_statement(&tx, &first, true).unwrap();
    engine.refresh_retry_snapshot(&tx).unwrap();
    assert!(!watch.is_ready());
    assert!(engine.reader().read_batch(&first_view, TEST_TABLET, &[KEY]).is_err());

    engine.commit(&holder).unwrap();
    assert!(watch.is_ready());
    let retry = engine.begin_statement(&tx).unwrap();
    assert_eq!(tx.id(), tx_id);
    let retry_view = engine.statement_snapshot(&retry).unwrap();
    assert_eq!(
        engine.reader().read_batch(&retry_view, TEST_TABLET, &[KEY, b"blocked"]).unwrap(),
        [Some(b"original".to_vec()), Some(b"new".to_vec())]
    );
    engine.write_statement_batch(&tx, &retry, TEST_TABLET, &[put(KEY, b"kept")]).unwrap();
    engine.end_statement(&tx, &retry, false).unwrap();
    assert_eq!(engine.refresh_retry_snapshot(&tx), Err(Error::InvalidStatement));
    engine.commit(&tx).unwrap();
}

#[test]
fn seeded_change_stream_detects_recycled_active_redo_and_retries_after_decision() {
    let fixture = Fixture::new();
    let wal = fixture.create_wal();
    let engine = replay_wal(wal.clone(), None, &[]).unwrap();
    // The open writer must have durable redo in the block selected for recycling.
    engine.set_memory_budget(0);
    let writer = engine.begin(Isolation::ReadCommitted, false).unwrap();
    fixture_write(&engine, &writer, TEST_TABLET, &[put(KEY, b"pending")]).unwrap();

    let filler = vec![0; 2 * 1024 * 1024];
    while wal.progress().unwrap().end_lsn < wal::BLOCK_SIZE {
        wal.append(&filler, 0).unwrap();
    }
    let (stream, checkpoint, _) = engine.seed_change_stream().unwrap();
    assert!(checkpoint.replay_lsn < wal::BLOCK_SIZE);
    assert_eq!(wal.set_base_lsn(wal::BLOCK_SIZE).unwrap().base_lsn, 0);
    drop(stream);
    assert_eq!(wal.set_base_lsn(wal::BLOCK_SIZE).unwrap().base_lsn, wal::BLOCK_SIZE);
    assert!(matches!(engine.seed_change_stream(), Err(Error::Wal(wal::Error::OutLower))));

    engine.commit(&writer).unwrap();
    let (_, checkpoint, _) = engine.seed_change_stream().unwrap();
    assert!(checkpoint.replay_lsn >= wal::BLOCK_SIZE);
    assert_eq!(checkpoint.replay_lsn, checkpoint.delivered_through_lsn);
}

#[test]
fn write_schema_changes_are_atomic_with_commit_and_survive_recovery() {
    use crate::{CommitProgress, WriteTarget};
    use std::{num::NonZeroU64, sync::Arc};

    let fixture = Fixture::new();
    let wal = fixture.create_wal();
    let engine = Arc::new(replay_wal(wal.clone(), None, &[]).unwrap());
    let old = WriteTarget { tablet: TEST_TABLET, schema_version: NonZeroU64::new(10) };
    let version = NonZeroU64::new(20).unwrap();
    let current = WriteTarget { schema_version: Some(version), ..old };
    let row = [put(KEY, b"row")];
    let other = TabletId(TEST_TABLET.0 + 1);
    let ddl = engine.begin(Isolation::ReadCommitted, false).unwrap();
    let writer = engine.begin(Isolation::ReadCommitted, false).unwrap();

    let statement = engine.begin_statement(&ddl).unwrap();
    engine.stage_write_schema(&ddl, &[TEST_TABLET], version).unwrap();
    assert_eq!(fixture_write(&engine, &writer, old, &row), Err(Error::Conflict));
    engine.end_statement(&ddl, &statement, true).unwrap();
    fixture_write(&engine, &writer, old, &row).unwrap();
    assert_eq!(engine.stage_write_schema(&ddl, &[other, TEST_TABLET], version), Err(Error::Conflict));
    fixture_write(&engine, &writer, other, &row).unwrap();
    engine.abort(&writer).unwrap();

    engine.stage_write_schema(&ddl, &[TEST_TABLET], version).unwrap();
    let writer = engine.begin(Isolation::ReadCommitted, false).unwrap();
    let statement = engine.begin_statement(&writer).unwrap();
    assert_eq!(
        engine.lock_statement_batch(&writer, &statement, old, &[KEY]),
        Err(Error::Conflict)
    );
    let CommitProgress::Install(receipt) = engine.commit_with_storage(&ddl).unwrap() else {
        panic!("missing write schema commit");
    };
    assert_eq!(engine.write_statement_batch(&writer, &statement, old, &row), Err(Error::Conflict));
    receipt.publish().unwrap();
    assert_eq!(
        engine.lock_statement_batch(&writer, &statement, old, &[KEY]),
        Err(Error::StaleSchema)
    );
    assert_eq!(fixture_write(&engine, &writer, TEST_TABLET, &row), Err(Error::StaleSchema));
    assert_eq!(
        engine.insert_statement_batch(&writer, &statement, old, &row, empty_base(&[BaseRow::Absent])),
        Err(Error::StaleSchema)
    );
    engine.write_statement_batch(&writer, &statement, current, &row).unwrap();
    engine.abort(&writer).unwrap();

    let newer = NonZeroU64::new(30).unwrap();
    let cancelled = engine.begin(Isolation::ReadCommitted, false).unwrap();
    engine.stage_write_schema(&cancelled, &[TEST_TABLET], newer).unwrap();
    engine.abort(&cancelled).unwrap();
    let image = engine.checkpoint().unwrap();
    drop(engine);

    let progress = wal.progress().unwrap();
    let mut replay = Recovery::open(wal.clone(), None).unwrap();
    let mut cursor = wal.cursor(progress.base_lsn, false);
    while cursor.next(progress.end_scn).unwrap() == Next::Entry {
        match replay.apply_record(cursor.lsn(), cursor.scn(), cursor.payload()) {
            Err(Error::EffectsPending) => replay.acknowledge_effect_commit(cursor.lsn()).unwrap(),
            result => result.unwrap(),
        }
    }
    replay.seal(progress.end_lsn).unwrap();
    for engine in [
        replay.promote().unwrap(),
        replay_wal(wal, Some(image.bytes()), &[]).unwrap(),
    ] {
        let writer = engine.begin(Isolation::ReadCommitted, false).unwrap();
        assert_eq!(fixture_write(&engine, &writer, old, &row), Err(Error::StaleSchema));
        fixture_write(&engine, &writer, current, &row).unwrap();
        fixture_write(&engine, &writer, other, &row).unwrap();
        engine.abort(&writer).unwrap();
    }
}

#[test]
fn durable_snapshot_holds_survive_replay_checkpoint_and_tablet_retirement() {
    use crate::{CommitProgress, SnapshotId};
    use std::{num::NonZeroU64, sync::Arc};

    let fixture = Fixture::new();
    let wal = fixture.create_wal();
    let engine = Arc::new(replay_wal(wal.clone(), None, &[]).unwrap());
    let id = SnapshotId(NonZeroU64::new(1).unwrap());
    let other_id = SnapshotId(NonZeroU64::new(2).unwrap());
    let begin = |engine: &Engine| engine.begin(Isolation::ReadCommitted, false).unwrap();
    let commit = |engine: &Arc<Engine>, tx: &crate::Transaction| {
        let CommitProgress::Published(version) = engine.commit_with_storage(tx).unwrap() else {
            panic!("snapshot retention alone requires no physical installer");
        };
        version
    };

    let tx = begin(&engine);
    engine.stage_hold_snapshot(&tx, other_id, crate::SnapshotPoint::Commit).unwrap();
    engine.abort(&tx).unwrap();
    assert!(engine.open_held_snapshot(other_id).unwrap().is_none());

    let tx = begin(&engine);
    fixture_write(&engine, &tx, TEST_TABLET, &[put(KEY, b"before")]).unwrap();
    engine.commit(&tx).unwrap();
    let tx = begin(&engine);
    engine.stage_hold_snapshot(&tx, id, crate::SnapshotPoint::Commit).unwrap();
    fixture_write(&engine, &tx, TEST_TABLET, &[put(KEY, b"held")]).unwrap();
    assert!(engine.open_held_snapshot(id).unwrap().is_none());
    let version = commit(&engine, &tx);

    let tx = begin(&engine);
    engine.stage_hold_snapshot(&tx, id, crate::SnapshotPoint::Commit).unwrap();
    let stmt = engine.begin_statement(&tx).unwrap();
    engine.stage_release_snapshot(&tx, id).unwrap();
    engine.end_statement(&tx, &stmt, true).unwrap();
    fixture_write(&engine, &tx, TEST_TABLET, &[put(KEY, b"after")]).unwrap();
    commit(&engine, &tx);
    assert_eq!(engine.reader().oldest_readable_version(), Ok(version));

    let snapshot = engine.open_held_snapshot(id).unwrap().unwrap();
    assert_eq!(snapshot.version(), version);
    assert_eq!(read(&engine, &snapshot), Some(b"held".to_vec()));
    drop(snapshot);
    drop(engine);

    let engine = Arc::new(replay_wal(wal.clone(), None, &[]).unwrap());
    let snapshot = engine.open_held_snapshot(id).unwrap().unwrap();
    assert_eq!(snapshot.version(), version);
    assert_eq!(read(&engine, &snapshot), Some(b"held".to_vec()));
    assert_eq!(read(&engine, &engine.snapshot(None).unwrap()), Some(b"after".to_vec()));
    drop(snapshot);

    let tx = begin(&engine);
    engine.stage_tablet_removal(&tx, &[TEST_TABLET]).unwrap();
    let CommitProgress::Install(retirement) = engine.commit_with_storage(&tx).unwrap() else {
        panic!("missing retirement receipt");
    };
    retirement.publish().unwrap();
    assert!(engine.freeze_tablet(TEST_TABLET, 0).unwrap().rows.as_slice().is_empty());
    let image = engine.checkpoint().unwrap();
    drop(engine);

    let engine = Arc::new(replay_wal(wal.clone(), Some(image.bytes()), &[]).unwrap());
    let snapshot = engine.open_held_snapshot(id).unwrap().unwrap();
    assert_eq!(snapshot.version(), version);
    assert_eq!(read(&engine, &snapshot), Some(b"held".to_vec()));
    assert_eq!(read(&engine, &engine.snapshot(None).unwrap()), None);

    let tx = begin(&engine);
    engine.stage_release_snapshot(&tx, id).unwrap();
    commit(&engine, &tx);
    assert!(engine.open_held_snapshot(id).unwrap().is_none());
    assert_eq!(engine.reader().oldest_readable_version(), Ok(version));
    assert_eq!(read(&engine, &snapshot), Some(b"held".to_vec()));
    drop(snapshot);
    assert!(engine.reader().oldest_readable_version().unwrap() > version);

    drop(engine);
    let engine = replay_wal(wal, Some(image.bytes()), &[]).unwrap();
    assert!(engine.open_held_snapshot(id).unwrap().is_none());
    assert_eq!(read(&engine, &engine.snapshot(None).unwrap()), None);
}

#[test]
fn historical_snapshot_hold_survives_checkpoint_before_its_commit() {
    use crate::{CommitProgress, SnapshotId};
    use std::{num::NonZeroU64, sync::Arc};

    let fixture = Fixture::new();
    let wal = fixture.create_wal();
    let engine = Arc::new(replay_wal(wal.clone(), None, &[]).unwrap());
    let begin = || engine.begin(Isolation::ReadCommitted, false).unwrap();
    let tx = begin();
    fixture_write(&engine, &tx, TEST_TABLET, &[put(KEY, b"before retirement")]).unwrap();
    let version = engine.commit(&tx).unwrap();
    let snapshot = engine.snapshot(None).unwrap();

    let tx = begin();
    engine.stage_tablet_removal(&tx, &[TEST_TABLET]).unwrap();
    let CommitProgress::Install(retirement) = engine.commit_with_storage(&tx).unwrap() else {
        panic!("missing retirement receipt");
    };
    retirement.publish().unwrap();
    let image_before_staging = engine.checkpoint().unwrap();

    let hold = SnapshotId(NonZeroU64::new(1).unwrap());
    let task = begin();
    engine.stage_hold_snapshot(&task, hold, crate::SnapshotPoint::At(version)).unwrap();
    drop(snapshot);
    let image_before_commit = engine.checkpoint().unwrap();
    assert!(engine.open_held_snapshot(hold).unwrap().is_none());
    assert!(!engine.can_release_tablet(TEST_TABLET).unwrap());

    let CommitProgress::Published(commit) = engine.commit_with_storage(&task).unwrap() else {
        panic!("snapshot hold requires no storage installation");
    };
    assert!(commit > version);
    let image_after_commit = engine.checkpoint().unwrap();
    drop(engine);

    for image in [
        None,
        Some(image_before_staging.bytes()),
        Some(image_before_commit.bytes()),
        Some(image_after_commit.bytes()),
    ] {
        let mut recovery = Recovery::open(wal.clone(), image).unwrap();
        let progress = wal.progress().unwrap();
        let mut cursor = wal.cursor(recovery.checkpoint_lsn(), false);
        while cursor.next(progress.end_scn).unwrap() == Next::Entry {
            recovery
                .apply_record_with_effects(cursor.lsn(), cursor.scn(), cursor.payload(), |_| Ok::<_, Error>(()))
                .unwrap();
        }
        recovery.seal(progress.end_lsn).unwrap();
        let recovered = recovery.promote().unwrap();
        let old = recovered.open_held_snapshot(hold).unwrap().unwrap();
        assert_eq!(old.version(), version);
        assert_eq!(read(&recovered, &old), Some(b"before retirement".to_vec()));
        assert_eq!(read(&recovered, &recovered.snapshot(None).unwrap()), None);
        assert!(!recovered.can_release_tablet(TEST_TABLET).unwrap());
    }

    let recovered = Arc::new(replay_wal(wal, Some(image_after_commit.bytes()), &[]).unwrap());
    let old = recovered.open_held_snapshot(hold).unwrap().unwrap();
    let release = recovered.begin(Isolation::ReadCommitted, false).unwrap();
    recovered.stage_release_snapshot(&release, hold).unwrap();
    assert!(matches!(recovered.commit_with_storage(&release), Ok(CommitProgress::Published(_))));
    assert!(recovered.open_held_snapshot(hold).unwrap().is_none());
    assert!(!recovered.can_release_tablet(TEST_TABLET).unwrap());
    drop(old);
    assert!(recovered.can_release_tablet(TEST_TABLET).unwrap());
}

#[test]
fn historical_snapshot_hold_releases_its_pin_on_rollback() {
    use crate::{CommitProgress, SnapshotId, SnapshotPoint};
    use std::{num::NonZeroU64, sync::Arc};

    let fixture = Fixture::new();
    let wal = fixture.create_wal();
    let engine = Arc::new(replay_wal(wal.clone(), None, &[]).unwrap());
    let id = SnapshotId(NonZeroU64::new(1).unwrap());
    let begin = || engine.begin(Isolation::ReadCommitted, false).unwrap();
    let tx = begin();
    fixture_write(&engine, &tx, TEST_TABLET, &[put(KEY, b"before")]).unwrap();
    engine.commit(&tx).unwrap();
    let snapshot = engine.snapshot(None).unwrap();
    let tx = begin();
    fixture_write(&engine, &tx, TEST_TABLET, &[put(KEY, b"after")]).unwrap();
    let latest = engine.commit(&tx).unwrap();

    let task = begin();
    assert_eq!(
        engine.stage_hold_snapshot(&task, id, SnapshotPoint::At(u64::MAX)),
        Err(Error::SnapshotNotYetReadable)
    );
    let statement = engine.begin_statement(&task).unwrap();
    engine.stage_hold_snapshot(&task, id, SnapshotPoint::At(snapshot.version())).unwrap();
    let retry = begin();
    engine.stage_hold_snapshot(&retry, id, SnapshotPoint::At(snapshot.version())).unwrap();
    let old = snapshot.version();
    drop(snapshot);

    engine.end_statement(&task, &statement, true).unwrap();
    assert_eq!(engine.reader().oldest_readable_version(), Ok(old));
    engine.abort(&retry).unwrap();
    assert_eq!(engine.reader().oldest_readable_version(), Ok(latest));
    assert_eq!(
        engine.stage_hold_snapshot(&task, id, SnapshotPoint::At(old)),
        Err(Error::SnapshotExpired)
    );
    assert!(matches!(engine.commit_with_storage(&task), Ok(CommitProgress::Published(_))));
    assert!(engine.open_held_snapshot(id).unwrap().is_none());
    drop(engine);

    let recovered = replay_wal(wal, None, &[]).unwrap();
    assert!(recovered.open_held_snapshot(id).unwrap().is_none());
    assert_eq!(read(&recovered, &recovered.snapshot(None).unwrap()), Some(b"after".to_vec()));
}

#[test]
fn durable_snapshot_waits_for_installation_when_it_shares_a_commit() {
    use crate::{CommitProgress, EffectKind, SnapshotId, StorageEffect};
    use std::{num::NonZeroU64, sync::Arc};

    let fixture = Fixture::new();
    let wal = fixture.create_wal();
    let engine = Arc::new(replay_wal(wal.clone(), None, &[]).unwrap());
    let id = SnapshotId(NonZeroU64::new(1).unwrap());
    let tx = engine.begin(Isolation::ReadCommitted, false).unwrap();
    engine.stage_hold_snapshot(&tx, id, crate::SnapshotPoint::Commit).unwrap();
    let root = TEST_TABLET.0.to_le_bytes();
    engine
        .stage_storage_effect(&tx, StorageEffect { kind: EffectKind::CreateTablets, payload: &root })
        .unwrap();
    fixture_write(&engine, &tx, TEST_TABLET, &[put(KEY, b"created")]).unwrap();
    let CommitProgress::Install(receipt) = engine.commit_with_storage(&tx).unwrap() else {
        panic!("missing physical installation");
    };
    let version = receipt.version();
    assert!(engine.open_held_snapshot(id).unwrap().is_none());
    drop(receipt);
    drop(engine);

    let mut replay = Recovery::open(wal.clone(), None).unwrap();
    let progress = wal.progress().unwrap();
    let mut cursor = wal.cursor(progress.base_lsn, false);
    while cursor.next(progress.end_scn).unwrap() == Next::Entry {
        let result = replay.apply_record(cursor.lsn(), cursor.scn(), cursor.payload());
        if cursor.scn() == version {
            assert_eq!(result, Err(Error::EffectsPending));
            let pending = replay.pending_effect_commit().unwrap();
            assert_eq!(pending.effects[1].kind, EffectKind::CreateTablets);
            assert_eq!(pending.effects[1].payload, root);
            break;
        }
        result.unwrap();
    }
    assert_eq!(replay.seal(progress.end_lsn), Err(Error::EffectsPending));
    replay.acknowledge_effect_commit(cursor.lsn()).unwrap();
    replay.seal(progress.end_lsn).unwrap();
    let engine = replay.promote().unwrap();
    let snapshot = engine.open_held_snapshot(id).unwrap().unwrap();
    assert_eq!(snapshot.version(), version);
    assert_eq!(read(&engine, &snapshot), Some(b"created".to_vec()));
}

#[test]
fn replay_skips_tablet_creation_already_covered_by_checkpoint() {
    use crate::CommitProgress;
    use std::sync::Arc;

    let fixture = Fixture::new();
    let wal = fixture.create_wal();
    let engine = Arc::new(replay_wal(wal.clone(), None, &[]).unwrap());
    let ddl = engine.begin(Isolation::ReadCommitted, false).unwrap();
    fixture_write(&engine, &ddl, TEST_TABLET, &[put(KEY, b"catalog")]).unwrap();
    engine.stage_tablet_creation(&ddl, &[TabletId(2)]).unwrap();
    let CommitProgress::Install(receipt) = engine.commit_with_storage(&ddl).unwrap() else {
        panic!("missing storage receipt");
    };
    let ddl_version = receipt.version();
    receipt.publish().unwrap();
    let checkpoint = engine.checkpoint().unwrap();
    let next = engine.begin(Isolation::ReadCommitted, false).unwrap();
    fixture_write(&engine, &next, TEST_TABLET, &[put(KEY, b"newer")]).unwrap();
    let next_version = engine.commit(&next).unwrap();
    drop(engine);

    let mut replay = Recovery::open(wal.clone(), Some(checkpoint.bytes())).unwrap();
    let progress = wal.progress().unwrap();
    let mut cursor = wal.cursor(progress.base_lsn, false);
    while cursor.next(progress.end_scn).unwrap() == Next::Entry {
        if cursor.scn() == ddl_version {
            assert!(cursor.lsn() < checkpoint.replay_lsn());
        }
        replay.apply_record(cursor.lsn(), cursor.scn(), cursor.payload()).unwrap();
    }
    replay.seal(progress.end_lsn).unwrap();
    let engine = replay.promote().unwrap();
    assert_eq!(engine.outcome(next.id()), Ok(Some(Outcome::Committed { version: next_version })));
    assert_eq!(read(&engine, &engine.snapshot(None).unwrap()), Some(b"newer".to_vec()));
}

#[test]
fn transaction_locks_can_use_their_sessions_durable_object_locks() {
    use crate::{CommitProgress, LockObject, ObjectLockAction, ObjectLockKind, ObjectLockMode, ObjectLockOwner};
    use std::{num::NonZeroU64, sync::Arc};

    let fixture = Fixture::new();
    let engine = Arc::new(replay_wal(fixture.create_wal(), None, &[]).unwrap());
    let object = LockObject { kind: ObjectLockKind::Table, id: NonZeroU64::new(8).unwrap() };
    let session = ObjectLockOwner { category: 2, id: 17 };
    let other_session = ObjectLockOwner { id: 18, ..session };
    let lock = crate::ObjectLock { object, owner: session, mode: ObjectLockMode::Exclusive };
    let acquire = engine.begin(Isolation::ReadCommitted, false).unwrap();
    let rename = engine.begin(Isolation::ReadCommitted, false).unwrap();
    let other = engine.begin(Isolation::ReadCommitted, false).unwrap();
    let targets = [(object, ObjectLockMode::Exclusive)];

    engine.wait_for_object_locks(&acquire, targets.to_vec(), session, false, Some(ObjectLockAction::Acquire), 0, std::time::Duration::ZERO).unwrap();
    assert_eq!(engine.wait_for_object_locks(&rename, targets.to_vec(), session, true, None, 0, std::time::Duration::ZERO), Err(Error::Conflict));
    assert!(matches!(engine.commit_with_storage(&acquire).unwrap(), CommitProgress::Published(_)));
    assert_eq!(engine.wait_for_object_locks(&rename, targets.to_vec(), session, false, None, 0, std::time::Duration::ZERO), Err(Error::Conflict));
    assert_eq!(engine.wait_for_object_locks(&other, targets.to_vec(), other_session, true, None, 0, std::time::Duration::ZERO), Err(Error::Conflict));
    engine.wait_for_object_locks(&rename, targets.to_vec(), session, true, None, 0, std::time::Duration::ZERO).unwrap();
    assert_eq!(engine.wait_for_object_locks(&other, targets.to_vec(), session, true, None, 0, std::time::Duration::ZERO), Err(Error::Conflict));
    engine.commit(&rename).unwrap();
    assert_eq!(engine.held_object_locks().unwrap()[0].lock, lock);
    engine.wait_for_object_locks(&other, targets.to_vec(), session, true, None, 0, std::time::Duration::ZERO).unwrap();
    engine.abort(&other).unwrap();
}

#[test]
fn object_locks_keep_their_claims_through_installation_and_restart() {
    use crate::{
        CommitProgress, EffectKind, LockObject, ObjectLockAction, ObjectLockKind,
        ObjectLockMode, ObjectLockOwner, StorageEffect,
    };
    use std::{num::NonZeroU64, sync::Arc};

    let fixture = Fixture::new();
    let wal = fixture.create_wal();
    let engine = Arc::new(replay_wal(wal.clone(), None, &[]).unwrap());
    let begin = |engine: &Engine| engine.begin(Isolation::ReadCommitted, false).unwrap();
    let source = LockObject {
        kind: ObjectLockKind::Tablet,
        id: NonZeroU64::new(TEST_TABLET.0).unwrap(),
    };
    let online = LockObject { kind: ObjectLockKind::OnlineDdlTablet, id: source.id };
    let owner = ObjectLockOwner { category: 2, id: 1 };
    let targets = [(source, ObjectLockMode::RowShare), (online, ObjectLockMode::Exclusive)];
    let other_owner = ObjectLockOwner { category: 0, id: 2 };
    let tx = begin(&engine);
    let other = begin(&engine);
    let point = engine.savepoint(&tx).unwrap();
    engine.wait_for_object_locks(&tx, targets[1..].to_vec(), owner, false, Some(ObjectLockAction::Acquire), 0, std::time::Duration::ZERO).unwrap();
    assert_eq!(
        engine.wait_for_object_locks(&other, [(online, ObjectLockMode::RowShare)].to_vec(), owner, false, None, 0, std::time::Duration::ZERO),
        Err(Error::Conflict)
    );
    engine.rollback_to(&tx, &point).unwrap();
    let other_point = engine.savepoint(&other).unwrap();
    engine.wait_for_object_locks(&other, [(online, ObjectLockMode::RowShare)].to_vec(), owner, false, None, 0, std::time::Duration::ZERO).unwrap();
    assert_eq!(
        engine.wait_for_object_locks(&tx, targets.to_vec(), owner, false, Some(ObjectLockAction::Acquire), 0, std::time::Duration::ZERO),
        Err(Error::Conflict)
    );
    engine.rollback_to(&other, &other_point).unwrap();
    engine.wait_for_object_locks(&tx, targets.to_vec(), owner, false, Some(ObjectLockAction::Acquire), 0, std::time::Duration::ZERO).unwrap();
    engine.stage_storage_effect(&tx, StorageEffect {
        kind: EffectKind::CreateTablets,
        payload: TabletId(2).0.to_le_bytes().as_slice(),
    }).unwrap();
    let CommitProgress::Install(receipt) = engine.commit_with_storage(&tx).unwrap() else {
        panic!("expected an installation receipt");
    };
    assert!(engine.held_object_locks().unwrap().is_empty());
    assert_eq!(
        engine.wait_for_object_locks(&other, targets[1..].to_vec(), other_owner, false, Some(ObjectLockAction::Acquire), 0, std::time::Duration::ZERO),
        Err(Error::Conflict)
    );
    fixture_write(&engine, &other, TEST_TABLET, &[put(KEY, b"source stays writable")]).unwrap();
    let version = receipt.publish().unwrap();
    engine.commit(&other).unwrap();
    let held = engine.held_object_locks().unwrap();
    assert_eq!(held.len(), 2);
    assert!(held.iter().all(|entry| entry.transaction == tx.id() && entry.version == version));
    let structural = begin(&engine);
    assert_eq!(engine.reserve_tablet_writes(&structural, &[TEST_TABLET]), Err(Error::Conflict));
    assert_eq!(engine.stage_tablet_removal(&structural, &[TEST_TABLET]), Err(Error::Conflict));
    engine.stage_write_schema(&structural, &[TEST_TABLET], NonZeroU64::new(2).unwrap()).unwrap();
    engine.abort(&structural).unwrap();

    let release = begin(&engine);
    engine.wait_for_object_locks(&release, targets[1..].to_vec(), owner, false, Some(ObjectLockAction::Release), 0, std::time::Duration::ZERO).unwrap();
    engine.abort(&release).unwrap();
    assert_eq!(engine.held_object_locks().unwrap(), held);
    let image = engine.checkpoint().unwrap().bytes().to_vec();
    drop(engine);
    drop(wal);

    let wal = Stream::open(&fixture.0).unwrap();
    let engine = Arc::new(replay_wal(wal.clone(), Some(&image), &[]).unwrap());
    assert_eq!(engine.held_object_locks().unwrap(), held);
    let release = begin(&engine);
    engine.wait_for_object_locks(&release, targets.to_vec(), owner, false, Some(ObjectLockAction::Release), 0, std::time::Duration::ZERO).unwrap();
    assert!(matches!(engine.commit_with_storage(&release).unwrap(), CommitProgress::Published(_)));
    drop(engine);
    drop(wal);

    let wal = Stream::open(&fixture.0).unwrap();
    let restored = replay_wal(wal, Some(&image), &[]).unwrap();
    assert!(restored.held_object_locks().unwrap().is_empty());
}

#[test]
fn historical_read_floor_survives_checkpoint_and_wal_replay() {
    let fixture = Fixture::new();
    let wal = fixture.create_wal();
    let mut recovery = Recovery::open(wal.clone(), None).unwrap();
    recovery.enable_history_retention();
    recovery.seal(wal.progress().unwrap().end_lsn).unwrap();
    let engine = recovery.promote().unwrap();

    let first = engine.begin(Isolation::ReadCommitted, false).unwrap();
    fixture_write(&engine, &first, TEST_TABLET, &[put(KEY, b"first")]).unwrap();
    let first_version = engine.commit(&first).unwrap();
    let second = engine.begin(Isolation::ReadCommitted, false).unwrap();
    fixture_write(&engine, &second, TEST_TABLET, &[put(KEY, b"second")]).unwrap();
    let second_version = engine.commit(&second).unwrap();

    engine.advance_history_floor(first_version).unwrap();
    let checkpoint = engine.checkpoint().unwrap();
    engine.retire();
    let recovered = replay_wal(wal.clone(), Some(checkpoint.bytes()), &[]).unwrap();
    let current = recovered.snapshot_at_applied_wal().unwrap();
    assert!(matches!(
        current.committed_at(current.version() + 1),
        Err(Error::SnapshotNotYetReadable)
    ));
    let old = current.committed_at(first_version).unwrap();
    assert_eq!(read(&recovered, &old), Some(b"first".to_vec()));
    assert_eq!(read(&recovered, &current), Some(b"second".to_vec()));

    recovered.advance_history_floor(second_version).unwrap();
    assert_eq!(read(&recovered, &old), Some(b"first".to_vec()));
    drop(old);
    assert!(matches!(current.committed_at(first_version), Err(Error::SnapshotExpired)));
    recovered.retire();

    let replayed = replay_wal(wal, Some(checkpoint.bytes()), &[]).unwrap();
    let current = replayed.snapshot_at_applied_wal().unwrap();
    assert!(matches!(current.committed_at(first_version), Err(Error::SnapshotExpired)));
    assert_eq!(read(&replayed, &current), Some(b"second".to_vec()));
}

#[test]
fn ended_statement_and_aborted_transaction_cannot_pin_physical_tables() {
    let fixture = Fixture::new();
    let engine = replay_wal(fixture.create_wal(), None, &[]).unwrap();
    let transaction = engine.begin(Isolation::RepeatableRead, false).unwrap();
    let first = engine.begin_statement(&transaction).unwrap();
    let old = engine.statement_snapshot(&first).unwrap();
    assert!(old.pin_physical(TEST_TABLET, None).is_ok());
    engine.end_statement(&transaction, &first, false).unwrap();
    assert_eq!(old.can_read_physical_only(TEST_TABLET, None), Err(Error::InvalidStatement));
    assert!(matches!(old.pin_physical(TEST_TABLET, None), Err(Error::InvalidStatement)));

    let second = engine.begin_statement(&transaction).unwrap();
    let current = engine.statement_snapshot(&second).unwrap();
    engine.abort(&transaction).unwrap();
    assert_eq!(current.can_read_physical_only(TEST_TABLET, None), Err(Error::InvalidSnapshot));
    assert!(matches!(current.pin_physical(TEST_TABLET, None), Err(Error::InvalidSnapshot)));
}

#[test]
fn native_recovery_records_keep_unchanged_transactions_across_deltas_and_retries() {
    use crate::{CheckpointRecords, CommitProgress, SnapshotId};
    use std::collections::BTreeMap;

    let fixture = Fixture::new();
    let wal = fixture.create_wal();
    let engine = Arc::new(replay_wal(wal.clone(), None, &[]).unwrap());
    let hold = |number| {
        let tx = engine.begin(Isolation::ReadCommitted, false).unwrap();
        let id = SnapshotId(NonZeroU64::new(number).unwrap());
        engine.stage_hold_snapshot(&tx, id, crate::SnapshotPoint::Commit).unwrap();
        let CommitProgress::Published(version) = engine.commit_with_storage(&tx).unwrap() else { panic!() };
        (tx, id, version)
    };
    let (tx1, id1, first_version) = hold(1);
    let base = engine.checkpoint_records(None).unwrap();
    assert!(!base.is_transaction_delta());
    let mut stored: BTreeMap<_, _> = base.entries().map(|(key, value)| (key.to_vec(), value.to_vec())).collect();
    assert_eq!(stored.keys().filter(|key| CheckpointRecords::is_transaction_key(key)).count(), 1);

    // A durable change between capture and publication belongs to the next cut.
    let (tx2, id2, second_version) = hold(2);
    engine.acknowledge_checkpoint_records(&base).unwrap();
    let failed = engine.checkpoint_records(None).unwrap();
    assert!(failed.is_transaction_delta());
    let tx_updates = |r: &CheckpointRecords| r.entries().filter(|(k, _)| CheckpointRecords::is_transaction_key(k))
        .map(|(key, value)| (key.to_vec(), value.to_vec())).collect::<Vec<_>>();
    let changes = tx_updates(&failed);
    assert_eq!(changes.len(), 1);
    assert!(!stored.contains_key(&changes[0].0));
    drop(failed);

    let retry = engine.checkpoint_records(None).unwrap();
    assert_eq!(tx_updates(&retry), changes);
    stored.extend(retry.entries().map(|(key, value)| (key.to_vec(), value.to_vec())));
    let image = CheckpointRecords::restore_image(retry.head(), stored.clone()).unwrap();
    let restored = replay_wal(wal, Some(&image), &[]).unwrap();
    assert_eq!(restored.open_held_snapshot(id1).unwrap().unwrap().version(), first_version);
    assert_eq!(restored.open_held_snapshot(id2).unwrap().unwrap().version(), second_version);
    let mut corrupt = stored.clone();
    let value = corrupt.get_mut(&changes[0].0).unwrap();
    *value.last_mut().unwrap() ^= 1;
    assert_eq!(CheckpointRecords::restore_image(retry.head(), corrupt), Err(Error::InvalidCheckpoint));
    engine.acknowledge_checkpoint_records(&retry).unwrap();
    assert!(tx_updates(&engine.checkpoint_records(None).unwrap()).is_empty());

    drop(tx1);
    assert!(engine.has_reclaimable_checkpoint_outcomes());
    let collected = engine.checkpoint_records(None).unwrap();
    assert_eq!(collected.removed_transaction_keys().count(), 1);
    assert!(tx_updates(&collected).is_empty());
    // Failure after the in-memory sweep still schedules the durable deletion.
    drop(collected);
    assert!(engine.has_reclaimable_checkpoint_outcomes());
    let retry = engine.checkpoint_records(None).unwrap();
    assert_eq!(retry.removed_transaction_keys().count(), 1);
    for key in retry.removed_transaction_keys() { assert!(stored.remove(key).is_some()); }
    assert!(CheckpointRecords::restore_image(retry.head(), stored).is_ok());
    engine.acknowledge_checkpoint_records(&retry).unwrap();
    assert!(!engine.has_reclaimable_checkpoint_outcomes());
    drop(tx2);
}

#[test]
fn native_recovery_records_require_durable_tablet_coverage_for_rows() {
    let fixture = Fixture::new();
    let wal = fixture.create_wal();
    let engine = replay_wal(wal.clone(), None, &[]).unwrap();
    let writer = engine.begin(Isolation::ReadCommitted, false).unwrap();
    fixture_write(&engine, &writer, TEST_TABLET, &[put(KEY, b"durable")]).unwrap();
    engine.commit(&writer).unwrap();
    assert!(matches!(engine.checkpoint_records(None), Err(Error::CheckpointRowsPending)));
    let portable = engine.checkpoint().unwrap();
    let restored = replay_wal(wal, Some(portable.bytes()), &[]).unwrap();
    assert_eq!(read(&restored, &restored.snapshot(None).unwrap()), Some(b"durable".to_vec()));
}
