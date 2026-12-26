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

#[test]
fn flat_reader_preserves_row_metadata_and_rejects_damaged_hash_trailers() {
    let mut writer = FlatWriter::new(FlatWriterConfig {
        column_count: 2,
        rowkey_column_count: 1,
        micro_block_size_limit: 4096,
        block_size_upper_bound: 4096,
        need_column_checksums: false,
        build_hash_index: true,
    })
    .unwrap();
    for row in 0..20u8 {
        let result = writer
            .append_row(
                &[FlatDatum::RawBytes(&[row]), FlatDatum::Null],
                FlatRowInfo {
                    row_flag: 0,
                    multi_version_flag: 0,
                    rowkey_column_count: 1,
                    column_count: 2,
                    trans_id: i64::from(row),
                },
                FlatAppendOptions {
                    block_size_upper_bound: 4096,
                    skip_hash_index: false,
                    ends_rowkey: true,
                },
                || Ok(u64::from(row)),
            )
            .unwrap();
        assert!(!result.is_full);
    }
    let mut record = writer
        .prepare_record(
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
    record.seal(None).unwrap();
    let mut bytes = record.bytes.clone();
    let block = FlatBlock::new(&bytes).unwrap();
    let (projection, rows) = block.project(&[19, 0], &[1, 0]).unwrap();
    assert_eq!(rows[0].trans_id, 19);
    assert_eq!(block.row_info(0).unwrap(), rows[1]);
    assert_eq!(projection.get(0, 0), Ok(Cell::Null));
    assert_eq!(projection.get(0, 1), Ok(Cell::Bytes(&[19])));
    assert_eq!(projection.get(1, 1), Ok(Cell::Bytes(&[0])));
    assert_eq!(block.cell(20, 0), Err(Error::InvalidArgument));
    *bytes.last_mut().unwrap() ^= 1;
    assert!(matches!(
        FlatBlock::new(&bytes),
        Err(Error::ChecksumMismatch)
    ));

    // An out-of-range bucket must fail even with a valid payload checksum.
    *record.bytes.last_mut().unwrap() = 20;
    let (invalid, _) = record.seal_original().unwrap();
    assert!(matches!(FlatBlock::new(&invalid), Err(Error::InvalidData)));
}

#[test]
fn pax_reader_projects_values_and_rejects_truncated_or_corrupt_blocks() {
    let config = WriterConfig::new(vec![ColumnSpec::variable(22), ColumnSpec::variable(22)], 1);
    let mut writer = BlockWriter::new(config).unwrap();
    for row in 1..=32u8 {
        let value = vec![row; row as usize];
        let result = writer
            .append_borrowed_row(&[BorrowedDatum::Bytes(&[row]), BorrowedDatum::Bytes(&value)])
            .unwrap();
        assert!(!result.is_full);
    }
    let mut bytes = writer.finish().unwrap();
    let block = Block::new(&bytes).unwrap();
    assert_eq!(block.row_count(), 32);
    let projection = block.project(&[31, 0, 12], &[1, 0]).unwrap();
    assert_eq!(projection.get(0, 0), Ok(Cell::Bytes(&[32; 32])));
    assert_eq!(projection.get(1, 0), Ok(Cell::Bytes(&[1])));
    assert_eq!(projection.get(2, 1), Ok(Cell::Bytes(&[13])));
    assert_eq!(projection.get(3, 0), Err(Error::InvalidArgument));
    assert!(Block::new(&bytes[..bytes.len() - 1]).is_err());
    *bytes.last_mut().unwrap() ^= 1;
    assert!(matches!(Block::new(&bytes), Err(Error::ChecksumMismatch)));
}

#[test]
fn integer_blocks_preserve_packing_across_unaligned_null_maps() {
    // Length and CRC of the original sealed payloads, before layout consolidation.
    for (packed, count, length, crc) in [
        (false, 7, 161, 0x8ba178c6afb25bc8),
        (false, 8, 164, 0x1648ea919f0459e9),
        (false, 9, 169, 0xed9b2e071af6a0b5),
        (false, 17, 197, 0xe1f764d9afa86af6),
        (true, 7, 139, 0x5eee243758b37cba),
        (true, 8, 139, 0x7d1345e98a8a2bd7),
        (true, 9, 144, 0x7077ebd1134ec78b),
        (true, 17, 167, 0xb198ad0d9d4f2566),
    ] {
        let mut integer = ColumnSpec::fixed(10, 8);
        integer.enable_bit_packing = packed;
        let mut signed = ColumnSpec::fixed(2, 2);
        signed.enable_bit_packing = packed;
        let config = WriterConfig::new(vec![integer, signed, integer], 1);
        let mut writer = BlockWriter::new(config).unwrap();
        for id in 0..count {
            let raw = (id as i16 - 9).to_le_bytes();
            let signed = match id % 7 {
                1 => BorrowedDatum::Null,
                4 => BorrowedDatum::Nop,
                _ => BorrowedDatum::Bytes(&raw),
            };
            let payload = if id == 3 {
                BorrowedDatum::Null
            } else {
                BorrowedDatum::UInt(u64::MAX - id as u64)
            };
            let result = writer
                .append_borrowed_row(&[BorrowedDatum::UInt(id as u64), signed, payload])
                .unwrap();
            assert!(!result.is_full);
        }
        let bytes = writer.finish().unwrap();
        assert_eq!((bytes.len(), ::checksum::crc64(&bytes)), (length, crc));
        let block = Block::new(&bytes).unwrap();
        for id in 0..count {
            assert_eq!(block.cell(id, 0).unwrap().as_u64().unwrap(), id as u64);
            let signed = block.cell(id, 1).unwrap();
            match id % 7 {
                1 => assert_eq!(signed, Cell::Null),
                4 => assert_eq!(signed, Cell::Nop),
                _ => assert_eq!(signed.as_i64().unwrap(), id as i64 - 9),
            }
            let payload = block.cell(id, 2).unwrap();
            if id == 3 {
                assert_eq!(payload, Cell::Null);
            } else {
                assert_eq!(payload.as_u64().unwrap(), u64::MAX - id as u64);
            }
        }
    }
}

#[test]
fn projected_strings_preserve_null_nop_and_odd_widths() {
    let config = WriterConfig::new(vec![ColumnSpec::variable(22); 4], 1);
    let mut writer = BlockWriter::new(config).unwrap();
    let values = |i: u8| {
        [
            i.to_be_bytes().to_vec(),
            (0..11).map(|n| b'a' + ((i + n) % 15)).collect(),
            format!("region-{i:03}-end").into_bytes(),
            vec![i % 3 + b'a'; 15],
        ]
    };
    for id in 0..37 {
        let data = values(id);
        let mut row = data.each_ref().map(|s| BorrowedDatum::Bytes(s));
        if id == 3 {
            row[1..].fill(BorrowedDatum::Null);
        } else if id == 31 {
            row[1..].fill(BorrowedDatum::Nop);
        }
        assert!(!writer.append_borrowed_row(&row).unwrap().is_full);
    }
    let bytes = writer.finish().unwrap();
    assert_eq!(
        (bytes.len(), ::checksum::crc64(&bytes)),
        (644, 0x8d628996ca408b9b)
    );
    let block = Block::new(&bytes).unwrap();
    let rows = (0..37).rev().collect::<Vec<_>>();
    let result = block.project(&rows, &[1, 2, 3]).unwrap();
    for (i, id) in rows.into_iter().enumerate() {
        let data = values(id as u8);
        for col in 0..3 {
            let expected = match id {
                3 => Cell::Null,
                31 => Cell::Nop,
                _ => Cell::Bytes(&data[col + 1]),
            };
            assert_eq!(result.get(i, col), Ok(expected));
        }
    }
}
