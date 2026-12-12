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

use super::*;
use storage_io::{BlockFile, GrowthPolicy};

struct TestDir(std::path::PathBuf);
impl TestDir {
    fn new() -> Self {
        let dir = std::env::temp_dir().join(format!(
            "physical-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir(&dir).unwrap();
        Self(dir)
    }
}
impl Drop for TestDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

const TABLE: TabletId = TabletId(42);

fn writer(file: &BlockFile, id: TabletId) -> sstable::RowWriter<'_> {
    let growth = GrowthPolicy {
        max_bytes: 512 << 20,
        next_bytes: 4 << 20,
    };
    sstable::RowWriter::new(
        sstable::Writer::new_spanning(file, id, growth, Default::default()).unwrap(),
        4096,
    )
    .unwrap()
}

fn build(store: &TabletStore, id: TabletId, count: u64) -> Arc<sstable::Sstable> {
    let mut out = writer(store.tables.data_file().unwrap(), id);
    let mut r = 100u64;
    for i in 0..count {
        let mut value = [0u8; 1024];
        for chunk in value.chunks_exact_mut(8) {
            r ^= r << 13;
            r ^= r >> 7;
            r ^= r << 17;
            chunk.copy_from_slice(&r.to_le_bytes());
        }
        out.append(&PhysicalRow {
            key: i.to_be_bytes().to_vec(),
            version: 1,
            data: transaction::FrozenTabletData::Value(value.as_slice().into()),
        })
        .unwrap();
    }
    Arc::new(out.finish().unwrap().unwrap())
}

#[test]
fn transferred_tree_survives_two_replacements_and_a_detached_cursor() {
    let dir = TestDir::new();
    let store = TabletStore::open(&dir.0).unwrap();
    store.register(TABLE).unwrap();
    let first = build(&store, TABLE, 9000);
    assert!(first.macroblock_count() > 128);
    let a = first.reference();
    store
        .tables
        .publish(TABLE, &[], &[first], |_| Ok(()))
        .unwrap();
    store.scrub().unwrap();
    drop(store);
    let store = TabletStore::open_existing(&dir.0).unwrap();
    let view = store.pin(TABLE).unwrap();
    let mut cursor = sstable::Rows::new(
        Arc::clone(&view.tables[0]),
        (Bound::Unbounded, Bound::Unbounded),
        false,
        sstable::Projection::All,
    );
    let mut out = writer(store.tables.data_file().unwrap(), TABLE);
    out.merge_ranges::<sstable::Error>(&view.tables, 1, |_, _, _| panic!("no overlap"))
        .unwrap();
    let second = Arc::new(out.finish().unwrap().unwrap());
    let b = second.reference();
    assert_ne!(a, b);
    assert_eq!(
        view.tables[0].physical_ids().unwrap().last(),
        second.physical_ids().unwrap().last()
    );
    drop(view);
    store
        .tables
        .publish(TABLE, &[a], &[second], |_| Ok(()))
        .unwrap();
    store.tables.publish(TABLE, &[b], &[], |_| Ok(())).unwrap();
    store.scrub().unwrap();
    assert!(!store.reclaim_space().unwrap());
    for i in 0u64..9000 {
        let row = cursor.next().unwrap().unwrap();
        assert_eq!(row.key, i.to_be_bytes());
        assert_eq!(row.data.payload().len(), 1024);
    }
    drop(cursor);
    assert!(store.reclaim_space().unwrap());
    while store.reclaim_space().unwrap() {}
    store.scrub().unwrap();
    let stats = store.tables.data_file().unwrap().snapshot();
    assert_eq!(stats.free_blocks + 1, stats.total_blocks);
}

#[test]
fn concurrent_reservations_share_a_bitmap_without_sharing_ownership() {
    let dir = TestDir::new();
    let store = TabletStore::open(&dir.0).unwrap();
    let ids = [TABLE, TabletId(43)];
    store.register_batch(&ids).unwrap();
    let a = build(&store, ids[0], 1);
    let b = build(&store, ids[1], 1);
    let unpublished = build(&store, ids[0], 1);
    let refs = [a.reference(), b.reference()];
    let tables = &store.tables;
    std::thread::scope(|scope| {
        for (id, t) in ids.into_iter().zip([a, b]) {
            scope.spawn(move || tables.publish(id, &[], &[t], |_| Ok(())).unwrap());
        }
    });
    store.scrub().unwrap();
    drop(unpublished);
    drop(store);
    let store = TabletStore::open_existing(&dir.0).unwrap();
    for (id, r) in ids.into_iter().zip(refs) {
        assert_eq!(store.pin(id).unwrap().table_references(), [r]);
    }
    let next = build(&store, TABLE, 1);
    assert!(refs
        .iter()
        .all(|r| r.first.offset() != next.reference().first.offset()));
    store.scrub().unwrap();
}

#[test]
fn damaged_data_is_deferred_and_damaged_map_is_never_used_as_free_space() {
    use std::io::{Seek, SeekFrom, Write};
    let dir = TestDir::new();
    let store = TabletStore::open(&dir.0).unwrap();
    store.register(TABLE).unwrap();
    let table = build(&store, TABLE, 50);
    let id = table.physical_ids().unwrap()[1];
    store
        .tables
        .publish(TABLE, &[], &[table], |_| Ok(()))
        .unwrap();
    drop(store);
    let mut f = std::fs::OpenOptions::new()
        .write(true)
        .open(dir.0.join("sstables"))
        .unwrap();
    f.seek(SeekFrom::Start(id.offset())).unwrap();
    f.write_all(&[0; 8]).unwrap();
    f.sync_all().unwrap();
    drop(f);
    let store = TabletStore::open_existing(&dir.0).unwrap();
    assert!(store.pin(TABLE).unwrap().tables[0]
        .read_macroblock(0)
        .is_err());
    assert!(store.scrub().is_err());
    let mut txn = store.store.begin().unwrap();
    assert!(txn.delete(&[14, 0, 0, 0, 0, 0, 0, 0, 0]).unwrap());
    txn.commit().unwrap();
    drop(store);
    assert!(TabletStore::open_existing(&dir.0).is_err());
}

#[test]
fn one_manifest_transaction_covers_both_sides_of_a_shard_boundary() {
    let dir = TestDir::new();
    let store = TabletStore::open(&dir.0).unwrap();
    store.register(TABLE).unwrap();
    let file = store.tables.data_file().unwrap();
    let low = build(&store, TABLE, 1);
    let growth = GrowthPolicy {
        max_bytes: 256 << 20,
        next_bytes: 8 << 20,
    };
    let holes = (0..2048)
        .map(|_| file.allocate_owned(growth, Default::default()).unwrap())
        .collect::<Vec<_>>();
    let high = build(&store, TABLE, 1);
    // The first shard may have room for a short object after full-size extents.
    let mut extras = Vec::new();
    let mut chosen = high;
    while chosen.reference().first.offset() < 128 << 20 {
        extras.push(chosen);
        chosen = build(&store, TABLE, 1);
        assert!(extras.len() <= 16);
    }
    let roots = [low.reference(), chosen.reference()];
    assert!(roots[0].first.offset() < 128 << 20 && roots[1].first.offset() >= 128 << 20);
    let tables = [low, chosen];
    assert!(store
        .tables
        .publish(TABLE, &[], &tables, |_| Err(
            storage_metadata::Error::TransactionAborted
        ))
        .is_err());
    assert!(store.pin(TABLE).unwrap().table_references().is_empty());
    store.scrub().unwrap();
    store
        .tables
        .publish(TABLE, &[], &tables, |_| Ok(()))
        .unwrap();
    store.scrub().unwrap();
    drop((tables, holes, extras, store));
    let store = TabletStore::open_existing(&dir.0).unwrap();
    assert_eq!(store.pin(TABLE).unwrap().table_references(), roots);
    store.scrub().unwrap();
    store
        .tables
        .publish(TABLE, &roots, &[], |_| Ok(()))
        .unwrap();
    drop(store);
    let store = TabletStore::open_existing(&dir.0).unwrap();
    store.scrub().unwrap();
    assert!(store.reclaim_space().unwrap());
    assert!(!store.reclaim_space().unwrap());
    store.scrub().unwrap();
    let stats = store.tables.data_file().unwrap().snapshot();
    assert_eq!(stats.free_blocks + 1, stats.total_blocks);
}

#[test]
fn losing_the_commit_ack_fences_even_an_already_borrowed_file() {
    use std::sync::atomic::{AtomicBool, Ordering};
    use storage_metadata as meta;
    struct LoseAck(meta::Store, Arc<AtomicBool>);
    struct Commit<'a>(meta::Transaction<'a>);
    impl meta::Backend for LoseAck {
        fn check_health(&self) -> meta::Result<()> {
            self.0.check_health()
        }
        fn snapshot(&self) -> meta::Result<meta::Snapshot> {
            self.0.snapshot()
        }
        fn begin(&self) -> meta::Result<meta::Transaction<'_>> {
            let tx = self.0.begin()?;
            if self.1.swap(false, Ordering::Relaxed) {
                Ok(meta::Transaction::new(Commit(tx)))
            } else {
                Ok(tx)
            }
        }
    }
    impl meta::Write for Commit<'_> {
        fn get(&self, k: &[u8]) -> meta::Result<Option<Vec<u8>>> {
            self.0.get(k)
        }
        fn put(&mut self, k: &[u8], v: &[u8]) -> meta::Result<()> {
            self.0.put(k, v)
        }
        fn delete(&mut self, k: &[u8]) -> meta::Result<bool> {
            self.0.delete(k)
        }
        fn commit(self: Box<Self>) -> meta::Result<()> {
            self.0.commit()?;
            Err(meta::Error::Io(std::io::Error::other(
                "lost acknowledgement",
            )))
        }
    }
    let dir = TestDir::new();
    let trigger = Arc::new(AtomicBool::new(false));
    let backend = meta::Store::new(LoseAck(meta::Store::open(&dir.0).unwrap(), trigger.clone()));
    let store = TabletStore::open_with_store(&dir.0, backend).unwrap();
    store.register(TABLE).unwrap();
    let file = store.tables.data_file().unwrap();
    let table = build(&store, TABLE, 50);
    let r = table.reference();
    trigger.store(true, Ordering::Relaxed);
    assert!(matches!(
        store.tables.publish(TABLE, &[], &[table], |_| Ok(())),
        Err(sstable_manifest::Error::CommitUnknown(_))
    ));
    assert!(store.pin(TABLE).is_err());
    assert!(file.trim_tail(0).is_err());
    assert!(file
        .allocate_owned(
            GrowthPolicy {
                max_bytes: 16 << 20,
                next_bytes: 4 << 20
            },
            Default::default()
        )
        .is_err());
    drop(store);
    let store = TabletStore::open_existing(&dir.0).unwrap();
    assert_eq!(store.pin(TABLE).unwrap().table_references(), [r]);
    store.scrub().unwrap();
}

fn checkpoint_engine(path: &Path) -> Engine {
    let wal_dir = path.join("wal");
    std::fs::create_dir(&wal_dir).unwrap();
    let mut recovery = Recovery::open(Stream::create(wal_dir, BaseInfo::ORIGIN, 0).unwrap(), None).unwrap();
    recovery.seal(0).unwrap();
    recovery.promote().unwrap()
}

fn write_tablets(engine: &Engine, tablets: &[(TabletId, &[u8])]) -> u64 {
    let tx = engine.begin(Isolation::ReadCommitted, false).unwrap();
    for &(tablet, value) in tablets {
        let stmt = engine.begin_statement(&tx).unwrap();
        engine
            .write_statement_batch(&tx, &stmt, tablet, &[Mutation::put(b"k", value)])
            .unwrap();
        engine.end_statement(&tx, &stmt, false).unwrap();
    }
    engine.commit(&tx).unwrap()
}

#[test]
fn scans_merge_pending_sstable_rows_with_later_memory_changes() {
    // Linux reports read calls per thread, including reads served by the page
    // cache. Other platforms still check the full result for every snapshot.
    fn read_calls() -> Option<u64> {
        std::fs::read_to_string("/proc/thread-self/io").ok()?
            .lines()
            .find_map(|line| line.strip_prefix("syscr: "))?
            .parse().ok()
    }

    let dir = TestDir::new();
    let engine = checkpoint_engine(&dir.0);
    let store = TabletStore::open(&dir.0.join("tables")).unwrap();
    store.register(TABLE).unwrap();
    // Make the open transaction's rows eligible for a pending flush.
    engine.set_memory_budget(0);
    let keys: Vec<_> = (0u32..400).map(u32::to_be_bytes).collect();
    let stage = |mutations: &[Mutation<'_>]| {
        let tx = engine.begin(Isolation::ReadCommitted, false).unwrap();
        let stmt = engine.begin_statement(&tx).unwrap();
        engine.write_statement_batch(&tx, &stmt, TABLE, mutations).unwrap();
        engine.end_statement(&tx, &stmt, false).unwrap();
        tx
    };
    let even: Vec<_> = keys.iter().step_by(2)
        .map(|key| Mutation::put(key, b"disk"))
        .collect();
    let writer = stage(&even);
    let installed = store.flush(&engine, TABLE).unwrap().unwrap();
    assert_eq!(installed.evict(&engine, NonZeroUsize::MAX).unwrap().0, even.len());
    let before = engine.snapshot(None).unwrap();
    engine.commit(&writer).unwrap();
    let first = engine.snapshot(None).unwrap();

    let mut changes: Vec<_> = keys.iter().skip(1).step_by(2)
        .map(|key| Mutation::put(key, b"memory"))
        .collect();
    changes.push(Mutation::delete(&keys[0]));
    changes.push(Mutation::put(&keys[2], b"updated"));
    let writer = stage(&changes);
    let check = |snapshot: &transaction::Snapshot, count| {
        let read = store.pin_read(TABLE, snapshot).unwrap();
        let requested: Vec<_> = keys.iter().map(|key| key.as_slice()).collect();
        let points = read.get_many(&requested).unwrap();
        let mut expected: Vec<_> = requested.into_iter().zip(points)
            .filter_map(|(key, row)| row.map(|row| (key.to_vec(), row)))
            .collect();
        assert_eq!(expected.len(), count);
        for reverse in [false, true] {
            let range = || ScanRange {
                lower: Bound::Unbounded,
                upper: Bound::Unbounded,
                reverse,
                limit: usize::MAX,
            };
            if reverse {
                expected.reverse();
            }
            let start = read_calls();
            let rows = read.scan(range()).unwrap().collect::<Result<Vec<_>, _>>().unwrap();
            assert_eq!(rows, expected);
            let keys = read.scan_keys(range()).unwrap().collect::<Result<Vec<_>, _>>().unwrap();
            assert!(keys.iter().eq(expected.iter().map(|(key, _)| key)));
            if let (Some(start), Some(end)) = (start, read_calls()) {
                // Both scans of this small SSTable should need fewer reads
                // together than one point lookup per interleaved memory key.
                assert!(end - start < even.len() as u64, "{} reads for two scans", end - start);
            }
        }
    };
    check(&engine.snapshot(Some(&writer)).unwrap(), 399);
    engine.commit(&writer).unwrap();
    check(&before, 0);
    check(&first, 200);
    check(&engine.snapshot(None).unwrap(), 399);
}

#[test]
fn checkpoint_batch_preserves_a_newer_empty_root_with_the_same_manifest() {
    let dir = TestDir::new();
    let engine = checkpoint_engine(&dir.0);
    let data = dir.0.join("tables");
    let store = TabletStore::open(&data).unwrap();
    let empty = TabletId(1);
    let changed = TabletId(65);
    store.register_batch(&[empty, changed]).unwrap();
    let first = write_tablets(&engine, &[(changed, b"first")]);
    let mut staged = Vec::new();
    for tablet in [empty, changed] {
        let _guard = store.lock_publisher(tablet).unwrap();
        staged.push(store.stage_flush_locked(&engine, tablet).unwrap().unwrap());
    }
    // Another publisher advances only the coverage of the empty tablet
    // after the batch has prepared both roots.
    let second = write_tablets(&engine, &[(changed, b"second")]);
    let newer = store.flush(&engine, empty).unwrap().unwrap().coverage();
    assert!(newer.through >= second);
    store.install_batch(&mut staged).unwrap();
    drop(store);

    let store = TabletStore::open_existing(&data).unwrap();
    assert_eq!(store.pin(empty).unwrap().coverage(), Some(newer));
    let view = store.pin(changed).unwrap();
    assert!(view.published_through() < second);
    assert_eq!(view.get(b"k", first).unwrap().unwrap().data.payload(), b"first");
    store.flush_checkpoint_tablets(&engine, &[changed], None).unwrap();
    assert_eq!(
        store
            .pin(changed)
            .unwrap()
            .get(b"k", second)
            .unwrap()
            .unwrap()
            .data
            .payload(),
        b"second"
    );
    store.scrub().unwrap();
}

#[test]
fn restart_after_checkpoint_batch_selects_all_small_roots_before_a_large_one() {
    const ROOT: &str = "CHECKPOINT_BATCH_CRASH_DIR";
    let tablets = [TabletId(1), TabletId(65), TabletId(66)];
    if let Some(path) = std::env::var_os(ROOT) {
        let path = std::path::PathBuf::from(path);
        let engine = checkpoint_engine(&path);
        let store = TabletStore::open(path.join("tables")).unwrap();
        store.register_batch(&tablets).unwrap();
        write_tablets(
            &engine,
            &[
                (tablets[0], b"first"),
                (tablets[1], b"second"),
                (tablets[2], &vec![7; 5 << 20]),
            ],
        );
        // Terminate after durable selection but before in-memory installation.
        sstable_manifest::INTERRUPT_AFTER_COMMIT.set(true);
        store.flush_checkpoint_tablets(&engine, &tablets, None).unwrap();
        panic!("the first publication was never reached");
    }
    let dir = TestDir::new();
    let result = std::process::Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "tests::managed::restart_after_checkpoint_batch_selects_all_small_roots_before_a_large_one",
        ])
        .env(ROOT, &dir.0)
        .status()
        .unwrap();
    assert_eq!(result.code(), Some(72));
    let store = TabletStore::open_existing(dir.0.join("tables")).unwrap();
    for (id, value) in [
        (tablets[0], b"first".as_slice()),
        (tablets[1], b"second".as_slice()),
    ] {
        let view = store.pin(id).unwrap();
        assert_eq!(
            view.get(b"k", view.published_through())
                .unwrap()
                .unwrap()
                .data
                .payload(),
            value
        );
    }
    assert_eq!(store.pin(tablets[2]).unwrap().coverage(), None);
    store.scrub().unwrap();
}
