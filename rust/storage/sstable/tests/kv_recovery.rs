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

//! One KV keyspace, real SSTable blocks, and a file-owned recovery root.

use std::{
    fs,
    io::Write,
    num::NonZeroUsize,
    ops::Bound::Unbounded,
    path::Path,
    process::Command,
    time::{SystemTime, UNIX_EPOCH},
};

use sstable::{RowWriter, Sstable, Writer};
use storage_io::{
    BlockConfig, BlockObjectRef, FileSize, GrowthPolicy, SpaceBudget, UnmarkedBlockFile,
};
use transaction::{
    BaseRow, Checkpoint, Engine, Error, FrozenTabletData, InsertBase, Isolation, Mutation,
    Recovery, TabletId, TabletPublication,
};
use wal::{BaseInfo, Next, Stream};

const DATASET: TabletId = TabletId(1);
const EXIT_AT_CUT: i32 = 73;

fn config() -> BlockConfig {
    BlockConfig {
        block_size: 64 * 1024,
        initial_size: FileSize::Bytes(128 * 1024),
        direct_io: false,
        punch_holes: false,
    }
}

// The fixture owns one table. Its selected root contains the block reference,
// coverage and optional transaction checkpoint, all published in one rename.
fn publish(dir: &Path, root: BlockObjectRef, coverage: TabletPublication, checkpoint: &[u8]) {
    let temporary = dir.join("manifest.tmp");
    let mut out = fs::File::create(&temporary).unwrap();
    out.write_all(&root.encode()).unwrap();
    out.write_all(&coverage.through.to_le_bytes()).unwrap();
    out.write_all(&coverage.replay_lsn.to_le_bytes()).unwrap();
    out.write_all(checkpoint).unwrap();
    out.sync_all().unwrap();
    drop(out);
    file_io::publish_file(&temporary, &dir.join("manifest")).unwrap();
    file_io::sync_directory(dir).unwrap();
}

fn put(engine: &Engine, rows: &[Mutation<'_>]) {
    let tx = engine.begin(Isolation::ReadCommitted, false).unwrap();
    let stmt = engine.begin_statement(&tx).unwrap();
    engine
        .write_statement_batch(&tx, &stmt, DATASET, rows)
        .unwrap();
    engine.end_statement(&tx, &stmt, false).unwrap();
    engine.commit(&tx).unwrap();
}

fn write_until_cut(dir: &Path, cut: &str) {
    fs::create_dir(dir.join("wal")).unwrap();
    let wal = Stream::create(dir.join("wal"), BaseInfo::ORIGIN, 0).unwrap();
    let mut recovery = Recovery::open(wal, None).unwrap();
    recovery.enable_history_retention();
    recovery.seal(0).unwrap();
    let engine = recovery.promote().unwrap();
    put(
        &engine,
        &[Mutation::put(b"a", b"disk"), Mutation::put(b"c", b"first")],
    );

    let file = UnmarkedBlockFile::open(
        &dir.join("data"),
        config(),
        SpaceBudget::default(),
        file_io::DirectoryDurability::Required,
        &mut file_io::DirectorySyncSummary::default(),
    )
    .unwrap()
    .finish_marking()
    .unwrap();
    let writer = Writer::new(
        &file,
        DATASET,
        60 * 1024,
        GrowthPolicy {
            next_bytes: 128 * 1024,
            max_bytes: 1024 * 1024,
        },
        SpaceBudget::default(),
    )
    .unwrap();
    let mut writer = RowWriter::new(writer, 1024).unwrap();
    let frozen = engine.freeze_tablet(DATASET, 0).unwrap();
    for row in frozen.rows.as_slice() {
        writer
            .append_version(&row.key, row.version, &row.data)
            .unwrap();
    }
    let table = writer.finish().unwrap().unwrap();
    file.sync().unwrap();
    if cut == "data" {
        std::process::exit(EXIT_AT_CUT);
    }

    let pos = frozen.applied_position();
    let coverage = TabletPublication {
        tablet: DATASET,
        from_exclusive: 0,
        through: pos.prev_scn,
        replay_lsn: pos.curr_lsn,
    };
    publish(dir, table.reference(), coverage, &[]);
    if cut == "manifest" {
        std::process::exit(EXIT_AT_CUT);
    }
    engine
        .evict_published_tablet_rows(&frozen.boundary, coverage, NonZeroUsize::new(16).unwrap())
        .unwrap();
    drop(frozen);
    assert_eq!(engine.reader().retained_row_bytes(), 0);
    let checkpoint = engine.checkpoint().unwrap();
    publish(dir, table.reference(), coverage, checkpoint.bytes());

    // Consult the published table, then send the actual physical result to the
    // insert path. Check both an existing key and an absent key after eviction.
    for key in [b"a", b"b"] {
        let mut start = sstable::row_prefix(DATASET, key);
        let mut end = start.clone();
        start.extend_from_slice(&(!coverage.through).to_be_bytes());
        end.extend_from_slice(&u64::MAX.to_be_bytes());
        let bounds = (
            std::ops::Bound::Included(start),
            std::ops::Bound::Included(end),
        );
        let row = match table.rows(bounds, false).next().transpose().unwrap() {
            Some(row) if matches!(row.data, FrozenTabletData::Value(_)) => BaseRow::Present,
            _ => BaseRow::Absent,
        };
        let tx = engine.begin(Isolation::ReadCommitted, false).unwrap();
        let stmt = engine.begin_statement(&tx).unwrap();
        let result = engine.insert_statement_batch(
            &tx,
            &stmt,
            DATASET,
            &[Mutation::insert(key, b"later")],
            InsertBase {
                upper_version: coverage.through,
                physical_after: 0,
                physical_through: coverage.through,
                rows: &[row],
            },
        );
        if key == b"a" {
            assert_eq!(result, Err(Error::DuplicateKey { row: 0 }));
            engine.end_statement(&tx, &stmt, true).unwrap();
            engine.abort(&tx).unwrap();
        } else {
            result.unwrap();
            engine.end_statement(&tx, &stmt, false).unwrap();
            engine.commit(&tx).unwrap();
        }
    }
    put(&engine, &[Mutation::delete(b"c")]);
    std::process::exit(EXIT_AT_CUT);
}

fn reopen(dir: &Path, cut: &str) {
    let manifest = match fs::read(dir.join("manifest")) {
        Ok(bytes) => Some(bytes),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
        Err(error) => panic!("{error}"),
    };
    assert_eq!(manifest.is_some(), cut != "data");
    let wal = Stream::open(dir.join("wal")).unwrap();
    let mut file = UnmarkedBlockFile::open_existing(&dir.join("data"), config()).unwrap();
    let physical = manifest.as_ref().map(|m| {
        let root = BlockObjectRef::decode(&m[..24]).unwrap();
        let table = Sstable::recover(&mut file, DATASET, root).unwrap();
        let publication = TabletPublication {
            tablet: DATASET,
            from_exclusive: 0,
            through: u64::from_le_bytes(m[24..32].try_into().unwrap()),
            replay_lsn: u64::from_le_bytes(m[32..40].try_into().unwrap()),
        };
        (table, publication)
    });
    let _file = file.finish_marking().unwrap();
    let image = manifest
        .as_ref()
        .map(|m| &m[40..])
        .filter(|s| !s.is_empty());
    assert_eq!(image.is_some(), cut == "checkpoint");
    let coverage = physical.as_ref().map(|(_, publication)| *publication);
    let mut recovery = Recovery::open(wal.clone(), image).unwrap();
    if image.is_some() {
        assert_eq!(
            recovery.validate_physical_coverage(&[]),
            Err(Error::PhysicalMergeRequired)
        );
    }
    recovery
        .validate_physical_coverage(coverage.as_slice())
        .unwrap();
    let start = image
        .map(|i| Checkpoint::inspect_position(i).unwrap().curr_lsn)
        .unwrap_or(0);
    let end = wal.progress().unwrap();
    let mut cursor = wal.cursor(start, false);
    while cursor.next(end.end_scn).unwrap() == Next::Entry {
        recovery
            .apply_record(cursor.lsn(), cursor.scn(), cursor.payload())
            .unwrap();
    }
    recovery.seal(end.end_lsn).unwrap();
    let engine = recovery.promote().unwrap();
    let snap = engine.snapshot(None).unwrap();
    let overlay = snap.pin_physical(DATASET, coverage).unwrap();
    let keys: &[&[u8]] = &[b"a", b"b", b"c"];
    let changes = overlay.read_changes(keys).unwrap();
    let mut values = std::collections::BTreeMap::new();
    if let Some((table, _)) = physical {
        for row in table.rows((Unbounded, Unbounded), false) {
            let row = row.unwrap();
            let FrozenTabletData::Value(value) = row.data else {
                panic!("expected a value")
            };
            values.insert(row.key, value.to_vec());
        }
        assert_eq!(values.get(b"a".as_slice()).unwrap(), b"disk");
        assert!(changes[0].is_none());
    }
    for (&key, change) in keys.iter().zip(changes) {
        if let Some(change) = change {
            match change.value {
                Some(value) => {
                    values.insert(key.to_vec(), value);
                }
                None => {
                    values.remove(key);
                }
            }
        }
    }
    let expected_second = if cut == "checkpoint" {
        (&b"b"[..], &b"later"[..])
    } else {
        (&b"c"[..], &b"first"[..])
    };
    assert_eq!(
        values,
        [
            (b"a".to_vec(), b"disk".to_vec()),
            (expected_second.0.to_vec(), expected_second.1.to_vec())
        ]
        .into()
    );
}

#[test]
fn independent_kv_recovers_real_sstable_and_wal() {
    if let Some(dir) = std::env::var_os("SSTABLE_TEST_WRITER_DIR") {
        write_until_cut(Path::new(&dir), &std::env::var("SSTABLE_TEST_CUT").unwrap());
        unreachable!();
    }
    for cut in ["data", "manifest", "checkpoint"] {
        let nonce = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!("sstable-kv-{}-{nonce}", std::process::id()));
        fs::create_dir(&dir).unwrap();
        let status = Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "independent_kv_recovers_real_sstable_and_wal"])
            .env("SSTABLE_TEST_WRITER_DIR", &dir)
            .env("SSTABLE_TEST_CUT", cut)
            .status()
            .unwrap();
        assert_eq!(status.code(), Some(EXIT_AT_CUT), "writer at {cut}");
        reopen(&dir, cut);
        fs::remove_dir_all(dir).unwrap();
    }
}
