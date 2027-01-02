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
    sync::{
        atomic::{AtomicUsize, Ordering},
        Arc,
    },
    thread,
    time::{Duration, Instant},
};
use engine::{
    test_support, DatabaseStore, Isolation, Mutation, ScanRange, Snapshot, StorageDirectory, TabletId,
    Transaction, METADATA_TABLET,
};
use tempfile::tempdir;

fn open(root: &Path, create: bool) -> DatabaseStore {
    try_open(root, create).unwrap()
}

fn try_open(root: &Path, create: bool) -> Result<DatabaseStore, engine::Error> {
    let dir = StorageDirectory::open(root, create)?;
    let metadata = if dir.can_create_metadata() {
        KVStore::open(root.join("kv"))
    } else {
        KVStore::open_existing(root.join("kv"))
    }
    .map_err(kv_api::Error::from)?;
    DatabaseStore::open_rows(dir, kv_api::Store::new(metadata))
}

fn begin(db: &DatabaseStore) -> Transaction {
    db.begin(Isolation::ReadCommitted, false)
        .unwrap()
}

fn create(db: &DatabaseStore) -> TabletId {
    let tx = begin(db);
    let id = db.stage_create_tablet(&tx).unwrap().id();
    db.commit(&tx).unwrap();
    id
}

fn write_rows<'a>(
    db: &DatabaseStore,
    tx: &Transaction,
    id: TabletId,
    rows: impl IntoIterator<Item = Mutation<'a>>,
) {
    let statement = db.begin_statement(tx).unwrap();
    for row in rows {
        db.write_in_statement(tx, &statement, id.into(), row).unwrap();
    }
    db.end_statement(tx, &statement, false).unwrap();
}

fn put(db: &DatabaseStore, id: TabletId, value: &[u8]) -> u64 {
    let tx = begin(db);
    db.write(&tx, id, Mutation::put(b"k", value)).unwrap();
    db.commit(&tx).unwrap()
}

fn read(db: &DatabaseStore, id: TabletId, snapshot: &Snapshot) -> Option<Vec<u8>> {
    db.read(id, snapshot, None)
        .unwrap()
        .get_many(&[b"k"])
        .unwrap()
        .pop()
        .unwrap()
        .map(|v| v.value.to_vec())
}

fn latest(db: &DatabaseStore, id: TabletId) -> Option<Vec<u8>> {
    read(db, id, &db.snapshot(None).unwrap())
}

fn flush(db: &DatabaseStore, id: TabletId) {
    test_support::flush(db, id, Some(NonZeroUsize::MAX));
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
fn a_logical_snapshot_can_use_published_history_after_resident_eviction() {
    let dir = tempdir().unwrap();
    let db = open(dir.path(), true);
    let id = create(&db);
    let initial = test_support::resident_bytes(&db);
    put(&db, id, b"old");
    let old = db.snapshot(None).unwrap();
    put(&db, id, b"middle");
    let middle = db.snapshot(None).unwrap();
    put(&db, id, b"new");
    flush(&db, id);
    assert_eq!(test_support::resident_bytes(&db), initial);
    let tx = begin(&db);
    write_rows(&db, &tx, id, [Mutation::delete_row(b"k", Some(b"k"), b"new")]);
    db.commit(&tx).unwrap();
    flush(&db, id);
    test_support::advance_history_floor(&db, db.snapshot(None).unwrap().version());
    test_support::compact_history(&db, id);
    assert_eq!(test_support::resident_bytes(&db), initial);
    assert_eq!(read(&db, id, &old).unwrap(), b"old");
    assert_eq!(read(&db, id, &middle).unwrap(), b"middle");
    assert_eq!(latest(&db, id), None);
    drop((old, middle));
    db.checkpoint().unwrap();
    drop(db);
    let db = open(dir.path(), false);
    assert_eq!(latest(&db, id), None);
    test_support::scrub(&db);
}

#[test]
fn releasing_physical_readers_reclaims_published_rows_under_an_old_snapshot() {
    let dir = tempdir().unwrap();
    let db = open(dir.path(), true);
    let id = create(&db);
    put(&db, id, b"old");
    flush(&db, id);
    db.checkpoint().unwrap();
    let initial = test_support::resident_bytes(&db);
    let old = db.snapshot(None).unwrap();
    put(&db, id, &[42; 8192]);
    let latest_reader = db.read(id, &db.snapshot(None).unwrap(), None).unwrap();
    flush(&db, id);
    db.maintain(0).unwrap();
    assert!(test_support::resident_bytes(&db) > initial);
    let rows = latest_reader.get_many(&[b"k"]).unwrap();
    assert_eq!(&*rows[0].as_ref().unwrap().value, [42; 8192]);
    drop(rows);
    drop(latest_reader);
    db.maintain(0).unwrap();
    assert_eq!(test_support::resident_bytes(&db), initial);
    assert_eq!(read(&db, id, &old).unwrap(), b"old");
    assert_eq!(latest(&db, id).unwrap(), [42; 8192]);
}

#[test]
fn write_admission_reclaims_published_history_only_after_reader_release() {
    let dir = tempdir().unwrap();
    let db = open(dir.path(), true);
    let id = create(&db);
    put(&db, id, b"old");
    flush(&db, id);
    db.checkpoint().unwrap();
    let initial = test_support::resident_bytes(&db);
    let old = db.snapshot(None).unwrap();
    put(&db, id, &[42; 8192]);
    let pinned = db.read(id, &db.snapshot(None).unwrap(), None).unwrap();
    flush(&db, id);
    let retained = test_support::resident_bytes(&db);
    assert!(retained > initial + 4096);
    db.set_resident_pressure(NonZeroUsize::new(initial + 4096).unwrap());

    // A writer cannot reclaim the physical reader's base even under pressure.
    db.abort(&begin(&db)).unwrap();
    assert_eq!(test_support::resident_bytes(&db), retained);
    assert_eq!(&*pinned.get_many(&[b"k"]).unwrap()[0].as_ref().unwrap().value, [42; 8192]);
    drop(pinned);

    // No maintenance worker is running. A read-only admission leaves this
    // work for the next writer, which can rely on the published history.
    let reader = db.begin(Isolation::ReadCommitted, true).unwrap();
    db.abort(&reader).unwrap();
    assert_eq!(test_support::resident_bytes(&db), retained);
    let writer = begin(&db);
    assert_eq!(test_support::resident_bytes(&db), initial);
    write_rows(&db, &writer, id, [Mutation::put(b"k", b"new")]);
    db.commit(&writer).unwrap();
    assert_eq!(read(&db, id, &old).unwrap(), b"old");
    assert_eq!(latest(&db, id).unwrap(), b"new");
}

#[test]
fn deferred_eviction_shares_maintenance_turns_and_revisits_blocked_tablets() {
    let dir = tempdir().unwrap();
    let db = open(dir.path(), true);
    let tx = begin(&db);
    let ids: Vec<_> = (0..160).map(|_| db.stage_create_tablet(&tx).unwrap().id()).collect();
    db.commit(&tx).unwrap();
    db.checkpoint().unwrap();
    let initial = test_support::resident_bytes(&db);
    let old = db.snapshot(None).unwrap();
    let tx = begin(&db);
    for &id in &ids {
        db.write(&tx, id, Mutation::put(b"k", &[7; 512])).unwrap();
    }
    db.commit(&tx).unwrap();
    let snapshot = db.snapshot(None).unwrap();
    let mut readers: Vec<_> = ids.iter().map(|&id| db.read(id, &snapshot, None).unwrap()).collect();
    db.checkpoint().unwrap();
    let pinned = test_support::resident_bytes(&db);
    readers.truncate(1);
    db.maintain(0).unwrap();
    let partial = test_support::resident_bytes(&db);
    assert!(partial < pinned && partial > initial + 512 * 2);
    for _ in 0..4 {
        db.maintain(0).unwrap();
    }
    let blocked = test_support::resident_bytes(&db);
    assert!(blocked > initial && blocked < partial);
    assert_eq!(&*readers[0].get_many(&[b"k"]).unwrap()[0].as_ref().unwrap().value, [7; 512]);
    drop(readers);
    db.maintain(0).unwrap();
    assert_eq!(test_support::resident_bytes(&db), initial);
    for id in ids {
        assert_eq!(read(&db, id, &old), None);
        assert_eq!(read(&db, id, &snapshot).unwrap(), [7; 512]);
    }
}

#[test]
fn published_history_keeps_conflict_checks_for_an_active_transaction() {
    let dir = tempdir().unwrap();
    let db = open(dir.path(), true);
    let id = create(&db);
    put(&db, id, b"old");
    flush(&db, id);
    db.checkpoint().unwrap();
    let initial = test_support::resident_bytes(&db);
    let held = db.snapshot(None).unwrap();
    let reader = db.begin(Isolation::RepeatableRead, false).unwrap();
    let old = db.snapshot(Some(&reader)).unwrap();
    assert_eq!(read(&db, id, &old).unwrap(), b"old");
    put(&db, id, b"new");
    flush(&db, id);
    assert_eq!(read(&db, id, &old).unwrap(), b"old");
    db.maintain(0).unwrap();
    assert!(test_support::resident_bytes(&db) > initial);
    let result = db.write(&reader, id, Mutation::put(b"k", b"conflict"));
    assert!(matches!(
        result,
        Err(engine::TabletError::Transaction(engine::TransactionError::Outcome(TxFailure::StaleWrite)))
    ), "{result:?}");
    db.abort(&reader).unwrap();
    db.maintain(0).unwrap();
    assert_eq!(test_support::resident_bytes(&db), initial);
    assert_eq!(read(&db, id, &held).unwrap(), b"old");
    assert_eq!(latest(&db, id).unwrap(), b"new");
}

#[test]
fn superseded_flush_cannot_evict_from_an_older_root() {
    let dir = tempdir().unwrap();
    let db = open(dir.path(), true);
    let id = create(&db);
    put(&db, id, b"first");
    let evict_first = test_support::flush_before_eviction(&db, id);
    let snapshot = db.snapshot(None).unwrap();

    // Another publisher installs and reclaims a newer root before the first
    // publisher resumes its eviction outside the publication lock.
    let second = put(&db, id, b"second");
    flush(&db, id);
    assert!(test_support::flush_coverage(&db, id).unwrap() >= second);
    assert_eq!(evict_first(NonZeroUsize::MAX), (0, false));
    assert_eq!(read(&db, id, &snapshot).unwrap(), b"first");
    assert_eq!(latest(&db, id).unwrap(), b"second");
    drop(snapshot);
    db.checkpoint().unwrap();
    drop(db);

    let db = open(dir.path(), false);
    assert_eq!(latest(&db, id).unwrap(), b"second");
    test_support::scrub(&db);
}

#[test]
fn startup_preserves_missing_storage_until_restored() {
    let dir = tempdir().unwrap();
    let root = dir.path();
    let db = open(root, true);
    let id = create(&db);
    put(&db, id, b"committed");
    drop(db);

    for component in ["wal", "kv", "kv/meta/manifest"] {
        reject_missing(root, component);
    }
    assert_eq!(latest(&open(root, false), id).unwrap(), b"committed");
}

#[test]
fn large_rows_recover_after_wal_recycling_and_an_unfinished_write() {
    use storage_row::StatementWrite;
    let reserve = |db: &DatabaseStore| {
        let tx = begin(db);
        let stmt = db.begin_statement(&tx).unwrap();
        let result = db.statement_writes(&tx, &stmt).reserve_row_id(METADATA_TABLET).unwrap();
        db.end_statement(&tx, &stmt, true).unwrap();
        db.abort(&tx).unwrap();
        result
    };
    const ROOT: &str = "STORAGE_LARGE_ROW_TEST_DIR";
    // Leave room for row metadata while spanning a standard WAL segment.
    let payload = [0, 0xff].repeat(((16 << 20) - 512) / 2);
    if let Some(root) = std::env::var_os(ROOT) {
        let db = open(Path::new(&root), true);
        let id = create(&db);
        // Write the lease into the first segment so recovery needs the checkpoint.
        assert_eq!(reserve(&db), 1);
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
    reject_missing(dir.path(), "sstables");

    let mut last_id = 1;
    for after_reinsert in [false, true] {
        let db = open(dir.path(), false);
        let fresh = reserve(&db);
        assert!(fresh > last_id + 1, "recycling must preserve the entire lease");
        last_id = fresh;
        let id = test_support::tablet_ids(&db)
            .into_iter()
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
fn tablet_creation_follows_commit_and_rollback() {
    let dir = tempdir().unwrap();
    assert!(StorageDirectory::open(dir.path(), false).is_err());
    let db = open(dir.path(), true);
    assert!(try_open(dir.path(), true).is_err());
    let tx = begin(&db);
    let cancelled = db.stage_create_tablet(&tx).unwrap().id();
    db.abort(&tx).unwrap();
    let live = create(&db);
    put(&db, live, b"kept");
    let tx = begin(&db);
    db.stage_retire_tablets(&tx, &[live]).unwrap();
    db.abort(&tx).unwrap();
    drop(db);
    let db = open(dir.path(), false);
    assert!(matches!(
        db.validate_tablet(cancelled),
        Err(engine::TabletError::UnregisteredTablet(_))
    ));
    let tx = begin(&db);
    assert!(matches!(
        db.write(&tx, cancelled, Mutation::put(b"k", b"stale")),
        Err(engine::TabletError::Transaction(engine::TransactionError::Outcome(
            TxFailure::StaleWrite
        )))
    ));
    db.abort(&tx).unwrap();
    assert_eq!(latest(&db, live).unwrap(), b"kept");
}

#[test]
fn durable_snapshot_keeps_a_retired_tablet_readable_until_release() {
    let dir = tempdir().unwrap();
    let db = open(dir.path(), true);
    let id = create(&db);
    let version = put(&db, id, b"old");
    let old = db.snapshot(None).unwrap();
    put(&db, id, b"new");
    let tag = NonZeroU64::new(7).unwrap();
    let tx = begin(&db);
    test_support::hold_snapshot(&db, &tx, tag, version);
    drop(old);
    db.checkpoint().unwrap();
    db.commit(&tx).unwrap();
    let tx = begin(&db);
    db.stage_retire_tablets(&tx, &[id]).unwrap();
    db.commit(&tx).unwrap();
    db.checkpoint().unwrap();
    drop(db);

    let db = open(dir.path(), false);
    let held = test_support::held_snapshot(&db, tag).unwrap();
    assert_eq!(read(&db, id, &held).unwrap(), b"old");
    assert_eq!(latest(&db, id), None);
    let tx = begin(&db);
    test_support::release_snapshot(&db, &tx, tag);
    db.commit(&tx).unwrap();
    assert!(test_support::held_snapshot(&db, tag).is_none());
    assert_eq!(read(&db, id, &held).unwrap(), b"old");
    drop(held);
    let floor = db.snapshot(None).unwrap().version();
    let deadline = Instant::now() + Duration::from_secs(10);
    while db.validate_tablet(id).is_ok() {
        assert!(
            Instant::now() < deadline,
            "retired tablet still held after release"
        );
        db.maintain(floor).unwrap();
    }
    db.checkpoint().unwrap();
    drop(db);
    let db = open(dir.path(), false);
    assert!(test_support::held_snapshot(&db, tag).is_none());
    assert!(matches!(
        db.validate_tablet(id),
        Err(engine::TabletError::UnregisteredTablet(_))
    ));
}

fn random_values(count: usize) -> Vec<[u8; 128]> {
    let mut seed = 253u64;
    (0..count).map(|_| {
        std::array::from_fn(|_| {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            seed as u8
        })
    }).collect()
}

#[test]
fn memory_usage_stays_stable_during_repeated_point_reads_and_tracks_flush() {
    let dir = tempdir().unwrap();
    let db = open(dir.path(), true);
    let id = create(&db);
    let initial = db.memory_usage();
    let tx = begin(&db);
    db.write(&tx, id, Mutation::insert(b"k", b"uncommitted")).unwrap();
    let pending = db.memory_usage();
    assert!(pending.buffered_redo_bytes > initial.buffered_redo_bytes);
    assert!(pending.row_bytes > initial.row_bytes);
    db.abort(&tx).unwrap();
    assert_eq!(db.memory_usage().buffered_redo_bytes, initial.buffered_redo_bytes);
    assert_eq!(latest(&db, id), None);

    let values = random_values(1024);
    let tx = begin(&db);
    for (i, value) in values.iter().enumerate() {
        db.write(&tx, id, Mutation::insert(&i.to_be_bytes(), value)).unwrap();
    }
    db.commit(&tx).unwrap();
    let committed = db.memory_usage();
    assert_eq!(committed.buffered_redo_bytes, initial.buffered_redo_bytes);
    assert!(committed.row_bytes > initial.row_bytes);

    let snapshot = db.snapshot(None).unwrap();
    let get = |reader: &engine::TabletRead, i: usize| {
        let row = reader.get_many(&[&i.to_be_bytes()]).unwrap().pop().unwrap().unwrap();
        assert_eq!(&*row.value, values[i]);
    };
    {
        let first = db.read(id, &snapshot, None).unwrap();
        let second = db.read(id, &snapshot, None).unwrap();
        for i in (0..values.len()).cycle().take(4096) {
            get(&first, i);
        }
        assert_eq!(db.memory_usage().row_bytes, committed.row_bytes);
        assert_eq!(test_support::resident_bytes(&db), committed.row_bytes);
        drop(first);
        get(&second, 0);
    }
    assert_eq!(test_support::resident_bytes(&db), committed.row_bytes);

    flush(&db, id);
    let reader = db.read(id, &snapshot, None).unwrap();
    for i in (0..values.len()).cycle().take(4096) {
        get(&reader, i);
    }
    let flushed = db.memory_usage();
    assert!(flushed.row_bytes < committed.row_bytes);
    assert!(flushed.sstable_index_bytes > committed.sstable_index_bytes);
    assert!(flushed.span_cache_bytes.unwrap() > committed.span_cache_bytes.unwrap());
}

#[test]
fn background_merge_reclaims_dense_history_but_leaves_sparse_updates_alone() {
    for dense in [true, false] {
        let dir = tempdir().unwrap();
        let db = open(dir.path(), true);
        let id = create(&db);
        let keys: Vec<_> = (0u32..1024).map(u32::to_be_bytes).collect();
        let values = random_values(keys.len() * 6);
        let update = |rows: usize, batch: usize| {
            let tx = begin(&db);
            let data = &values[batch * keys.len()..];
            let mut changes: Vec<_> = keys[..rows].iter().zip(data).map(|(k, v)| Mutation::put(k, v)).collect();
            changes.push(Mutation::put(b"k", &data[0]));
            write_rows(&db, &tx, id, changes);
            db.commit(&tx).unwrap();
        };
        update(keys.len(), 0);
        let old = db.snapshot(None).unwrap();
        for batch in 1..6 {
            update(if dense { keys.len() } else { 1 }, batch);
        }
        flush(&db, id);
        let tx = begin(&db);
        db.write(&tx, id, Mutation::put(b"tail", b"new")).unwrap();
        let floor = db.commit(&tx).unwrap();
        drop(tx);
        flush(&db, id);
        test_support::advance_history_floor(&db, floor);
        assert!(test_support::plan_merge(&db, id, false).is_none());
        assert_eq!(read(&db, id, &old).unwrap(), values[0]);
        drop(old);
        db.checkpoint().unwrap();
        drop(db);

        let db = open(dir.path(), false);
        test_support::advance_history_floor(&db, floor);
        if dense {
            test_support::plan_merge(&db, id, false).expect("old versions dominate the inputs")();
        }
        assert!(test_support::plan_merge(&db, id, false).is_none());
        assert_eq!(latest(&db, id).unwrap(), values[5 * keys.len()]);
        let snapshot = db.snapshot(None).unwrap();
        let tail = db.read(id, &snapshot, None).unwrap().get_many(&[b"tail"]).unwrap();
        assert_eq!(tail[0].as_ref().unwrap().value.as_ref(), b"new");
    }
}

#[test]
fn sparse_merge_skips_untouched_blocks_and_preserves_versions_after_reopen() {
    let dir = tempdir().unwrap();
    let db = open(dir.path(), true);
    let id = create(&db);
    let keys: Vec<_> = (0u32..4096).map(u32::to_be_bytes).collect();
    let values = random_values(keys.len());
    let tx = begin(&db);
    let rows: Vec<_> = keys.iter().zip(&values).map(|(k, v)| Mutation::put(k, v)).collect();
    write_rows(&db, &tx, id, rows);
    db.commit(&tx).unwrap();
    drop(tx);
    flush(&db, id);
    let old = db.snapshot(None).unwrap();

    // Both runs span the middle. Only the second one deletes a row there.
    for changes in [
        vec![Mutation::put(&keys[0], b"first"), Mutation::put(&keys[4095], b"last")],
        vec![
            Mutation::put(&keys[0], b"new"),
            Mutation::delete_row(&keys[2048], Some(&keys[2048]), &values[2048]),
            Mutation::put(b"tail", b"added"),
        ],
    ] {
        let tx = begin(&db);
        write_rows(&db, &tx, id, changes);
        db.commit(&tx).unwrap();
        flush(&db, id);
    }
    let merge = test_support::plan_merge(&db, id, true).unwrap();
    let before = engine::thread_block_reads();
    merge();
    let pages = engine::thread_block_reads() - before;
    assert!((1..64).contains(&pages), "sparse merge read {pages} pages");

    let check = |db: &DatabaseStore, snapshot: &Snapshot, latest: bool| {
        let reader = db.read(id, snapshot, None).unwrap();
        let mut rows = reader.scan(ScanRange {
            lower: Bound::Unbounded,
            upper: Bound::Unbounded,
            reverse: false,
            limit: usize::MAX,
        }).unwrap();
        for (i, key) in keys.iter().enumerate() {
            let expected: &[u8] = match (latest, i) {
                (true, 0) => b"new",
                (true, 2048) => continue,
                (true, 4095) => b"last",
                _ => &values[i],
            };
            let (actual, row) = rows.next().unwrap().unwrap();
            assert_eq!(actual, *key);
            assert_eq!(&*row.value, expected);
        }
        if latest {
            let (key, row) = rows.next().unwrap().unwrap();
            assert_eq!(key, b"tail");
            assert_eq!(&*row.value, b"added");
        }
        assert!(rows.next().is_none());
    };
    check(&db, &old, false);
    check(&db, &db.snapshot(None).unwrap(), true);
    drop(old);
    db.checkpoint().unwrap();
    drop(db);

    let db = open(dir.path(), false);
    test_support::scrub(&db);
    check(&db, &db.snapshot(None).unwrap(), true);
}

#[test]
fn bounded_reads_preserve_snapshot_versions_and_range_edges_after_reopen() {
    let dir = tempdir().unwrap();
    let db = open(dir.path(), true);
    let id = create(&db);
    // Incompressible values keep the short ranges inside a large macroblock
    // while forcing both the range and the history of one key across children.
    let values = random_values(1024);
    let keys: Vec<_> = (0u32..1024).map(u32::to_be_bytes).collect();
    let tx = begin(&db);
    let batch: Vec<_> = keys.iter().zip(&values).map(|(k, v)| Mutation::put(k, v)).collect();
    write_rows(&db, &tx, id, batch);
    db.commit(&tx).unwrap();
    drop(tx);
    let tag = NonZeroU64::new(77).unwrap();
    for (i, value) in values.iter().take(96).enumerate() {
        let version = put(&db, id, value);
        if i == 37 {
            let tx = begin(&db);
            test_support::hold_snapshot(&db, &tx, tag, version);
            db.commit(&tx).unwrap();
        }
    }
    flush(&db, id);
    db.checkpoint().unwrap();
    drop(db);

    let db = open(dir.path(), false);
    let held = test_support::held_snapshot(&db, tag).unwrap();
    assert_eq!(read(&db, id, &held).unwrap(), values[37]);
    assert_eq!(latest(&db, id).unwrap(), values[95]);
    let reader = db.read(id, &held, None).unwrap();
    let result = reader.get_many(&[&keys[34], b"k\0", &keys[1010]]).unwrap();
    assert_eq!(&*result[0].as_ref().unwrap().value, values[34]);
    assert!(result[1].is_none());
    assert_eq!(&*result[2].as_ref().unwrap().value, values[1010]);
    // The versions of k straddle several microblocks. A limit counts the
    // visible keys, even when the reverse cursor visits old versions first.
    for (snapshot, version) in [(&held, 37), (&db.snapshot(None).unwrap(), 95)] {
        let view = db.read(id, snapshot, None).unwrap();
        for reverse in [false, true] {
            let mut point = view.scan(ScanRange {
                lower: Bound::Included(b"k"),
                upper: Bound::Included(b"k"),
                reverse,
                limit: 2,
            }).unwrap();
            let (key, row) = point.next().unwrap().unwrap();
            assert_eq!(key, b"k");
            assert_eq!(&*row.value, values[version]);
            assert!(point.next().is_none());

            let mut expected = [
                (keys[1022].as_slice(), 1022),
                (keys[1023].as_slice(), 1023),
                (b"k".as_slice(), version),
            ];
            if reverse {
                expected.reverse();
            }
            for limit in [0, 1, 2, 3, 4] {
                let mut rows = view.scan(ScanRange {
                    lower: Bound::Excluded(&keys[1021]),
                    upper: Bound::Included(b"k"),
                    reverse,
                    limit,
                }).unwrap();
                for &(key, index) in expected.iter().take(limit) {
                    let (actual, row) = rows.next().unwrap().unwrap();
                    assert_eq!(actual, key);
                    assert_eq!(&*row.value, values[index]);
                }
                assert!(rows.next().is_none());
                assert!(rows.next().is_none());
            }
        }
    }
    for (lo, hi) in [(31, 95), (339, 600), (4, 1000)] {
        for reverse in [false, true] {
            let before = engine::thread_block_reads();
            let mut rows = reader.scan(ScanRange {
                lower: Bound::Excluded(&keys[lo]),
                upper: Bound::Included(&keys[hi]),
                reverse,
                limit: usize::MAX,
            }).unwrap();
            for i in 0..hi - lo {
                let j = if reverse { hi - i } else { lo + 1 + i };
                let (key, row) = rows.next().unwrap().unwrap();
                assert_eq!(key, keys[j]);
                assert_eq!(&*row.value, values[j]);
            }
            assert!(rows.next().is_none());
            if lo == 31 {
                let pages = engine::thread_block_reads() - before;
                assert!((1..8).contains(&pages), "short scan read {pages} pages");
            }
        }
    }
}

#[test]
fn overlapping_batch_edges_resolve_versions_in_both_directions() {
    let dir = tempdir().unwrap();
    let db = open(dir.path(), true);
    let id = create(&db);
    let keys: Vec<_> = (0u32..96).map(u32::to_be_bytes).collect();
    // The first two batches share their endpoint. The last one starts
    // inside the second batch and supersedes both an interior and a tail row.
    for (range, value) in [(0..33, b"a"), (32..65, b"b"), (60..96, b"c")] {
        let tx = begin(&db);
        write_rows(&db, &tx, id, keys[range].iter().map(|key| Mutation::put(key, value)));
        db.commit(&tx).unwrap();
        flush(&db, id);
    }
    let snapshot = db.snapshot(None).unwrap();
    let tx = begin(&db);
    db.write(&tx, id, Mutation::delete_row(&keys[32], Some(&keys[32]), b"b")).unwrap();
    db.commit(&tx).unwrap();
    let current = db.snapshot(None).unwrap();
    for (view, deleted) in [(&snapshot, false), (&current, true)] {
        let reader = db.read(id, view, None).unwrap();
        for reverse in [false, true] {
            let mut scan = reader.scan(ScanRange {
                lower: Bound::Unbounded, upper: Bound::Unbounded, reverse, limit: usize::MAX,
            }).unwrap();
            for offset in 0..keys.len() {
                let i = if reverse { keys.len() - 1 - offset } else { offset };
                if deleted && i == 32 { continue; }
                let (key, row) = scan.next().unwrap().unwrap();
                assert_eq!(key, keys[i]);
                let expected = if i < 32 { b"a" } else if i < 60 { b"b" } else { b"c" };
                assert_eq!(&*row.value, expected);
            }
            assert!(scan.next().is_none());
        }
    }
}

#[test]
fn binary_scan_keys_survive_batch_refills_and_alternating_consumers() {
    let dir = tempdir().unwrap();
    let db = open(dir.path(), true);
    let id = create(&db);
    let keys: Vec<_> = (0u32..768).map(|i| {
        // Keys share a prefix across children. Adjacent pairs differ only by a trailing zero.
        let mut key = b"tenant\0shared\xff".to_vec();
        key.extend_from_slice(&(i / 2).to_be_bytes());
        key.resize(key.len() + (i / 2 % 37) as usize, (i / 2) as u8);
        if i / 2 % 101 == 0 { key.extend_from_slice(&[0; 1024]); }
        if i % 2 == 1 { key.push(0); }
        key
    }).collect();
    for start in [0, 1] {
        let tx = begin(&db);
        for key in keys.iter().skip(start).step_by(2) {
            db.write(&tx, id, Mutation::put(key, key)).unwrap();
        }
        db.commit(&tx).unwrap();
        flush(&db, id);
    }
    let reader = db.read(id, &db.snapshot(None).unwrap(), None).unwrap();
    for pair in keys.chunks_exact(2) {
        let mut missing = pair[1].clone();
        missing.push(0);
        let rows = reader.get_many(&[&pair[1], &missing, &pair[0], &pair[1]]).unwrap();
        assert_eq!(&*rows[0].as_ref().unwrap().value, pair[1]);
        assert!(rows[1].is_none());
        assert_eq!(&*rows[2].as_ref().unwrap().value, pair[0]);
        assert_eq!(rows[3].as_ref().unwrap().value, rows[0].as_ref().unwrap().value);
    }
    for reverse in [false, true] {
        let mut scan = reader.scan(ScanRange {
            lower: Bound::Excluded(&keys[7]),
            upper: Bound::Included(&keys[757]),
            reverse,
            limit: usize::MAX,
        }).unwrap();
        let mut saved = Vec::new();
        for offset in 0..750 {
            let index = if reverse { 757 - offset } else { 8 + offset };
            if offset % 17 == 0 {
                saved.push((index, scan.next().unwrap().unwrap()));
            } else {
                assert_eq!(scan.next_with(|key, _, value| {
                    assert_eq!(key, keys[index]);
                    assert_eq!(value, keys[index]);
                }).unwrap(), Some(()));
            }
        }
        assert!(scan.next().is_none());
        for (index, (key, row)) in saved {
            assert_eq!(key, keys[index]);
            assert_eq!(&*row.value, keys[index]);
        }
    }
}

#[test]
fn scan_interleaves_memory_pages_with_disk_rows_and_keeps_saved_rows() {
    let dir = tempdir().unwrap();
    let db = open(dir.path(), true);
    let id = create(&db);
    let keys: Vec<_> = (0u32..600).map(u32::to_be_bytes).collect();
    let tx = begin(&db);
    for i in (0..600).step_by(2) {
        db.write(&tx, id, Mutation::put(&keys[i], b"base")).unwrap();
    }
    let base = db.commit(&tx).unwrap();
    flush(&db, id);
    let tx = begin(&db);
    for (i, key) in keys.iter().enumerate() {
        if i % 10 == 0 {
            db.write(&tx, id, Mutation::delete_row(key, Some(key), b"base")).unwrap();
        } else if i % 2 != 0 || i % 6 == 0 {
            db.write(&tx, id, Mutation::put(key, b"recent")).unwrap();
        }
    }
    let recent = db.commit(&tx).unwrap();
    let view = db.read(id, &db.snapshot(None).unwrap(), None).unwrap();
    for reverse in [false, true] {
        let mut order: Vec<_> = (12..571).filter(|i| i % 10 != 0).collect();
        if reverse { order.reverse(); }
        let mut scan = view.scan(ScanRange {
            lower: Bound::Included(&keys[12]),
            upper: Bound::Excluded(&keys[571]),
            reverse,
            limit: 461,
        }).unwrap();
        let check = |pos: usize, key: &[u8], version, value: &[u8]| {
            let i = order[pos];
            let (v, bytes) = if i % 2 == 0 && i % 6 != 0 {
                (base, b"base".as_slice())
            } else {
                (recent, b"recent".as_slice())
            };
            assert_eq!(key, keys[i]);
            assert_eq!(version, engine::ScanVersion::Committed { version: v });
            assert_eq!(value, bytes);
        };
        let saved = scan.next().unwrap().unwrap();
        for pos in 1..130 {
            assert_eq!(scan.next_with(|key, version, value| {
                check(pos, key, version, value);
                pos
            }).unwrap(), Some(pos));
        }
        let (key, value) = scan.next().unwrap().unwrap();
        assert_eq!(key, keys[order[130]]);
        assert!(!value.value.is_empty());
        let mut seen = 131;
        scan.try_for_each_row(|key, version, value| {
            check(seen, key, version, value);
            seen += 1;
            Ok::<_, engine::TabletError>(())
        }).unwrap();
        assert_eq!(seen, 461);
        assert_eq!(saved.0, keys[order[0]]);
        assert_eq!(&*saved.1.value, b"recent");
    }
}

#[test]
fn visiting_rows_respects_snapshot_order_limits_and_consumer_errors() {
    let dir = tempdir().unwrap();
    let db = open(dir.path(), true);
    let id = create(&db);
    let values = random_values(256);
    let keys: Vec<_> = (0u32..256).map(|i| (2 * i).to_be_bytes()).collect();
    let tx = begin(&db);
    for (key, value) in keys.iter().zip(&values) {
        db.write(&tx, id, Mutation::put(key, value)).unwrap();
    }
    let original = db.commit(&tx).unwrap();
    flush(&db, id);
    let old = db.snapshot(None).unwrap();
    let tx = begin(&db);
    for i in (0..256).step_by(3) {
        db.write(&tx, id, Mutation::delete_row(&keys[i], Some(&keys[i]), &values[i])).unwrap();
    }
    db.write(&tx, id, Mutation::put(&keys[5], b"changed")).unwrap();
    let changed = db.commit(&tx).unwrap();
    let latest = db.snapshot(None).unwrap();

    for on_disk in [false, true] {
        if on_disk { flush(&db, id); }
        for (snapshot, current) in [(&old, false), (&latest, true)] {
            let read = db.read(id, snapshot, None).unwrap();
            for reverse in [false, true] {
                let range = |limit| ScanRange {
                    lower: Bound::Excluded(&keys[2]),
                    upper: Bound::Included(&keys[249]),
                    reverse,
                    limit,
                };
                let mut expected: Vec<_> = (3..=249).filter(|i| !current || i % 3 != 0).collect();
                if reverse { expected.reverse(); }
                for limit in [0, 1, 137, usize::MAX] {
                    let check = |i: usize, key: &[u8], version, value: &[u8]| {
                        let (v, bytes) = if current && i == 5 {
                            (changed, b"changed".as_slice())
                        } else {
                            (original, values[i].as_slice())
                        };
                        assert_eq!(key, keys[i]);
                        assert_eq!(value, bytes);
                        assert_eq!(version, engine::ScanVersion::Committed { version: v });
                    };
                    let mut seen = 0;
                    read.scan(range(limit)).unwrap().try_for_each_row(|key, version, value| {
                        check(expected[seen], key, version, value);
                        seen += 1;
                        Ok::<_, engine::TabletError>(())
                    }).unwrap();
                    assert_eq!(seen, expected.len().min(limit));
                    let mut scan = read.scan(range(limit)).unwrap();
                    for &i in expected.iter().take(limit) {
                        let row = scan.next_with(|key, version, value| check(i, key, version, value)).unwrap();
                        assert!(row.is_some());
                    }
                    assert!(scan.next_with(|_, _, _| unreachable!()).unwrap().is_none());
                    assert!(scan.next().is_none());
                }
                for resume in [false, true] {
                    let mut scan = read.scan(range(8)).unwrap();
                    if resume {
                        assert_eq!(scan.next().unwrap().unwrap().0, keys[expected[0]]);
                    }
                    let mut seen = 0;
                    let result = scan.try_for_each_row(|key, _, _| {
                        assert_eq!(key, keys[expected[seen + usize::from(resume)]]);
                        seen += 1;
                        if seen == 3 { Err(engine::TabletError::InvalidExport) } else { Ok(()) }
                    });
                    assert!(matches!(result, Err(engine::TabletError::InvalidExport)));
                    assert_eq!(seen, 3);
                }
            }
        }
    }
}

#[test]
fn snapshot_scans_skip_superseded_overflow_values_across_tables() {
    let dir = tempdir().unwrap();
    let db = open(dir.path(), true);
    let id = create(&db);
    let old_value = vec![42; 512 * 1024];
    put(&db, id, &old_value);
    let old = db.snapshot(None).unwrap();
    flush(&db, id);
    put(&db, id, b"replacement");
    flush(&db, id);
    let current = db.snapshot(None).unwrap();
    let tx = begin(&db);
    db.write(&tx, id, Mutation::delete_row(b"k", Some(b"k"), b"replacement")).unwrap();
    db.commit(&tx).unwrap();
    flush(&db, id);
    let deleted = db.snapshot(None).unwrap();

    for (snapshot, expected) in [
        (&current, Some(b"replacement".as_slice())),
        (&deleted, None),
        (&old, Some(old_value.as_slice())),
    ] {
        let before = engine::thread_block_reads();
        assert_eq!(read(&db, id, snapshot).as_deref(), expected);
        let pages = engine::thread_block_reads() - before;
        // Only the old snapshot should fetch the 512 KiB overflow value.
        assert_eq!(pages >= 64, expected == Some(old_value.as_slice()), "{pages} pages");

        for reverse in [false, true] {
            let view = db.read(id, snapshot, None).unwrap();
            let mut visited = 0;
            view.scan(ScanRange {
                lower: Bound::Unbounded,
                upper: Bound::Unbounded,
                reverse,
                limit: 1,
            }).unwrap().try_for_each_row(|key, _, value| {
                assert_eq!(key, b"k");
                assert_eq!(Some(value), expected);
                visited += 1;
                Ok::<_, engine::TabletError>(())
            }).unwrap();
            assert_eq!(visited, usize::from(expected.is_some()));
            let before = engine::thread_block_reads();
            let mut rows = view.scan(ScanRange {
                lower: Bound::Unbounded,
                upper: Bound::Unbounded,
                reverse,
                limit: 1,
            }).unwrap();
            if let Some(value) = expected {
                let (key, row) = rows.next().unwrap().unwrap();
                assert_eq!(key, b"k");
                assert_eq!(&*row.value, value);
            }
            assert!(rows.next().is_none());
            let pages = engine::thread_block_reads() - before;
            // The 512 KiB value alone occupies at least 64 counted 8 KiB pages.
            assert_eq!(pages >= 64, expected == Some(old_value.as_slice()), "{pages} pages");
        }
    }
}

#[test]
fn a_late_merge_preserves_newer_writes_deletions_and_old_readers() {
    let dir = tempdir().unwrap();
    let db = open(dir.path(), true);
    let id = create(&db);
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
    let batch = original.iter().map(|(key, value)| Mutation::put(key, value));
    let tx = begin(&db);
    write_rows(&db, &tx, id, batch);
    db.commit(&tx).unwrap();
    db.checkpoint().unwrap();
    let old = db.snapshot(None).unwrap();
    put(&db, id, b"middle");
    flush(&db, id);
    let merge = test_support::plan_merge(&db, id, true).unwrap();
    let tx = begin(&db);
    write_rows(
        &db,
        &tx,
        id,
        [
            Mutation::delete_row(b"a", Some(b"a"), b"remove"),
            Mutation::put(b"k", b"later"),
        ],
    );
    db.commit(&tx).unwrap();
    let mut current = original.clone();
    current.remove(b"a".as_slice());
    current.insert(b"k".to_vec(), b"later".to_vec());
    let check = |db: &DatabaseStore,
                 view: &Snapshot,
                 expected: &std::collections::BTreeMap<Vec<u8>, Vec<u8>>| {
        let reader = db.read(id, view, None).unwrap();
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
    check(&db, &db.snapshot(None).unwrap(), &current);
    flush(&db, id);
    merge();
    check(&db, &db.snapshot(None).unwrap(), &current);
    check(&db, &old, &original);
    drop(old);
    db.checkpoint().unwrap();
    drop(db);
    let db = open(dir.path(), false);
    check(
        &db,
        &db.snapshot(None).unwrap(),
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
    let old = db.snapshot(None).unwrap();
    let tx = begin(&db);
    db.write(&tx, id, Mutation::patch_columns(b"k", &delta, &initial)).unwrap();
    db.commit(&tx).unwrap();
    let verify = |db: &DatabaseStore| {
        assert_eq!(latest(db, id).unwrap(), expected);
        let view = db.snapshot(None).unwrap();
        let projected = db.read(id, &view, Some(&[1, 3])).unwrap();
        let rows = projected.get_many(&[b"k"]).unwrap();
        assert_eq!(
            rows[0].as_ref().unwrap().value.as_ref(),
            columns(&[(1, Some(b"same")), (3, Some(b""))])
        );
        let mut scan = projected.scan(ScanRange {
            lower: Bound::Unbounded, upper: Bound::Unbounded, reverse: true, limit: 1,
        }).unwrap();
        assert_eq!(scan.next_with(|key, _, value| {
            assert_eq!(key, b"k");
            assert_eq!(value, columns(&[(1, Some(b"same")), (3, Some(b""))]));
        }).unwrap(), Some(()));
        assert!(scan.next().is_none());
    };
    verify(&db);
    db.checkpoint().unwrap();
    test_support::compact_history(&db, id);
    assert_eq!(read(&db, id, &old).unwrap(), initial);
    drop(old);
    drop(db);
    verify(&open(dir.path(), false));
}

#[test]
fn unflushed_column_delta_uses_resolved_predecessor_at_the_same_commit() {
    let dir = tempdir().unwrap();
    let db = open(dir.path(), true);
    let id = create(&db);
    test_support::set_memory_budget(&db, 0);
    let encode = |fields: &[(u32, &[u8])]| {
        let mut row = storage_row::Encoder::with_capacity(64);
        for &(column, value) in fields {
            row.push(column, Some(value)).unwrap();
        }
        row.finish()
    };
    let first = encode(&[(1, b"keep"), (2, b"first")]);
    let delta = encode(&[(2, b"last")]);
    let expected = encode(&[(1, b"keep"), (2, b"last")]);
    let tx = begin(&db);
    db.write(&tx, id, Mutation::put(b"k", &first)).unwrap();
    flush(&db, id);
    db.checkpoint().unwrap();
    let prior = test_support::flush_coverage(&db, id);
    db.write(&tx, id, Mutation::patch_columns(b"k", &delta, &first)).unwrap();
    db.commit(&tx).unwrap();
    test_support::plan_merge(&db, id, false).unwrap()();
    assert_eq!(test_support::flush_coverage(&db, id), prior);
    assert_eq!(latest(&db, id).unwrap(), expected);
    drop(db);
    let db = open(dir.path(), false);
    assert_eq!(latest(&db, id).unwrap(), expected);
    flush(&db, id);
    test_support::compact_history(&db, id);
    assert_eq!(latest(&db, id).unwrap(), expected);
}

#[test]
fn merge_plan_keeps_later_decisions_pending_across_reopen() {
    for commit in [false, true] {
        let dir = tempdir().unwrap();
        let db = open(dir.path(), true);
        let id = create(&db);
        test_support::set_memory_budget(&db, 0);
        let early = begin(&db);
        let late = begin(&db);
        db.write(&early, id, Mutation::put(b"a", b"early")).unwrap();
        db.write(&late, id, Mutation::put(b"k", b"late")).unwrap();
        flush(&db, id);
        db.checkpoint().unwrap();
        let through = test_support::flush_coverage(&db, id);
        db.commit(&early).unwrap();
        let run = test_support::plan_merge(&db, id, false).unwrap();
        let stale = test_support::plan_merge(&db, id, false).unwrap();
        if commit {
            db.commit(&late).unwrap();
        } else {
            db.abort(&late).unwrap();
        }
        run();
        stale();
        let expected = commit.then(|| b"late".to_vec());
        assert_eq!(latest(&db, id), expected);
        assert_eq!(test_support::flush_coverage(&db, id), through);
        drop(db);
        let db = open(dir.path(), false);
        assert_eq!(latest(&db, id), expected);
        test_support::plan_merge(&db, id, false).expect("late decision should still need resolution")();
        assert!(test_support::plan_merge(&db, id, false).is_none());
        assert_eq!(test_support::flush_coverage(&db, id), through);
        assert_eq!(latest(&db, id), expected);
        test_support::scrub(&db);
    }
}

#[test]
fn a_failed_manifest_publication_keeps_the_original_pending_run() {
    use std::sync::atomic::{AtomicBool, Ordering};

    struct FailPublication {
        store: kv_api::Store,
        fail: Arc<AtomicBool>,
    }

    impl kv_api::Backend for FailPublication {
        fn check_health(&self) -> kv_api::Result<()> {
            self.store.check_health()
        }

        fn snapshot(&self) -> kv_api::Result<kv_api::Snapshot> {
            self.store.snapshot()
        }

        fn begin(&self) -> kv_api::Result<kv_api::Transaction<'_>> {
            if self.fail.swap(false, Ordering::SeqCst) {
                return Err(kv_api::Error::TransactionAborted);
            }
            self.store.begin()
        }
    }

    let dir = tempdir().unwrap();
    let fail = Arc::new(AtomicBool::new(false));
    let directory = StorageDirectory::open(dir.path(), true).unwrap();
    let metadata = kv_api::Store::new(FailPublication {
        store: kv_api::Store::new(KVStore::open(dir.path().join("kv")).unwrap()),
        fail: Arc::clone(&fail),
    });
    let db = DatabaseStore::open_rows(directory, metadata).unwrap();
    let id = create(&db);
    test_support::set_memory_budget(&db, 0);
    let tx = begin(&db);
    db.write(&tx, id, Mutation::put(b"k", &[42; 96 * 1024])).unwrap();
    flush(&db, id);
    db.checkpoint().unwrap();
    db.commit(&tx).unwrap();
    let prior = test_support::flush_coverage(&db, id);
    fail.store(true, Ordering::SeqCst);
    assert!(test_support::try_merge(&db, id).is_err());
    assert!(!fail.load(Ordering::SeqCst));
    assert_eq!(latest(&db, id).unwrap(), [42; 96 * 1024]);
    drop(db);
    let db = open(dir.path(), false);
    test_support::plan_merge(&db, id, false).unwrap()();
    assert_eq!(test_support::flush_coverage(&db, id), prior);
    assert_eq!(latest(&db, id).unwrap(), [42; 96 * 1024]);
    test_support::scrub(&db);
}

#[test]
fn history_resolves_across_runs_without_flushing_new_writes() {
    for sweep in [false, true] {
        let dir = tempdir().unwrap();
        let mut db = open(dir.path(), true);
        let id = create(&db);
        test_support::set_memory_budget(&db, 0);
        let old = db.snapshot(None).unwrap();
        let tx = begin(&db);
        for value in [b"first".as_slice(), b"winner"] {
            db.write(&tx, id, Mutation::put(b"k", value)).unwrap();
            flush(&db, id);
        }
        db.checkpoint().unwrap();
        let through = test_support::flush_coverage(&db, id).unwrap();
        let commit = db.commit(&tx).unwrap();
        assert!(commit > through);
        // Retain both views in the WAL so recovery can reopen them after each rewrite.
        let before = NonZeroU64::MIN;
        let after = NonZeroU64::new(2).unwrap();
        let later = begin(&db);
        test_support::hold_snapshot(&db, &later, before, old.version());
        test_support::hold_snapshot(&db, &later, after, commit);
        db.write(&later, id, Mutation::put(b"z", b"resident")).unwrap();
        db.commit(&later).unwrap();
        drop(old);

        let check = |db: &DatabaseStore, snapshot: &Snapshot, has_later: bool| {
            assert_eq!(read(db, id, snapshot).unwrap(), b"winner");
            let reader = db.read(id, snapshot, None).unwrap();
            for reverse in [false, true] {
                let mut expected = vec![(b"k".as_slice(), b"winner".as_slice())];
                if has_later { expected.push((b"z", b"resident")); }
                if reverse { expected.reverse(); }
                let mut rows = reader.scan(ScanRange {
                    lower: Bound::Unbounded, upper: Bound::Unbounded, reverse, limit: usize::MAX,
                }).unwrap();
                for (key, value) in expected {
                    let (actual, row) = rows.next().unwrap().unwrap();
                    assert_eq!(actual, key);
                    assert_eq!(row.value.as_ref(), value);
                }
                assert!(rows.next().is_none());
            }
        };
        let check_views = |db: &DatabaseStore| {
            let old = test_support::held_snapshot(db, before).unwrap();
            let committed = test_support::held_snapshot(db, after).unwrap();
            assert_eq!(test_support::flush_coverage(db, id), Some(through));
            assert_eq!(read(db, id, &old), None);
            check(db, &committed, false);
            check(db, &db.snapshot(None).unwrap(), true);
        };
        // Two individual rewrites exercise mixed Pending/Resolved reads.
        for _ in 0..if sweep { 1 } else { 2 } {
            test_support::plan_merge(&db, id, sweep).expect("unfinished decision")();
            check_views(&db);
            drop(db);
            db = open(dir.path(), false);
            check_views(&db);
        }
        assert!(test_support::plan_merge(&db, id, false).is_none());
        let release = begin(&db);
        test_support::release_snapshot(&db, &release, before);
        test_support::release_snapshot(&db, &release, after);
        db.commit(&release).unwrap();
        test_support::compact_history(&db, id);
        drop(db);
        let db = open(dir.path(), false);
        check(&db, &db.snapshot(None).unwrap(), true);
        flush(&db, id);
        test_support::compact_history(&db, id);
        check(&db, &db.snapshot(None).unwrap(), true);
    }
}

#[test]
fn savepoint_and_final_decision_survive_independent_flushes_and_merges() {
    for commit in [false, true] {
        let dir = tempdir().unwrap();
        let db = open(dir.path(), true);
        let id = create(&db);
        test_support::set_memory_budget(&db, 0);
        let base = vec![7; 192 * 1024];
        put(&db, id, &base);
        db.checkpoint().unwrap();
        let old = db.snapshot(None).unwrap();
        let tx = begin(&db);
        db.write(&tx, id, Mutation::put(b"k", b"first")).unwrap();
        flush(&db, id);
        db.savepoint_named(&tx, b"before_discard").unwrap();
        db.write(&tx, id, Mutation::put(b"k", b"discard")).unwrap();
        flush(&db, id);
        db.rollback_to_named(&tx, b"before_discard").unwrap();
        db.write(&tx, id, Mutation::put(b"k", b"winner")).unwrap();
        flush(&db, id);
        // The highest sequence is undone. It must never win a partial rewrite.
        db.savepoint_named(&tx, b"keep_winner").unwrap();
        db.write(&tx, id, Mutation::put(b"k", b"discard_last")).unwrap();
        flush(&db, id);
        db.rollback_to_named(&tx, b"keep_winner").unwrap();
        db.checkpoint().unwrap();
        assert_eq!(latest(&db, id).unwrap(), base);
        if commit {
            db.commit(&tx).unwrap();
        } else {
            db.abort(&tx).unwrap();
        }
        let expected = if commit { b"winner".as_slice() } else { &base };
        db.checkpoint().unwrap();
        let deadline = Instant::now() + Duration::from_secs(10);
        while let Some(merge) = test_support::plan_merge(&db, id, false) {
            assert!(Instant::now() < deadline, "merge made no progress");
            merge();
            assert_eq!(latest(&db, id).unwrap(), expected);
            assert_eq!(read(&db, id, &old).unwrap(), base);
        }
        assert_eq!(latest(&db, id).unwrap(), expected);
        drop(old);
        test_support::compact_history(&db, id);
        drop(db);
        let db = open(dir.path(), false);
        assert_eq!(latest(&db, id).unwrap(), expected);
        test_support::scrub(&db);
    }
}

#[test]
fn a_lower_resident_threshold_wakes_writeback_before_the_next_timed_pass() {
    let dir = tempdir().unwrap();
    let db = Arc::new(open(dir.path(), true));
    let id = create(&db);
    put(&db, id, b"initial");
    let interval = Duration::from_secs(120);
    db.maintain_with_interval(0, interval).unwrap();
    let worker = db.start_maintenance("pressure", move || (interval, 2)).unwrap();
    // Reconfigure after the WAL callback was installed. A small write is
    // below both the normal WAL trigger and the default resident threshold.
    db.set_resident_pressure(NonZeroUsize::new(4096).unwrap());
    put(&db, id, &[1; 8192]);
    let version = put(&db, id, &[2; 8192]);
    let deadline = Instant::now() + Duration::from_secs(10);
    while !test_support::flush_coverage(&db, id).is_some_and(|through| through >= version) {
        assert!(Instant::now() < deadline, "pressure did not trigger writeback");
        thread::sleep(Duration::from_millis(5));
    }
    drop(worker);
    assert_eq!(latest(&db, id).unwrap(), [2; 8192]);
}

#[test]
fn foreground_commits_and_snapshot_reads_progress_during_background_flush() {
    let dir = tempdir().unwrap();
    let db = Arc::new(open(dir.path(), true));
    let id = create(&db);
    put(&db, id, b"original");
    let old = db.snapshot(None).unwrap();
    let worker = db
        .start_maintenance("test-maintenance", || (Duration::from_millis(10), 4))
        .unwrap();
    for n in 1..=4 {
        let version = put(&db, id, &[n; 1024]);
        let deadline = Instant::now() + Duration::from_secs(10);
        while !test_support::flush_coverage(&db, id).is_some_and(|through| through >= version) {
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
        test_support::set_memory_budget(&db, 0);
        let tx = begin(&db);
        for id in [left, right] {
            db.write(&tx, id, Mutation::put(b"k", &[42; 4096])).unwrap();
        }
        flush(&db, left);
        let phase = std::env::var(PHASE).unwrap();
        if phase != "one-flushed" && phase != "commit-partial" {
            db.checkpoint().unwrap();
        }
        if phase.starts_with("commit") {
            db.commit(&tx).unwrap();
            if phase == "commit-merged" {
                let prior = test_support::flush_coverage(&db, left);
                test_support::plan_merge(&db, left, false).unwrap()();
                assert_eq!(test_support::flush_coverage(&db, left), prior);
            }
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
        "commit-merged",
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
            for tablet in test_support::tablet_ids(&db) {
                if tablet == METADATA_TABLET {
                    continue;
                }
                let expected = phase.starts_with("commit").then(|| vec![42; 4096]);
                assert_eq!(latest(&db, tablet), expected, "{phase}");
                seen += 1;
            }
            assert_eq!(seen, 2);
            db.checkpoint().unwrap();
        }
    }
}

#[test]
fn projected_scans_preserve_selected_values_and_keys_across_blocks() {
    use storage_row::{Column, Encoder, Layout, StorageType};

    let dir = tempdir().unwrap();
    let db = open(dir.path(), true);
    let column = |id, storage_type| Column {
        id, storage_type, nullable: id == 18, added: 0, dropped: None, missing: None,
    };
    let layout = Layout::new(0, vec![
        column(16, StorageType::I64),
        column(17, StorageType::Bytes),
        column(18, StorageType::Bytes),
        column(19, StorageType::I64),
    ]).unwrap();
    let tx = begin(&db);
    let id = db.stage_create_tablet(&tx).unwrap().id();
    db.stage_layout(&tx, id, Some(&layout)).unwrap();
    db.commit(&tx).unwrap();

    let image = |n: u64, full: bool| {
        let mut row = Encoder::with_capacity(128);
        if full {
            row.push(17, Some(&[n as u8; 64])).unwrap();
        }
        let value: Option<&[u8]> = match n % 3 {
            0 => None,
            1 => Some(b""),
            _ => Some(b"present"),
        };
        row.push(18, value).unwrap();
        row.push(19, Some(&n.to_le_bytes())).unwrap();
        row.finish_image(0).unwrap()
    };
    let tx = begin(&db);
    for n in 0u64..512 {
        db.write(&tx, id, Mutation::put(&n.to_be_bytes(), &image(n, true))).unwrap();
    }
    db.commit(&tx).unwrap();
    drop(tx);
    // A raw scan must omit unselected fields even when a complete
    // immutable version is available in memory. Alternate pull styles
    // across an overlay page boundary before flushing the same data.
    {
        let snapshot = db.snapshot(None).unwrap();
        let reader = db.read(id, &snapshot, Some(&[18, 19])).unwrap();
        let mut rows = reader.scan(ScanRange {
            lower: Bound::Unbounded, upper: Bound::Unbounded, reverse: false, limit: 200,
        }).unwrap();
        for n in 0u64..200 {
            if n % 2 == 0 {
                let row = rows.next_with(|_, _, bytes| bytes.to_vec()).unwrap().unwrap();
                assert_eq!(row, image(n, false));
            } else {
                let (_, row) = rows.next().unwrap().unwrap();
                assert_eq!(&*row.value, image(n, false));
            }
        }
        assert!(rows.next().is_none());
    }
    flush(&db, id);
    db.checkpoint().unwrap();
    drop(db);

    let db = open(dir.path(), false);
    let snapshot = db.snapshot(None).unwrap();
    let reader = db.read(id, &snapshot, Some(&[18, 19])).unwrap();
    for reverse in [false, true] {
        let lower = 31u64.to_be_bytes();
        let upper = 384u64.to_be_bytes();
        let range = || ScanRange {
            lower: Bound::Excluded(&lower),
            upper: Bound::Included(&upper),
            reverse,
            limit: 200,
        };
        // Alternate projected and raw pulls on the same bounded snapshot.
        {
            use storage_row::{RowRead, RowScan};
            let mut scan = RowRead::scan(&reader, range()).unwrap();
            for i in 0..200u64 {
                let n = if reverse { 384 - i } else { 32 + i };
                if i % 17 == 0 {
                    let (key, bytes) = scan.next().unwrap().unwrap();
                    assert_eq!(key, n.to_be_bytes());
                    assert_eq!(&*bytes, image(n, false));
                    continue;
                }
                scan.next_for_decode(|key, input| {
                    assert_eq!(key, n.to_be_bytes());
                    let mut seen = Vec::new();
                    layout.visit_with_writer(input, Some(&[18, 19]), |id, v| {
                        seen.push((id, v.map(<[u8]>::to_vec)));
                        Some(())
                    }).unwrap();
                    let text: Option<&[u8]> = match n % 3 {
                        0 => None, 1 => Some(b""), _ => Some(b"present"),
                    };
                    assert_eq!(seen, [(18, text.map(<[u8]>::to_vec)), (19, Some(n.to_le_bytes().to_vec()))]);
                }).unwrap().unwrap();
            }
            assert!(scan.next().is_none());
        }
        let mut visited = 0u64;
        reader.scan(range()).unwrap().try_for_each_row(|key, _, value| {
            let n = if reverse { 384 - visited } else { 32 + visited };
            assert_eq!(key, n.to_be_bytes());
            assert_eq!(value, image(n, false));
            visited += 1;
            Ok::<_, engine::TabletError>(())
        }).unwrap();
        assert_eq!(visited, 200);
        let mut keys = reader.scan_keys(range()).unwrap();
        let mut rows = reader.scan(range()).unwrap();
        for i in 0u64..200 {
            let n = if reverse { 384 - i } else { 32 + i };
            assert_eq!(keys.next().unwrap().unwrap(), n.to_be_bytes());
            let (key, row) = rows.next().unwrap().unwrap();
            assert_eq!(key, n.to_be_bytes());
            assert_eq!(&*row.value, image(n, false));
        }
        assert!(keys.next().is_none());
        assert!(rows.next().is_none());
    }
}

#[test]
fn layout_visibility_follows_the_ddl_decision_across_checkpoint_and_replay() {
    use storage_row::{Column, Layout, StorageType};
    let dir = tempfile::tempdir().unwrap();
    let engine = open(dir.path(), true);
    let key = Column {
        id: 16,
        storage_type: StorageType::I64,
        nullable: false,
        added: 0,
        dropped: None,
        missing: None,
    };
    let mut image = storage_row::Encoder::with_capacity(32);
    image.push(storage_row::Layout::WRITER_XID, Some(&42_u32.to_le_bytes())).unwrap();
    let original = image.finish_image(0).unwrap();
    let mut fields = storage_row::Encoder::with_capacity(40);
    fields.push(17, Some(b"added")).unwrap();
    let image = fields.finish_image(1).unwrap();
    let first = Layout::new(0, vec![key.clone()]).unwrap();
    let next = Layout::new(
        1,
        vec![
            key,
            Column {
                id: 17,
                storage_type: StorageType::Bytes,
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
        let old = engine.snapshot(None).unwrap();
        test_support::set_memory_budget(&engine, 0);
        let insert = begin(&engine);
        engine.write(&insert, tablet, Mutation::put(b"old", &original)).unwrap();
        engine.commit(&insert).unwrap();
        for commit in [false, true] {
            let tx = begin(&engine);
            engine
                .stage_tablet_write_revision(&tx, tablet, std::num::NonZeroU64::new(2).unwrap())
                .unwrap();
            engine.stage_layout(&tx, tablet, Some(&next)).unwrap();
            let target = engine::WriteTarget { tablet, schema_version: NonZeroU64::new(2) };
            engine.write(&tx, target, Mutation::put(b"k", &image)).unwrap();
            flush(&engine, tablet);
            engine.checkpoint().unwrap();
            test_support::compact_history(&engine, tablet);
            assert_eq!(latest(&engine, tablet), None);
            assert_eq!(read(&engine, tablet, &engine.snapshot(Some(&tx)).unwrap()), Some(image.clone()));
            let live = || {
                engine
                    .physical_layout(tablet, &engine.snapshot(None).unwrap())
                    .unwrap()
                    .unwrap()
            };
            assert_eq!(live(), first);
            if commit {
                engine.commit(&tx).unwrap();
                assert_eq!(live(), next);
            } else {
                engine.abort(&tx).unwrap();
                assert_eq!(live(), first);
            }
            test_support::compact_history(&engine, tablet);
            assert_eq!(latest(&engine, tablet), commit.then(|| image.clone()));
        }
        assert_eq!(
            engine.physical_layout(tablet, &old).unwrap().unwrap(),
            first
        );
        tablet
    };
    drop(engine);
    let engine = open(dir.path(), false);
    let reads = engine::thread_block_reads();
    assert_eq!(latest(&engine, tablet), Some(image));
    let snapshot = engine.snapshot(None).unwrap();
    let rows = engine.read(tablet, &snapshot, None).unwrap().get_many(&[b"old"]).unwrap();
    assert_eq!(rows[0].as_ref().unwrap().value.as_ref(), original);
    assert!(engine::thread_block_reads() > reads);
    let stale = begin(&engine);
    let old_target = engine::WriteTarget {
        tablet,
        schema_version: NonZeroU64::new(1),
    };
    assert!(matches!(
        engine.write(&stale, old_target, Mutation::put(b"k", b"obsolete")),
        Err(engine::TabletError::Transaction(engine::TransactionError::Outcome(TxFailure::StaleSchema)))
    ));
    engine.abort(&stale).unwrap();
    let before_drop = engine.snapshot(None).unwrap();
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
            .physical_layout(tablet, &engine.snapshot(None).unwrap())
            .unwrap(),
        None
    );
}

#[test]
fn read_committed_insert_checks_newly_flushed_keys_during_a_statement() {
    let dir = tempdir().unwrap();
    let db = open(dir.path(), true);
    let id = create(&db);
    test_support::set_memory_budget(&db, 0);
    let tx = begin(&db);
    let statement = db.begin_statement(&tx).unwrap();
    db.write_in_statement(
        &tx,
        &statement,
        id.into(),
        Mutation::insert(b"before", b"1"),
    )
    .unwrap();

    // A checkpoint can advance the durable base beyond the snapshot taken
    // at statement start while a bulk writer is still streaming rows.
    put(&db, id, b"concurrent");
    db.checkpoint().unwrap();
    db.write_in_statement(&tx, &statement, id.into(), Mutation::insert(b"after", b"2"))
        .unwrap();
    let error = db
        .write_in_statement(&tx, &statement, id.into(), Mutation::insert(b"k", b"3"))
        .unwrap_err();
    assert!(
        matches!(
            error,
            engine::TabletError::Transaction(engine::TransactionError::Outcome(
                TxFailure::DuplicateKey { .. }
            ))
        ),
        "{error:?}"
    );
    db.end_statement(&tx, &statement, true).unwrap();
    db.commit(&tx).unwrap();
    let current = db.snapshot(None).unwrap();
    let rows = db
        .read(id, &current, None)
        .unwrap()
        .get_many(&[b"before", b"after", b"k"])
        .unwrap();
    assert!(rows[0].is_none() && rows[1].is_none());
    assert_eq!(&*rows[2].as_ref().unwrap().value, b"concurrent");
}

#[test]
fn pinned_root_keeps_two_sealed_indexes_and_releases_both_after_handoff() {
    let dir = tempdir().unwrap();
    let db = open(dir.path(), true);
    let id = create(&db);
    let baseline = test_support::resident_bytes(&db);
    put(&db, id, b"first");
    let snapshot = db.snapshot(None).unwrap();
    let pinned = db.read(id, &snapshot, None).unwrap();
    flush(&db, id);
    assert_eq!(test_support::frozen_count(&db, id), 1);
    put(&db, id, b"second");
    flush(&db, id);
    assert_eq!(test_support::frozen_count(&db, id), 2);
    assert_eq!(pinned.get_many(&[b"k"]).unwrap()[0].as_ref().unwrap().value.as_ref(), b"first");
    assert_eq!(latest(&db, id).unwrap(), b"second");
    drop((pinned, snapshot));
    test_support::flush_and_reclaim(&db, id, Instant::now() + Duration::from_secs(10));
    assert_eq!(test_support::frozen_count(&db, id), 0);
    assert_eq!(test_support::resident_bytes(&db), baseline);
    assert_eq!(latest(&db, id).unwrap(), b"second");
}

#[test]
fn workers_keep_the_pinned_reader_across_checkpoint() {
    let dir = tempdir().unwrap();
    let db = open(dir.path(), true);
    let id = create(&db);
    let read_across_checkpoint = |value: &[u8]| {
        put(&db, id, value);
        let snapshot = db.snapshot(None).unwrap();
        let reader = db.read(id, &snapshot, None).unwrap();
        let open_worker = reader.worker_factory();

        flush(&db, id);
        db.checkpoint().unwrap();
        let worker = open_worker().unwrap();
        for view in [&reader, &worker] {
            let rows = view.get_many(&[b"k"]).unwrap();
            assert_eq!(rows[0].as_ref().unwrap().value.as_ref(), value);
        }
        (reader, open_worker)
    };

    let (first, without_base) = read_across_checkpoint(b"first");
    drop(first);
    test_support::flush_and_reclaim(&db, id, Instant::now() + Duration::from_secs(10));
    db.checkpoint().unwrap();

    // The second reader still needs the first root after its rows leave memory.
    let (_second, _) = read_across_checkpoint(b"second");
    assert!(matches!(
        without_base(),
        Err(engine::TabletError::Transaction(engine::TransactionError::Internal(_)))
    ));
}

#[test]
fn snapshot_range_resolves_flushed_statements_before_applying_the_limit() {
    let dir = tempdir().unwrap();
    let db = open(dir.path(), true);
    let id = create(&db);
    test_support::set_memory_budget(&db, 0);
    let tx = begin(&db);
    for key in [b"a", b"b", b"c", b"d", b"e"] {
        db.write(&tx, id, Mutation::put(key, key)).unwrap();
    }
    db.commit(&tx).unwrap();
    flush(&db, id);
    let old = db.snapshot(None).unwrap();
    let tx = begin(&db);
    db.write(&tx, id, Mutation::put(b"b", b"first")).unwrap();
    flush(&db, id);
    db.write(&tx, id, Mutation::put(b"b", b"last")).unwrap();
    db.write(&tx, id, Mutation::delete_row(b"c", Some(b"c"), b"c")).unwrap();
    flush(&db, id);
    db.savepoint_named(&tx, b"s").unwrap();
    db.write(&tx, id, Mutation::put(b"c", b"undone")).unwrap();
    flush(&db, id);
    db.rollback_to_named(&tx, b"s").unwrap();
    let scan = |snapshot: &Snapshot, reverse| {
        let mut rows = db.read(id, snapshot, None).unwrap().scan(ScanRange {
            lower: Bound::Excluded(b"a"),
            upper: Bound::Excluded(b"e"),
            reverse,
            limit: 2,
        }).unwrap();
        let mut values = Vec::new();
        while let Some(value) = rows.next_with(|_, _, value| value.to_vec()).unwrap() {
            values.push(value);
        }
        values
    };
    assert_eq!(scan(&db.snapshot(Some(&tx)).unwrap(), false), [b"last".to_vec(), b"d".to_vec()]);
    db.commit(&tx).unwrap();
    let now = db.snapshot(None).unwrap();
    assert_eq!(scan(&old, true), [b"d", b"c"]);
    assert_eq!(scan(&old, false), [b"b", b"c"]);
    assert_eq!(scan(&now, true), [b"d".to_vec(), b"last".to_vec()]);
    assert_eq!(scan(&now, false), [b"last".to_vec(), b"d".to_vec()]);
}

#[test]
fn published_pending_versions_keep_conflicts_and_savepoints_without_frozen_indexes() {
    let dir = tempdir().unwrap();
    let db = open(dir.path(), true);
    let id = create(&db);
    test_support::set_memory_budget(&db, 0);
    let owner = begin(&db);
    db.write(&owner, id, Mutation::put(b"k", b"keep")).unwrap();
    flush(&db, id);
    db.savepoint_named(&owner, b"keep").unwrap();
    for n in 1..=5 {
        db.write(&owner, id, Mutation::put(b"k", &[n; 4096])).unwrap();
        flush(&db, id);
        assert_eq!(test_support::frozen_count(&db, id), 0);
        assert_eq!(latest(&db, id), None);
    }
    let rival = begin(&db);
    let statement = db.begin_statement(&rival).unwrap();
    assert!(matches!(
        db.write_in_statement(&rival, &statement, id.into(), Mutation::put(b"k", b"conflict")),
        Err(engine::TabletError::Transaction(engine::TransactionError::Outcome(TxFailure::Conflict)))
    ));
    db.end_statement(&rival, &statement, true).unwrap();
    db.abort(&rival).unwrap();
    db.rollback_to_named(&owner, b"keep").unwrap();
    assert_eq!(read(&db, id, &db.snapshot(Some(&owner)).unwrap()).unwrap(), b"keep");
    db.commit(&owner).unwrap();
    db.checkpoint().unwrap();
    drop(db);
    let db = open(dir.path(), false);
    assert_eq!(latest(&db, id).unwrap(), b"keep");
}

#[test]
fn buffered_writer_spans_physical_cuts_without_advancing_redo_coverage() {
    let dir = tempdir().unwrap();
    let db = open(dir.path(), true);
    let id = create(&db);
    let tx = begin(&db);
    db.write(&tx, id, Mutation::put(b"k", b"buffered")).unwrap();
    let other = begin(&db);
    db.write(&other, id, Mutation::put(b"other", b"durable")).unwrap();
    db.commit(&other).unwrap();
    flush(&db, id);
    assert_eq!(latest(&db, id), None);
    assert_eq!(read(&db, id, &db.snapshot(Some(&tx)).unwrap()).unwrap(), b"buffered");
    db.checkpoint().unwrap();
    db.write(&tx, id, Mutation::put(b"tail", b"end")).unwrap();
    db.commit(&tx).unwrap();
    drop(db);
    let db = open(dir.path(), false);
    let view = db.snapshot(None).unwrap();
    let values = db.read(id, &view, None).unwrap().get_many(&[b"k", b"other", b"tail"]).unwrap();
    let bytes = values.iter().map(|row| row.as_ref().unwrap().value.as_ref()).collect::<Vec<_>>();
    assert_eq!(bytes, [b"buffered".as_slice(), b"durable", b"end"]);
}

#[test]
fn a_stalled_tablet_bounds_writes_without_blocking_rollback_or_other_tablets() {
    let dir = tempdir().unwrap();
    let db = open(dir.path(), true);
    let id = create(&db);
    let other = create(&db);
    db.set_resident_pressure(NonZeroUsize::MIN);
    put(&db, id, b"a");
    let snapshot = db.snapshot(None).unwrap();
    let old = db.read(id, &snapshot, None).unwrap();
    flush(&db, id);
    put(&db, id, b"b");
    flush(&db, id);
    let writer = begin(&db);
    let error = db.write(&writer, id, Mutation::put(b"k", b"rejected")).unwrap_err();
    assert_eq!(error.to_string(), "tablet transaction failure: transaction resources exhausted");
    db.abort(&writer).unwrap();
    put(&db, other, b"ok");
    assert_eq!(latest(&db, other).unwrap(), b"ok");
    assert_eq!(latest(&db, id).unwrap(), b"b");
    drop((old, snapshot));
    test_support::flush_and_reclaim(&db, id, Instant::now() + Duration::from_secs(10));
    put(&db, id, b"resumed");
    assert_eq!(latest(&db, id).unwrap(), b"resumed");
}

#[test]
fn a_decision_without_more_tablet_redo_releases_published_identities() {
    let dir = tempdir().unwrap();
    let db = open(dir.path(), true);
    let id = create(&db);
    // Isolate the user tablet's memory from the new topology row.
    flush(&db, METADATA_TABLET);
    test_support::set_memory_budget(&db, 0);
    let baseline = test_support::resident_bytes(&db);
    let tx = begin(&db);
    db.write(&tx, id, Mutation::put(b"k", b"pending")).unwrap();
    db.checkpoint().unwrap();
    let covered = test_support::flush_coverage(&db, id).unwrap();
    let old = db.snapshot(None).unwrap();
    let version = db.commit(&tx).unwrap();
    assert!(version > covered);
    db.maintain(0).unwrap();
    assert_eq!(read(&db, id, &old), None);
    drop(old);
    db.maintain(0).unwrap();
    assert_eq!(latest(&db, id).unwrap(), b"pending");
    assert_eq!(test_support::flush_coverage(&db, id), Some(covered));
    assert_eq!(test_support::resident_bytes(&db), baseline);
}

#[test]
fn a_write_blocks_retirement_and_rollback_revokes_private_roots() {
    let dir = tempdir().unwrap();
    let db = open(dir.path(), true);
    let live = create(&db);
    db.checkpoint().unwrap();
    let writer = begin(&db);
    db.write(&writer, live, Mutation::put(b"k", b"value")).unwrap();
    let ddl = begin(&db);
    assert!(db.stage_retire_tablets(&ddl, &[live]).is_err());
    db.abort(&ddl).unwrap();
    db.commit(&writer).unwrap();

    let ddl = begin(&db);
    db.stage_retire_tablets(&ddl, &[live]).unwrap();
    let writer = begin(&db);
    assert!(matches!(
        db.write(&writer, live, Mutation::put(b"k", b"conflict")),
        Err(engine::TabletError::Transaction(engine::TransactionError::Outcome(TxFailure::Conflict)))
    ));
    db.abort(&writer).unwrap();
    db.abort(&ddl).unwrap();
    assert_eq!(latest(&db, live).unwrap(), b"value");

    let tx = begin(&db);
    db.savepoint_named(&tx, b"before").unwrap();
    let private = db.stage_create_tablet(&tx).unwrap().id();
    db.write(&tx, private, Mutation::put(b"k", b"private")).unwrap();
    assert_eq!(read(&db, private, &db.snapshot(Some(&tx)).unwrap()).unwrap(), b"private");
    db.rollback_to_named(&tx, b"before").unwrap();
    assert!(matches!(
        db.read(private, &db.snapshot(Some(&tx)).unwrap(), None),
        Err(engine::TabletError::UnregisteredTablet(_))
    ));
    assert!(matches!(
        db.write(&tx, private, Mutation::put(b"k", b"stale")),
        Err(engine::TabletError::Transaction(engine::TransactionError::Outcome(TxFailure::StaleWrite)))
    ));
    db.abort(&tx).unwrap();
}

#[test]
fn checkpoint_before_create_commit_keeps_private_redo() {
    let dir = tempdir().unwrap();
    let db = open(dir.path(), true);
    let tx = begin(&db);
    let id = db.stage_create_tablet(&tx).unwrap().id();
    let payload = vec![7; 256 * 1024];
    let before = test_support::wal_position(&db);
    db.write(&tx, id, Mutation::put(b"k", &payload)).unwrap();
    // Large writes can return at WAL admission. Require the spill to become
    // checkpointable while the creating transaction is still uncommitted.
    let deadline = Instant::now() + Duration::from_secs(10);
    while test_support::wal_position(&db).1 <= before.1 {
        assert!(Instant::now() < deadline, "private redo never reached the applied WAL prefix");
        thread::sleep(Duration::from_millis(1));
    }
    test_support::checkpoint_without_flush(&db);
    db.commit(&tx).unwrap();
    drop(db);
    let db = open(dir.path(), false);
    assert_eq!(latest(&db, id).as_deref(), Some(payload.as_slice()));
}

#[test]
fn catalog_reservations_skip_wal_on_hits_and_expire_with_the_root() {
    use catalog_storage::Edit;

    let dir = tempdir().unwrap();
    let db = open(dir.path(), true);
    let id = catalog_storage::database_metadata(5);
    let tx = begin(&db);
    db.stage_roots(&tx, &[id]).unwrap();
    db.commit(&tx).unwrap();
    let tx = begin(&db);
    let edit = db.catalog_transaction(&tx);
    let reserve = || edit.reserve_oids(5, NonZeroU64::MIN, 100);
    let before = test_support::wal_position(&db);
    assert_eq!(reserve().unwrap(), Some(1..2));
    let reserved = test_support::wal_position(&db);
    assert!(reserved.1 > before.1);
    assert_eq!(reserve().unwrap(), Some(2..3));
    assert_eq!(test_support::wal_position(&db), reserved);
    db.abort(&tx).unwrap();

    let tx = begin(&db);
    db.stage_retire_tablets(&tx, &[id]).unwrap();
    db.commit(&tx).unwrap();
    test_support::advance_history_floor(&db, db.snapshot(None).unwrap().version());
    test_support::checkpoint_without_flush(&db);
    test_support::reclaim_retired(&db);
    assert!(!test_support::retirement_pending(&db));

    let tx = begin(&db);
    assert!(db.catalog_transaction(&tx).reserve_oids(5, NonZeroU64::MIN, 100).is_err());
    db.abort(&tx).unwrap();
}

#[test]
fn retirement_finishes_even_when_other_tablets_need_older_redo() {
    let dir = tempdir().unwrap();
    let db = open(dir.path(), true);
    let keep = create(&db);
    let retired = create(&db);
    let tx = begin(&db);
    db.write(&tx, keep, Mutation::put(b"k", b"live")).unwrap();
    db.write(&tx, retired, Mutation::put(b"k", b"obsolete")).unwrap();
    db.commit(&tx).unwrap();
    let tx = begin(&db);
    db.stage_retire_tablets(&tx, &[retired]).unwrap();
    db.commit(&tx).unwrap();
    let floor = db.snapshot(None).unwrap().version();
    test_support::advance_history_floor(&db, floor);
    test_support::checkpoint_without_flush(&db);
    assert!(test_support::retirement_pending(&db));
    test_support::reclaim_retired(&db);
    assert!(!test_support::retirement_pending(&db));
    test_support::checkpoint_without_flush(&db);
    let expected = test_support::resident_bytes(&db);
    drop(db);

    let db = open(dir.path(), false);
    assert_eq!(latest(&db, keep).unwrap(), b"live");
    assert!(!test_support::retirement_pending(&db));
    assert_eq!(test_support::resident_bytes(&db), expected);
    let tx = begin(&db);
    assert!(matches!(
        db.write(&tx, retired, Mutation::put(b"k", b"stale")),
        Err(engine::TabletError::Transaction(engine::TransactionError::Outcome(TxFailure::StaleWrite)))
    ));
    db.abort(&tx).unwrap();
}

#[test]
fn retirement_retries_after_restart_and_drains_a_batch() {
    let dir = tempdir().unwrap();
    let db = open(dir.path(), true);
    let tx = begin(&db);
    let ids: Vec<_> = (0..16).map(|_| db.stage_create_tablet(&tx).unwrap().id()).collect();
    db.commit(&tx).unwrap();
    put(&db, ids[0], b"flushed");
    db.checkpoint().unwrap();
    let tx = begin(&db);
    db.stage_retire_tablets(&tx, &ids).unwrap();
    db.commit(&tx).unwrap();
    let floor = db.snapshot(None).unwrap().version();
    test_support::advance_history_floor(&db, floor);
    db.checkpoint().unwrap();
    test_support::reclaim_retired(&db);
    assert!(test_support::tablet_ids(&db).iter().all(|id| *id == METADATA_TABLET));
    // Lose the in-memory completion before it is checkpointed. Some roots had
    // SSTables, others were empty, and every deletion must be safe to repeat.
    drop(db);
    let db = open(dir.path(), false);
    assert!(test_support::retirement_pending(&db));
    test_support::reclaim_retired(&db);
    assert!(!test_support::retirement_pending(&db));
    db.checkpoint().unwrap();
    drop(db);
    let db = open(dir.path(), false);
    assert!(!test_support::retirement_pending(&db));
    assert!(db.live_tablets().unwrap().is_empty());
}

#[test]
fn retiring_a_large_tablet_releases_all_resident_versions_after_the_last_reader() {
    let dir = tempdir().unwrap();
    let db = open(dir.path(), true);
    let id = create(&db);
    // Isolate the user tablet's memory from the new topology row.
    flush(&db, METADATA_TABLET);
    let before = test_support::resident_bytes(&db);
    let keys: Vec<_> = (0u64..8192).map(u64::to_be_bytes).collect();
    let rows = keys.iter().map(|key| Mutation::put(key, b"data"));
    let tx = begin(&db);
    write_rows(&db, &tx, id, rows);
    db.commit(&tx).unwrap();
    let snapshot = db.snapshot(None).unwrap();
    let tx = begin(&db);
    db.stage_retire_tablets(&tx, &[id]).unwrap();
    db.commit(&tx).unwrap();
    let floor = db.snapshot(None).unwrap().version();
    test_support::advance_history_floor(&db, floor);
    test_support::checkpoint_without_flush(&db);
    test_support::reclaim_retired(&db);
    let reader = db.read(id, &snapshot, None).unwrap();
    assert_eq!(&*reader.get_many(&[&keys[0]]).unwrap()[0].as_ref().unwrap().value, b"data");
    drop(reader);
    drop(snapshot);

    // Only now may eviction also release the DROP metadata versions.
    flush(&db, METADATA_TABLET);
    test_support::checkpoint_without_flush(&db);
    assert!(test_support::resident_bytes(&db) > before);
    test_support::reclaim_retired(&db);
    assert_eq!(test_support::resident_bytes(&db), before);
    assert!(!test_support::retirement_pending(&db));
}

#[test]
fn a_physical_root_pinned_during_retirement_cannot_expose_dropped_rows() {
    let dir = tempdir().unwrap();
    let db = open(dir.path(), true);
    let id = create(&db);
    put(&db, id, b"obsolete");
    db.checkpoint().unwrap();
    let tx = begin(&db);
    db.stage_retire_tablets(&tx, &[id]).unwrap();
    db.commit(&tx).unwrap();
    let snapshot = db.snapshot(None).unwrap();
    test_support::advance_history_floor(&db, snapshot.version());
    db.checkpoint().unwrap();
    match test_support::read_during_retirement(&db, id, &snapshot) {
        Ok(read) => assert!(read.get_many(&[b"k"]).unwrap()[0].is_none()),
        Err(engine::TabletError::UnregisteredTablet(missing)) => assert_eq!(missing, id),
        Err(err) => panic!("{err}"),
    }
}

#[test]
fn idle_retirement_batches_share_a_completion_checkpoint() {
    let dir = tempdir().unwrap();
    let db = open(dir.path(), true);
    let tx = begin(&db);
    let ids: Vec<_> = (0..150).map(|_| db.stage_create_tablet(&tx).unwrap().id()).collect();
    db.commit(&tx).unwrap();
    let tx = begin(&db);
    db.stage_retire_tablets(&tx, &ids).unwrap();
    db.commit(&tx).unwrap();
    let floor = db.snapshot(None).unwrap().version();
    // A WAL advance (including a segment switch) warrants its own checkpoint.
    // Only the final batch needs another one when the WAL stays idle.
    let mut previous = None;
    let mut idle_checkpoints = 0;
    for _ in 0..10 {
        let position = test_support::wal_position(&db);
        let published = db.maintain(floor).unwrap().is_some();
        if previous == Some(position) && published {
            idle_checkpoints += 1;
        }
        previous = Some(position);
    }
    assert!(test_support::tablet_ids(&db).iter().all(|id| *id == METADATA_TABLET));
    assert_eq!(idle_checkpoints, 1);
    drop(db);
    let db = open(dir.path(), false);
    assert!(!test_support::retirement_pending(&db));
    assert!(db.live_tablets().unwrap().is_empty());
}

#[derive(Default)]
struct MetadataCalls {
    begins: AtomicUsize,
    snapshots: AtomicUsize,
}

struct CountingMetadata {
    store: kv_api::Store,
    calls: Arc<MetadataCalls>,
}

fn open_counted(root: &Path) -> (DatabaseStore, Arc<MetadataCalls>) {
    let directory = StorageDirectory::open(root, true).unwrap();
    let calls = Arc::new(MetadataCalls::default());
    let metadata = CountingMetadata {
        store: kv_api::Store::new(KVStore::open(root.join("kv")).unwrap()),
        calls: calls.clone(),
    };
    let db = DatabaseStore::open_rows(directory, kv_api::Store::new(metadata)).unwrap();
    (db, calls)
}

impl kv_api::Backend for CountingMetadata {
    fn check_health(&self) -> kv_api::Result<()> {
        self.store.check_health()
    }

    fn snapshot(&self) -> kv_api::Result<kv_api::Snapshot> {
        self.calls.snapshots.fetch_add(1, Ordering::Relaxed);
        self.store.snapshot()
    }

    fn begin(&self) -> kv_api::Result<kv_api::Transaction<'_>> {
        self.calls.begins.fetch_add(1, Ordering::Relaxed);
        self.store.begin()
    }
}

#[test]
fn private_tablet_reads_and_inserts_do_not_reopen_metadata() {
    let dir = tempdir().unwrap();
    let (db, calls) = open_counted(dir.path());
    let tx = begin(&db);
    let id = db.stage_create_tablet(&tx).unwrap().id();
    let before = calls.snapshots.load(Ordering::Relaxed);
    db.write(&tx, id, Mutation::insert(b"k", b"private")).unwrap();
    for i in 0u64..32 {
        db.write(&tx, id, Mutation::insert(&i.to_be_bytes(), b"data")).unwrap();
    }
    assert_eq!(read(&db, id, &db.snapshot(Some(&tx)).unwrap()).unwrap(), b"private");
    assert!(matches!(
        db.write(&tx, id, Mutation::insert(b"k", b"duplicate")),
        Err(engine::TabletError::Transaction(engine::TransactionError::Outcome(
            TxFailure::DuplicateKey { .. }
        )))
    ));
    assert_eq!(calls.snapshots.load(Ordering::Relaxed), before);
    assert!(matches!(
        db.read(id, &db.snapshot(None).unwrap(), None),
        Err(engine::TabletError::UnregisteredTablet(_))
    ));
    let kv_before = calls.begins.load(Ordering::Relaxed);
    db.commit(&tx).unwrap();
    assert_eq!(calls.begins.load(Ordering::Relaxed), kv_before);
    let reservation = begin(&db);
    let ids = db.reserve_row_ids(&reservation, id, NonZeroU64::MIN, None).unwrap();
    assert_eq!(ids, 1..2);
    assert_eq!(calls.begins.load(Ordering::Relaxed), kv_before);
    db.abort(&reservation).unwrap();
    assert_eq!(latest(&db, id).unwrap(), b"private");

    // A warmed, published tablet also reuses its view across ordinary inserts.
    let tx = begin(&db);
    let before = calls.snapshots.load(Ordering::Relaxed);
    for i in 32u64..64 {
        db.write(&tx, id, Mutation::insert(&i.to_be_bytes(), b"data")).unwrap();
    }
    assert_eq!(calls.snapshots.load(Ordering::Relaxed), before);
    db.commit(&tx).unwrap();
}

#[test]
fn staged_creation_cannot_hide_a_published_root_after_restart() {
    let dir = tempdir().unwrap();
    let db = open(dir.path(), true);
    let id = create(&db);
    put(&db, id, b"published");
    db.checkpoint().unwrap();
    drop(db);
    let db = open(dir.path(), false);
    let tx = begin(&db);
    db.stage_roots(&tx, &[id]).unwrap();
    assert_eq!(read(&db, id, &db.snapshot(Some(&tx)).unwrap()).unwrap(), b"published");
    assert!(matches!(
        db.write(&tx, id, Mutation::insert(b"k", b"duplicate")),
        Err(engine::TabletError::Transaction(engine::TransactionError::Outcome(
            TxFailure::DuplicateKey { .. }
        )))
    ));
    db.abort(&tx).unwrap();
}

#[test]
fn retirement_releases_frozen_and_active_generations_after_a_pinned_read() {
    let dir = tempdir().unwrap();
    let db = open(dir.path(), true);
    let id = create(&db);
    // Isolate the user tablet's memory from the new topology row.
    flush(&db, METADATA_TABLET);
    let baseline = test_support::resident_bytes(&db);
    put(&db, id, b"first");
    let snapshot = db.snapshot(None).unwrap();
    let reader = db.read(id, &snapshot, None).unwrap();
    flush(&db, id);
    put(&db, id, b"second");
    flush(&db, id);
    put(&db, id, b"active");
    assert_eq!(test_support::frozen_count(&db, id), 2);

    let tx = begin(&db);
    db.stage_retire_tablets(&tx, &[id]).unwrap();
    db.commit(&tx).unwrap();
    test_support::advance_history_floor(&db, db.snapshot(None).unwrap().version());
    test_support::checkpoint_without_flush(&db);
    test_support::reclaim_retired(&db);
    assert_eq!(&*reader.get_many(&[b"k"]).unwrap()[0].as_ref().unwrap().value, b"first");
    drop((reader, snapshot));

    // Only now may eviction also release the DROP metadata versions.
    flush(&db, METADATA_TABLET);
    test_support::checkpoint_without_flush(&db);
    test_support::reclaim_retired(&db);
    assert_eq!(test_support::resident_bytes(&db), baseline);
    // Roots containing SSTables are unlinked before their metadata is removed.
    assert!(!test_support::tablet_ids(&db).contains(&id));
    test_support::reclaim_retired(&db);
    assert_eq!(test_support::resident_bytes(&db), baseline);
    assert!(!test_support::retirement_pending(&db));
}

#[test]
fn concurrent_inserts_survive_rotation_and_a_late_decision_without_new_redo() {
    let dir = tempdir().unwrap();
    let db = Arc::new(open(dir.path(), true));
    let id = create(&db);
    test_support::set_memory_budget(&db, 0);
    let tx = begin(&db);
    db.write(&tx, id, Mutation::put(b"k", b"winner")).unwrap();
    db.savepoint_named(&tx, b"keep").unwrap();
    db.write(&tx, id, Mutation::put(b"k", b"discard")).unwrap();
    flush(&db, id);
    let initial = test_support::flush_coverage(&db, id).unwrap();
    let old = db.snapshot(None).unwrap();
    let worker = db
        .start_maintenance("concurrent-inserts", || (Duration::from_millis(2), 4))
        .unwrap();
    let keys = (0u32..256).map(u32::to_be_bytes).collect::<Vec<_>>();
    thread::scope(|scope| {
        for chunk in keys.chunks(64) {
            let db = &db;
            scope.spawn(move || {
                for key in chunk {
                    let writer = begin(db);
                    db.write(&writer, id, Mutation::put(key, key)).unwrap();
                    db.commit(&writer).unwrap();
                }
            });
        }
    });
    // A flush can include the last row before its commit decision. The decision
    // does not dirty the tablet again, so wait for row redo, not the commit SCN.
    let deadline = Instant::now() + Duration::from_secs(10);
    while test_support::has_uncovered_redo(&db, id) {
        assert!(Instant::now() < deadline, "maintenance did not cover the inserts");
        thread::sleep(Duration::from_millis(5));
    }
    drop(worker);
    db.rollback_to_named(&tx, b"keep").unwrap();
    let decision = db.commit(&tx).unwrap();
    let through = test_support::flush_coverage(&db, id).unwrap();
    assert!(initial < through && through < decision);
    assert_eq!(read(&db, id, &old), None);
    assert_eq!(latest(&db, id).unwrap(), b"winner");
    drop(old);
    test_support::checkpoint_without_flush(&db);
    drop(db);

    let lookup = keys.iter().map(|key| key.as_slice()).collect::<Vec<_>>();
    for _ in 0..2 {
        let db = open(dir.path(), false);
        assert_eq!(latest(&db, id).unwrap(), b"winner");
        let view = db.snapshot(None).unwrap();
        let rows = db.read(id, &view, None).unwrap().get_many(&lookup).unwrap();
        assert_eq!(rows.len(), keys.len());
        for (row, key) in rows.iter().zip(&keys) {
            assert_eq!(row.as_ref().unwrap().value.as_ref(), key);
        }
        drop(view);
        db.checkpoint().unwrap();
        test_support::compact_history(&db, id);
        test_support::scrub(&db);
    }
}

#[test]
fn publication_behind_a_visible_commit_preserves_the_row_across_recovery() {
    for checkpoint in [false, true] {
        let dir = tempdir().unwrap();
        let db = open(dir.path(), true);
        test_support::set_memory_budget(&db, 0);
        let id = create(&db);
        let other = create(&db);
        put(&db, id, b"original");
        db.checkpoint().unwrap();
        let old = db.snapshot(None).unwrap();
        put(&db, other, b"independent");
        let tx = begin(&db);
        db.write(&tx, id, Mutation::put(b"k", b"winner")).unwrap();

        let resume = test_support::delay_wal_application(&db);
        let cut = test_support::wal_position(&db).0;
        let commit = db.commit(&tx).unwrap();
        assert!(commit > cut);
        flush(&db, other);
        flush(&db, id);
        assert_eq!(test_support::flush_coverage(&db, id), Some(cut));
        assert_eq!(test_support::flush_coverage(&db, other), Some(cut));
        assert_eq!(read(&db, id, &old).unwrap(), b"original");
        assert_eq!(latest(&db, id).unwrap(), b"winner");
        resume();
        drop(old);
        if checkpoint {
            test_support::checkpoint_without_flush(&db);
        }
        drop(db);

        for _ in 0..2 {
            let db = open(dir.path(), false);
            assert_eq!(latest(&db, id).unwrap(), b"winner");
            assert_eq!(latest(&db, other).unwrap(), b"independent");
            db.checkpoint().unwrap();
            test_support::compact_history(&db, id);
            test_support::scrub(&db);
        }
    }
}

#[test]
fn virtual_base_survives_a_row_free_checkpoint_and_materializes_on_flush() {
    let dir = tempdir().unwrap();
    let db = open(dir.path(), true);
    let id = create(&db);
    db.checkpoint().unwrap();
    drop(db);
    let db = open(dir.path(), false);
    assert_eq!(latest(&db, id), None);
    put(&db, id, b"durable");
    drop(db);
    let db = open(dir.path(), false);
    assert_eq!(latest(&db, id).unwrap(), b"durable");
    flush(&db, id);
    db.checkpoint().unwrap();
    drop(db);
    let db = open(dir.path(), false);
    assert_eq!(latest(&db, id).unwrap(), b"durable");
    assert!(test_support::flush_coverage(&db, id).is_some());
}

#[test]
fn lifecycle_and_schema_rows_follow_snapshot_commit_and_recovery() {
    use transaction::MetadataKey;
    let dir = tempdir().unwrap();
    let db = open(dir.path(), true);
    let tx = begin(&db);
    let id = db.stage_create_tablet(&tx).unwrap().id();
    db.write(&tx, id, Mutation::put(b"k", b"inserted")).unwrap();
    let keys = [MetadataKey::Tablet(id).encode(), MetadataKey::WriteSchema(id).encode()];
    let lookup = |db: &DatabaseStore, snapshot: &Snapshot| {
        db.read(METADATA_TABLET, snapshot, None).unwrap().get_many(&[&keys[0], &keys[1]])
            .unwrap().into_iter().map(|value| value.map(|row| row.value.to_vec())).collect::<Vec<_>>()
    };
    let old = db.snapshot(None).unwrap();
    db.commit(&tx).unwrap();
    assert_eq!(lookup(&db, &old), [None, None]);
    drop(old);
    let tx = begin(&db);
    db.stage_tablet_write_revision(&tx, id, NonZeroU64::new(7).unwrap()).unwrap();
    db.commit(&tx).unwrap();
    let expected = [Some(vec![1]), Some(7u64.to_be_bytes().to_vec())];
    assert_eq!(lookup(&db, &db.snapshot(None).unwrap()), expected);
    // Physical metadata may be newer than the last transaction checkpoint.
    flush(&db, METADATA_TABLET);
    drop(db);
    let db = open(dir.path(), false);
    let saved = db.snapshot(None).unwrap();
    assert_eq!(lookup(&db, &saved), expected);
    assert_eq!(latest(&db, id).unwrap(), b"inserted");
    let tx = begin(&db);
    db.stage_retire_tablets(&tx, &[id]).unwrap();
    db.commit(&tx).unwrap();
    assert_eq!(lookup(&db, &saved), expected);
    assert_eq!(lookup(&db, &db.snapshot(None).unwrap()), [None, None]);
    drop(saved);
    db.checkpoint().unwrap();
    drop(db);
    let db = open(dir.path(), false);
    assert_eq!(lookup(&db, &db.snapshot(None).unwrap()), [None, None]);
    assert!(!db.live_tablets().unwrap().contains(&id));
}

#[test]
fn reservation_is_independent_of_the_allocating_snapshot_and_survives_recycling() {
    let dir = tempdir().unwrap();
    let db = open(dir.path(), true);
    let id = create(&db);
    let tx = db.begin(Isolation::RepeatableRead, false).unwrap();
    let snapshot = db.snapshot(Some(&tx)).unwrap();
    let count = NonZeroU64::new(5).unwrap();
    assert_eq!(db.reserve_row_ids(&tx, id, count, None).unwrap(), 1..6);
    assert_eq!(db.reserve_row_ids(&tx, id, count, None).unwrap(), 6..11);
    db.abort(&tx).unwrap();
    drop(snapshot);
    db.checkpoint().unwrap();
    drop(db);
    let db = open(dir.path(), false);
    let tx = begin(&db);
    assert_eq!(db.reserve_row_ids(&tx, id, count, None).unwrap(), 11..16);
    db.abort(&tx).unwrap();
}

#[test]
fn losing_a_published_root_must_not_turn_a_tablet_into_an_empty_one() {
    let dir = tempdir().unwrap();
    let db = open(dir.path(), true);
    let id = create(&db);
    put(&db, id, b"must not disappear");
    db.checkpoint().unwrap();
    assert!(test_support::flush_coverage(&db, id).is_some());
    drop(db);

    // Fault injection in a private image. Preserve its SSTables and checkpoint
    // but remove the published coverage record (Root = 0, big-endian ID).
    let kv = kv_api::Store::new(KVStore::open_existing(dir.path().join("kv")).unwrap());
    let mut key = [0; 9];
    key[1..].copy_from_slice(&id.0.to_be_bytes());
    let mut damage = kv.begin().unwrap();
    assert!(damage.delete(&key).unwrap());
    damage.commit().unwrap();
    drop(kv);
    assert!(try_open(dir.path(), false).is_err());
}

// Both instances bootstrap locally. Transfer the complete WAL before
// recycling without copying the source KV or its SSTables.
fn recover_from_wal_only(source: &Path, dest: &Path) -> DatabaseStore {
    drop(open(dest, true));
    fs::rename(dest.join("wal"), dest.join("pristine")).unwrap();
    fs::rename(source.join("wal"), dest.join("wal")).unwrap();
    open(dest, false)
}

#[test]
fn row_wal_from_origin_recovers_metadata_with_an_independent_local_store() {
    let source = tempdir().unwrap();
    let dest = tempdir().unwrap();
    let db = open(source.path(), true);
    let tx = begin(&db);
    let id = db.stage_create_tablet(&tx).unwrap().id();
    db.write(&tx, id, Mutation::put(b"k", b"replicated")).unwrap();
    db.commit(&tx).unwrap();
    let tx = begin(&db);
    let count = NonZeroU64::new(5).unwrap();
    assert_eq!(db.reserve_row_ids(&tx, id, count, None).unwrap(), 1..6);
    db.abort(&tx).unwrap();
    flush(&db, id);
    assert!(test_support::flush_coverage(&db, id).is_some());
    let live = db.live_tablets().unwrap();
    drop(db);

    let db = recover_from_wal_only(source.path(), dest.path());
    assert_eq!(db.live_tablets().unwrap(), live);
    assert_eq!(latest(&db, id).unwrap(), b"replicated");
    assert!(test_support::flush_coverage(&db, id).is_none());
    let tx = begin(&db);
    assert_eq!(db.reserve_row_ids(&tx, id, count, None).unwrap(), 6..11);
    db.abort(&tx).unwrap();
    db.checkpoint().unwrap();
    drop(db);
    let db = open(dest.path(), false);
    assert_eq!(latest(&db, id).unwrap(), b"replicated");
    assert!(test_support::flush_coverage(&db, id).is_some());
}

#[test]
fn hidden_row_leases_are_independent_of_tablets_and_rollback() {
    use storage_row::StatementWrite;
    let dir = tempdir().unwrap();
    let db = open(dir.path(), true);
    let a = create(&db);
    let tx = begin(&db);
    let staged = db.stage_create_tablet(&tx).unwrap().id();
    let stmt = db.begin_statement(&tx).unwrap();
    let writer = db.statement_writes(&tx, &stmt);
    let first = writer.reserve_row_id(METADATA_TABLET).unwrap();
    let after_lease = db.current_wal_lsn().unwrap();
    let second = writer.reserve_row_id(METADATA_TABLET).unwrap();
    assert_eq!(second, first + 1);
    let batch = writer.reserve_row_ids(METADATA_TABLET, NonZeroU64::new(4096).unwrap()).unwrap();
    assert!(batch.start > second);
    assert_eq!(batch.end - batch.start, 4096);
    assert_eq!(after_lease, db.current_wal_lsn().unwrap());
    db.end_statement(&tx, &stmt, true).unwrap();
    db.abort(&tx).unwrap();
    assert!(!db.live_tablets().unwrap().contains(&staged));
    let tx = begin(&db);
    let stmt = db.begin_statement(&tx).unwrap();
    let next = db.statement_writes(&tx, &stmt).reserve_row_id(METADATA_TABLET).unwrap();
    assert!(next > second && !batch.contains(&next));
    // Permanent writes must leave the tablet-scoped namespace untouched.
    assert_eq!(db.allocated_row_ids(&tx, a).unwrap(), 0);
    db.end_statement(&tx, &stmt, false).unwrap();
    db.abort(&tx).unwrap();
    db.checkpoint().unwrap();
    drop(db);
    let db = open(dir.path(), false);
    let tx = begin(&db);
    let stmt = db.begin_statement(&tx).unwrap();
    let writer = db.statement_writes(&tx, &stmt);
    let fresh = writer.reserve_row_id(METADATA_TABLET).unwrap();
    assert!(fresh >= batch.end && fresh > next);
    assert_eq!(writer.reserve_temporary_row_id(a).unwrap(), 1);
    db.end_statement(&tx, &stmt, false).unwrap();
    db.abort(&tx).unwrap();
}

#[test]
fn hidden_row_lease_replays_to_an_independent_store_before_promotion() {
    use storage_row::StatementWrite;
    let source = tempdir().unwrap();
    let dest = tempdir().unwrap();
    let db = open(source.path(), true);
    create(&db);
    let tx = begin(&db);
    let stmt = db.begin_statement(&tx).unwrap();
    let writer = db.statement_writes(&tx, &stmt);
    let consumed = writer.reserve_row_ids(METADATA_TABLET, NonZeroU64::new(70_000).unwrap()).unwrap();
    let last = writer.reserve_row_id(METADATA_TABLET).unwrap();
    assert!(last >= consumed.end);
    db.end_statement(&tx, &stmt, false).unwrap();
    db.abort(&tx).unwrap();
    drop(db);
    let db = recover_from_wal_only(source.path(), dest.path());
    let tx = begin(&db);
    let stmt = db.begin_statement(&tx).unwrap();
    let first = db.statement_writes(&tx, &stmt).reserve_row_id(METADATA_TABLET).unwrap();
    assert!(first > last + 1, "promotion must skip the unused lease tail");
    db.end_statement(&tx, &stmt, false).unwrap();
    db.abort(&tx).unwrap();
}

#[test]
fn imported_row_ids_fence_cached_ranges_and_recover_to_the_signed_limit() {
    use storage_row::StatementWrite;
    let dir = tempdir().unwrap();
    let db = open(dir.path(), true);
    let tx = begin(&db);
    let stmt = db.begin_statement(&tx).unwrap();
    let writer = db.statement_writes(&tx, &stmt);
    assert_eq!(writer.reserve_row_id(METADATA_TABLET).unwrap(), 1);
    let after_lease = db.current_wal_lsn().unwrap();
    db.advance_hidden_row_ids(50, None).unwrap();
    assert_eq!(writer.reserve_row_id(METADATA_TABLET).unwrap(), 51);
    db.advance_hidden_row_ids(10_000, None).unwrap();
    db.advance_hidden_row_ids(1, None).unwrap();
    assert_eq!(writer.reserve_row_id(METADATA_TABLET).unwrap(), 10_001);
    assert_eq!(after_lease, db.current_wal_lsn().unwrap());
    db.end_statement(&tx, &stmt, false).unwrap();
    db.abort(&tx).unwrap();
    assert!(db.advance_hidden_row_ids(u64::MAX, None).is_err());
    let max = i64::MAX as u64;
    db.advance_hidden_row_ids(max - 2, None).unwrap();
    drop(db);

    let db = open(dir.path(), false);
    let tx = begin(&db);
    let stmt = db.begin_statement(&tx).unwrap();
    let writer = db.statement_writes(&tx, &stmt);
    assert!(writer.reserve_row_ids(METADATA_TABLET, NonZeroU64::new(3).unwrap()).is_err());
    let last = writer.reserve_row_ids(METADATA_TABLET, NonZeroU64::new(2).unwrap()).unwrap();
    assert_eq!(last, max - 1..max + 1);
    assert!(writer.reserve_row_id(METADATA_TABLET).is_err());
    db.end_statement(&tx, &stmt, false).unwrap();
    db.abort(&tx).unwrap();
}

#[test]
fn idle_tablets_do_not_grow_the_hidden_id_allocator() {
    use storage_row::StatementWrite;
    let dir = tempdir().unwrap();
    let db = open(dir.path(), true);
    assert_eq!(test_support::hidden_id_footprint(&db), (0, 0));
    let reserve = || {
        let tx = begin(&db);
        let stmt = db.begin_statement(&tx).unwrap();
        let writer = db.statement_writes(&tx, &stmt);
        let start = db.current_wal_lsn().unwrap();
        let ids = writer.reserve_row_ids(METADATA_TABLET, NonZeroU64::new(16_384).unwrap()).unwrap();
        let wal = db.current_wal_lsn().unwrap() - start;
        db.end_statement(&tx, &stmt, false).unwrap();
        db.abort(&tx).unwrap();
        (ids, wal)
    };
    let (before, cold_wal) = reserve();
    let footprint = test_support::hidden_id_footprint(&db);
    assert!(footprint.0 > 0 && footprint.1 <= 17 * 1024);
    assert!(cold_wal > 0);
    let baseline = db.live_tablets().unwrap().len();
    for _ in 0..16 {
        let tx = begin(&db);
        for _ in 0..256 {
            db.stage_create_tablet(&tx).unwrap();
        }
        db.commit(&tx).unwrap();
    }
    assert_eq!(db.live_tablets().unwrap().len(), baseline + 4096);
    let (after, cached_wal) = reserve();
    assert_eq!(before.end, after.start);
    assert_eq!(cached_wal, 0);
    assert_eq!(test_support::hidden_id_footprint(&db), footprint);
    eprintln!("4096 idle tablets, {} shards, {} bytes before and after", footprint.0, footprint.1);
}

#[test]
fn hidden_leases_survive_process_exit_with_an_open_statement() {
    use storage_row::StatementWrite;
    const ROOT: &str = "STORAGE_HIDDEN_LEASE_TEST_DIR";
    if let Some(root) = std::env::var_os(ROOT) {
        let db = open(Path::new(&root), true);
        let tx = begin(&db);
        let stmt = db.begin_statement(&tx).unwrap();
        let writer = db.statement_writes(&tx, &stmt);
        let batch = writer.reserve_row_ids(METADATA_TABLET, NonZeroU64::new(70_000).unwrap()).unwrap();
        let last = writer.reserve_row_id(METADATA_TABLET).unwrap();
        assert!(last >= batch.end);
        fs::write(Path::new(&root).join("issued"), last.to_be_bytes()).unwrap();
        // No statement completion, transaction decision, checkpoint or destructor.
        std::process::exit(42);
    }

    let dir = tempdir().unwrap();
    let output = Command::new(std::env::current_exe().unwrap())
        .args(["--exact", "hidden_leases_survive_process_exit_with_an_open_statement"])
        .env(ROOT, dir.path())
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(42), "{}", String::from_utf8_lossy(&output.stderr));
    let last = u64::from_be_bytes(fs::read(dir.path().join("issued")).unwrap().try_into().unwrap());
    let db = open(dir.path(), false);
    let readonly = db.begin(Isolation::ReadCommitted, true).unwrap();
    let stmt = db.begin_statement(&readonly).unwrap();
    assert!(db.statement_writes(&readonly, &stmt).reserve_row_id(METADATA_TABLET).is_err());
    db.end_statement(&readonly, &stmt, false).unwrap();
    db.abort(&readonly).unwrap();

    let tx = begin(&db);
    let stmt = db.begin_statement(&tx).unwrap();
    let fresh = db.statement_writes(&tx, &stmt).reserve_row_id(METADATA_TABLET).unwrap();
    assert!(fresh > last + 1);
    db.end_statement(&tx, &stmt, false).unwrap();
    db.abort(&tx).unwrap();
}

#[test]
fn cached_hidden_ids_need_no_kv_reads_or_writes_even_across_block_boundaries() {
    use storage_row::StatementWrite;
    let dir = tempdir().unwrap();
    let (db, calls) = open_counted(dir.path());
    let tx = begin(&db);
    let stmt = db.begin_statement(&tx).unwrap();
    let writer = db.statement_writes(&tx, &stmt);
    let first = writer.reserve_row_id(METADATA_TABLET).unwrap();
    let io = || (
        db.current_wal_lsn().unwrap(),
        calls.begins.load(Ordering::Relaxed),
        calls.snapshots.load(Ordering::Relaxed),
    );
    let after_lease = io();
    for offset in 1..4096 {
        assert_eq!(writer.reserve_row_id(METADATA_TABLET).unwrap(), first + offset);
    }
    assert_eq!(io(), after_lease);
    db.end_statement(&tx, &stmt, false).unwrap();
    db.abort(&tx).unwrap();
}

#[test]
fn import_fences_every_writer_and_refills_from_current_metadata() {
    use std::sync::Barrier;
    use storage_row::StatementWrite;
    const WRITERS: usize = 8;
    const IMPORTED: u64 = 1_000_000;
    let dir = tempdir().unwrap();
    let db = open(dir.path(), true);
    let ready = Barrier::new(WRITERS + 1);
    let published = Barrier::new(WRITERS + 1);
    let mut ranges = thread::scope(|scope| {
        let mut threads = Vec::new();
        for _ in 0..WRITERS {
            threads.push(scope.spawn(|| {
                let tx = begin(&db);
                let stmt = db.begin_statement(&tx).unwrap();
                let writer = db.statement_writes(&tx, &stmt);
                let first = writer.reserve_row_id(METADATA_TABLET);
                ready.wait();
                published.wait();
                assert!(first.unwrap() < IMPORTED);
                // A previously opened statement still needs the current
                // durable lease, including a refill after sibling commits.
                let mut ids = Vec::new();
                for width in [1, 4096, 70_000, 1] {
                    let batch = writer.reserve_row_ids(METADATA_TABLET, NonZeroU64::new(width).unwrap()).unwrap();
                    assert!(batch.start > IMPORTED);
                    assert_eq!(batch.end - batch.start, width);
                    ids.push(batch);
                }
                db.end_statement(&tx, &stmt, false).unwrap();
                db.abort(&tx).unwrap();
                ids
            }));
        }
        ready.wait();
        let advance = db.advance_hidden_row_ids(IMPORTED, None);
        published.wait();
        advance.unwrap();
        threads.into_iter().flat_map(|worker| worker.join().unwrap()).collect::<Vec<_>>()
    });
    ranges.sort_by_key(|r| r.start);
    assert!(ranges.windows(2).all(|pair| pair[0].end <= pair[1].start));
    let end = ranges.last().unwrap().end;
    db.checkpoint().unwrap();
    drop(db);

    let db = open(dir.path(), false);
    let tx = begin(&db);
    let stmt = db.begin_statement(&tx).unwrap();
    assert!(db.statement_writes(&tx, &stmt).reserve_row_id(METADATA_TABLET).unwrap() >= end);
    db.end_statement(&tx, &stmt, false).unwrap();
    db.abort(&tx).unwrap();
}

#[test]
fn database_counters_are_isolated_and_cached_reservations_are_memory_only() {
    use catalog_storage::{database_metadata, Edit, SequenceKey, SequenceLog, SequencePosition, SequenceRead};
    use storage_row::StatementWrite;
    let root = tempdir().unwrap();
    let other = tempdir().unwrap();
    let (main, calls) = open_counted(root.path());
    let independent = open(other.path(), true);
    let key = SequenceKey { database: 5, oid: 16385, generation: 16385 };
    for engine in [&main, &independent] {
        let tx = begin(engine);
        engine.stage_roots(&tx, &[database_metadata(5), database_metadata(6)]).unwrap();
        engine.catalog_transaction(&tx).initialize_sequence(key, 1, false).unwrap();
        engine.commit(&tx).unwrap();
        for number in [5, 6] {
            let db = engine.bind(number);
            let tx = begin(&db);
            let edit = db.catalog_transaction(&tx);
            let id = database_metadata(number);
            assert_eq!(edit.reserve_oids(number, NonZeroU64::MIN, 1 << 32).unwrap(), Some(1..2));
            let stmt = db.begin_statement(&tx).unwrap();
            let writer = db.statement_writes(&tx, &stmt);
            assert_eq!(writer.reserve_row_id(id).unwrap(), 1);
            db.end_statement(&tx, &stmt, false).unwrap();
            db.abort(&tx).unwrap();
        }
    }
    let db = main.bind(5);
    let tx = begin(&db);
    let edit = db.catalog_transaction(&tx);
    let mut p = SequencePosition::initial(1, true);
    p.revision = NonZeroU64::new(2).unwrap();
    p.log_cnt = 32;
    let initial = db.snapshot(None).unwrap().version();
    assert!(edit.update_sequence(key, p, SequenceLog::ReserveThrough(33)).unwrap());
    let stmt = db.begin_statement(&tx).unwrap();
    let writer = db.statement_writes(&tx, &stmt);
    let io = || (
        db.snapshot(None).unwrap().version(),
        db.current_wal_lsn().unwrap(),
        calls.begins.load(Ordering::Relaxed),
        calls.snapshots.load(Ordering::Relaxed),
    );
    let before = io();
    assert!(before.0 > initial);
    for n in 2..=33 {
        assert_eq!(writer.reserve_row_id(database_metadata(5)).unwrap(), n);
        assert_eq!(edit.reserve_oids(5, NonZeroU64::MIN, 1 << 32).unwrap(), Some(n..n+1));
        let mut p = edit.sequence_position(key).unwrap().unwrap();
        assert_eq!(p.value, n as i64 - 1);
        p.value += 1;
        p.revision = p.revision.checked_add(1).unwrap();
        p.log_cnt -= 1;
        assert!(edit.update_sequence(key, p, SequenceLog::Covered).unwrap());
    }
    assert_eq!(io(), before);
    db.end_statement(&tx, &stmt, false).unwrap();
    db.abort(&tx).unwrap();
    let tx = begin(&independent);
    assert_eq!(independent.catalog_transaction(&tx).allocation_position(key).unwrap().unwrap().value, 1);
    independent.abort(&tx).unwrap();
    assert_eq!(main.runtime_counts(), (2, 1));
    let tx = begin(&db);
    db.savepoint_named(&tx, b"keep").unwrap();
    db.catalog_transaction(&tx).remove_sequence(key).unwrap();
    db.rollback_to_named(&tx, b"keep").unwrap();
    db.commit(&tx).unwrap();
    assert_eq!(main.runtime_counts(), (2, 1));
    assert_eq!(main.sequence_position(key).unwrap().unwrap().value, 33);
    let tx = begin(&db);
    db.catalog_transaction(&tx).remove_sequence(key).unwrap();
    db.commit(&tx).unwrap();
    assert_eq!(main.runtime_counts(), (2, 0));
    let tx = begin(&main);
    main.stage_retire_tablets(&tx, &[database_metadata(5)]).unwrap();
    main.abort(&tx).unwrap();
    assert_eq!(main.runtime_counts(), (2, 0));
    let tx = begin(&main);
    main.stage_retire_tablets(&tx, &[database_metadata(5)]).unwrap();
    main.commit(&tx).unwrap();
    assert_eq!(main.runtime_counts(), (1, 0));
    assert_eq!(independent.runtime_counts(), (2, 1));
}

#[test]
fn only_the_surviving_sequence_generation_publishes_its_private_lease() {
    use catalog_storage::{database_metadata, Edit, SequenceKey, SequenceLog, SequencePosition, SequenceRead};
    let root = tempdir().unwrap();
    let key = SequenceKey { database: 5, oid: 16385, generation: 16385 };
    let replacement = SequenceKey { generation: 16386, ..key };
    {
        let db = open(root.path(), true).bind(5);
        let tx = begin(&db);
        db.stage_roots(&tx, &[database_metadata(5)]).unwrap();
        let edit = db.catalog_transaction(&tx);
        edit.initialize_sequence(key, 1, false).unwrap();
        db.savepoint_named(&tx, b"keep").unwrap();
        let reserve = |key, value| {
            let mut p = SequencePosition::initial(value, true);
            p.revision = NonZeroU64::new(2).unwrap();
            assert!(edit.update_sequence(key, p, SequenceLog::ReserveThrough(value + 32)).unwrap());
        };
        reserve(key, 3);
        edit.remove_sequence(key).unwrap();
        edit.initialize_sequence(replacement, 50, false).unwrap();
        reserve(replacement, 52);
        db.rollback_to_named(&tx, b"keep").unwrap();
        assert_eq!(edit.sequence_position(key).unwrap().unwrap().value, 3);
        db.commit(&tx).unwrap();
    }
    let db = open(root.path(), false).bind(5);
    let position = db.sequence_position(key).unwrap().unwrap();
    assert_eq!((position.value, position.called, position.log_cnt), (3, true, 0));
}

#[test]
fn point_lookups_skip_absent_binary_keys_after_recovery() {
    let dir = tempdir().unwrap();
    let db = open(dir.path(), true);
    let id = create(&db);
    let values = random_values(16_384);
    let keys: Vec<_> = (0u32..16_384).map(|i| (i * 2).to_be_bytes()).collect();
    let tx = begin(&db);
    let batch: Vec<_> = keys.iter().zip(&values).map(|(k, v)| Mutation::put(k, v)).collect();
    write_rows(&db, &tx, id, batch);
    db.commit(&tx).unwrap();
    drop(tx);
    flush(&db, id);
    db.checkpoint().unwrap();
    drop(db);

    let db = open(dir.path(), false);
    let snapshot = db.snapshot(None).unwrap();
    let reader = db.read(id, &snapshot, None).unwrap();
    let before = engine::thread_block_reads();
    // Spread cold misses across many different children. Repeating misses
    // within a tiny hot set could let the data cache hide a missing filter.
    for i in (0u32..16_384).step_by(32) {
        let key = (2 * i + 1).to_be_bytes();
        assert!(reader.get_many(&[&key]).unwrap()[0].is_none());
    }
    let pages = engine::thread_block_reads() - before;
    assert!(pages < 128, "512 absent keys read {pages} pages");
    // A bitmap heap fetch scans all versions of a single locator. A
    // different set of cold gaps must also avoid reading unrelated data.
    let before = engine::thread_block_reads();
    for i in (16u32..16_384).step_by(32) {
        let key = (2 * i + 1).to_be_bytes();
        let mut rows = reader.scan(ScanRange {
            lower: Bound::Included(&key),
            upper: Bound::Included(&key),
            reverse: i & 32 != 0,
            limit: usize::MAX,
        }).unwrap();
        assert!(rows.next().is_none());
    }
    let pages = engine::thread_block_reads() - before;
    assert!(pages < 128, "512 absent version ranges read {pages} pages");

    // Revisit a subset that fits the small file-local cache.
    let hot = keys.iter().zip(&values).take(512);
    for (key, expected) in hot.clone() {
        let rows = reader.get_many(&[key]).unwrap();
        assert_eq!(&*rows[0].as_ref().unwrap().value, expected.as_slice());
    }

    // Reusing the verified bytes must not cache a previous query's projection.
    let before = engine::thread_block_reads();
    for (key, expected) in hot.rev() {
        let rows = reader.get_many(&[key]).unwrap();
        assert_eq!(&*rows[0].as_ref().unwrap().value, expected.as_slice());
    }
    assert_eq!(engine::thread_block_reads(), before);

    // A single-locator range needs every visible version. Reuse the
    // same hot children even when the requested scan direction changes.
    for (i, (key, expected)) in keys.iter().zip(&values).take(512).enumerate() {
        let mut scan = reader.scan(ScanRange {
            lower: Bound::Included(key),
            upper: Bound::Included(key),
            reverse: i % 2 == 0,
            limit: usize::MAX,
        }).unwrap();
        let (found, row) = scan.next().unwrap().unwrap();
        assert_eq!(found.as_slice(), key);
        assert_eq!(row.value.as_ref(), expected.as_slice());
        assert!(scan.next().is_none());
    }
    let pages = engine::thread_block_reads() - before;
    assert!(pages < 128, "hot version ranges read {pages} pages");
}

#[test]
fn competing_single_inserts_share_one_chain_and_recover_one_winner() {
    const WRITERS: usize = 8;
    let dir = tempdir().unwrap();
    let db = open(dir.path(), true);
    let id = create(&db);
    let start = std::sync::Barrier::new(WRITERS);
    let winners = thread::scope(|scope| {
        let jobs: Vec<_> = (0..WRITERS).map(|i| {
            let db = &db;
            let start = &start;
            scope.spawn(move || {
                let tx = begin(db);
                start.wait();
                let value = i.to_be_bytes();
                match db.write(&tx, id, Mutation::insert(b"k", &value)) {
                    Ok(()) => {
                        db.commit(&tx).unwrap();
                        Some(value)
                    }
                    Err(engine::TabletError::Transaction(engine::TransactionError::Outcome(
                        TxFailure::DuplicateKey { .. } | TxFailure::Conflict | TxFailure::StaleWrite,
                    ))) => {
                        db.abort(&tx).unwrap();
                        None
                    }
                    other => panic!("unexpected insert result {other:?}"),
                }
            })
        }).collect();
        jobs.into_iter().filter_map(|j| j.join().unwrap()).collect::<Vec<_>>()
    });
    assert_eq!(winners.len(), 1);
    assert_eq!(latest(&db, id).unwrap(), winners[0]);
    flush(&db, id);
    db.checkpoint().unwrap();
    drop(db);
    assert_eq!(latest(&open(dir.path(), false), id).unwrap(), winners[0]);
}

#[test]
fn concurrent_points_find_wide_keys_after_recovery() {
    let dir = tempdir().unwrap();
    let db = open(dir.path(), true);
    let id = create(&db);
    // Wide end keys spread this small data set over multiple index pages.
    let keys: Vec<_> = (1..=128u8).map(|i| vec![i; 4096]).collect();
    let batch: Vec<_> = keys.iter().map(|key| Mutation::put(key, &key[..1])).collect();
    let tx = begin(&db);
    write_rows(&db, &tx, id, batch);
    db.commit(&tx).unwrap();
    drop(tx);
    flush(&db, id);
    db.checkpoint().unwrap();
    drop(db);

    let db = open(dir.path(), false);
    let start = std::sync::Barrier::new(4);
    thread::scope(|scope| {
        for stride in [1, 17, 31, 127] {
            let (db, keys, start) = (&db, &keys, &start);
            scope.spawn(move || {
                let snapshot = db.snapshot(None).unwrap();
                let reader = db.read(id, &snapshot, None).unwrap();
                start.wait();
                for i in 0..keys.len() {
                    let key = &keys[i * stride % keys.len()];
                    let rows = reader.get_many(&[key]).unwrap();
                    assert_eq!(&*rows[0].as_ref().unwrap().value, &key[..1]);
                }
                let reverse = stride > 17;
                let mut scan = reader.scan(ScanRange {
                    lower: Bound::Included(&keys[2]),
                    upper: Bound::Excluded(&keys[125]),
                    reverse,
                    limit: usize::MAX,
                }).unwrap();
                drop(reader);
                for i in 2..125 {
                    let expected = &keys[if reverse { 126 - i } else { i }];
                    assert_eq!(scan.next_with(|key, _, value| {
                        assert_eq!(key, expected);
                        assert_eq!(value, &expected[..1]);
                    }).unwrap(), Some(()));
                }
                assert!(scan.next().is_none());
            });
        }
    });
}

#[test]
fn repeated_scans_keep_retirement_relative_to_the_pinned_snapshot() {
    let dir = tempdir().unwrap();
    let db = open(dir.path(), true);
    let id = create(&db);
    put(&db, id, b"before");
    flush(&db, id);
    let before = db.read(id, &db.snapshot(None).unwrap(), None).unwrap();
    let scan = |reader: &engine::TabletRead| {
        reader.scan(ScanRange {
            lower: Bound::Unbounded,
            upper: Bound::Unbounded,
            reverse: false,
            limit: usize::MAX,
        }).unwrap().map(|row| row.unwrap().1.value.to_vec()).collect::<Vec<_>>()
    };
    assert_eq!(scan(&before), [b"before".to_vec()]);
    let tx = begin(&db);
    db.stage_retire_tablets(&tx, &[id]).unwrap();
    db.commit(&tx).unwrap();
    let after = db.read(id, &db.snapshot(None).unwrap(), None).unwrap();
    for _ in 0..2 {
        assert!(scan(&after).is_empty());
        assert_eq!(scan(&before), [b"before".to_vec()]);
    }
}

#[test]
fn physical_scans_respect_snapshot_coverage_and_transaction_lifetime() {
    use engine::ScanVersion::{Committed, OwnWrite};

    let dir = tempdir().unwrap();
    let db = open(dir.path(), true);
    let id = create(&db);
    let base = Committed { version: put(&db, id, b"base") };
    flush(&db, id);
    let old = db.snapshot(None).unwrap();
    let range = || ScanRange {
        lower: Bound::Included(b"k".as_slice()),
        upper: Bound::Included(b"k".as_slice()),
        reverse: false,
        limit: 2,
    };
    let check = |snapshot: &Snapshot, expected: &[u8], expected_version| {
        let mut rows = db.read(id, snapshot, None).unwrap().scan(range()).unwrap();
        assert_eq!(rows.next_with(|key, version, value| {
            assert_eq!(version, expected_version);
            assert_eq!(key, b"k");
            assert_eq!(value, expected);
        }).unwrap(), Some(()));
        assert!(rows.next().is_none());
    };
    check(&old, b"base", base);
    let mut invalid = db.read(id, &old, None).unwrap()
        .scan(ScanRange { lower: Bound::Included(b"z"), ..range() }).unwrap();
    assert!(invalid.next().unwrap().is_err());
    assert!(invalid.next().is_none());

    let tx = begin(&db);
    db.write(&tx, id, Mutation::put(b"k", b"mine")).unwrap();
    let own = db.snapshot(Some(&tx)).unwrap();
    check(&own, b"mine", OwnWrite);
    check(&old, b"base", base);
    let reader = db.read(id, &own, None).unwrap();
    let mut pending = reader.scan(range()).unwrap();
    let committed = Committed { version: db.commit(&tx).unwrap() };
    assert!(reader.scan(range()).is_err());
    assert!(pending.next().unwrap().is_err());
    check(&db.snapshot(None).unwrap(), b"mine", committed);
    flush(&db, id);
    check(&old, b"base", base);
    check(&db.snapshot(None).unwrap(), b"mine", committed);
}

#[test]
fn point_batches_distinguish_published_rows_and_own_writes() {
    let dir = tempdir().unwrap();
    let db = open(dir.path(), true);
    let id = create(&db);
    put(&db, id, b"base");
    flush(&db, id);
    let old = db.snapshot(None).unwrap();
    let check = |snapshot: &Snapshot, expected: &[u8]| {
        let reader = db.read(id, snapshot, None).unwrap();
        let rows = reader.get_many(&[b"k", b"gap", b"k"]).unwrap();
        assert_eq!(&*rows[0].as_ref().unwrap().value, expected);
        assert!(rows[1].is_none());
        assert_eq!(&*rows[2].as_ref().unwrap().value, expected);
    };
    let tx = begin(&db);
    db.write(&tx, id, Mutation::put(b"k", b"mine")).unwrap();
    check(&db.snapshot(Some(&tx)).unwrap(), b"mine");
    check(&old, b"base");
    db.commit(&tx).unwrap();
    check(&db.snapshot(None).unwrap(), b"mine");
    check(&old, b"base");
}

#[test]
fn owner_changes_follow_flush_and_savepoint_rollback() {
    let dir = tempdir().unwrap();
    let db = open(dir.path(), true);
    let id = create(&db);
    let tx = begin(&db);
    db.write(&tx, id, Mutation::put(b"k", b"first")).unwrap();
    let snapshot = db.snapshot(Some(&tx)).unwrap();
    let start = snapshot.current_write_position().unwrap();
    db.savepoint_named(&tx, b"keep").unwrap();
    db.write(&tx, id, Mutation::delete_row(b"k", Some(b"k"), b"first")).unwrap();
    flush(&db, id);
    assert!(snapshot.changed_since(id, b"k", start).unwrap());
    assert!(snapshot.deleted_since(id, b"k", start).unwrap());
    db.rollback_to_named(&tx, b"keep").unwrap();
    assert!(!snapshot.changed_since(id, b"k", start).unwrap());
    db.write(&tx, id, Mutation::put(b"k", b"last")).unwrap();
    assert!(snapshot.changed_since(id, b"k", start).unwrap());
    assert!(!snapshot.deleted_since(id, b"k", start).unwrap());
    assert_eq!(read(&db, id, &snapshot).unwrap(), b"first");
    db.commit(&tx).unwrap();
    assert_eq!(latest(&db, id).unwrap(), b"last");
}

#[test]
fn overwrite_statements_preserve_conflicts_and_release_reservations() {
    let dir = tempdir().unwrap();
    let db = open(dir.path(), true);
    let id = create(&db);
    let initial = test_support::resident_bytes(&db);
    let seed = begin(&db);
    write_rows(&db, &seed, id, [Mutation::put(b"a", b"old"), Mutation::put(b"k", b"base")]);
    db.commit(&seed).unwrap();

    let owner = begin(&db);
    write_rows(&db, &owner, id, [Mutation::put(b"k", b"mine"), Mutation::put(b"a", b"first")]);
    let rival = begin(&db);
    let statement = db.begin_statement(&rival).unwrap();
    let before = test_support::resident_bytes(&db);
    assert!(matches!(
        db.write_in_statement(&rival, &statement, id.into(), Mutation::put(b"a", b"conflict")),
        Err(engine::TabletError::Transaction(engine::TransactionError::Outcome(TxFailure::Conflict)))
    ));
    db.end_statement(&rival, &statement, true).unwrap();
    db.abort(&rival).unwrap();
    assert_eq!(test_support::resident_bytes(&db), before);
    assert_eq!(latest(&db, id).unwrap(), b"base");

    // A partial hit must reserve the missing key and charge each version once.
    write_rows(&db, &owner, id, [Mutation::put(b"a", b"last"), Mutation::put(b"b", b"new")]);
    db.commit(&owner).unwrap();
    flush(&db, id);
    assert_eq!(test_support::resident_bytes(&db), initial);
    let snapshot = db.snapshot(None).unwrap();
    let reader = db.read(id, &snapshot, None).unwrap();
    let rows = reader.get_many(&[b"k", b"b", b"a"]).unwrap();
    let values: Vec<_> = rows.iter().map(|row| row.as_ref().unwrap().value.as_ref()).collect();
    assert_eq!(values, [b"mine".as_slice(), b"new", b"last"]);
}

#[test]
fn mixed_statement_repeated_keys_publish_in_input_order_and_release_all_versions() {
    let dir = tempdir().unwrap();
    let db = open(dir.path(), true);
    let id = create(&db);
    let initial = test_support::resident_bytes(&db);
    let tx = begin(&db);
    write_rows(&db, &tx, id, [Mutation::put(b"b", b"seed")]);
    write_rows(&db, &tx, id, [
        Mutation::put(b"c", b"first"),
        Mutation::put(b"b", b"middle"),
        Mutation::put(b"a", b"new"),
        Mutation::put(b"c", b"last"),
        Mutation::put(b"b", b"final"),
    ]);
    db.commit(&tx).unwrap();
    for flushed in [false, true] {
        if flushed {
            flush(&db, id);
            assert_eq!(test_support::resident_bytes(&db), initial);
        }
        let snapshot = db.snapshot(None).unwrap();
        let reader = db.read(id, &snapshot, None).unwrap();
        let rows = reader.get_many(&[b"a", b"b", b"c"]).unwrap();
        let values: Vec<_> = rows.iter().map(|row| row.as_ref().unwrap().value.as_ref()).collect();
        assert_eq!(values, [b"new".as_slice(), b"final", b"last"]);
    }
}

#[test]
fn block_sample_ranges_cover_a_flushed_interval_once_in_key_order() {
    let dir = tempdir().unwrap();
    let db = open(dir.path(), true);
    let id = create(&db);
    let keys: Vec<_> = (0u32..256).map(u32::to_be_bytes).collect();
    let value = [42; 256];
    let rows = keys.iter().map(|key| Mutation::put(key, &value));
    let tx = begin(&db);
    write_rows(&db, &tx, id, rows);
    db.commit(&tx).unwrap();
    flush(&db, id);

    let read = db.read(id, &db.snapshot(None).unwrap(), None).unwrap();
    let ranges = read
        .block_sample_ranges(
            Bound::Included(&keys[16]),
            Bound::Excluded(&keys[240]),
            100.0,
            42,
        )
        .unwrap()
        .collect::<Result<Vec<_>, _>>()
        .unwrap();
    assert!(ranges.len() > 1);
    let mut next = keys[16].as_slice();
    for range in &ranges {
        assert_eq!(
            range.lower.as_ref().map(Vec::as_slice),
            Bound::Included(next)
        );
        let Bound::Excluded(end) = &range.upper else {
            panic!("each range must have an exclusive upper bound");
        };
        assert!(next < end.as_slice());
        next = end;
    }
    assert_eq!(next, keys[240]);
}

#[test]
fn wide_pending_rows_preserve_scan_order_visibility_and_recovery() {
    use storage_row::{Column, Encoder, Layout, StorageType};
    let dir = tempdir().unwrap();
    let image = |n: u8| {
        let mut fields = Encoder::with_capacity(2400);
        fields.push(17, Some(&[n; 2304])).unwrap();
        fields.finish_image(0).unwrap()
    };
    let id = {
        let db = open(dir.path(), true);
        let ddl = begin(&db);
        let id = db.stage_create_tablet(&ddl).unwrap().id();
        let column = |id, storage_type| Column {
            id, storage_type, nullable: false, added: 0, dropped: None, missing: None,
        };
        let layout = Layout::new(0, vec![column(16, StorageType::I64), column(17, StorageType::Bytes)]).unwrap();
        db.stage_layout(&ddl, id, Some(&layout)).unwrap();
        db.commit(&ddl).unwrap();
        db.checkpoint().unwrap();
        test_support::set_memory_budget(&db, 0);
        let owner = begin(&db);
        let inputs: Vec<_> = (1..=96).map(|n| ([n], image(n))).collect();
        write_rows(&db, &owner, id, inputs.iter().map(|(k, v)| Mutation::put(k, v)));
        flush(&db, id);
        db.savepoint_named(&owner, b"original").unwrap();
        db.write(&owner, id, Mutation::put(&[32], &image(201))).unwrap();
        flush(&db, id);
        let at = |tx: Option<&Transaction>| {
            db.read(id, &db.snapshot(tx).unwrap(), None).unwrap()
                .get_many(&[&[32]]).unwrap().pop().unwrap().map(|r| r.value.to_vec())
        };
        assert_eq!(at(Some(&owner)), Some(image(201)));
        assert_eq!(at(None), None);
        db.rollback_to_named(&owner, b"original").unwrap();
        let scan = db.read(id, &db.snapshot(Some(&owner)).unwrap(), None).unwrap();
        let mut rows = scan.scan(ScanRange {
            lower: Bound::Included(&[11]), upper: Bound::Excluded(&[87]), reverse: true, limit: 100,
        }).unwrap();
        for n in (11..87).rev() {
            let item = rows.next_with(|k, _, v| (k.to_vec(), v.to_vec())).unwrap();
            assert_eq!(item, Some((vec![n], image(n))));
        }
        assert!(rows.next().is_none());
        drop(rows);
        drop(scan);
        db.commit(&owner).unwrap();
        assert_eq!(at(None), Some(image(32)));
        db.checkpoint().unwrap();
        id
    };
    let db = open(dir.path(), false);
    let read = db.read(id, &db.snapshot(None).unwrap(), None).unwrap();
    let rows = read.get_many(&[&[96], &[32], &[1], &[97]]).unwrap();
    let found = rows.into_iter().map(|r| r.map(|r| r.value.to_vec())).collect::<Vec<_>>();
    assert_eq!(found, [Some(image(96)), Some(image(32)), Some(image(1)), None]);
}
