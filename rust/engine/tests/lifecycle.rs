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
use kv::KVStore;
use std::{
    fs,
    num::{NonZeroU64, NonZeroUsize},
    ops::Bound,
    path::Path,
    process::Command,
    sync::Arc,
    thread,
    time::{Duration, Instant},
};
use engine::{
    DirectoryDurability, SegmentSize, StorageDirectory, StorageEngine, StorageOptions,
    METADATA_TABLET,
};
use engine::TableLayout;
use tempfile::tempdir;
use transaction::{
    Isolation, Mutation, ScanRange, Snapshot, SnapshotId, SnapshotPoint, TabletId, Transaction,
};

fn open(root: &Path, create: bool) -> StorageEngine {
    try_open(root, create).unwrap()
}

fn try_open(root: &Path, create: bool) -> Result<StorageEngine, engine::Error> {
    let dir = StorageDirectory::open(root, create)?;
    let metadata = if dir.can_create_metadata() {
        KVStore::open(dir.metadata_path())
    } else {
        KVStore::open_existing(dir.metadata_path())
    }
    .map_err(engine::kv::Error::from)?;
    let options = StorageOptions {
        wal_segment_size: SegmentSize::Standard,
        table_layout: TableLayout::default().with_root(METADATA_TABLET, None),
        directory_durability: DirectoryDurability::Required,
    };
    StorageEngine::open_directory(
        dir,
        options,
        engine::kv::Store::new(metadata),
        &mut Default::default(),
    )
}

fn begin(db: &StorageEngine) -> Transaction {
    db.begin(Isolation::ReadCommitted, false)
        .unwrap()
}

fn create(db: &StorageEngine) -> TabletId {
    let tx = begin(db);
    let id = db.stage_create_tablet(&tx).unwrap().id();
    db.commit(&tx).unwrap();
    id
}

fn write(db: &StorageEngine, tx: &Transaction, id: TabletId, rows: &[Mutation<'_>]) {
    let engine = db.transaction_engine();
    let statement = engine.begin_statement(tx).unwrap();
    engine
        .write_statement_batch(tx, &statement, id, rows)
        .unwrap();
    engine.end_statement(tx, &statement, false).unwrap();
}

fn put(db: &StorageEngine, id: TabletId, value: &[u8]) -> u64 {
    let tx = begin(db);
    db.write(&tx, id, Mutation::put(b"k", value)).unwrap();
    db.commit(&tx).unwrap()
}

fn read(db: &StorageEngine, id: TabletId, snapshot: &Snapshot) -> Option<Vec<u8>> {
    db.read(id, snapshot, None)
        .unwrap()
        .get_many(&[b"k"])
        .unwrap()
        .pop()
        .unwrap()
        .map(|v| v.value.to_vec())
}

fn latest(db: &StorageEngine, id: TabletId) -> Option<Vec<u8>> {
    read(db, id, &db.transaction_engine().snapshot(None).unwrap())
}

fn flush(db: &StorageEngine, id: TabletId) {
    let engine = db.transaction_engine();
    db.tablets()
        .flush(engine, id)
        .unwrap()
        .expect("writes ready to flush")
        .evict(engine, NonZeroUsize::MAX)
        .unwrap();
}

// Use the same create-if-empty policy as startup. A strict reopen alone
// would not catch a damaged instance being mistaken for a new one.
fn reject_missing(root: &Path, relative: &str) {
    let path = root.join(relative);
    let saved = root.join("saved");
    fs::rename(&path, &saved).unwrap();
    let error = try_open(root, true).err().expect("opened damaged storage");
    if relative == "wal" {
        assert!(matches!(error, engine::Error::MissingWal), "{error:?}");
    } else {
        assert!(
            format!("{error:?}").contains("NotFound"),
            "{relative}: {error:?}"
        );
    }
    assert!(!path.try_exists().unwrap(), "recreated {relative}");
    fs::rename(saved, path).unwrap();
}

#[test]
fn startup_preserves_missing_storage_until_restored() {
    let dir = tempdir().unwrap();
    let root = dir.path();
    let db = open(root, true);
    let id = create(&db);
    put(&db, id, b"committed");
    drop(db);

    for component in ["wal", "tablet", "tablet/tablet/manifest"] {
        reject_missing(root, component);
    }
    assert_eq!(latest(&open(root, false), id).unwrap(), b"committed");
}

#[test]
fn large_rows_recover_after_wal_recycling_and_an_unfinished_write() {
    const ROOT: &str = "STORAGE_LARGE_ROW_TEST_DIR";
    // Leave room for row metadata while spanning a standard WAL segment.
    let payload = [0, 0xff].repeat(((16 << 20) - 512) / 2);
    if let Some(root) = std::env::var_os(ROOT) {
        let db = open(Path::new(&root), true);
        let id = create(&db);
        put(&db, id, &payload);
        let tx = begin(&db);
        db.write(&tx, id, Mutation::put(b"tail", b"B")).unwrap();
        db.commit(&tx).unwrap();
        assert!(db.checkpoint().unwrap() > 0, "main WAL did not recycle");

        // Force a fragmented redo into the WAL without publishing a commit.
        let tx = begin(&db);
        let pending = vec![0xab; 4 << 20];
        db.write(&tx, id, Mutation::insert(b"pending", &pending))
            .unwrap();
        let snapshot = db.snapshot(Some(&tx)).unwrap();
        let read = db.read(id, &snapshot, None).unwrap();
        let rows = read.get_many(&[b"pending"]).unwrap();
        assert!(rows[0].as_ref().unwrap().value.as_ref() == pending.as_slice());
        std::process::exit(42);
    }

    let dir = tempdir().unwrap();
    let output = Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "large_rows_recover_after_wal_recycling_and_an_unfinished_write",
        ])
        .env(ROOT, dir.path())
        .output()
        .unwrap();
    assert_eq!(
        output.status.code(),
        Some(42),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    reject_missing(dir.path(), "tablet/sstables");

    for after_reinsert in [false, true] {
        let db = open(dir.path(), false);
        let id = db
            .tablets()
            .pin_all()
            .unwrap()
            .into_iter()
            .map(|t| t.id())
            .find(|&id| id != METADATA_TABLET)
            .unwrap();
        let snapshot = db.snapshot(None).unwrap();
        let read = db.read(id, &snapshot, None).unwrap();
        let rows = read.get_many(&[b"k", b"tail", b"pending"]).unwrap();
        assert!(rows[0].as_ref().unwrap().value.as_ref() == payload.as_slice());
        assert_eq!(&*rows[1].as_ref().unwrap().value, b"B");
        if after_reinsert {
            assert_eq!(&*rows[2].as_ref().unwrap().value, b"new");
        } else {
            assert!(rows[2].is_none());
            let tx = begin(&db);
            db.write(&tx, id, Mutation::insert(b"pending", b"new"))
                .unwrap();
            db.commit(&tx).unwrap();
        }
    }
}

#[test]
fn instance_ownership_and_tablet_creation_follow_commit_and_rollback() {
    let dir = tempdir().unwrap();
    assert!(StorageDirectory::open(dir.path(), false).is_err());
    let db = open(dir.path(), true);
    assert!(StorageDirectory::open(dir.path(), true).is_err());
    let tx = begin(&db);
    let cancelled = db.stage_create_tablet(&tx).unwrap().id();
    db.transaction_engine().abort(&tx).unwrap();
    let live = create(&db);
    put(&db, live, b"kept");
    let tx = begin(&db);
    db.stage_retire_tablets(&tx, &[live]).unwrap();
    db.transaction_engine().abort(&tx).unwrap();
    drop(db);
    let db = open(dir.path(), false);
    assert!(matches!(
        db.tablets().pin(cancelled),
        Err(engine::TabletError::UnregisteredTablet(_))
    ));
    assert_eq!(latest(&db, live).unwrap(), b"kept");
}

#[test]
fn durable_snapshot_keeps_a_retired_tablet_readable_until_release() {
    let dir = tempdir().unwrap();
    let db = open(dir.path(), true);
    let id = create(&db);
    let version = put(&db, id, b"old");
    let old = db.transaction_engine().snapshot(None).unwrap();
    put(&db, id, b"new");
    let tag = SnapshotId(NonZeroU64::new(7).unwrap());
    let tx = begin(&db);
    db.transaction_engine()
        .stage_hold_snapshot(&tx, tag, SnapshotPoint::At(version))
        .unwrap();
    drop(old);
    db.checkpoint().unwrap();
    db.commit(&tx).unwrap();
    let tx = begin(&db);
    db.stage_retire_tablets(&tx, &[id]).unwrap();
    db.commit(&tx).unwrap();
    db.checkpoint().unwrap();
    drop(db);

    let db = open(dir.path(), false);
    let engine = db.transaction_engine();
    let held = engine.open_held_snapshot(tag).unwrap().unwrap();
    assert_eq!(read(&db, id, &held).unwrap(), b"old");
    assert_eq!(latest(&db, id), None);
    let tx = begin(&db);
    engine.stage_release_snapshot(&tx, tag).unwrap();
    db.commit(&tx).unwrap();
    assert!(engine.open_held_snapshot(tag).unwrap().is_none());
    assert_eq!(read(&db, id, &held).unwrap(), b"old");
    drop(held);
    let floor = engine.snapshot(None).unwrap().version();
    let deadline = Instant::now() + Duration::from_secs(10);
    while db.tablets().pin(id).is_ok() {
        assert!(
            Instant::now() < deadline,
            "retired tablet still held after release"
        );
        db.maintain(floor).unwrap();
    }
    db.checkpoint().unwrap();
    drop(db);
    let db = open(dir.path(), false);
    assert!(db
        .transaction_engine()
        .open_held_snapshot(tag)
        .unwrap()
        .is_none());
    assert!(matches!(
        db.tablets().pin(id),
        Err(engine::TabletError::UnregisteredTablet(_))
    ));
}

#[test]
fn a_late_merge_preserves_newer_writes_deletions_and_old_readers() {
    let dir = tempdir().unwrap();
    let db = open(dir.path(), true);
    let id = create(&db);
    let engine = db.transaction_engine();
    // Include a range of untouched keys among the updates and the deletion.
    let mut original = std::collections::BTreeMap::from([
        (b"a".to_vec(), b"remove".to_vec()),
        (b"k".to_vec(), b"original".to_vec()),
        (b"z".to_vec(), b"end".to_vec()),
    ]);
    for n in 0..1024 {
        let key = format!("item-{n:04}").into_bytes();
        original.insert(key.clone(), key.repeat(32));
    }
    let batch: Vec<_> = original
        .iter()
        .map(|(key, value)| Mutation::put(key, value))
        .collect();
    let tx = begin(&db);
    write(&db, &tx, id, &batch);
    db.commit(&tx).unwrap();
    db.checkpoint().unwrap();
    let old = engine.snapshot(None).unwrap();
    put(&db, id, b"middle");
    flush(&db, id);
    let plan = db
        .tablets()
        .plan_history(engine.reader(), id, true)
        .unwrap()
        .unwrap();
    let tx = begin(&db);
    write(
        &db,
        &tx,
        id,
        &[
            Mutation::delete_row(b"a", Some(b"a"), b"remove"),
            Mutation::put(b"k", b"later"),
        ],
    );
    db.commit(&tx).unwrap();
    let mut current = original.clone();
    current.remove(b"a".as_slice());
    current.insert(b"k".to_vec(), b"later".to_vec());
    let check = |db: &StorageEngine,
                 view: &Snapshot,
                 expected: &std::collections::BTreeMap<Vec<u8>, Vec<u8>>| {
        let reader = db.tablets().pin_read(id, view).unwrap();
        for reverse in [false, true] {
            let range = ScanRange {
                lower: Bound::Unbounded,
                upper: Bound::Unbounded,
                reverse,
                limit: usize::MAX,
            };
            let mut rows = reader.scan(range).unwrap();
            let mut entries = expected.iter();
            while let Some((key, value)) = if reverse {
                entries.next_back()
            } else {
                entries.next()
            } {
                let (actual, row) = rows.next().expect("missing row").unwrap();
                assert_eq!(&actual, key);
                assert_eq!(row.value.as_ref(), value.as_slice());
            }
            assert!(rows.next().is_none());
        }
    };
    check(&db, &engine.snapshot(None).unwrap(), &current);
    flush(&db, id);
    db.tablets().execute_history(engine, plan).unwrap();
    check(&db, &engine.snapshot(None).unwrap(), &current);
    check(&db, &old, &original);
    drop(old);
    db.checkpoint().unwrap();
    drop(db);
    let db = open(dir.path(), false);
    check(
        &db,
        &db.transaction_engine().snapshot(None).unwrap(),
        &current,
    );
}

#[test]
fn partial_column_updates_keep_absent_null_and_empty_values_distinct() {
    fn columns(fields: &[(u32, Option<&[u8]>)]) -> Vec<u8> {
        let mut encoder = storage_row::Encoder::with_capacity(64);
        for &(id, value) in fields {
            encoder.push(id, value).unwrap();
        }
        encoder.finish()
    }
    let dir = tempdir().unwrap();
    let db = open(dir.path(), true);
    let id = create(&db);
    let initial = columns(&[(1, Some(b"same")), (2, Some(b"change")), (3, None)]);
    let delta = columns(&[(2, None), (3, Some(b""))]);
    let expected = columns(&[(1, Some(b"same")), (2, None), (3, Some(b""))]);
    put(&db, id, &initial);
    db.checkpoint().unwrap();
    let old = db.transaction_engine().snapshot(None).unwrap();
    let tx = begin(&db);
    write(
        &db,
        &tx,
        id,
        &[Mutation::patch_columns(b"k", &delta, &initial)],
    );
    db.commit(&tx).unwrap();
    let verify = |db: &StorageEngine| {
        assert_eq!(latest(db, id).unwrap(), expected);
        let view = db.transaction_engine().snapshot(None).unwrap();
        let projected = db.tablets().pin_columns(id, &view, &[1, 3]).unwrap();
        let rows = projected.get_many(&[b"k"]).unwrap();
        assert_eq!(
            rows[0].as_ref().unwrap().value.as_ref(),
            columns(&[(1, Some(b"same")), (3, Some(b""))])
        );
    };
    verify(&db);
    db.checkpoint().unwrap();
    db.tablets()
        .compact_history(db.transaction_engine().reader(), id)
        .unwrap();
    assert_eq!(read(&db, id, &old).unwrap(), initial);
    drop(old);
    drop(db);
    verify(&open(dir.path(), false));
}

#[test]
fn savepoint_and_final_decision_survive_independent_flushes_and_merges() {
    for commit in [false, true] {
        let dir = tempdir().unwrap();
        let db = open(dir.path(), true);
        let id = create(&db);
        let engine = db.transaction_engine();
        engine.set_memory_budget(0);
        let base = vec![7; 192 * 1024];
        put(&db, id, &base);
        db.checkpoint().unwrap();
        let old = engine.snapshot(None).unwrap();
        let tx = begin(&db);
        write(&db, &tx, id, &[Mutation::put(b"k", b"first")]);
        flush(&db, id);
        let save = engine.savepoint(&tx).unwrap();
        write(&db, &tx, id, &[Mutation::put(b"k", b"discard")]);
        flush(&db, id);
        engine.rollback_to(&tx, &save).unwrap();
        write(&db, &tx, id, &[Mutation::put(b"k", b"winner")]);
        flush(&db, id);
        db.checkpoint().unwrap();
        assert_eq!(latest(&db, id).unwrap(), base);
        if commit {
            db.commit(&tx).unwrap();
        } else {
            engine.abort(&tx).unwrap();
        }
        let expected = if commit { b"winner".as_slice() } else { &base };
        db.checkpoint().unwrap();
        let deadline = Instant::now() + Duration::from_secs(10);
        while let Some(plan) = db
            .tablets()
            .plan_history(engine.reader(), id, false)
            .unwrap()
        {
            assert!(Instant::now() < deadline, "merge made no progress");
            db.tablets().execute_history(engine, plan).unwrap();
            assert_eq!(latest(&db, id).unwrap(), expected);
            assert_eq!(read(&db, id, &old).unwrap(), base);
        }
        assert_eq!(latest(&db, id).unwrap(), expected);
        drop(old);
        db.tablets().compact_history(engine.reader(), id).unwrap();
        drop(db);
        let db = open(dir.path(), false);
        assert_eq!(latest(&db, id).unwrap(), expected);
        db.tablets().scrub().unwrap();
    }
}

#[test]
fn foreground_commits_and_snapshot_reads_progress_during_background_flush() {
    let dir = tempdir().unwrap();
    let db = Arc::new(open(dir.path(), true));
    let id = create(&db);
    put(&db, id, b"original");
    let old = db.transaction_engine().snapshot(None).unwrap();
    let worker = db
        .start_maintenance("test-maintenance", || (Duration::from_millis(10), 4))
        .unwrap();
    for n in 1..=4 {
        let version = put(&db, id, &[n; 1024]);
        let deadline = Instant::now() + Duration::from_secs(10);
        while !db
            .tablets()
            .pin(id)
            .unwrap()
            .coverage()
            .is_some_and(|p| p.through >= version)
        {
            assert!(
                Instant::now() < deadline,
                "background flush did not reach the commit"
            );
            thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(read(&db, id, &old).unwrap(), b"original");
        assert_eq!(latest(&db, id).unwrap(), [n; 1024]);
    }
    drop((worker, old, db));
    let db = open(dir.path(), false);
    assert_eq!(latest(&db, id).unwrap(), [4; 1024]);
}

// Bypass all destructors, including those of the independent metadata engine.
#[test]
fn cross_tablet_commit_is_atomic_across_crashes_and_repeated_recovery() {
    const ROOT: &str = "STORAGE_CRASH_TEST_DIR";
    const PHASE: &str = "STORAGE_CRASH_TEST_STAGE";
    if let Some(root) = std::env::var_os(ROOT) {
        let db = open(Path::new(&root), true);
        let left = create(&db);
        let right = create(&db);
        db.checkpoint().unwrap();
        let engine = db.transaction_engine();
        engine.set_memory_budget(0);
        let tx = begin(&db);
        for id in [left, right] {
            write(&db, &tx, id, &[Mutation::put(b"k", &[42; 4096])]);
        }
        flush(&db, left);
        let phase = std::env::var(PHASE).unwrap();
        if phase != "one-flushed" && phase != "commit-partial" {
            db.checkpoint().unwrap();
        }
        if phase.starts_with("commit") {
            db.commit(&tx).unwrap();
            if phase == "commit-checkpoint" {
                db.checkpoint().unwrap();
            }
        }
        std::process::exit(42);
    }
    for phase in [
        "one-flushed",
        "checkpoint-only",
        "commit-partial",
        "commit-after-checkpoint",
        "commit-checkpoint",
    ] {
        let dir = tempdir().unwrap();
        let output = Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "cross_tablet_commit_is_atomic_across_crashes_and_repeated_recovery",
            ])
            .env(ROOT, dir.path())
            .env(PHASE, phase)
            .output()
            .unwrap();
        assert_eq!(
            output.status.code(),
            Some(42),
            "{phase}: {} {}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        for _ in 0..2 {
            let db = open(dir.path(), false);
            let mut seen = 0;
            for tablet in db.tablets().pin_all().unwrap() {
                if tablet.id() == METADATA_TABLET {
                    continue;
                }
                let expected = phase.starts_with("commit").then(|| vec![42; 4096]);
                assert_eq!(latest(&db, tablet.id()), expected, "{phase}");
                seen += 1;
            }
            assert_eq!(seen, 2);
            db.checkpoint().unwrap();
        }
    }
}

#[test]
fn layout_visibility_follows_the_ddl_decision_across_checkpoint_and_replay() {
    use storage_row::{Column, Layout, PhysicalType};
    let dir = tempfile::tempdir().unwrap();
    let engine = open(dir.path(), true);
    let key = Column {
        id: 16,
        physical_type: PhysicalType::I64,
        byte_constraint: storage_row::ByteConstraint::None,
        nullable: false,
        added: 0,
        dropped: None,
        missing: None,
    };
    let first = Layout::new(0, vec![key.clone()]).unwrap();
    let next = Layout::new(
        1,
        vec![
            key,
            Column {
                id: 17,
                physical_type: PhysicalType::Bytes,
                byte_constraint: storage_row::ByteConstraint::None,
                nullable: false,
                added: 1,
                dropped: None,
                missing: Some(b"original".to_vec()),
            },
        ],
    )
    .unwrap();
    let tablet = {
        let create = begin(&engine);
        let tablet = engine.stage_create_tablet(&create).unwrap().id();
        engine.stage_layout(&create, tablet, Some(&first)).unwrap();
        engine.commit(&create).unwrap();
        engine.checkpoint().unwrap();
        let old = engine.transaction_engine().snapshot(None).unwrap();
        for commit in [false, true] {
            let tx = begin(&engine);
            engine
                .stage_tablet_write_revision(&tx, tablet, std::num::NonZeroU64::new(2).unwrap())
                .unwrap();
            engine.stage_layout(&tx, tablet, Some(&next)).unwrap();
            let live = || {
                engine
                    .physical_layout(tablet, &engine.transaction_engine().snapshot(None).unwrap())
                    .unwrap()
                    .unwrap()
            };
            assert_eq!(live(), first);
            if commit {
                engine.commit(&tx).unwrap();
                assert_eq!(live(), next);
            } else {
                engine.transaction_engine().abort(&tx).unwrap();
                assert_eq!(live(), first);
            }
        }
        assert_eq!(
            engine.physical_layout(tablet, &old).unwrap().unwrap(),
            first
        );
        tablet
    };
    drop(engine);
    let engine = open(dir.path(), false);
    let stale = begin(&engine);
    let txns = engine.transaction_engine();
    let stmt = txns.begin_statement(&stale).unwrap();
    let old_target = transaction::WriteTarget {
        tablet,
        schema_version: NonZeroU64::new(1),
    };
    assert_eq!(
        txns.write_statement_batch(
            &stale,
            &stmt,
            old_target,
            &[Mutation::put(b"k", b"obsolete")]
        ),
        Err(transaction::Error::Outcome(TxFailure::StaleSchema))
    );
    txns.end_statement(&stale, &stmt, true).unwrap();
    txns.abort(&stale).unwrap();
    let before_drop = engine.transaction_engine().snapshot(None).unwrap();
    assert_eq!(
        engine
            .physical_layout(tablet, &before_drop)
            .unwrap()
            .unwrap(),
        next
    );
    let tx = begin(&engine);
    engine.stage_retire_tablets(&tx, &[tablet]).unwrap();
    engine.stage_layout(&tx, tablet, None).unwrap();
    engine.commit(&tx).unwrap();
    engine.checkpoint().unwrap();
    assert_eq!(
        engine
            .physical_layout(tablet, &before_drop)
            .unwrap()
            .unwrap(),
        next
    );
    assert_eq!(
        engine
            .physical_layout(tablet, &engine.transaction_engine().snapshot(None).unwrap())
            .unwrap(),
        None
    );
}
