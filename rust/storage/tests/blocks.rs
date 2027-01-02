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
fn sorted_index_batch_preserves_header_and_bounds_replay() {
    use storage::sstable::run::{pack, unpack};
    let header = b"batch";
    let mut rows = Vec::new();
    assert!(pack(header, &rows).is_none());
    for i in 1..=8192u64 {
        rows.extend_from_slice(&8u32.to_be_bytes());
        rows.extend_from_slice(&0u32.to_be_bytes());
        rows.extend_from_slice(&i.to_be_bytes());
    }
    assert_eq!(&*unpack(&rows, rows.len()).unwrap(), &rows);
    let logged = pack(header, &rows).unwrap();
    let frame = logged.strip_prefix(header).unwrap();
    assert!(frame.len() < rows.len());
    assert_eq!(&*unpack(frame, rows.len()).unwrap(), &rows);
    assert!(unpack(frame, rows.len() - 1).is_err());
    for end in [4, 7, 8, frame.len() - 1] {
        assert!(unpack(&frame[..end], rows.len()).is_err());
    }
    for size in [0, 4096, rows.len() as u32 + 1, u32::MAX] {
        let mut bad = frame.to_vec();
        bad[4..8].copy_from_slice(&size.to_be_bytes());
        assert!(unpack(&bad, rows.len() + 1).is_err());
    }
}

#[test]
fn recovered_posting_runs_keep_matching_ranges_and_prune_absent_terms() {
    use std::ops::Bound::{Excluded, Included, Unbounded};
    use storage::sstable::{run::Prefix, RowWriter, Sstable, Writer};
    use storage_row::TabletId;

    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("postings");
    let tablet = TabletId(1);
    let term = |i: u64| {
        let mut bytes = [0; 9];
        bytes[1..].copy_from_slice(&i.to_be_bytes());
        bytes
    };
    let keys: Vec<_> = (0..4096u64)
        .map(|i| [term(2 * (i / 4) + 1).as_slice(), &i.to_be_bytes()].concat())
        .collect();
    let rows: Vec<_> = keys.iter().map(|key| (key.as_slice(), &[][..])).collect();
    let reference = {
        let file = create_blocks(&path).unwrap();
        let growth = GrowthPolicy { max_bytes: 8 << 20, next_bytes: 1 << 20 };
        let writer = Writer::new_spanning(&file, tablet, growth, SpaceBudget::default()).unwrap();
        let table = RowWriter::new(writer, 4096).unwrap().finish_run(10, &rows).unwrap().unwrap();
        file.sync().unwrap();
        table.reference()
    };
    let config = BlockConfig {
        block_size: 16384,
        initial_size: FileSize::Bytes(32768),
        direct_io: false,
        punch_holes: false,
    };
    let mut file = UnmarkedBlockFile::open_existing(&path, config).unwrap();
    let table = Sstable::recover(&mut file, tablet, reference).unwrap();
    let _file = file.finish_marking().unwrap();
    // Check unescaped logical keys across microblock boundaries in both
    // directions. All postings for the selected terms must survive.
    let keep: storage_row::KeyFilter = std::sync::Arc::new(|key| key[8] == 1);
    let expected: Vec<_> = keys.iter().filter(|key| keep(key)).cloned().collect();
    assert_eq!(expected.len(), 32);
    for reverse in [false, true] {
        let mut actual = table.rows((Unbounded, Unbounded), reverse)
            .with_candidates(Some(keep.clone()))
            .map(|row| row.unwrap().key).collect::<Vec<_>>();
        if reverse { actual.reverse(); }
        assert_eq!(actual, expected);
    }
    // A point at every fence must use that child's filter, even after
    // neighboring directories have been opened. Exercise suffixes with
    // embedded zeroes and ranges that start or end outside the shared prefix.
    use storage::sstable::{row_namespace, row_point_bounds, Projection};
    // Pin exact physical endpoints both within a block and across refills.
    // The upper endpoint can be the same physical key as the lower one.
    for (first, last) in [(0, 0), (1, 3), (127, 258), (253, 4022), (4094, 4095)] {
        let lo = row_point_bounds(tablet, &keys[first], 10).0;
        let hi = row_point_bounds(tablet, &keys[last], 10).0;
        for (lower, start) in [(Included(lo.clone()), first), (Excluded(lo), first + 1)] {
            for (upper, end) in [(Included(hi.clone()), last + 1), (Excluded(hi.clone()), last)] {
                for reverse in [false, true] {
                    let mut actual = table.rows((lower.clone(), upper.clone()), reverse)
                        .map(|row| row.unwrap().key).collect::<Vec<_>>();
                    if reverse { actual.reverse(); }
                    assert_eq!(actual, keys[start..end.max(start)]);
                }
            }
        }
    }
    for key in &keys {
        let (lo, end) = row_point_bounds(tablet, key, 10);
        let row = table.first_from(&lo, Excluded(&end), &Projection::All).unwrap().unwrap();
        assert_eq!(&row.key, key);
    }
    let lo = row_namespace(tablet).to_vec();
    let hi = row_namespace(TabletId(tablet.0 + 1)).to_vec();
    for reverse in [false, true] {
        let mut found: Vec<_> = table.rows((Included(lo.clone()), Excluded(hi.clone())), reverse)
            .map(|row| row.unwrap().key).collect();
        if reverse { found.reverse(); }
        assert_eq!(found, keys);
    }
    let mut skipped = 0;
    for i in 0..2048 {
        let lo = term(i);
        let hi = term(i + 1);
        let end = hi.iter().rposition(|b| *b != 0).unwrap() + 1;
        let probe = Prefix::for_range(Included(&lo), Excluded(&hi[..end])).unwrap();
        if i % 2 == 1 {
            assert!(probe.may_match(&table), "missing term {i}");
        } else if !probe.may_match(&table) {
            skipped += 1;
        }
    }
    assert!(skipped > 950, "only skipped {skipped} of 1024 absent terms");
    assert!(Prefix::for_range(Included(&term(2)), Included(&term(3))).is_none());
    assert!(Prefix::for_range(Included(&term(2)), Excluded(&term(4))).is_none());
    assert!(Prefix::for_range(Included(&term(2)[..8]), Excluded(&term(3))).is_none());
    assert!(Prefix::for_range(Unbounded, Excluded(&term(3))).is_none());
}

#[test]
fn compressed_string_columns_reuse_descriptors_across_projections() {
    use storage::sstable::micro_block::{Block, BlockWriter, BorrowedDatum, ColumnSpec, Error, WriterConfig};

    let mut writer = BlockWriter::new(WriterConfig::new(vec![ColumnSpec::variable(22); 3], 1)).unwrap();
    let rows: Vec<_> = (0..96).map(|i| [
        format!("indexed-key-{i:03}-same-suffix"),
        "constant".to_owned(),
        format!("nested-value-with-common-prefix-{}", "x".repeat(i + 1)),
    ]).collect();
    for row in &rows {
        let cells = row.each_ref().map(|s| BorrowedDatum::Bytes(s.as_bytes()));
        assert!(!writer.append_borrowed_row(&cells).unwrap().is_full);
    }
    let bytes = writer.finish().unwrap();
    let block = Block::new(&bytes).unwrap();
    for ids in [[95, 13, 0], [0, 95, 0]] {
        let projection = block.project(&ids, &[2, 0, 1, 2]).unwrap();
        for (index, id) in ids.into_iter().enumerate() {
            for (slot, column) in [2, 0, 1, 2].into_iter().enumerate() {
                assert_eq!(projection.get(index, slot).unwrap().bytes().unwrap(), rows[id as usize][column].as_bytes());
            }
        }
    }
    let limited = block.with_decode_limit(rows[0][0].len());
    assert_eq!(limited.project(&[0], &[0]).unwrap().get(0, 0).unwrap().bytes().unwrap(), rows[0][0].as_bytes());
    assert!(matches!(limited.project(&[0, 1], &[0]), Err(Error::SizeOverflow)));
}

#[test]
fn filtered_projection_keeps_each_version_and_its_writer_across_refills() {
    use std::ops::Bound::{Excluded, Included};
    use std::sync::Arc;
    use storage::sstable::{row_end, row_prefix, Projection, RowWriter, Rows, VersionRows, Writer};
    use storage_row::{Column, Encoder, FrozenRowVersion, FrozenTabletData, Layout, StorageType, TabletId};

    let dir = tempfile::tempdir().unwrap();
    let file = create_blocks(&dir.path().join("versions")).unwrap();
    let tablet = TabletId(9);
    let growth = GrowthPolicy { max_bytes: 8 << 20, next_bytes: 1 << 20 };
    let writer = Writer::new_spanning(&file, tablet, growth, SpaceBudget::default()).unwrap();
    let columns = (16..=18).map(|id| Column {
        id, storage_type: StorageType::Bytes, nullable: id == 17,
        added: 0, dropped: None, missing: None,
    }).collect();
    let layout = Arc::new(Layout::new(0, columns).unwrap());
    let mut writer = RowWriter::new(writer, 4096).unwrap().with_layout(Some(layout.clone())).unwrap();
    let image = |n: u64, version: u64, full: bool| {
        let mut row = Encoder::with_capacity(256);
        let text = format!("common-prefix-{n:04}-{version}-{}", "x".repeat(80));
        row.push(17, match n % 8 {
            0 => None,
            2 => Some(b""),
            _ => Some(text.as_bytes()),
        }).unwrap();
        if full { row.push(18, Some(b"not selected")).unwrap(); }
        if version == 8 { row.push(Layout::WRITER_XID, Some(&(n as u32).to_le_bytes())).unwrap(); }
        row.finish_image(0).unwrap()
    };
    for n in 1u64..=512 {
        for version in [8, 4] {
            writer.append_version(&n.to_be_bytes(), FrozenRowVersion::Committed { version },
                &FrozenTabletData::Value(image(n, version, true).into())).unwrap();
        }
    }
    let table = writer.finish().unwrap().unwrap();
    for reverse in [false, true] {
        let bounds = (Included(row_prefix(tablet, &23u64.to_be_bytes())), Excluded(row_end(tablet, &490u64.to_be_bytes())));
        let rows = VersionRows::new(&table, bounds.clone(), reverse, Projection::Columns(Arc::from([17])))
            .with_candidates(Some(Arc::new(|key| key[7] & 1 == 0)));
        let mut expected = (24u64..=490).step_by(2).flat_map(|n| [(n, 8), (n, 4)]).collect::<Vec<_>>();
        if reverse { expected.reverse(); }
        let actual = rows.collect::<Result<Vec<_>, _>>().unwrap();
        assert_eq!(actual.len(), expected.len());
        let ids = [17, Layout::WRITER_XID];
        let mut scan = Rows::new(&table, bounds, reverse, Projection::Columns(Arc::from(ids)))
            .with_candidates(Some(Arc::new(|key| key[7] & 1 == 0)));
        for (row, (n, version)) in actual.into_iter().zip(expected) {
            assert_eq!(row.key, n.to_be_bytes());
            assert_eq!(row.version, FrozenRowVersion::Committed { version });
            let FrozenTabletData::Value(value) = row.data else { panic!("expected a live row") };
            assert_eq!(&*value, image(n, version, false));

            // Alternate decoding and raw pulls on the same cursor. Both
            // must advance exactly once, in either direction across blocks.
            let mut batch = scan.batch().unwrap();
            if (n + version).is_multiple_of(6) {
                batch.next_with(|key, v, bytes| {
                    assert_eq!((key, v, bytes), (row.key.as_slice(), version, Some(value.as_ref())));
                }).unwrap().unwrap();
            } else {
                batch.next_for_decode(|key, v, input| {
                    assert_eq!((key, v), (row.key.as_slice(), version));
                    let mut rebuilt = Encoder::with_capacity(128);
                    let xid = layout.visit_with_writer(input.unwrap(), Some(&ids), |id, bytes| {
                        rebuilt.push(id, bytes)
                    }).unwrap();
                    if let Some(xid) = xid {
                        rebuilt.push(Layout::WRITER_XID, Some(&xid.to_le_bytes())).unwrap();
                    }
                    assert_eq!(rebuilt.finish_image(0).unwrap(), value.as_ref());
                }).unwrap().unwrap();
            }
        }
        assert!(scan.next().is_none());
    }
}

#[test]
fn compressed_bytes_preserve_null_markers_and_row_local_offsets() {
    use storage::sstable::micro_block::{Block, BlockWriter, BorrowedDatum, Cell, ColumnSpec, WriterConfig};

    let mut writer = BlockWriter::new(WriterConfig::new(vec![ColumnSpec::variable(22); 3], 1)).unwrap();
    let rows: Vec<_> = (0u8..96).map(|n| {
        let mut value = [b'x'; 120];
        for i in 0..12 { value[3 + i * 9] = n.wrapping_add(i as u8); }
        value
    }).collect();
    for (i, bytes) in rows.iter().enumerate() {
        let field = |skip| if skip { BorrowedDatum::Null } else { BorrowedDatum::Bytes(bytes) };
        let row = [BorrowedDatum::Bytes(&bytes[..2]), field(i == 0), field(i % 2 == 0)];
        assert!(!writer.append_borrowed_row(&row).unwrap().is_full);
    }
    let data = writer.finish().unwrap();
    let block = Block::new(&data).unwrap();
    let ids: Vec<_> = (0..96).rev().collect();
    let result = block.project(&ids, &[2, 1]).unwrap();
    for (slot, id) in ids.into_iter().enumerate() {
        let expected = Cell::Bytes(&rows[id as usize]);
        assert_eq!(result.get(slot, 0).unwrap(), if id % 2 == 0 { Cell::Null } else { expected });
        assert_eq!(result.get(slot, 1).unwrap(), if id == 0 { Cell::Null } else { expected });
    }
}

#[test]
fn binary_keys_keep_shared_bytes_and_charge_each_projected_copy() {
    use storage::sstable::micro_block::{Block, BlockWriter, BorrowedDatum, ColumnSpec, Error, WriterConfig};

    let mut writer = BlockWriter::new(WriterConfig::new(vec![ColumnSpec::variable(22); 3], 1)).unwrap();
    let rows: Vec<_> = (0u8..96).map(|i| {
        let mut key = [0xff; 32];
        key[..9].fill(0);
        key[15] = i;
        key[16] = 95 - i;
        let mut left = [0x42; 17];
        left[0] = 2 * i;
        let mut right = [0x99; 23];
        right[22] = i ^ 0x55;
        [key.to_vec(), left.to_vec(), right.to_vec()]
    }).collect();
    for row in &rows {
        let cells = row.each_ref().map(|v| BorrowedDatum::Bytes(v));
        assert!(!writer.append_borrowed_row(&cells).unwrap().is_full);
    }
    let bytes = writer.finish().unwrap();
    let ids = [95, 1, 0, 64, 1];
    let columns = [2, 0, 1, 0];
    let size = ids.len() * (23 + 32 + 17 + 32);
    let block = Block::new(&bytes).unwrap().with_decode_limit(size);
    let projection = block.project(&ids, &columns).unwrap();
    for (r, id) in ids.into_iter().enumerate() {
        for (c, col) in columns.into_iter().enumerate() {
            assert_eq!(projection.get(r, c).unwrap().bytes().unwrap(), rows[id as usize][col as usize]);
        }
    }
    assert!(matches!(block.with_decode_limit(size - 1).project(&ids, &columns), Err(Error::SizeOverflow)));
}

#[test]
fn projected_rows_keep_large_fields_nulls_and_writer_after_cursor_release() {
    use std::ops::Bound::Unbounded;
    use std::sync::Arc;
    use storage::sstable::{Projection, RowWriter, VersionRows, Writer};
    use storage_row::{Column, Encoder, FrozenRowVersion, FrozenTabletData, Layout, StorageType, TabletId};

    let dir = tempfile::tempdir().unwrap();
    let file = create_blocks(&dir.path().join("large-fields")).unwrap();
    let growth = GrowthPolicy { max_bytes: 8 << 20, next_bytes: 1 << 20 };
    let writer = Writer::new_spanning(&file, TabletId(42), growth, SpaceBudget::default()).unwrap();
    let columns = (16..=20).map(|id| Column {
        id, storage_type: StorageType::Bytes, nullable: id == 18,
        added: 0, dropped: None, missing: None,
    }).collect();
    let layout = Arc::new(Layout::new(3, columns).unwrap());
    let mut writer = RowWriter::new(writer, 4096).unwrap().with_layout(Some(layout)).unwrap();
    let image = |n: u8, selected: &[u32]| {
        let mut enc = Encoder::with_capacity(64);
        let first = vec![n; 37_000 + n as usize];
        let last = vec![!n; 19_000 + n as usize];
        for &id in selected {
            enc.push(id, match id {
                17 => Some(&first),
                18 => if n.is_multiple_of(2) { None } else { Some(&[]) },
                19 => Some(&[0, 255, 0]),
                20 => Some(&last),
                _ => unreachable!(),
            }).unwrap();
        }
        if !n.is_multiple_of(3) {
            enc.push(Layout::WRITER_XID, Some(&(n as u32).to_le_bytes())).unwrap();
        }
        enc.finish_image(3).unwrap()
    };
    for n in 1..=12 {
        let payload = image(n, &[17, 18, 19, 20]);
        writer.append_version(&[n], FrozenRowVersion::Committed { version: 8 },
            &FrozenTabletData::Value(payload.into())).unwrap();
    }
    let table = writer.finish().unwrap().unwrap();
    for selected in [&[17, 18, 19, 20][..], &[18, 19], &[18, 20], &[17, 20]] {
        let rows = VersionRows::new(&table, (Unbounded, Unbounded), true, Projection::Columns(Arc::from(selected)));
        let actual = rows.collect::<Result<Vec<_>, _>>().unwrap();
        assert_eq!(actual.len(), 12);
        for (row, n) in actual.into_iter().zip((1..=12).rev()) {
            assert_eq!(row.key, [n]);
            let FrozenTabletData::Value(value) = row.data else { panic!("expected a live row") };
            assert_eq!(&*value, image(n, selected));
        }
    }
}

#[test]
fn bounded_image_requires_exact_length_and_ordered_fields() {
    use storage_row::{Fields, ImageWriter, Layout, IMAGE_HEADER_BYTES};

    let mut bytes = [0xaa; IMAGE_HEADER_BYTES + 8 * 3 + 2];
    let mut row = ImageWriter::new(&mut bytes).unwrap();
    row.push(10, None).unwrap();
    assert!(row.push(10, Some(&[])).is_none());
    assert!(row.push(9, None).is_none());
    assert!(row.field(11, Some(usize::MAX)).is_none());
    row.push(11, Some(&[])).unwrap();
    row.field(12, Some(2)).unwrap().copy_from_slice(&[0, 255]);
    row.finish_image(7).unwrap();

    let mut fields = Fields::new(&bytes).unwrap();
    assert_eq!(fields.next_value(), Some(Some((10, None))));
    assert_eq!(fields.next_value(), Some(Some((11, Some(&[][..])))));
    assert_eq!(fields.next_value(), Some(Some((12, Some(&[0, 255][..])))));
    assert_eq!(
        fields.next_value(),
        Some(Some((
            Layout::GENERATION,
            Some(&7u32.to_le_bytes()[..])
        )))
    );
    assert_eq!(fields.next_value(), Some(None));

    for size in [IMAGE_HEADER_BYTES - 1, IMAGE_HEADER_BYTES + 1] {
        let row = ImageWriter::new(&mut bytes[..size]).unwrap();
        assert!(row.finish_image(7).is_none());
    }
}

#[test]
fn posting_batches_keep_the_right_value_across_refills_and_direction_changes() {
    use std::ops::Bound::{Excluded, Included};
    use storage::sstable::{row_point_bounds, BlockPolicy, Compression, RowWriter, Writer};
    use storage_row::TabletId;

    let tablet = TabletId(15);
    let entries: Vec<_> = (0..1024u64).map(|n| {
        let key = n.to_be_bytes();
        let mut value = vec![b'a' + (n % 11) as u8; 53];
        value.extend_from_slice(&key);
        if n % 7 == 0 { value.clear(); }
        (key, value)
    }).collect();
    let rows: Vec<_> = entries.iter().map(|(k, v)| (k.as_slice(), v.as_slice())).collect();
    for compression in [Compression::Off, Compression::Zstd, Compression::Zlib] {
        let dir = tempfile::tempdir().unwrap();
        let file = create_blocks(&dir.path().join("values")).unwrap();
        let growth = GrowthPolicy { max_bytes: 8 << 20, next_bytes: 1 << 20 };
        let writer = Writer::new_spanning(&file, tablet, growth, SpaceBudget::default()).unwrap();
        let table = RowWriter::new(writer, 4096).unwrap()
            .with_policy(BlockPolicy { encoding: None, compression })
            .finish_run(12, &rows).unwrap().unwrap();
        for reverse in [false, true] {
            for (start, end) in [(0, 1024), (17, 1021), (382, 383), (64, 70)] {
                let lo = row_point_bounds(tablet, rows[start].0, 12).0;
                let hi = row_point_bounds(tablet, rows[end - 1].0, 12).1;
                let mut scan = table.rows((Included(lo), Excluded(hi)), reverse);
                for offset in 0..end - start {
                    let expected = rows[if reverse { end - offset - 1 } else { start + offset }];
                    let mut batch = scan.batch().unwrap();
                    batch.next_with(|key, version, payload| {
                        assert_eq!(version, 12);
                        assert_eq!((key, payload.unwrap()), expected);
                    }).unwrap().unwrap();
                }
                assert!(scan.batch().unwrap().head().is_none());
            }
        }
    }
}

#[test]
fn overflow_fields_survive_reopen_with_mixed_compressibility() {
    use std::ops::Bound::Unbounded;
    use std::sync::Arc;
    use storage::sstable::{BlockPolicy, Compression, Projection, RowWriter, Sstable, VersionRows, Writer};
    use storage_row::{Column, Encoder, FrozenRowVersion, FrozenTabletData, Layout, StorageType, TabletId};

    let tablet = TabletId(61);
    let layout = Arc::new(Layout::new(0, (16..=18).map(|id| Column {
        id, storage_type: StorageType::Bytes, nullable: false, added: 0, dropped: None, missing: None,
    }).collect()).unwrap());
    let repeated = vec![b'a'; 1 << 20];
    let mut seed = 123456789u64;
    let noise: Vec<u8> = (0..100_000).map(|_| {
        seed ^= seed << 13;
        seed ^= seed >> 7;
        seed ^= seed << 17;
        seed as u8
    }).collect();
    let image = |ids: &[u32], repeated: &[u8]| {
        let mut enc = Encoder::with_capacity(64);
        for &id in ids {
            enc.push(id, Some(if id == 17 { repeated } else { &noise })).unwrap();
        }
        enc.finish_image(0).unwrap()
    };
    for compression in [Compression::Off, Compression::Zstd, Compression::Zlib] {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("overflow");
        let reference = {
            let file = create_blocks(&path).unwrap();
            let growth = GrowthPolicy { max_bytes: 8 << 20, next_bytes: 1 << 20 };
            let writer = Writer::new_spanning(&file, tablet, growth, SpaceBudget::default()).unwrap();
            let mut writer = RowWriter::new(writer, 4096).unwrap()
                .with_layout(Some(layout.clone())).unwrap()
                .with_policy(BlockPolicy { encoding: None, compression });
            for (key, data) in [(b"a", &repeated[..]), (b"b", &vec![b'b'; repeated.len()]),
                                (b"c", &vec![b'c'; repeated.len()])] {
                writer.append_version(key, FrozenRowVersion::Committed { version: 7 },
                    &FrozenTabletData::Value(image(&[17, 18], data).into())).unwrap();
            }
            let table = writer.finish().unwrap().unwrap();
            file.sync().unwrap();
            table.reference()
        };
        let config = BlockConfig {
            block_size: 16384, initial_size: FileSize::Bytes(32768), direct_io: false, punch_holes: false,
        };
        let mut file = UnmarkedBlockFile::open_existing(&path, config).unwrap();
        let table = Sstable::recover(&mut file, tablet, reference).unwrap();
        let _file = file.finish_marking().unwrap();
        for ids in [&[17, 18][..], &[17], &[18]] {
            let mut rows = VersionRows::new(&table, (Unbounded, Unbounded), false, Projection::Columns(ids.into()));
            for byte in b"abc" {
                let row = rows.next().unwrap().unwrap();
                let FrozenTabletData::Value(value) = row.data else { panic!("expected a live row") };
                assert_eq!(&*value, image(ids, &vec![*byte; repeated.len()]));
            }
            assert!(rows.next().is_none());
        }
        // Hold the first result across refills and release later rows immediately.
        // The first document must remain unchanged even for equal-length images.
        let mut scan = storage::sstable::Rows::new(&table, (Unbounded, Unbounded), false,
            Projection::Columns(Arc::from([17])));
        let mut saved = None;
        let mut buffer = None;
        for byte in b"abc" {
            scan.batch().unwrap().decode_with_buffer(&mut buffer, |key, version, input| {
                assert_eq!(key, &[*byte]);
                assert_eq!(version, 7);
                let Some(storage_row::RowInput::Image(storage_row::RowView::Shared(value))) = input else {
                    panic!("missing overflow image");
                };
                assert_eq!(value.as_ref(), image(&[17], &vec![*byte; repeated.len()]));
                saved.get_or_insert_with(|| value.clone());
            }).unwrap().unwrap();
        }
        assert_eq!(saved.unwrap().as_ref(), image(&[17], &repeated));
        // The noisy field must survive either policy. The repeated field
        // should take less space only when compression is enabled.
        let size = table.encoded_bytes();
        assert!(size >= noise.len() as u64);
        match compression {
            Compression::Off => assert!(size >= (repeated.len() + noise.len()) as u64),
            _ => assert!(size < repeated.len() as u64 / 2),
        }
    }
}
