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
use std::time::{SystemTime, UNIX_EPOCH};
use transaction::{BaseRow, Engine, InsertBase, Isolation, Mutation, Recovery};
use wal::{BaseInfo, Next, Stream};

#[test]
fn scan_tasks_keep_overlapping_ranges_in_their_original_order() {
    let range = |lower, upper| storage_metadata::Range {
        start: Bound::Included(vec![lower]),
        end: Bound::Excluded(vec![upper]),
    };
    let ranges = [range(20, 40), range(70, 80), range(35, 50), range(88, 99)];
    assert_eq!(scan_task_ends(&ranges, &[30, 10, 30, 10], 4), [3, 4]);

    let touching = [range(60, 80), range(40, 60), range(20, 40), range(0, 20)];
    assert_eq!(scan_task_ends(&touching, &[1; 4], 4), [1, 2, 3, 4]);
    assert_eq!(scan_task_ends(&touching, &[2, 8, 1, 1], 2), [2, 4]);
}

#[test]
fn publishes_real_frozen_rows_and_reopens_the_installed_root() {
    let directory = std::env::temp_dir().join(format!(
        "tablet-storage-{}-{}",
        std::process::id(),
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos(),
    ));
    struct Cleanup(std::path::PathBuf);
    impl Drop for Cleanup {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }
    std::fs::create_dir(&directory).unwrap();
    let _cleanup = Cleanup(directory.clone());
    let wal_dir = directory.join("wal");
    std::fs::create_dir(&wal_dir).unwrap();
    let wal = Stream::create(
        &wal_dir,
        BaseInfo {
            curr_lsn: 0,
            prev_lsn: 0,
            prev_scn: 0,
            prev_log_id: 0,
            prev_accumulated_checksum: 0,
        },
        0,
    ).unwrap();
    let mut recovery = Recovery::open(wal, None).unwrap();
    recovery.enable_history_retention();
    recovery.validate_physical_coverage(&[]).unwrap();
    recovery.seal(0).unwrap();
    let engine = recovery.promote().unwrap();
    let tablet = TabletId(1);
    let tx = engine.begin(Isolation::ReadCommitted, false).unwrap();
    let stmt = engine.begin_statement(&tx).unwrap();
    engine
        .insert_statement_batch(
            &tx,
            &stmt,
            tablet,
            &[
                Mutation::insert(b"x", b"first"),
                Mutation::insert(b"x\x00", b"second"),
            ],
            InsertBase {
                upper_version: 0,
                physical_after: 0,
                physical_through: 0,
                rows: &[BaseRow::Absent; 2],
            },
        )
        .unwrap();
    engine.end_statement(&tx, &stmt, false).unwrap();
    let version = engine.commit(&tx).unwrap();
    drop(stmt);
    drop(tx);

    let physical_dir = directory.join("physical");
    let late_tablet = TabletId(2);
    let (coverage, delete_version) = {
        let store = TabletStore::open(&physical_dir).unwrap();
        assert!(matches!(store.pin(tablet), Err(Error::UnregisteredTablet(id)) if id == tablet));
        assert!(
            matches!(store.flush(&engine, tablet), Err(Error::UnregisteredTablet(id)) if id == tablet)
        );
        store.register(tablet).unwrap();
        store.register(late_tablet).unwrap();
        let old = store.pin(tablet).unwrap();
        let mut unsupported = engine.freeze_tablet(tablet, 0).unwrap();
        let mut rows: Vec<_> = unsupported.rows.collect();
        rows[1].data = FrozenTabletData::Sparse(Arc::from(&b"delta"[..]));
        unsupported.rows = rows.into_iter();
        assert!(matches!(
            store.publish(unsupported),
            Err(Error::UnsupportedRow)
        ));
        assert_eq!(store.pin(tablet).unwrap().coverage(), None);
        assert!(
            store
                .pin(tablet)
                .unwrap()
                .versions()
                .unwrap()
                .next()
                .is_none()
        );

        let installed = store.flush(&engine, tablet).unwrap().unwrap();
        store.register(tablet).unwrap();
        assert_eq!(
            store.pin(tablet).unwrap().coverage(),
            Some(installed.coverage())
        );
        assert!(store.flush(&engine, tablet).unwrap().is_none());
        assert_eq!(old.coverage(), None);
        assert_eq!(old.get(b"x", version).unwrap(), None);
        assert!(matches!(
            store.publish(engine.freeze_tablet(tablet, 0).unwrap()),
            Err(Error::StaleRoot)
        ));
        let snapshot = engine.snapshot(None).unwrap();
        let old_lease = old.pin_overlay(&snapshot).unwrap();
        assert_eq!(
            installed.evict(&engine, NonZeroUsize::MAX).unwrap(),
            (0, false)
        );
        drop(old_lease);
        drop(snapshot);
        assert_eq!(
            installed.evict(&engine, NonZeroUsize::MAX).unwrap(),
            (2, false)
        );
        assert!(matches!(
            old.pin_overlay(&engine.snapshot(None).unwrap()),
            Err(Error::Transaction(
                transaction::Error::PhysicalMergeRequired
            ))
        ));
        let tx = engine.begin(Isolation::ReadCommitted, false).unwrap();
        let stmt = engine.begin_statement(&tx).unwrap();
        engine
            .write_statement_batch(
                &tx,
                &stmt,
                tablet,
                &[Mutation::delete_row(b"x", Some(b"x"), b"first")],
            )
            .unwrap();
        engine.end_statement(&tx, &stmt, false).unwrap();
        let delete_version = engine.commit(&tx).unwrap();
        drop(stmt);
        drop(tx);
        let first_root = store.pin(tablet).unwrap();
        let next = store.flush(&engine, tablet).unwrap().unwrap();
        assert_eq!(
            first_root
                .get(b"x", delete_version)
                .unwrap()
                .unwrap()
                .data
                .payload(),
            b"first"
        );
        assert_eq!(next.evict(&engine, NonZeroUsize::MAX).unwrap(), (1, false));
        (next.coverage(), delete_version)
    };
    let checkpoint = engine.checkpoint().unwrap();
    let tx = engine.begin(Isolation::ReadCommitted, false).unwrap();
    let stmt = engine.begin_statement(&tx).unwrap();
    engine
        .write_statement_batch(&tx, &stmt, late_tablet, &[Mutation::put(b"late", b"wal")])
        .unwrap();
    engine.end_statement(&tx, &stmt, false).unwrap();
    engine.commit(&tx).unwrap();
    drop(stmt);
    drop(tx);
    drop(engine);

    let store = TabletStore::open(physical_dir).unwrap();
    let restored = store.pin(tablet).unwrap();
    assert_eq!(restored.coverage(), Some(coverage));
    let wal = Stream::open(&wal_dir).unwrap();
    let mut recovery = Recovery::open(wal.clone(), Some(checkpoint.bytes())).unwrap();
    let incomplete = TabletStore::open(directory.join("incomplete")).unwrap();
    incomplete.register(tablet).unwrap();
    let required = recovery.required_physical_tablets();
    let incomplete_coverage = incomplete.physical_coverage(&required).unwrap();
    assert!(matches!(
        recovery.validate_physical_coverage(&incomplete_coverage),
        Err(transaction::Error::PhysicalMergeRequired)
    ));
    let copied_store = TabletStore::open(directory.join("restored-physical")).unwrap();
    let mut image = Vec::new();
    restored.write_image(&mut image, coverage.through, coverage.replay_lsn).unwrap();
    assert!(matches!(copied_store.read_image(tablet, &image[..image.len() - 1]),
        Err(Error::Transfer(error)) if error.kind() == std::io::ErrorKind::UnexpectedEof));
    assert!(matches!(copied_store.pin(tablet), Err(Error::UnregisteredTablet(_))));
    copied_store.read_image(tablet, image.as_slice()).unwrap();
    let coverage = copied_store.physical_coverage(&required).unwrap();
    recovery.validate_physical_coverage(&coverage).unwrap();
    let start = transaction::Checkpoint::inspect_position(checkpoint.bytes()).unwrap();
    let progress = wal.progress().unwrap();
    let mut cursor = wal.cursor(start.curr_lsn, false);
    while cursor.next(progress.end_scn).unwrap() == Next::Entry {
        recovery
            .apply_record(cursor.lsn(), cursor.scn(), cursor.payload())
            .unwrap();
    }
    recovery.seal(progress.end_lsn).unwrap();
    let engine = Arc::new(recovery.promote().unwrap());
    let current = engine.snapshot(None).unwrap();
    let copied = copied_store.pin_read(tablet, &current).unwrap();
    let rows = copied.get_many(&[b"x", b"x\x00"]).unwrap();
    assert_eq!(rows[0], None);
    assert_eq!(rows[1].as_ref().unwrap().value.as_ref(), b"second");
    drop(copied);
    let write_row = |mutation: Mutation<'_>| {
        let tx = engine.begin(Isolation::ReadCommitted, false).unwrap();
        let stmt = engine.begin_statement(&tx).unwrap();
        engine
            .write_statement_batch(&tx, &stmt, late_tablet, &[mutation])
            .unwrap();
        engine.end_statement(&tx, &stmt, false).unwrap();
        tx
    };
    let late = store.pin_read(late_tablet, &current).unwrap();
    let change = late
        .overlay()
        .read_changes(&[b"late"])
        .unwrap()
        .pop()
        .flatten()
        .unwrap();
    assert_eq!(change.value.as_deref(), Some(&b"wal"[..]));
    assert!(late.physical_row(b"late", u64::MAX).unwrap().is_none());

    assert_eq!(
        late.get_many(&[b"late", b"missing"]).unwrap()[0]
            .as_ref()
            .unwrap()
            .value
            .as_ref(),
        b"wal"
    );
    drop(late);

    let original = columns(&[(16, b"before"), (17, b"disk column")]);
    let seed = write_row(Mutation::put(b"sparse", &original));
    engine.commit(&seed).unwrap();
    drop(seed);
    drop(current);
    let installed = store.flush(&engine, late_tablet).unwrap().unwrap();
    assert_eq!(
        installed.evict(&engine, NonZeroUsize::MAX).unwrap(),
        (2, false)
    );

    let duplicate = engine.begin(Isolation::ReadCommitted, false).unwrap();
    let stmt = engine.begin_statement(&duplicate).unwrap();
    assert!(matches!(
        store.insert_batch(
            &engine,
            &duplicate,
            &stmt,
            late_tablet.into(),
            &[Mutation::insert(b"sparse", b"duplicate")]
        ),
        Err(Error::Transaction(transaction::Error::DuplicateKey {
            row: 0
        }))
    ));
    engine.end_statement(&duplicate, &stmt, true).unwrap();
    engine.abort(&duplicate).unwrap();
    drop(stmt);
    drop(duplicate);

    let before = columns(&[(16, b"before")]);
    let delta = columns(&[(16, b"after")]);
    let full = columns(&[(16, b"after"), (17, b"disk column")]);
    let writer = write_row(Mutation::patch_columns(b"sparse", &delta, &before));
    let own = engine.snapshot(Some(&writer)).unwrap();
    let read = store.pin_read(late_tablet, &own).unwrap();
    let rows = read.get_many(&[b"sparse"]).unwrap();
    let row = rows[0].as_ref().unwrap();
    assert_eq!(row.version, VisibleVersion::OwnWrite);
    assert_eq!(row.value.as_ref(), full);
    assert_eq!(read.count_range_rows(Bound::Included(b"sparse"), Bound::Included(b"sparse"), 1)
        .unwrap(), (1, true));
    for reverse in [false, true] {
        let (key, scan_row) = read
            .scan(ScanRange {
                lower: Bound::Included(b"sparse"),
                upper: Bound::Included(b"sparse"),
                reverse,
                limit: 1,
            })
            .unwrap()
            .next()
            .unwrap()
            .unwrap();
        assert_eq!(key, b"sparse");
        assert_eq!(scan_row, *row);
    }
    drop(read);
    drop(own);
    let patched = engine.commit(&writer).unwrap();
    drop(writer);

    let current = engine.snapshot(None).unwrap();
    let read = store.pin_read(late_tablet, &current).unwrap();
    let rows = read.get_many(&[b"sparse"]).unwrap();
    assert_eq!(rows[0].as_ref().unwrap().value.as_ref(), full);
    drop(read);
    drop(current);

    let installed = store.flush(&engine, late_tablet).unwrap().unwrap();
    assert_eq!(
        installed.evict(&engine, NonZeroUsize::MAX).unwrap(),
        (1, false)
    );
    let physical = store.pin(late_tablet).unwrap();
    assert_eq!(
        physical
            .get(b"sparse", patched)
            .unwrap()
            .unwrap()
            .data
            .payload(),
        full
    );
    let current = engine.snapshot(None).unwrap();
    let deleted = store.pin_read(tablet, &current).unwrap();
    assert_eq!(deleted.get_many(&[b"x", b"missing"]).unwrap(), [None, None]);

    let historical = current.committed_at(version).unwrap();
    let read = store.pin_read(tablet, &historical).unwrap();
    assert_eq!(
        read.physical_row(b"x", u64::MAX)
            .unwrap()
            .unwrap()
            .data
            .payload(),
        b"first"
    );
    assert_eq!(restored.get(b"x", version - 1).unwrap(), None);
    assert_eq!(
        restored.get(b"x", version).unwrap().unwrap().data.payload(),
        b"first"
    );
    assert!(matches!(
        restored.get(b"x", delete_version).unwrap().unwrap().data,
        FrozenTabletData::Delete(_)
    ));
    let keys: Vec<_> = restored
        .versions()
        .unwrap()
        .map(|row| row.unwrap().key)
        .collect();
    assert_eq!(keys, [b"x".to_vec(), b"x".to_vec(), b"x\x00".to_vec()]);
    let prefix_key: Vec<_> = restored
        .versions_in(Bound::Included(b"x"), Bound::Included(b"x"))
        .unwrap()
        .map(|row| row.unwrap().version)
        .collect();
    assert_eq!(prefix_key, [delete_version, version]);
    let next_keys: Vec<_> = restored
        .versions_in(Bound::Excluded(b"x"), Bound::Included(b"x\x00"))
        .unwrap()
        .map(|row| row.unwrap().key)
        .collect();
    assert_eq!(next_keys, [b"x\x00".to_vec()]);
    assert_eq!(
        restored
            .versions_in(Bound::Unbounded, Bound::Excluded(b"x"))
            .unwrap()
            .count(),
        0
    );
    assert!(matches!(
        store.pin(TabletId(3)),
        Err(Error::UnregisteredTablet(_))
    ));
    drop(read);
    drop(historical);
    drop(deleted);
    drop(current);
    check_scan_pages(&store, &engine);
    check_index_verification(&engine, &directory.join("index-verification"));
    check_fork_snapshot(&engine, &directory.join("fork-snapshot"));
    check_batched_publication(&engine, &directory.join("batched-physical"));
    check_long_row_keys(&engine, &directory.join("long-keys"));
    check_block_sstable(&engine, &directory.join("sstable-data"));
    check_sstable_rows(&directory.join("sstable-rows"));
    check_backfill_writer(&engine, &directory.join("backfill-writer"));
    check_sequence_restore(&engine, &directory.join("native-sequence"));
    check_backfill_wal(&directory.join("index-backfill-wal"));
    check_history_compaction(&directory.join("native-history"));
    check_interrupted_restore(&directory.join("interrupted-restore"));
    check_major_sums(&directory.join("major-sums"));
    check_pending_images(&engine, &directory);
}

fn check_sstable_rows(path: &Path) {
    use storage_io::{BlockConfig, FileSize, GrowthPolicy, SpaceBudget};

    let tablet = TabletId(813);
    let block_size = 64 * 1024;
    let budget = SpaceBudget::default();
    let config = BlockConfig {
        block_size,
        initial_size: FileSize::Bytes(2 * block_size),
        direct_io: false,
        punch_holes: false,
    };
    let growth = GrowthPolicy {
        max_bytes: 32 * 1024 * 1024,
        next_bytes: 16 * block_size,
    };
    let open = || {
        let metadata = storage_metadata::Store::open(path.with_extension("metadata")).unwrap();
        sstable_manifest::Store::open(metadata, path, config, budget, file_io::DirectoryDurability::Required, &mut Default::default()).unwrap()
    };
    let store = open();
    let image = |n: i64, full: bool| {
        let mut image = storage_row::Encoder::with_capacity(128);
        image.push(2, Some(&(n - 50).to_le_bytes())).unwrap();
        if full { image.push(3, (n % 3 != 0).then_some(&[0x5b; 64][..])).unwrap(); }
        image.finish_image(0).unwrap()
    };
    let schema = Arc::new(storage_row::Layout::new(0, (1..=3).map(|id| storage_row::Column {
        id,
        kind: if id == 2 { storage_row::Kind::Signed64 } else { storage_row::Kind::Bytes },
        nullable: id == 3, added: 0, dropped: None, missing: None,
    }).collect()).unwrap());
    let mut formats = Vec::new();
    for encoding in [None, Some(RowStoreType::Encoding), Some(RowStoreType::Selective)] {
        for compression in [Compression::Off, Compression::Zstd, Compression::Zlib] {
            let id = TabletId(900 + formats.len() as u64);
            let writer = sstable::Writer::new(store.data_file().unwrap(), id, 60 * 1024, growth, budget).unwrap();
            let mut writer = sstable::RowWriter::new(writer, 4096).unwrap()
                .with_policy(BlockPolicy { encoding, compression })
                .with_layout(Some(schema.clone())).unwrap();
            for n in 0..100i64 {
                writer.append(&PhysicalRow {
                    key: n.to_be_bytes().to_vec(), version: 1,
                    data: FrozenTabletData::Value(image(n, true).into()),
                }).unwrap();
            }
            let table = Arc::new(writer.finish().unwrap().unwrap());
            store.publish(id, &[], &[table], |tx| {
                tx.put(&Key::Root.for_tablet(id), &TabletRoot { coverage: None, backfill: None }.encode())
            }).unwrap();
            formats.push(id);
        }
    }
    drop(store);
    let store = open();
    for id in formats {
        let pinned = store.pin(id).unwrap();
        let table = &pinned.tables[0];
        let rows = table.rows(storage_metadata::Range::all(), true);
        let mut projected = sstable::Rows::new(table.clone(), storage_metadata::Range::all(), true, sstable::Projection::Columns(Arc::from([2])));
        let mut count = 0;
        for row in rows {
            let n = 99 - count;
            assert_eq!(row.unwrap().data.payload(), image(n, true));
            assert_eq!(projected.next().unwrap().unwrap().data.payload(), image(n, false));
            count += 1;
        }
        assert_eq!(count, 100);
        assert!(projected.next().is_none());
    }
    let table = sstable::Writer::new(store.data_file().unwrap(), tablet, 60 * 1024, growth, budget).unwrap();
    {
        use std::io::{Seek, SeekFrom, Write};
        use storage_row::{Column, Encoder, Kind, Layout};
        let layout = Layout::new(0, (1..=3).map(|id| Column {
            id, kind: Kind::Bytes, nullable: false, added: 0, dropped: None, missing: None,
        }).collect()).unwrap();
        let mut writer = sstable::RowWriter::new(table, 4096).unwrap().with_layout(Some(Arc::new(layout))).unwrap();
        let image = |both| {
            let mut row = Encoder::with_capacity(200_000);
            row.push(2, Some(&[0x31; 70_000])).unwrap();
            if both { row.push(3, Some(&[0xa7; 70_000])).unwrap(); }
            row.finish_image(0).unwrap()
        };
        writer.append(&PhysicalRow {
            key: b"x".to_vec(), version: 1, data: FrozenTabletData::Value(image(true).into()),
        }).unwrap();
        let table = writer.finish().unwrap().unwrap();
        let scan = || table.rows(storage_metadata::Range::all(), false);
        assert_eq!(scan().next().unwrap().unwrap().data.payload(), image(true));
        let data = std::fs::read(path).unwrap();
        let offset = data.windows(64).position(|v| v == [0xa7; 64]).unwrap();
        let mut file = std::fs::OpenOptions::new().write(true).open(path).unwrap();
        file.seek(SeekFrom::Start(offset as u64)).unwrap();
        file.write_all(&[0]).unwrap();
        file.sync_all().unwrap();
        let selected = sstable::Rows::new(&table, storage_metadata::Range::all(), false, sstable::Projection::Columns(Arc::from([2]))).next().unwrap().unwrap();
        assert_eq!(selected.data.payload(), image(false));
        assert!(scan().next().unwrap().is_err());
    }
    let table = sstable::Writer::new(store.data_file().unwrap(), tablet, 60 * 1024, growth, budget).unwrap();
    let mut writer = sstable::RowWriter::new(table, 512).unwrap();
    let mut lob = vec![0x5a; MAX_ROW_BYTES];
    lob[127 * 1024] = 0x75;
    let expected = [
        PhysicalRow {
            key: b"k\0".to_vec(),
            version: 5,
            data: FrozenTabletData::Delete(Arc::from(b"k\0".as_slice())),
        },
        PhysicalRow {
            key: b"k\0".to_vec(),
            version: 2,
            data: FrozenTabletData::Value(Arc::from(lob)),
        },
        PhysicalRow {
            key: b"s".repeat(24_000),
            version: 4,
            data: FrozenTabletData::Value(Arc::from(b"wide boundary".as_slice())),
        },
        PhysicalRow {
            key: b"t".repeat(20_000),
            version: 3,
            data: FrozenTabletData::Value(Arc::from(b"wide key".as_slice())),
        },
        PhysicalRow {
            key: b"z".repeat(20_000),
            version: 8,
            data: FrozenTabletData::Value(Arc::from(b"last".as_slice())),
        },
    ];
    for row in &expected {
        writer.append(row).unwrap();
    }
    let table = Arc::new(writer.finish().unwrap().unwrap());
    assert!(table.macroblock_count() > 1);
    store.publish(tablet, &[], &[table], |txn| {
        let root = TabletRoot { coverage: None, backfill: None };
        txn.put(&Key::Root.for_tablet(tablet), &root.encode())
    }).unwrap();
    drop(store);

    let store = open();
    let pinned = store.pin(tablet).unwrap();
    let table = &pinned.tables[0];
    let rows = table
        .rows(storage_metadata::Range::all(), false)
        .collect::<Result<Vec<_>, _>>()
        .unwrap();
    assert_eq!(rows, expected);
    let rows = table
        .rows(point_range(tablet, b"k\0", 4), false)
        .collect::<Result<Vec<_>, _>>()
        .unwrap();
    assert_eq!(rows, expected[1..2]);
    let rows = table
        .rows(storage_metadata::Range::all(), true)
        .collect::<Result<Vec<_>, _>>()
        .unwrap();
    assert!(rows.iter().eq(expected.iter().rev()));
}

fn check_block_sstable(engine: &Engine, path: &Path) {
    use micro_block::{
        Cell, FlatAppendOptions, FlatDatum, FlatFinishOptions, FlatRowInfo, FlatWriter,
        FlatWriterConfig,
    };
    use storage_io::{
        BlockConfig, BlockError, FileSize, GrowthPolicy, SpaceBudget, HEADER_PAGE_SIZE,
    };

    let tablet = TabletId(812);
    let block_size = HEADER_PAGE_SIZE as u64;
    let capacity = block_size * 5;
    let config = BlockConfig {
        block_size,
        initial_size: FileSize::Bytes(capacity),
        direct_io: false,
        punch_holes: false,
    };
    let budget = SpaceBudget::default();
    let metadata = path.with_extension("metadata");
    let growth = GrowthPolicy {
        max_bytes: capacity,
        next_bytes: 0,
    };
    let open = || {
        let kv = storage_metadata::Store::open(&metadata).unwrap();
        let store = sstable_manifest::Store::open(kv.clone(), path, config, budget, file_io::DirectoryDurability::Required, &mut Default::default()).unwrap();
        (kv, store)
    };
    let (kv, store) = open();
    let write = |mutations: &[Mutation<'_>]| {
        let tx = engine.begin(Isolation::ReadCommitted, false).unwrap();
        let statement = engine.begin_statement(&tx).unwrap();
        engine
            .write_statement_batch(&tx, &statement, tablet, mutations)
            .unwrap();
        engine.end_statement(&tx, &statement, false).unwrap();
        engine.commit(&tx).unwrap()
    };
    let old = [0x81; 600];
    let new = [0x82; 600];
    let tail = [0x83; 600];
    let before = write(&[Mutation::put(b"k", &old)]);
    let after = write(&[Mutation::put(b"k", &new), Mutation::put(b"k\0", &tail)]);

    let mut writer = sstable::Writer::new(store.data_file().unwrap(), tablet, 1024, growth, budget).unwrap();
    let (boundary, rows) = engine
        .freeze_committed_tablet(tablet, 0)
        .unwrap()
        .into_rows();
    let mut first_microblock = None;
    for row in rows {
        let row = row.unwrap();
        let transaction::FrozenRowVersion::Committed { version } = row.version else {
            panic!("expected committed row");
        };
        let mut microblock = FlatWriter::new(FlatWriterConfig {
            column_count: 3,
            rowkey_column_count: 2,
            micro_block_size_limit: 1024,
            block_size_upper_bound: 1024,
            need_column_checksums: false,
            build_hash_index: false,
        })
        .unwrap();
        assert!(
            !microblock
                .append_row(
                    &[
                        FlatDatum::RawBytes(&row.key),
                        FlatDatum::Bytes(&version.to_le_bytes()),
                        FlatDatum::RawBytes(row.data.payload()),
                    ],
                    FlatRowInfo {
                        row_flag: 3,
                        multi_version_flag: 0,
                        rowkey_column_count: 2,
                        column_count: 3,
                        trans_id: 0,
                    },
                    FlatAppendOptions {
                        block_size_upper_bound: 1024,
                        skip_hash_index: true,
                        ends_rowkey: true
                    },
                    || unreachable!(),
                )
                .unwrap()
                .is_full
        );
        let bytes = microblock
            .finish(
                FlatFinishOptions {
                    single_version_rows: false,
                    contain_uncommitted_rows: false,
                    is_last_row_last_flag: false,
                    has_string_out_row: false,
                    all_lob_in_row: true,
                    has_min_merged_trans_version: false,
                    min_merged_trans_version: 0,
                    max_merged_trans_version: 0,
                },
                &[],
            )
            .unwrap();
        first_microblock.get_or_insert_with(|| bytes.clone());
        writer.append_microblock(&bytes).unwrap();
    }
    let table = Arc::new(writer.finish().unwrap().unwrap());
    assert_eq!(table.macroblock_count(), 3);
    let reference = table.reference();
    let manifest_key = Key::Root.for_tablet(tablet);
    let root = TabletRoot {
        coverage: Some(TabletPublication {
            tablet,
            from_exclusive: 0,
            through: boundary.applied_position().prev_scn,
            replay_lsn: boundary.applied_position().curr_lsn,
        }),
        backfill: None,
    }
    .encode();
    store
        .publish(tablet, &[], &[table], |txn| txn.put(&manifest_key, &root))
        .unwrap();
    let expected = [reference];
    let stale_group = [(tablet, expected.as_slice(), &[][..]), (TabletId(813), expected.as_slice(), &[][..])];
    assert!(matches!(
        store.publish_group(stale_group, |_| panic!("a stale group changed metadata")),
        Err(sstable_manifest::Error::Stale)
    ));
    assert_eq!(store.pin(tablet).unwrap().tables[0].reference(), reference);
    assert!(matches!(
        store.publish(tablet, &[], &[], |_| panic!(
            "stale writer changed metadata"
        )),
        Err(sstable_manifest::Error::Stale)
    ));
    drop(store);
    drop(kv);

    let (kv, store) = open();
    let pinned = store.pin_with_metadata(tablet).unwrap();
    assert_eq!(
        pinned.snapshot.get(&manifest_key).unwrap().as_deref(),
        Some(root.as_slice())
    );
    let table = Arc::clone(&pinned.tables[0]);
    assert_eq!(table.lower_bound(b"k").unwrap(), Some(0));
    assert_eq!(table.lower_bound(b"k\0").unwrap(), Some(2));
    assert_eq!(table.lower_bound(b"z").unwrap(), None);
    let expected = [
        (b"k".as_slice(), after, new),
        (b"k", before, old),
        (b"k\0", after, tail),
    ];
    for (position, (key, version, value)) in expected.iter().enumerate() {
        let bytes = table.read_macroblock(position).unwrap();
        let block = bytes.open().unwrap();
        let mut scratch = Vec::new();
        let child = block
            .microblock(block.lower_bound(key).unwrap().unwrap(), &mut scratch)
            .unwrap();
        assert_eq!(child.cell(0, 0).unwrap(), Cell::Bytes(key));
        assert_eq!(child.cell(0, 1).unwrap().as_u64().unwrap(), *version);
        assert_eq!(child.cell(0, 2).unwrap(), Cell::Bytes(value));
    }
    store
        .publish(tablet, &[reference], &[], |txn| {
            txn.delete(&manifest_key).map(drop)
        })
        .unwrap();
    assert!(matches!(store.pin(tablet), Err(Error::UnregisteredTablet(_))));
    assert!(kv.get(&manifest_key).unwrap().is_none());
    assert_eq!(
        pinned.tables[0]
            .read_macroblock(0)
            .unwrap()
            .open()
            .unwrap()
            .microblock_count(),
        1
    );
    let microblock = first_microblock.unwrap();
    let mut replacement = sstable::Writer::new(store.data_file().unwrap(), tablet, 1024, growth, budget).unwrap();
    replacement.append_microblock(&microblock).unwrap();
    assert!(matches!(
        replacement.finish(),
        Err(sstable::Error::Block(BlockError::Exhausted))
    ));
    assert!(!store.reclaim().unwrap());
    store.scrub().unwrap();
    drop(table);
    drop(pinned);

    // Retired pages stay reserved until the cleanup transaction commits.
    assert_eq!(store.data_file().unwrap().snapshot().free_blocks,0);
    assert!(store.reclaim().unwrap());
    assert!(!store.reclaim().unwrap());
    store.scrub().unwrap();
    let mut replacement = sstable::Writer::new(store.data_file().unwrap(), tablet, 1024, growth, budget).unwrap();
    replacement.append_microblock(&microblock).unwrap();
    assert_ne!(replacement.finish().unwrap().unwrap().reference(), reference);
    drop(store);
    drop(kv);

    // Restart observes the committed bitmap and the consumed retirement.
    let (_kv, store) = open();
    assert!(matches!(store.pin(tablet), Err(Error::UnregisteredTablet(_))));
    let mut replacement = sstable::Writer::new(store.data_file().unwrap(), tablet, 1024, growth, budget).unwrap();
    replacement.append_microblock(&microblock).unwrap();
    assert_ne!(replacement.finish().unwrap().unwrap().reference(), reference);
}

fn check_fork_snapshot(engine: &Arc<transaction::Engine>, directory: &Path) {
    use std::time::{Duration, Instant};

    let source = TabletId(780);
    let target = TabletId(781);
    let store = TabletStore::open(directory).unwrap();
    store.register(source).unwrap();
    let write = |tablet, changes: &[Mutation<'_>]| {
        let tx = engine.begin(Isolation::ReadCommitted, false).unwrap();
        let statement = engine.begin_statement(&tx).unwrap();
        engine.write_statement_batch(&tx, &statement, tablet, changes).unwrap();
        engine.end_statement(&tx, &statement, false).unwrap();
        engine.commit(&tx).unwrap()
    };
    write(source, &[Mutation::put(b"a", b"physical"), Mutation::put(b"b", b"deleted")]);
    store.flush_and_reclaim(engine, source, 0, Instant::now() + Duration::from_secs(30)).result.unwrap();
    write(source, &[
        Mutation::put(b"a", b"resident"),
        Mutation::delete_row(b"b", Some(b"b"), b"deleted"),
        Mutation::put(b"c", b"new"),
    ]);
    let version = engine.snapshot(None).unwrap();
    let lsn = engine.applied_wal_position(version.version()).unwrap().curr_lsn;
    write(source, &[Mutation::put(b"a", b"later")]);
    store.fork_tablet(source, target, &version, lsn).unwrap();
    store.fork_tablet(source, target, &version, lsn).unwrap();
    drop(store);
    let store = TabletStore::open(directory).unwrap();
    let root = store.pin(target).unwrap();
    assert_eq!(root.get(b"a", version.version()).unwrap().unwrap().data,
               FrozenTabletData::Value(Arc::from(&b"resident"[..])));
    assert!(root.get(b"b", version.version()).unwrap().is_none());
    assert_eq!(root.get(b"c", version.version()).unwrap().unwrap().data,
               FrozenTabletData::Value(Arc::from(&b"new"[..])));
}

fn check_index_verification(engine: &transaction::Engine, directory: &Path) {
    use std::time::{Duration, Instant};

    let store = TabletStore::open(directory).unwrap();
    let data = TabletId(776);
    let index = TabletId(777);
    let swapped = TabletId(778);
    let snapshot = {
        let tx = engine.begin(Isolation::ReadCommitted, false).unwrap();
        let stmt = engine.begin_statement(&tx).unwrap();
        for (tablet, rows) in [
            (data, [columns(&[(1, b"a")]), columns(&[(1, b"b"), (2, b"y")])]),
            (index, [columns(&[(1, b"b"), (2, b"y")]), columns(&[(1, b"a"), (2, b"x")])]),
            (swapped, [columns(&[(1, b"a"), (2, b"y")]), columns(&[(1, b"b"), (2, b"x")])]),
        ] {
            store.register(tablet).unwrap();
            engine.insert_statement_batch(
                &tx, &stmt, tablet, &[Mutation::insert(b"1", &rows[0]), Mutation::insert(b"2", &rows[1])],
                InsertBase { upper_version: 0, physical_after: 0, physical_through: 0, rows: &[BaseRow::Absent; 2] },
            ).unwrap();
        }
        engine.end_statement(&tx, &stmt, false).unwrap();
        engine.commit(&tx).unwrap()
    };
    let projection = || vec![
        IndexColumn { id: 1, default: None },
        IndexColumn { id: 2, default: Some(b"x".to_vec()) },
    ];
    let deadline = Instant::now() + Duration::from_secs(30);
    for tablet in [data, index, swapped] {
        store.flush_and_reclaim(engine, tablet, snapshot, deadline).result.unwrap();
    }
    let tx = engine.begin(Isolation::ReadCommitted, false).unwrap();
    let stmt = engine.begin_statement(&tx).unwrap();
    engine.write_statement_batch(
        &tx, &stmt, data, &[Mutation::put(b"1", &columns(&[(1, b"new")]))],
    ).unwrap();
    engine.end_statement(&tx, &stmt, false).unwrap();
    let newer = engine.commit(&tx).unwrap();
    store.flush_and_reclaim(engine, data, newer, deadline).result.unwrap();
    let mut verification = store.start_index_verification(vec![data], vec![index], projection(), snapshot).unwrap();
    let budget = NonZeroUsize::MIN;
    assert_eq!(verification.advance(budget, Instant::now()).unwrap(), None);
    for _ in 0..6 {
        assert_eq!(verification.advance(budget, deadline).unwrap(), None);
    }
    let equal = verification.advance(budget, deadline).unwrap().unwrap();
    let single = store.start_index_verification(vec![data], vec![index], projection(), snapshot).unwrap()
        .advance(NonZeroUsize::MAX, deadline).unwrap().unwrap();
    let different = store.start_index_verification(vec![data], vec![swapped], projection(), snapshot).unwrap()
        .advance(NonZeroUsize::MAX, deadline).unwrap().unwrap();
    assert_eq!(equal, single);
    assert_eq!(equal.data, equal.index);
    assert_eq!(different.data.rows, different.index.rows);
    assert_ne!(different.data.hash, different.index.hash);
}

fn check_sequence_restore(engine: &Arc<transaction::Engine>, directory: &Path) {
    use std::num::NonZeroU64;
    use std::time::{Duration, Instant};

    let tablet = TabletId(774);
    let primary = TabletStore::open(directory.join("primary")).unwrap();
    primary.register(tablet).unwrap();
    let count = NonZeroU64::new(3).unwrap();
    let deadline = Instant::now() + Duration::from_secs(15);
    let reserve = || primary.reserve_sequence(engine, tablet, count, deadline).unwrap();
    let mut ranges = std::thread::scope(|scope| {
        let worker = scope.spawn(reserve);
        [reserve(), worker.join().unwrap()]
    });
    ranges.sort_by_key(|range| range.start);
    assert_eq!(ranges, [1..4, 4..7]);
    let upper_bound = NonZeroU64::new(12).unwrap();
    primary.advance_sequence(engine, tablet, upper_bound, deadline).unwrap();
    primary.advance_sequence(engine, tablet, count, deadline).unwrap();
    assert_eq!(primary.sequence_upper_bound(tablet).unwrap(), 12);
    let mut bytes = Vec::new();
    primary.pin(tablet).unwrap().write_image(&mut bytes, 0, 0).unwrap();
    let copied = directory.join("standby");
    TabletStore::open(&copied).unwrap().read_image(tablet, bytes.as_slice()).unwrap();
    let restored = TabletStore::open(copied).unwrap();
    let mut earlier = Vec::from(tablet.0.to_be_bytes());
    earlier.extend_from_slice(&4_u64.to_be_bytes());
    restored.apply_sequence_reservation(&earlier).unwrap();
    assert_eq!(restored.reserve_sequence(engine, tablet, count, deadline).unwrap(), 12..15);
}

#[test]
fn spanning_key_and_value_survive_tablet_image_transfer() {
    let directory = std::env::temp_dir().join(format!("tablet-spanning-image-{}", std::process::id()));
    let source = TabletStore::open(directory.join("source")).unwrap();
    let target = TabletStore::open(directory.join("target")).unwrap();
    let tablet = TabletId(1);
    let coverage = TabletPublication { tablet, from_exclusive: 0, through: 2, replay_lsn: 100 };
    let point = TabletRestorePoint {
        tablet, coverage: Some(coverage), history_floor: 0, backfill: None, attempt: None,
    };
    // The KV adapter adds a byte before the largest supported user key.
    let key = vec![1; 2 * 1024 * 1024 + 1];
    let value = Arc::<[u8]>::from(vec![9; sstable::MAX_STORED_VALUE_BYTES]);
    let row = PhysicalRow { key: key.clone(), version: 2, data: FrozenTabletData::Value(value.clone()) };
    source.restore_tablet(point, [Ok(row)]).unwrap();
    let mut image = Vec::new();
    source.pin(tablet).unwrap().write_image(&mut image, coverage.through, coverage.replay_lsn).unwrap();
    target.read_image(tablet, &image[..]).unwrap();
    assert_eq!(target.pin(tablet).unwrap().get(&key, 2).unwrap().unwrap().data.payload(), &*value);
    drop((source, target));
    std::fs::remove_dir_all(directory).unwrap();
}

fn check_interrupted_restore(directory: &Path) {
    let tablet = TabletId(23);
    let point = TabletRestorePoint {
        tablet,
        coverage: Some(TabletPublication { tablet, from_exclusive: 0, through: 50, replay_lsn: 4096 }),
        history_floor: 30,
        backfill: None,
        attempt: None,
    };
    let phased = |key: &[u8], version, data| {
        Ok(PhysicalRow { key: key.to_vec(), version, data })
    };
    let large_value = Arc::<[u8]>::from(vec![7; 1024 * 1024]);
    let store = TabletStore::open(directory).unwrap();
    let interrupted = [
        phased(b"abandoned", 50, FrozenTabletData::Value(large_value)),
        Err(Error::Corrupt),
    ];
    assert!(matches!(store.restore_tablet(point, interrupted), Err(Error::Corrupt)));
    assert!(store.is_empty().unwrap(), "the failed image must publish no metadata");
    assert!(matches!(store.pin(tablet), Err(Error::UnregisteredTablet(id)) if id == tablet));
    drop(store);

    let store = TabletStore::open(directory).unwrap();
    let replacement = [
        phased(b"fresh", 50, FrozenTabletData::Delete(Arc::from(&b"fresh"[..]))),
        phased(b"fresh", 30, FrozenTabletData::Value(Arc::from(&b"prior"[..]))),
        phased(b"live", 40, FrozenTabletData::Value(Arc::from(&b"value"[..]))),
    ];
    store.restore_tablet(point, replacement).unwrap();
    drop(store);

    let store = TabletStore::open(directory).unwrap();
    assert!(store.store.snapshot().unwrap()
        .scan(storage_metadata::Range::prefix(&row_namespace(tablet))).unwrap().next().is_none());
    let physical = store.pin(tablet).unwrap();
    assert_eq!(physical.restore_point(), point);
    assert_eq!(physical.versions().unwrap().count(), 3);
    assert_eq!(physical.get(b"abandoned", 50).unwrap(), None);
    assert!(matches!(physical.get(b"fresh", 29),
        Err(Error::Transaction(transaction::Error::SnapshotExpired))));
    assert_eq!(physical.get(b"fresh", 30).unwrap().unwrap().data.payload(), b"prior");
    assert!(matches!(physical.get(b"fresh", 50).unwrap().unwrap().data, FrozenTabletData::Delete(_)));
    assert!(matches!(store.restore_tablet(point, []), Err(Error::StaleRoot)));
    assert_eq!(physical.get(b"live", 50).unwrap().unwrap().data.payload(), b"value");

    let mut image = Vec::new();
    physical.write_image(&mut image, 40, 3072).unwrap();
    let target = TabletStore::open(directory.join("trimmed")).unwrap();
    target.read_image(tablet, image.as_slice()).unwrap();
    let trimmed = target.pin(tablet).unwrap();
    assert_eq!(trimmed.coverage().unwrap().through, 40);
    assert_eq!(trimmed.coverage().unwrap().replay_lsn, 3072);
    assert_eq!(trimmed.get(b"fresh", 40).unwrap().unwrap().data.payload(), b"prior");
    assert!(matches!(physical.write_image(Vec::new(), 29, 3072), Err(Error::InvalidExport)));
}

fn check_history_compaction(directory: &Path) {
    std::fs::create_dir(directory).unwrap();
    let wal_dir = directory.join("wal");
    std::fs::create_dir(&wal_dir).unwrap();
    let wal = Stream::create(&wal_dir, BaseInfo {
        curr_lsn: 0, prev_lsn: 0, prev_scn: 0, prev_log_id: 0, prev_accumulated_checksum: 0,
    }, 0).unwrap();
    let mut recovery = Recovery::open(wal, None).unwrap();
    recovery.enable_history_retention();
    recovery.seal(0).unwrap();
    let engine = recovery.promote().unwrap();
    let tablet = TabletId(1);
    let data = directory.join("physical");
    let store = TabletStore::open(&data).unwrap();
    store.register(tablet).unwrap();
    let write = |tablet, mutations: &[Mutation<'_>]| {
        let tx = engine.begin(Isolation::ReadCommitted, false).unwrap();
        let stmt = engine.begin_statement(&tx).unwrap();
        engine.write_statement_batch(&tx, &stmt, tablet, mutations).unwrap();
        engine.end_statement(&tx, &stmt, false).unwrap();
        engine.commit(&tx).unwrap()
    };
    let first = write(tablet, &[Mutation::put(b"dead", b"original"), Mutation::put(b"k", b"one")]);
    let held = engine.snapshot(None).unwrap();
    write(tablet, &[Mutation::put(b"k", b"two")]);
    let latest = write(tablet, &[
        Mutation::delete_row(b"dead", Some(b"dead"), b"original"), Mutation::put(b"k", b"three"),
    ]);
    store.flush(&engine, tablet).unwrap().unwrap();
    engine.advance_history_floor(latest).unwrap();
    let old = store.pin_read(tablet, &held).unwrap();
    assert_eq!(store.compact_history(engine.reader(), tablet).unwrap(), 0);
    assert_eq!(old.get_many(&[b"k"]).unwrap()[0].as_ref().unwrap().value.as_ref(), b"one");
    drop(old);
    drop(held);

    let pinned = store.pin(tablet).unwrap();
    assert_eq!(store.compact_history(engine.reader(), tablet).unwrap(), 3);
    assert_eq!(pinned.get(b"k", first).unwrap().unwrap().data.payload(), b"one");
    assert!(matches!(store.pin(tablet).unwrap().get(b"k", first),
        Err(Error::Transaction(transaction::Error::SnapshotExpired))));
    drop(pinned);
    drop(store);

    let store = TabletStore::open(&data).unwrap();
    assert_eq!(store.compact_history(engine.reader(), tablet).unwrap(), 0);
    let physical = store.pin(tablet).unwrap();
    assert_eq!(physical.versions().unwrap().count(), 2);
    assert!(matches!(physical.get(b"dead", latest).unwrap().unwrap().data, FrozenTabletData::Delete(_)));
    assert_eq!(physical.get(b"k", latest).unwrap().unwrap().data.payload(), b"three");

    let adjacent = TabletId(2);
    store.register(adjacent).unwrap();
    write(adjacent, &[Mutation::put(b"key", b"base")]);
    let idle_version = write(adjacent, &[Mutation::put(b"key", b"current")]);
    store.flush(&engine, adjacent).unwrap().unwrap();
    engine.advance_history_floor(idle_version).unwrap();
    assert_eq!(store.history_candidates(None, 64).unwrap(), [adjacent]);
    let busy = store.lock_publisher(adjacent).unwrap();
    assert_eq!(store.try_compact_history(&engine, adjacent).unwrap(), 0);
    drop(busy);
    assert_eq!(store.try_compact_history(&engine, adjacent).unwrap(), 1);
    assert_eq!(store.pin(adjacent).unwrap().versions().unwrap().count(), 1);
    assert!(store.history_candidates(None, 64).unwrap().is_empty());
    assert!(!store.remove_retired_tablet(tablet, NonZeroUsize::MIN).unwrap());
    assert!(matches!(store.pin(tablet), Err(Error::UnregisteredTablet(id)) if id == tablet));
    assert!(matches!(store.register(tablet), Err(Error::StaleRoot)));
    assert_eq!(physical.get(b"k", latest).unwrap().unwrap().data.payload(), b"three");
    drop(physical);
    drop(store);

    let store = TabletStore::open(&data).unwrap();
    assert!(store.remove_retired_tablet(tablet, NonZeroUsize::MIN).unwrap());
    assert!(store.remove_retired_tablet(tablet, NonZeroUsize::MIN).unwrap());
    for kind in 0..=5 {
        assert!(store.store.snapshot().unwrap()
            .scan(storage_metadata::Range::prefix(&metadata::tablet_prefix(kind, tablet))).unwrap().next().is_none());
    }
    assert_eq!(store.pin(adjacent).unwrap().get(b"key", idle_version)
        .unwrap().unwrap().data.payload(), b"current");

    let major = TabletId(3);
    store.register(major).unwrap();
    let baseline = write(major, &[Mutation::put(b"a", b"base"), Mutation::put(b"b", b"deleted later")]);
    assert!(matches!(store.install_major_baseline(engine.reader(), major, baseline), Err(Error::CutoffPending)));
    store.flush(&engine, major).unwrap().unwrap();
    let pinned = store.pin(major).unwrap();
    store.install_major_baseline(engine.reader(), major, baseline).unwrap();
    assert_ne!(pinned.table_references(), store.pin(major).unwrap().table_references());
    assert_eq!(pinned.major_baseline().unwrap(), None);
    assert_eq!(pinned.get(b"a", baseline).unwrap().unwrap().data.payload(), b"base");
    drop(pinned);
    write(major, &[Mutation::put(b"a", b"intermediate")]);
    let latest = write(major, &[
        Mutation::put(b"a", b"current"),
        Mutation::delete_row(b"b", Some(b"b"), b"deleted later"),
    ]);
    store.flush(&engine, major).unwrap().unwrap();
    engine.advance_history_floor(latest).unwrap();
    assert_eq!(store.compact_history(engine.reader(), major).unwrap(), 1);
    drop(store);

    let store = TabletStore::open(&data).unwrap();
    store.install_major_baseline(engine.reader(), major, baseline).unwrap();
    let physical = store.pin(major).unwrap();
    assert_eq!(physical.major_baseline().unwrap(), Some(baseline));
    let versions = physical.versions().unwrap().collect::<Result<Vec<_>, _>>().unwrap();
    assert_eq!(versions.iter().map(|row| row.version).collect::<Vec<_>>(), [latest, baseline, latest, baseline]);
    assert_eq!(physical.major_row(b"a").unwrap().unwrap().value.as_ref(), b"base");
    assert_eq!(physical.major_row(b"b").unwrap().unwrap().value.as_ref(), b"deleted later");

    let mut image = Vec::new();
    physical.write_image(&mut image, latest, physical.coverage().unwrap().replay_lsn).unwrap();
    let standby = TabletStore::open(directory.join("major-standby")).unwrap();
    standby.read_image(major, image.as_slice()).unwrap();
    let copied = standby.pin(major).unwrap();
    assert_eq!(copied.major_baseline().unwrap(), Some(baseline));
    assert_eq!(copied.major_row(b"a").unwrap().unwrap().value.as_ref(), b"base");
    assert!(matches!(copied.get(b"b", latest).unwrap().unwrap().data, FrozenTabletData::Delete(_)));
}

fn check_backfill_wal(directory: &Path) {
    use std::time::{Duration, Instant};
    use std::num::NonZeroU64;
    use transaction::{CommitProgress, SnapshotId, StorageEffect};

    let log = directory.join("wal");
    std::fs::create_dir_all(&log).unwrap();
    let wal = Stream::create(&log, BaseInfo {
        curr_lsn: 0, prev_lsn: 0, prev_scn: 0, prev_log_id: 0, prev_accumulated_checksum: 0,
    }, 0).unwrap();
    let mut recovery = Recovery::open(wal.clone(), None).unwrap();
    recovery.validate_physical_coverage(&[]).unwrap();
    recovery.seal(0).unwrap();
    let engine = Arc::new(recovery.promote().unwrap());
    let tablet = TabletId(1);
    let source = SnapshotId(NonZeroU64::MIN);
    let tx = engine.begin(Isolation::ReadCommitted, false).unwrap();
    engine.stage_hold_snapshot(&tx, source, transaction::SnapshotPoint::Commit).unwrap();
    let CommitProgress::Published(base) = engine.commit_with_storage(&tx).unwrap() else {
        panic!("expected a snapshot hold");
    };
    let initial = BackfillAttempt {
        tablet, source, base_version: NonZeroU64::new(base).unwrap(), attempt: NonZeroU64::MIN,
    };
    let retry = BackfillAttempt { attempt: NonZeroU64::new(2).unwrap(), ..initial };
    let primary = TabletStore::open(directory.join("primary")).unwrap();
    primary.register_pending_backfill(tablet).unwrap();
    let commit = |effect: StorageEffect<Vec<u8>>| {
        let tx = engine.begin(Isolation::ReadCommitted, false).unwrap();
        engine.stage_storage_effect(&tx, StorageEffect {
            kind: effect.kind, payload: &effect.payload,
        }).unwrap();
        let CommitProgress::Install(receipt) = engine.commit_with_storage(&tx).unwrap() else {
            panic!("backfill records require installation");
        };
        let effect = &receipt.effects()[0];
        primary.install_tablet_effect(effect, receipt.version(), receipt.lsn(),
            |tablet, lower, through| receipt.stream_source_rows(tablet, lower, through),
        ).unwrap();
        if effect.kind == crate::effects::FINISH_BACKFILL {
            primary.install_tablet_effect(effect, receipt.version(), receipt.lsn(),
                |_, _, _| panic!("a published root must not reread its history"),
            ).unwrap();
        }
        receipt.publish().unwrap()
    };
    commit(initial.begin_effect());
    commit(initial.rows_effect([(b"abandoned".as_slice(), b"old".as_slice())]).unwrap());
    let checkpoint = engine.checkpoint().unwrap();
    let start = transaction::Checkpoint::inspect_position(checkpoint.bytes()).unwrap();
    let pending = primary.pin(tablet).unwrap();
    let mut image = Vec::new();
    pending.write_image(&mut image, start.prev_scn, start.curr_lsn).unwrap();
    let standby_dir = directory.join("standby");
    let standby = TabletStore::open(&standby_dir).unwrap();
    standby.read_image(tablet, image.as_slice()).unwrap();
    assert!(standby.pin(tablet).unwrap().get(b"abandoned", base).unwrap().is_none());
    assert!(standby.pin(tablet).unwrap().read_version_at(b"abandoned", base).unwrap().is_some());
    drop(standby);

    commit(retry.begin_effect());
    let batch = retry.rows_effect([
        (b"delete".as_slice(), b"old".as_slice()), (b"retained".as_slice(), b"old".as_slice()),
    ]).unwrap();
    let version = commit(batch.clone());
    primary.apply_backfill_record(&batch.payload, version).unwrap();
    let pinned = primary.pin(tablet).unwrap();
    assert_eq!(pinned.tables.len(), 1, "replay must reuse the staged SSTable");
    assert!(pinned.snapshot.scan(storage_metadata::Range::prefix(&row_namespace(tablet)))
        .unwrap().next().is_none());
    drop(pinned);
    let stale = initial.rows_effect([(b"abandoned".as_slice(), b"old".as_slice())]).unwrap();
    primary.apply_backfill_record(&stale.payload, version).unwrap();
    let write = |rows: &[Mutation<'_>]| {
        let tx = engine.begin(Isolation::ReadCommitted, false).unwrap();
        let statement = engine.begin_statement(&tx).unwrap();
        engine.write_statement_batch(&tx, &statement, tablet, rows).unwrap();
        engine.end_statement(&tx, &statement, false).unwrap();
        engine.commit(&tx).unwrap()
    };
    let updated = write(&[
        Mutation::delete_row(b"delete", Some(b"delete"), b"old"),
        Mutation::put(b"retained", b"before cutoff"),
    ]);
    let finish = retry.finish_effect(&engine, Instant::now() + Duration::from_secs(5)).unwrap();
    let after = write(&[Mutation::put(b"retained", b"after cutoff")]);
    commit(finish);
    let snapshot = engine.snapshot(None).unwrap();
    let reader = primary.pin_read(tablet, &snapshot).unwrap();
    assert_eq!(reader.get_many(&[b"retained"]).unwrap()[0].as_ref().unwrap().value.as_ref(), b"after cutoff");
    drop(reader);
    drop(snapshot);
    drop(engine);

    let standby = TabletStore::open(&standby_dir).unwrap();
    let clipped = TabletStore::open(directory.join("clipped")).unwrap();
    let mut image = Vec::new();
    primary.pin(tablet).unwrap().write_image(&mut image, start.prev_scn, start.curr_lsn).unwrap();
    clipped.read_image(tablet, image.as_slice()).unwrap();
    assert_eq!(clipped.pin(tablet).unwrap().coverage().unwrap().through, start.prev_scn);
    let mut recovery = Recovery::open(wal.clone(), Some(checkpoint.bytes())).unwrap();
    let coverage = standby
        .physical_coverage(&recovery.required_physical_tablets())
        .unwrap();
    recovery.validate_physical_coverage(&coverage).unwrap();
    let progress = wal.progress().unwrap();
    let mut cursor = wal.cursor(start.curr_lsn, false);
    let mut applied = 0;
    while cursor.next(progress.end_scn).unwrap() == Next::Entry {
        match recovery.apply_record(cursor.lsn(), cursor.scn(), cursor.payload()) {
            Ok(()) => {}
            Err(transaction::Error::EffectsPending) => {
                let receipt = recovery.pending_effect_commit().unwrap();
                for effect in &receipt.effects {
                    for store in [&standby, &clipped] {
                        store.install_tablet_effect(effect, receipt.version, receipt.lsn,
                            |tablet, lower, through| receipt.stream_source_rows(tablet, lower, through),
                        ).unwrap();
                    }
                    applied += 1;
                }
                recovery.acknowledge_effect_commit(cursor.lsn()).unwrap();
            }
            Err(error) => panic!("backfill replay failed: {error:?}"),
        }
    }
    assert_eq!(applied, 3);
    recovery.seal(progress.end_lsn).unwrap();
    let engine = recovery.promote().unwrap();
    let snapshot = engine.snapshot(None).unwrap();
    let reader = standby.pin_read(tablet, &snapshot).unwrap();
    assert_eq!(reader.get_many(&[b"retained"]).unwrap()[0].as_ref().unwrap().value.as_ref(), b"after cutoff");
    assert_eq!(standby.pin(tablet).unwrap().restore_point(), primary.pin(tablet).unwrap().restore_point());
    assert_eq!(clipped.pin(tablet).unwrap().restore_point(), primary.pin(tablet).unwrap().restore_point());
    for store in [&primary, &standby, &clipped] {
        let pin = store.pin(tablet).unwrap();
        assert!(pin.attempt.is_none());
        assert!(pin.get(b"abandoned", base).unwrap().is_none());
        assert_eq!(pin.get(b"retained", base).unwrap().unwrap().data.payload(), b"old");
        assert_eq!(pin.get(b"retained", after).unwrap().unwrap().data.payload(), b"before cutoff");
        assert!(matches!(pin.get(b"delete", updated).unwrap().unwrap().data, FrozenTabletData::Delete(_)));
    }
}

fn check_backfill_writer(engine: &Arc<transaction::Engine>, directory: &Path) {
    use std::num::NonZeroU64;
    use std::time::{Duration, Instant};
    use transaction::{CommitProgress, SnapshotId};

    let tablet = TabletId(771);
    let source = SnapshotId(NonZeroU64::new(92).unwrap());
    let store = Arc::new(TabletStore::open(directory).unwrap());
    store.register_pending_backfill(tablet).unwrap();
    assert!(store.flush(engine, tablet).unwrap().is_none());
    let tx = engine.begin(Isolation::ReadCommitted, false).unwrap();
    engine.stage_hold_snapshot(&tx, source, transaction::SnapshotPoint::Commit).unwrap();
    let CommitProgress::Published(base) = engine.commit_with_storage(&tx).unwrap() else {
        panic!("expected a snapshot hold");
    };
    let base = NonZeroU64::new(base).unwrap();
    let scan = |execution| BackfillSource {
        snapshot: source,
        version: base,
        execution: NonZeroU64::new(execution).unwrap(),
    };
    let start = |execution| {
        store.start_backfill_writer(
            engine, tablet, scan(execution),
            Instant::now() + Duration::from_secs(15),
        )
    };
    let mut writer = start(1).unwrap().unwrap();
    assert!(matches!(start(2), Err(Error::Store(storage_metadata::Error::Busy))));
    writer.append(b"abandoned", &vec![1; 512 * 1024]).unwrap();
    writer.append(b"retry", b"first value").unwrap();
    assert!(matches!(writer.append(b"retry", b"second value"),
        Err(Error::Transaction(transaction::Error::DuplicateKey { .. }))));
    assert!(writer.finish().is_err());
    let pending = store.pin(tablet).unwrap();
    assert!(pending.get(b"abandoned", base.get()).unwrap().is_none());
    assert!(pending.read_version_at(b"abandoned", base.get()).unwrap().is_some());
    drop(pending);

    let mut writer = start(2).unwrap().unwrap();
    writer.append(b"higher", b"first batch").unwrap();
    writer.flush().unwrap();
    writer.append(b"lower", b"second batch").unwrap();
    writer.flush().unwrap();
    writer.append(b"higher", b"duplicate in a later batch").unwrap();
    assert!(matches!(writer.finish(), Err(Error::Transaction(transaction::Error::DuplicateKey { .. }))));
    assert!(store.pin(tablet).unwrap().coverage().is_none());

    let other_tablet = TabletId(835); // Shares the publisher lock with tablet 771.
    store.register_pending_backfill(other_tablet).unwrap();
    let start_build = |execution| {
        store.start_backfill(engine, [tablet, other_tablet], scan(execution),
            2, Instant::now() + Duration::from_secs(15))
    };
    let build = start_build(3).unwrap();
    build.append(tablet, [(&b"unfinished"[..], &b"staged"[..])]).unwrap();
    build.flush(tablet).unwrap();
    build.worker_finished().unwrap();
    drop(build);
    assert!(store.pin(tablet).unwrap().coverage().is_none());
    assert!(store.pin(other_tablet).unwrap().coverage().is_none());

    let build = start_build(4).unwrap();
    build.append(tablet, [(&b"valid"[..], &b"must remain unpublished"[..])]).unwrap();
    build.append(other_tablet, [(&b"duplicate"[..], &b"first"[..])]).unwrap();
    assert!(build.append(other_tablet, [(&b"duplicate"[..], &b"second"[..])]).is_err());
    build.worker_finished().unwrap();
    assert!(build.worker_finished().is_err());
    assert!(store.pin(tablet).unwrap().coverage().is_none());
    assert!(store.pin(other_tablet).unwrap().coverage().is_none());

    let build = start_build(5).unwrap();
    build.append(tablet, [(&b"retained"[..], &b"new"[..])]).unwrap();
    build.flush(tablet).unwrap();
    build.worker_finished().unwrap();
    assert!(store.pin(tablet).unwrap().coverage().is_none());
    build.append(tablet, [(&b"early"[..], &b"ordered at publication"[..])]).unwrap();
    build.worker_finished().unwrap();
    assert!(build.worker_finished().is_err());
    let root = store.pin(tablet).unwrap();
    let other = store.pin(other_tablet).unwrap().coverage().unwrap();
    let coverage = root.coverage().unwrap();
    assert_eq!((coverage.through, coverage.replay_lsn), (other.through, other.replay_lsn));
    assert!(root.get(b"valid", base.get()).unwrap().is_none());
    assert!(root.get(b"abandoned", base.get()).unwrap().is_none());
    assert!(root.get(b"higher", base.get()).unwrap().is_none());
    assert!(root.get(b"unfinished", base.get()).unwrap().is_none());
    assert_eq!(root.get(b"early", base.get()).unwrap().unwrap().data.payload(), b"ordered at publication");
    assert_eq!(root.get(b"retained", base.get()).unwrap().unwrap().data.payload(), b"new");
    assert!(start(5).unwrap().is_none());
    store.register_pending_backfill(tablet).unwrap();
}

fn check_long_row_keys(engine: &transaction::Engine, directory: &Path) {
    let tablet = TabletId(6);
    // A long first component containing zero bytes and a second component at
    // the end exercise ordering past both the KV and tablet encoding prefixes.
    let long = vec![0; 96 * 1024];
    let keys = [0, 1, 255].map(|suffix| {
        let mut key = long.clone();
        key.push(suffix);
        key
    });
    let store = TabletStore::open(directory).unwrap();
    store.register(tablet).unwrap();
    let tx = engine.begin(Isolation::ReadCommitted, false).unwrap();
    let stmt = engine.begin_statement(&tx).unwrap();
    let rows: Vec<_> = keys.iter().map(|key| Mutation::put(key, b"wide key")).collect();
    engine.write_statement_batch(&tx, &stmt, tablet, &rows).unwrap();
    engine.end_statement(&tx, &stmt, false).unwrap();
    let version = engine.commit(&tx).unwrap();
    drop(stmt);
    drop(tx);
    let installed = store.flush(engine, tablet).unwrap().unwrap();
    assert_eq!(installed.evict(engine, NonZeroUsize::MAX).unwrap(), (3, false));
    drop(store);

    let store = TabletStore::open(directory).unwrap();
    let physical = store.pin(tablet).unwrap();
    assert_eq!(physical.get(&keys[1], version).unwrap().unwrap().key, keys[1]);
    let snapshot = engine.snapshot(None).unwrap();
    let read = store.pin_read(tablet, &snapshot).unwrap();
    let range = ScanRange {
        lower: Bound::Excluded(&keys[0]),
        upper: Bound::Included(&keys[2]),
        reverse: true,
        limit: 4,
    };
    let found: Vec<_> = read.scan(range).unwrap().map(|row| row.unwrap().0).collect();
    assert_eq!(found, [keys[2].clone(), keys[1].clone()]);

    let tx = engine.begin(Isolation::ReadCommitted, false).unwrap();
    let stmt = engine.begin_statement(&tx).unwrap();
    let duplicate = Mutation::insert(&keys[1], b"duplicate");
    assert!(matches!(store.insert_batch(engine, &tx, &stmt, tablet.into(), &[duplicate]),
        Err(Error::Transaction(transaction::Error::DuplicateKey { .. }))));
    engine.end_statement(&tx, &stmt, true).unwrap();
    engine.abort(&tx).unwrap();
}

fn check_batched_publication(engine: &transaction::Engine, directory: &Path) {
    let tablet = TabletId(5);
    let initial_version = {
        let tx = engine.begin(Isolation::ReadCommitted, false).unwrap();
        let stmt = engine.begin_statement(&tx).unwrap();
        engine
            .write_statement_batch(
                &tx,
                &stmt,
                tablet,
                &[Mutation::put(b"stable", b"published")],
            )
            .unwrap();
        engine.end_statement(&tx, &stmt, false).unwrap();
        engine.commit(&tx).unwrap()
    };
    let store = TabletStore::open(directory).unwrap();
    let conflict = store.tables.update_metadata(&[], |write| {
        write.put(b"contended", b"first")?;
        let mut other = store.store.begin()?;
        other.put(b"contended", b"concurrent")?;
        other.commit()?;
        Ok(())
    });
    assert!(matches!(
        conflict,
        Err(Error::Manifest(sstable_manifest::Error::Metadata(storage_metadata::Error::Conflict)))
    ));
    assert_eq!(store.store.get(b"contended").unwrap().as_deref(), Some(&b"concurrent"[..]));
    store.register(tablet).unwrap();
    let initial = store.flush(engine, tablet).unwrap().unwrap();
    let base = initial.coverage();
    assert_eq!(
        initial.evict(engine, NonZeroUsize::MAX).unwrap(),
        (1, false)
    );

    let keys: Vec<_> = (0..2048_u16).map(u16::to_be_bytes).collect();
    let value = [0xdc; 9000];
    let tx = engine.begin(Isolation::ReadCommitted, false).unwrap();
    for chunk in keys.chunks(64) {
        let stmt = engine.begin_statement(&tx).unwrap();
        let mutations: Vec<_> = chunk.iter().map(|key| Mutation::put(key, &value)).collect();
        engine
            .write_statement_batch(&tx, &stmt, tablet, &mutations)
            .unwrap();
        engine.end_statement(&tx, &stmt, false).unwrap();
    }
    let version = engine.commit(&tx).unwrap();
    drop(tx);

    let mut interrupted = engine.freeze_tablet(tablet, base.through).unwrap();
    let mut rows: Vec<_> = interrupted.rows.collect();
    rows[512].data = FrozenTabletData::Sparse(Arc::from(&b"invalid-export"[..]));
    interrupted.rows = rows.into_iter();
    assert!(matches!(
        store.publish(interrupted),
        Err(Error::UnsupportedRow)
    ));
    assert!(store.store.get(&metadata::tablet_prefix(2, tablet)).unwrap().is_none());
    assert!(store.store.snapshot().unwrap().scan(storage_metadata::Range::prefix(&row_namespace(tablet)))
        .unwrap().next().is_none());
    drop(store);

    // Incomplete SSTables never become reachable from the reopened root.
    let store = TabletStore::open(directory).unwrap();
    let before = store.pin(tablet).unwrap();
    assert_eq!(before.coverage(), Some(base));
    assert!(before.get(&keys[1], version).unwrap().is_none());
    assert_eq!(before.versions().unwrap().count(), 1);
    assert_eq!(
        before
            .get(b"stable", initial_version)
            .unwrap()
            .unwrap()
            .version,
        initial_version
    );

    let (left, right) = std::thread::scope(|threads| {
        let left = threads.spawn(|| store.flush(engine, tablet));
        let right = threads.spawn(|| store.flush(engine, tablet));
        (left.join().unwrap(), right.join().unwrap())
    });
    let installed = match (left.unwrap(), right.unwrap()) {
        (Some(installed), None) | (None, Some(installed)) => installed,
        _ => panic!("expected one publisher to install the interval"),
    };
    let published = store.pin(tablet).unwrap();
    assert_eq!(published.tables.len(), 2);
    assert!(published.snapshot
        .scan(storage_metadata::Range::prefix(&row_namespace(tablet)))
        .unwrap()
        .next()
        .is_none());
    drop(published);
    assert!(store.store.get(&metadata::tablet_prefix(2, tablet)).unwrap().is_none());
    assert_eq!(before.versions().unwrap().count(), 1);
    assert_eq!(before.coverage(), Some(base));
    assert_eq!(
        installed.evict(engine, NonZeroUsize::MAX).unwrap().0,
        keys.len()
    );

    drop(before);
    drop(store);
    let store = TabletStore::open(directory).unwrap();
    assert_eq!(
        store.pin(tablet).unwrap().coverage(),
        Some(installed.coverage())
    );
    let snapshot = engine.snapshot(None).unwrap();
    let read = store.pin_read(tablet, &snapshot).unwrap();
    let mut scan = read
        .scan(ScanRange {
            lower: Bound::Included(&keys[0]),
            upper: Bound::Included(keys.last().unwrap()),
            reverse: true,
            limit: keys.len(),
        })
        .unwrap();
    for key in keys.iter().rev() {
        let (found, row) = scan.next().unwrap().unwrap();
        assert_eq!(&found, key);
        assert_eq!(row.value.as_ref(), &value);
    }
    assert!(scan.next().is_none());
}

fn check_scan_pages(store: &TabletStore, engine: &transaction::Engine) {
    let tablet = TabletId(4);
    store.register(tablet).unwrap();
    let keys: Vec<_> = (0..400_u16).map(u16::to_be_bytes).collect();
    let value = [0xab; 80];
    let write = |mutations: &[Mutation<'_>]| {
        let tx = engine.begin(Isolation::ReadCommitted, false).unwrap();
        let stmt = engine.begin_statement(&tx).unwrap();
        engine
            .write_statement_batch(&tx, &stmt, tablet, mutations)
            .unwrap();
        engine.end_statement(&tx, &stmt, false).unwrap();
        engine.commit(&tx).unwrap();
    };
    let disk: Vec<_> = keys
        .iter()
        .step_by(2)
        .map(|key| Mutation::put(key, &value))
        .collect();
    write(&disk);
    let unfrozen = engine.snapshot(None).unwrap();
    let unfrozen = store.pin_read(tablet, &unfrozen).unwrap();
    let unbounded = (Bound::Unbounded, Bound::Unbounded);
    assert_eq!(unfrozen.block_sample_ranges(unbounded.0, unbounded.1, 3.0, 23333)
        .unwrap().collect::<Result<Vec<_>, _>>().unwrap(), [BlockSampleRange {
            lower: Bound::Unbounded,
            upper: Bound::Unbounded,
        }]);
    drop(unfrozen);
    let installed = store.flush(engine, tablet).unwrap().unwrap();
    assert_eq!(
        installed.evict(engine, NonZeroUsize::MAX).unwrap(),
        (200, false)
    );
    let old = engine.snapshot(None).unwrap();
    let mut memory: Vec<_> = keys
        .iter()
        .skip(1)
        .step_by(2)
        .map(|key| Mutation::put(key, b"new"))
        .collect();
    memory.extend([
        Mutation::delete(&keys[0]),
        Mutation::put(&keys[2], b"changed"),
    ]);
    write(&memory);
    let latest = engine.snapshot(None).unwrap();
    let latest = store.pin_read(tablet, &latest).unwrap();
    assert_eq!(latest.count_rows(399).unwrap(), Some(399));
    assert_eq!(latest.count_rows(398).unwrap(), None);
    assert_eq!(latest.count_range_rows(Bound::Included(&keys[0]), Bound::Excluded(&keys[5]), 4)
        .unwrap(), (4, true));
    assert_eq!(latest.count_range_rows(Bound::Included(&keys[0]), Bound::Excluded(&keys[5]), 3)
        .unwrap(), (3, false));

    let sample = |percent| latest.block_sample_ranges(
        Bound::Included(&keys[0]), Bound::Included(&keys[394]), percent, 23333,
    ).unwrap().collect::<Result<Vec<_>, _>>().unwrap();
    let blocks = sample(100.0);
    assert!(blocks.len() > 1);
    let sampled = sample(50.0);
    assert_eq!(sampled, sample(50.0));
    assert!(!sampled.is_empty() && sampled.len() < blocks.len());
    assert!(sampled.iter().all(|range| blocks.contains(range)));
    let mut visited = Vec::new();
    for block in blocks {
        for row in latest.scan(ScanRange {
            lower: block.lower.as_ref().map(Vec::as_slice),
            upper: block.upper.as_ref().map(Vec::as_slice),
            reverse: false,
            limit: usize::MAX,
        }).unwrap() {
            let (key, row) = row.unwrap();
            if key.as_slice() == keys[2] {
                assert_eq!(row.value.as_ref(), b"changed");
            }
            visited.push(key);
        }
    }
    assert_eq!(visited, keys[1..=394].iter().map(|key| key.to_vec()).collect::<Vec<_>>());

    for reverse in [false, true] {
        let rows: Vec<_> = latest
            .scan(ScanRange {
                lower: Bound::Included(&keys[0]),
                upper: Bound::Excluded(&keys[399]),
                reverse,
                limit: usize::MAX,
            })
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap();
        let mut expected: Vec<_> = (1..399).collect();
        if reverse {
            expected.reverse();
        }
        assert_eq!(rows.len(), expected.len());
        for ((key, row), i) in rows.into_iter().zip(expected) {
            assert_eq!(key, keys[i]);
            let expected: &[u8] = match i {
                2 => b"changed",
                i if i % 2 == 0 => &value,
                _ => b"new",
            };
            assert_eq!(row.value.as_ref(), expected);
        }
    }

    // A scan owns the selected generation even after its creating handle drops.
    let range = || ScanRange {
        lower: Bound::Unbounded,
        upper: Bound::Unbounded,
        reverse: false,
        limit: usize::MAX,
    };
    let mut scan = latest.scan(range()).unwrap();
    let mut key_scan = latest.scan_keys(range()).unwrap();
    drop(latest);
    for key in &keys[1..] {
        assert_eq!(key_scan.next().unwrap().unwrap(), *key);
        let (actual, row) = scan.next().unwrap().unwrap();
        assert_eq!(actual, *key);
        if key == &keys[2] { assert_eq!(row.value.as_ref(), b"changed"); }
    }
    assert!(scan.next().is_none());
    assert!(key_scan.next().is_none());
    drop((scan, key_scan));

    let old = store.pin_read(tablet, &old).unwrap();
    assert_eq!(old.count_rows(200).unwrap(), Some(200));
    let keys_read: Vec<_> = old
        .scan(ScanRange {
            lower: Bound::Unbounded,
            upper: Bound::Included(&keys[11]),
            reverse: true,
            limit: 3,
        })
        .unwrap()
        .map(|row| row.unwrap().0)
        .collect();
    assert_eq!(keys_read, [keys[10], keys[8], keys[6]]);
}

fn columns(fields: &[(u32, &[u8])]) -> Vec<u8> {
    let mut row = (-1_i32).to_be_bytes().to_vec();
    row.extend((fields.len() as u32).to_be_bytes());
    for &(id, value) in fields {
        row.extend(id.to_be_bytes());
        row.extend((1 + value.len() as u32).to_be_bytes());
        row.extend(value);
    }
    row
}

fn check_major_sums(directory: &Path) {
    use std::time::{Duration, Instant};

    let tablet = TabletId(42);
    let open = || Arc::new(TabletStore::open(directory.join("source")).unwrap());
    std::fs::create_dir(directory).unwrap();
    let store = open();
    let value = |key: &[u8], version, count: u64| {
        Ok(PhysicalRow {
            key: key.to_vec(),
            version,
            data: FrozenTabletData::Value(Arc::from(columns(&[(7, &count.to_ne_bytes())]))),
        })
    };
    let deleted = Ok(PhysicalRow {
        key: b"b".to_vec(),
        version: 30,
        data: FrozenTabletData::Delete(Arc::from(&b"b"[..])),
    });
    store.restore_tablet(TabletRestorePoint {
        tablet,
        coverage: Some(TabletPublication { tablet, from_exclusive: 0, through: 30, replay_lsn: 4096 }),
        history_floor: 10,
        backfill: None,
        attempt: None,
    }, [value(b"a", 30, 4), value(b"a", 10, u64::MAX), deleted, value(b"b", 10, 7)]).unwrap();

    let before = store.pin(tablet).unwrap();
    let first = MajorColumnSum { version: 10, column: 7, sum: u128::from(u64::MAX) + 7 };
    let latest = MajorColumnSum { version: 30, column: 7, sum: 4 };
    for stat in [first, latest] {
        let budget = NonZeroUsize::MIN;
        let deadline = Instant::now() + Duration::from_secs(10);
        let schedule = || store.schedule_major_sum(tablet, stat.version, stat.column, budget, deadline).unwrap();
        assert!(!schedule());
        assert_ne!(store.pin(tablet).unwrap().major_sum(stat.version).unwrap(), Some(stat));
        let mut done = false;
        for _ in 0..10 {
            if schedule() {
                done = true;
                break;
            }
        }
        assert!(done);
        assert!(store.start_major_sum(tablet, stat.version, stat.column).unwrap().is_none());
    }
    assert_eq!(before.major_sum(30).unwrap(), None);
    drop(before);
    drop(store);

    let store = open();
    let physical = store.pin(tablet).unwrap();
    assert_eq!(physical.major_sum(9).unwrap(), None);
    assert_eq!(physical.major_sum(29).unwrap(), Some(first));
    assert_eq!(physical.major_sum(30).unwrap(), Some(latest));
    for (through, lsn, expected) in [(20, 2048, first), (30, 4096, latest)] {
        let receiver = TabletStore::open(directory.join(through.to_string())).unwrap();
        let mut image = Vec::new();
        physical.write_image(&mut image, through, lsn).unwrap();
        assert!(receiver.read_image(tablet, &image[..image.len() - 1]).is_err());
        assert!(matches!(receiver.pin(tablet), Err(Error::UnregisteredTablet(_))));
        receiver.read_image(tablet, image.as_slice()).unwrap();
        assert_eq!(receiver.pin(tablet).unwrap().major_sum(30).unwrap(), Some(expected));
        assert!(!receiver.remove_retired_tablet(tablet, NonZeroUsize::MIN).unwrap());
        assert!(receiver.remove_retired_tablet(tablet, NonZeroUsize::MAX).unwrap());
        assert!(receiver.is_empty().unwrap());
    }
}


fn check_pending_images(engine: &Engine, directory: &Path) {
    let tablet = TabletId(964);
    let dir = directory.join("pending-tablet");
    let store = TabletStore::open(&dir).unwrap();
    store.register(tablet).unwrap();
    engine.set_memory_budget(0);
    let writer = engine.begin(Isolation::ReadCommitted, false).unwrap();
    let write = |value: &[u8]| {
        let stmt = engine.begin_statement(&writer).unwrap();
        engine.write_statement_batch(&writer, &stmt, tablet, &[Mutation::put(b"k", value)]).unwrap();
        engine.end_statement(&writer, &stmt, false).unwrap();
    };
    write(b"first");
    let save = engine.savepoint(&writer).unwrap();
    write(b"second");
    let installed = store.flush(engine, tablet).unwrap().unwrap();
    assert_eq!(installed.evict(engine, NonZeroUsize::MAX).unwrap().0, 2);
    // Start with only the durable SSTable and the transaction directory.
    drop(store);
    let store = TabletStore::open(&dir).unwrap();
    store.bind_pending_transactions(engine.reader()).unwrap();
    store.compact_history(engine.reader(), tablet).unwrap();
    let current = |own: bool| {
        let snap = engine.snapshot(own.then_some(&writer)).unwrap();
        let read = store.pin_read(tablet, &snap).unwrap();
        let point = read.get_many(&[b"k"]).unwrap().pop().unwrap();
        let scan = read.scan(ScanRange { lower: Bound::Unbounded, upper: Bound::Unbounded,
            reverse: true, limit: 10 }).unwrap().collect::<Result<Vec<_>, _>>().unwrap();
        assert_eq!(point.as_ref(), scan.first().map(|(_, row)| row));
        point.map(|row| row.value.to_vec())
    };
    assert_eq!(current(true), Some(b"second".to_vec()));
    assert_eq!(current(false), None);
    engine.rollback_to(&writer, &save).unwrap();
    assert_eq!(current(true), Some(b"first".to_vec()));
    let id = writer.id();
    let commit = engine.commit(&writer).unwrap();
    drop(writer);
    let old = store.pin(tablet).unwrap();
    engine.checkpoint().unwrap();
    assert_eq!(old.get(b"k", commit).unwrap().unwrap().data.payload(), b"first");
    assert!(old.get(b"k", commit - 1).unwrap().is_none());
    store.flush(engine, tablet).unwrap().unwrap().evict(engine, NonZeroUsize::MAX).unwrap();
    store.compact_history(engine.reader(), tablet).unwrap();
    assert_eq!(old.get(b"k", commit).unwrap().unwrap().data.payload(), b"first");
    assert!(engine.outcome(id).unwrap().is_some());
    drop(old);
    drop(store);
    let store = TabletStore::open(&dir).unwrap();
    store.bind_pending_transactions(engine.reader()).unwrap();
    assert_eq!(store.pin(tablet).unwrap().get(b"k", commit).unwrap().unwrap().data.payload(), b"first");
    engine.checkpoint().unwrap();
    assert_eq!(engine.outcome(id).unwrap(), None);
}

#[test]
fn evacuation_preserves_pinned_view_and_shrinks_after_release() {
    let path = std::env::var_os("TABLET_EVACUATION_DIR")
        .map(std::path::PathBuf::from)
        .unwrap_or_else(|| {
            std::env::temp_dir().join(format!(
                "evacuate-{}-{}",
                std::process::id(),
                SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos()
            ))
        });
    let wal_dir = path.join("wal");
    std::fs::create_dir_all(&wal_dir).unwrap();
    let mut recovery = Recovery::open(Stream::create(wal_dir, BaseInfo::ORIGIN, 0).unwrap(), None).unwrap();
    recovery.seal(0).unwrap();
    let engine = recovery.promote().unwrap();
    let data = path.join("tables");
    let tablet = TabletId(91);
    for (i, value) in [vec![7u8; 8], vec![9u8; 160_000]].into_iter().enumerate() {
        let directory = data.join(i.to_string());
        std::fs::create_dir_all(&directory).unwrap();
        let store = TabletStore::open(&directory).unwrap();
        let file = store.tables.data_file().unwrap();
        let holes = (0..16)
            .map(|_| {
                file.allocate_owned(
                    storage_io::GrowthPolicy {
                        max_bytes: 8 << 20,
                        next_bytes: 0,
                    },
                    Default::default(),
                )
                .unwrap()
            })
            .collect::<Vec<_>>();
        let id = TabletId(tablet.0 + i as u64);
        store.register(id).unwrap();
        let tx = engine.begin(Isolation::ReadCommitted, false).unwrap();
        let stmt = engine.begin_statement(&tx).unwrap();
        engine
            .write_statement_batch(&tx, &stmt, id, &[Mutation::put(b"k", &value)])
            .unwrap();
        engine.end_statement(&tx, &stmt, false).unwrap();
        let version = engine.commit(&tx).unwrap();
        store.flush(&engine, id).unwrap().unwrap();
        let old = store.pin(id).unwrap();
        store.scrub().unwrap();
        drop(holes);
        if i == 1 && std::env::var("TABLET_EVACUATION_CUT").as_deref() == Ok("copy") {
            let unpublished = old.tables[0]
                .relocate_before(file, 1 << 19, 4 << 20)
                .unwrap()
                .unwrap();
            assert_ne!(unpublished.reference(), old.tables[0].reference());
            std::process::exit(72);
        }
        let run = || {
            store
                .maintain_space(
                    engine.reader(),
                    &mut None,
                    0,
                    4 << 20,
                    std::time::Instant::now() + std::time::Duration::from_secs(5),
                )
                .unwrap()
        };
        let cut = std::env::var("TABLET_EVACUATION_CUT");
        sstable_manifest::INTERRUPT_AFTER_COMMIT.set(i == 1 && cut.as_deref() == Ok("select"));
        run();
        if i == 1 && std::env::var("TABLET_EVACUATION_CUT").as_deref() == Ok("publish") {
            std::process::exit(72);
        }
        store.scrub().unwrap();
        let pinned = file.snapshot().capacity;
        assert_ne!(old.table_references(), store.pin(id).unwrap().table_references());
        assert_eq!(
            old.get(b"k", version).unwrap().unwrap().data.payload(),
            value.as_slice()
        );
        drop(old);
        sstable_manifest::INTERRUPT_AFTER_COMMIT.set(i == 1 && cut.as_deref() == Ok("clear"));
        assert!(run() > 0);
        assert!(file.snapshot().capacity < pinned);
        if i == 1 && std::env::var("TABLET_EVACUATION_CUT").as_deref() == Ok("trim") {
            std::process::exit(72);
        }
        drop(store);
        let reopened = TabletStore::open(&directory).unwrap();
        reopened.scrub().unwrap();
        assert_eq!(
            reopened
                .pin(id)
                .unwrap()
                .get(b"k", version)
                .unwrap()
                .unwrap()
                .data
                .payload(),
            value.as_slice()
        );
    }
    drop(engine);
    std::fs::remove_dir_all(path).unwrap();
}

#[test]
fn restart_selects_only_published_evacuations() {
    for cut in ["copy", "select", "publish", "clear", "trim"] {
        let path = std::env::temp_dir().join(format!(
            "evacuation-{}-{}-{cut}",
            std::process::id(),
            SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos()
        ));
        let status = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "tests::evacuation_preserves_pinned_view_and_shrinks_after_release",
            ])
            .env("TABLET_EVACUATION_DIR", &path)
            .env("TABLET_EVACUATION_CUT", cut)
            .status()
            .unwrap();
        assert_eq!(status.code(), Some(72), "{cut}");
        for _ in 0..2 {
            let store = TabletStore::open_existing(path.join("tables/1")).unwrap();
            store.scrub().unwrap();
            let view = store.pin(TabletId(92)).unwrap();
            let root = view.table_references()[0].first;
            assert_eq!(root.offset() >= 1 << 20, cut == "copy");
            let file = store.tables.data_file().unwrap();
            let (_id, _hold) = file
                .allocate_owned(
                    storage_io::GrowthPolicy {
                        max_bytes: 8 << 20,
                        next_bytes: 0,
                    },
                    Default::default(),
                )
                .unwrap();
            let mut rows = view.versions().unwrap();
            assert_eq!(rows.next().unwrap().unwrap().data.payload(), &[9u8; 160_000][..]);
            assert!(rows.next().is_none());
            while store.reclaim_space().unwrap() {}
            store.scrub().unwrap();
        }
        std::fs::remove_dir_all(path).unwrap();
    }
}

#[test]
fn view_read_does_not_wait_for_metadata_writer() {
    use std::sync::mpsc::channel;
    let path = std::env::temp_dir().join(format!("manifest-read-{}", std::process::id()));
    std::fs::create_dir(&path).unwrap();
    let store = TabletStore::open(&path).unwrap();
    let id = TabletId(42);
    store.register(id).unwrap();
    let tables = &store.tables;
    std::thread::scope(|scope| {
        let (entered, waiting) = channel();
        let (resume, blocked) = channel();
        scope.spawn(move || {
            tables.update_metadata(&[id], |_| {
                entered.send(()).unwrap();
                blocked.recv().unwrap();
                Ok(())
            }).unwrap();
        });
        waiting.recv().unwrap();
        let (read, done) = channel();
        scope.spawn(move || read.send(tables.pin(id).unwrap().table_references()).unwrap());
        let result = done.recv_timeout(std::time::Duration::from_secs(5));
        resume.send(()).unwrap();
        assert!(result.unwrap().is_empty());
    });
    drop(store);
    std::fs::remove_dir_all(path).unwrap();
}

mod managed;
