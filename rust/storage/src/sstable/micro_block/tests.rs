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
