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

use storage::io::{
    BlockBatch, BlockConfig, BlockError, BlockFile, BlockKind, BlockObjectWriter, FileSize,
    GrowthPolicy, SpaceBudget, UnmarkedBlockFile,
};

fn create_blocks(path: &std::path::Path) -> Result<BlockFile, BlockError> {
    UnmarkedBlockFile::open(
        path,
        BlockConfig {
            block_size: 16384,
            initial_size: FileSize::Bytes(32768),
            direct_io: false,
            punch_holes: false,
        },
        SpaceBudget::default(),
        file_io::DirectoryDurability::Required,
        &mut Default::default(),
    )?
    .finish_marking()
}

#[cfg(target_os = "linux")]
#[test]
fn concurrent_region_reads_follow_the_locked_inode_after_rename() -> Result<(), BlockError> {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("blocks");
    let moved = dir.path().join("renamed");
    let file = create_blocks(&path)?;
    let (id, hold) = file.allocate_owned(
        GrowthPolicy {
            max_bytes: 32768,
            next_bytes: 0,
        },
        SpaceBudget::default(),
    )?;
    let region = file.region(id, 0..4096)?;
    std::fs::rename(&path, &moved)?;
    std::fs::write(&path, [0; 32768])?;
    for byte in [17, 42] {
        let write = region.write_at(&[byte; 4096], 0);
        write.result?;
        assert_eq!(write.bytes, 4096);
        std::thread::scope(|scope| {
            for offset in 0..16 {
                let region = &region;
                scope.spawn(move || {
                    let mut buf = [0; 128];
                    let read = region.read_at(&mut buf, offset * 128);
                    read.result.unwrap();
                    assert_eq!(read.bytes, buf.len());
                    assert_eq!(buf, [byte; 128]);
                });
            }
        });
    }
    drop((file, hold));
    let other = std::fs::File::open(&moved)?;
    assert!(matches!(
        other.try_lock(),
        Err(std::fs::TryLockError::WouldBlock)
    ));
    drop(region);
    other.try_lock().unwrap();
    Ok(())
}

#[test]
fn batch_pin_keeps_unaligned_reads_valid_after_releasing_the_writer() -> Result<(), BlockError> {
    let dir = tempfile::tempdir()?;
    let file = create_blocks(&dir.path().join("blocks"))?;
    let mut writer = BlockObjectWriter::new(
        &file,
        GrowthPolicy {
            max_bytes: 32768,
            next_bytes: 0,
        },
        SpaceBudget::default(),
        BlockKind::Data,
    )?;
    let data: Vec<_> = (0..12000).map(|i| (i % 251) as u8).collect();
    writer.append(&data)?;
    let object = writer.finish_with_suffix(5000)?;
    let batch = BlockBatch::pin(std::iter::once(&object))?;
    let mut reader = batch.objects();
    let location = reader.take(object.reference())?;
    reader.finish()?;
    drop((object, batch, file));

    let view = location.open()?;
    drop(location);
    for range in [4039..4097, 4097..6999, 7000..12000] {
        let mut buf = vec![0; range.len()];
        view.read_at(range.start as u64, &mut buf)?;
        assert_eq!(buf, data[range]);
    }
    assert!(view.read_at(11999, &mut [0; 2]).is_err());
    Ok(())
}

#[test]
fn a_valid_directory_does_not_mask_corrupt_child_data() {
    use storage::sstable::{macro_block, micro_block::*};

    let mut child = FlatWriter::new(FlatWriterConfig {
        column_count: 2,
        rowkey_column_count: 1,
        micro_block_size_limit: 4096,
        block_size_upper_bound: 4096,
        need_column_checksums: false,
        build_hash_index: false,
    })
    .unwrap();
    let value = [0xab; 1024];
    child
        .append_row(
            &[FlatDatum::RawBytes(b"key"), FlatDatum::RawBytes(&value)],
            FlatRowInfo {
                row_flag: 0,
                multi_version_flag: 0,
                rowkey_column_count: 1,
                column_count: 2,
                trans_id: 0,
            },
            FlatAppendOptions {
                block_size_upper_bound: 4096,
                skip_hash_index: true,
                ends_rowkey: true,
            },
            || unreachable!(),
        )
        .unwrap();
    let child = child
        .finish(
            FlatFinishOptions {
                single_version_rows: true,
                contain_uncommitted_rows: false,
                is_last_row_last_flag: true,
                has_string_out_row: false,
                all_lob_in_row: true,
                has_min_merged_trans_version: false,
                min_merged_trans_version: 0,
                max_merged_trans_version: 0,
            },
            &[],
        )
        .unwrap();
    let mut writer = macro_block::Writer::new(16384).unwrap();
    assert!(writer.append(&child).unwrap());
    let mut bytes = writer.finish().unwrap().unwrap();
    let mut scratch = Vec::new();
    let block = macro_block::Block::open(&bytes).unwrap();
    let row = block.microblock(0, &mut scratch).unwrap();
    assert_eq!(row.cell(0, 1).unwrap().bytes().unwrap(), value);

    let payload = bytes
        .windows(value.len())
        .position(|part| part == value)
        .unwrap();
    bytes[payload] ^= 1;
    let block = macro_block::Block::open(&bytes).unwrap();
    assert_eq!(block.lower_bound(b"key").unwrap(), Some(0));
    assert!(matches!(
        block.microblock(0, &mut scratch),
        Err(Error::ChecksumMismatch)
    ));
}

#[test]
fn bounded_scans_skip_only_blocks_that_cannot_contain_the_row() {
    use std::io::{Seek, SeekFrom, Write};
    use std::ops::Bound::{Excluded, Included};
    use storage::sstable::{
        row_end, row_prefix, BlockPolicy, Compression, PhysicalRow, RowWriter, Writer,
    };
    use storage_row::{FrozenTabletData, TabletId};

    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("blocks");
    let file = create_blocks(&path).unwrap();
    let tablet = TabletId(42);
    let growth = GrowthPolicy {
        max_bytes: 1 << 20,
        next_bytes: 16384,
    };
    let writer = Writer::new(&file, tablet, 12288, growth, SpaceBudget::default()).unwrap();
    let mut writer = RowWriter::new(writer, 2048)
        .unwrap()
        .with_policy(BlockPolicy {
            encoding: None,
            compression: Compression::Off,
        });
    let key = b"b\0key";
    for version in (1..=6).rev() {
        writer
            .append(&PhysicalRow {
                key: key.to_vec(),
                version,
                data: FrozenTabletData::Value(vec![version as u8; 1024].into()),
            })
            .unwrap();
    }
    writer
        .append(&PhysicalRow {
            key: b"d".to_vec(),
            version: 7,
            data: FrozenTabletData::Value(vec![7; 1024].into()),
        })
        .unwrap();
    let table = writer.finish().unwrap().unwrap();
    let versions = |lower: &[u8], reverse| {
        let bounds = (
            Included(row_prefix(tablet, lower)),
            Excluded(row_end(tablet, key)),
        );
        table
            .rows(bounds, reverse)
            .map(|r| r.unwrap().version)
            .collect::<Vec<_>>()
    };
    // A partial read of a later child must not establish the table's lower bound.
    let first = storage::sstable::row_point_bounds(tablet, key, 6).0;
    let last = storage::sstable::row_point_bounds(tablet, b"d", 7).0;
    let tail = (Included(last.clone()), Included(last.clone()));
    assert_eq!(table.rows(tail, true).next().unwrap().unwrap().version, 7);
    assert!(table.may_overlap(&Included(first.clone()), &Included(first.clone())));
    assert_eq!(versions(key, false), [6, 5, 4, 3, 2, 1]);
    let all = std::ops::Bound::Unbounded;
    assert!(table.may_overlap(&all, &Included(first.clone())));
    assert!(!table.may_overlap(&all, &Excluded(first)));
    assert!(table.may_overlap(&Included(last.clone()), &all));
    assert!(!table.may_overlap(&Excluded(last), &all));
    assert_eq!(versions(key, true), [1, 2, 3, 4, 5, 6]);
    assert_eq!(versions(b"a", false), [6, 5, 4, 3, 2, 1]);

    for lower in [b"c", b"d"] {
        let bounds = (
            Included(row_prefix(tablet, lower)),
            Excluded(row_end(tablet, b"d")),
        );
        let mut scan = table.rows(bounds, false);
        assert_eq!(scan.next().unwrap().unwrap().key, b"d");
        assert!(scan.next().is_none());
    }

    // A missing key before the first fence must not read the first block.
    // Damage its payload so that an unnecessary read is observable.
    let bytes = std::fs::read(&path).unwrap();
    let offset = bytes.windows(1024).position(|w| w == [6; 1024]).unwrap();
    let mut disk = std::fs::OpenOptions::new().write(true).open(&path).unwrap();
    disk.seek(SeekFrom::Start(offset as u64)).unwrap();
    disk.write_all(&[bytes[offset] ^ 1]).unwrap();
    for reverse in [false, true] {
        let missing = (
            Included(row_prefix(tablet, b"a")),
            Excluded(row_end(tablet, b"a")),
        );
        assert!(table.rows(missing, reverse).next().is_none());
    }
    let present = (
        Included(row_prefix(tablet, key)),
        Excluded(row_end(tablet, key)),
    );
    assert!(matches!(
        table.rows(present, false).next(),
        Some(Err(storage::sstable::Error::Block(
            BlockError::ChecksumMismatch
        )))
    ));
}

#[test]
fn point_reads_preserve_long_keys_across_macroblocks() {
    use std::ops::Bound::{Excluded, Included, Unbounded};
    use storage::sstable::{
        row_point_bounds, BlockPolicy, Compression, PhysicalRow, Projection, RowWriter, Writer,
    };
    use storage_row::{FrozenTabletData, TabletId};

    let dir = tempfile::tempdir().unwrap();
    let file = create_blocks(&dir.path().join("blocks")).unwrap();
    let tablet = TabletId(42);
    let growth = GrowthPolicy {
        max_bytes: 1 << 20,
        next_bytes: 16384,
    };
    let writer = Writer::new(&file, tablet, 12288, growth, SpaceBudget::default()).unwrap();
    let mut writer = RowWriter::new(writer, 2048)
        .unwrap()
        .with_policy(BlockPolicy {
            encoding: None,
            compression: Compression::Off,
        });
    let key = |i: u8| {
        let mut key = vec![0; 80];
        key.push(i);
        key
    };
    for i in 1..=24 {
        writer
            .append(&PhysicalRow {
                key: key(i),
                version: 1,
                data: FrozenTabletData::Value(vec![i; 1024].into()),
            })
            .unwrap();
    }
    let table = writer.finish().unwrap().unwrap();
    assert!(table.macroblock_count() > 1);
    for i in (1..=24).rev().chain(1..=24) {
        let (lo, hi) = row_point_bounds(tablet, &key(i), 1);
        assert!(table.may_overlap(&Included(lo.clone()), &Excluded(hi.clone())));
        let row = table
            .first_from(&lo, Excluded(&hi), &Projection::All)
            .unwrap()
            .unwrap();
        assert_eq!(row.key, key(i));
    }
    let (_, before) = row_point_bounds(tablet, b"", 1);
    assert!(!table.may_overlap(&Unbounded, &Excluded(before)));
}

#[test]
fn projected_strings_preserve_packed_runs_and_nulls() {
    use storage::sstable::micro_block::{
        Block, BlockWriter, Cell, ColumnSpec, OwnedDatum, WriterConfig,
    };

    let mut writer =
        BlockWriter::new(WriterConfig::new(vec![ColumnSpec::variable(22); 5], 1)).unwrap();
    let rows: Vec<_> = (0u8..80)
        .map(|i| {
            // An odd run leaves the next run starting in the low half of a byte.
            let key = format!("prefix-{}-middle-{i:02}-tail", i % 10).into_bytes();
            let digits: Vec<_> = (0..31)
                .map(|j| b'0' + if j % 2 == 0 { i % 10 } else { i / 10 })
                .collect();
            let text = format!("a variable string with a shared prefix {i}").into_bytes();
            let nullable = if i % 3 == 0 {
                OwnedDatum::Null
            } else {
                OwnedDatum::Bytes(digits.clone())
            };
            vec![
                OwnedDatum::Bytes(key.clone()),
                OwnedDatum::Bytes(digits),
                OwnedDatum::Bytes(text),
                nullable,
                OwnedDatum::Bytes(key),
            ]
        })
        .collect();
    for row in &rows {
        writer.append_row(row).unwrap();
    }
    let bytes = writer.finish().unwrap();
    let block = Block::new(&bytes).unwrap();
    let ids = [79, 0, 33, 1, 52, 79];
    let columns = [4, 1, 2, 3, 0];
    let result = block.project(&ids, &columns).unwrap();
    for (row, &i) in ids.iter().enumerate() {
        for (column, &j) in columns.iter().enumerate() {
            let value = result.get(row, column).unwrap();
            match &rows[i as usize][j as usize] {
                OwnedDatum::Null => assert_eq!(value, Cell::Null),
                OwnedDatum::Bytes(expected) => assert_eq!(value.bytes().unwrap(), expected),
                _ => unreachable!(),
            }
        }
    }
}

#[test]
fn bounded_reads_respect_physical_versions_within_a_microblock() {
    use std::ops::Bound::{Excluded, Included, Unbounded};
    use storage::sstable::{
        row_point_bounds, BlockPolicy, Compression, PhysicalRow, Projection, RowScratch, RowStream, RowWriter, Writer,
    };
    use storage_row::{FrozenTabletData, TabletId};

    for policy in [
        BlockPolicy {
            encoding: None,
            compression: Compression::Off,
        },
        BlockPolicy::default(),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let file = create_blocks(&dir.path().join("blocks")).unwrap();
        let tablet = TabletId(42);
        let growth = GrowthPolicy {
            max_bytes: 1 << 20,
            next_bytes: 16384,
        };
        let writer = Writer::new(&file, tablet, 12288, growth, SpaceBudget::default()).unwrap();
        let mut writer = RowWriter::new(writer, 6144).unwrap().with_policy(policy);
        for key in 1..=16 {
            for version in [5, 3, 1] {
                writer
                    .append(&PhysicalRow {
                        key: vec![0, key],
                        version,
                        data: FrozenTabletData::Value(vec![key; 32].into()),
                    })
                    .unwrap();
            }
        }
        let table = writer.finish().unwrap().unwrap();
        let (start, end) = row_point_bounds(tablet, &[0, 8], 4);
        let row = table
            .first_from(&start, Excluded(&end), &Projection::All)
            .unwrap()
            .unwrap();
        assert_eq!((row.key, row.version), (vec![0, 8], 3));
        let (lo, _) = row_point_bounds(tablet, &[0, 8], 3);
        let (hi, _) = row_point_bounds(tablet, &[0, 9], 3);
        for reverse in [false, true] {
            let bounds = (Excluded(lo.clone()), Included(hi.clone()));
            let actual: Vec<_> = table
                .rows(bounds, reverse)
                .map(|r| {
                    let row = r.unwrap();
                    (row.key[1], row.version)
                })
                .collect();
            let mut expected = [(8, 1), (9, 5), (9, 3)];
            if reverse {
                expected.reverse();
            }
            assert_eq!(actual, expected);
        }

        let mut rows = RowStream::for_snapshot(
            std::sync::Arc::new(table), (Unbounded, Unbounded), false, Projection::All, 0, u64::MAX,
        );
        let mut scratch = RowScratch::default();
        for key in 1..=16 {
            let row = rows.next_version(&mut scratch).unwrap().unwrap();
            assert_eq!(row.key, [0, key]);
            assert_eq!(row.version.committed_order().unwrap().0, 5);
        }
        assert!(rows.next_version(&mut scratch).is_none());
    }
}
