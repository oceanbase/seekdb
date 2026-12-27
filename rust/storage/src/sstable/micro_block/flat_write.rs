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

use super::flat::{
    CLUSTER_COLUMNS, ROWKEY_INDEPENDENT_MAX, ROW_HEADER_SIZE, VAL_ENCODING_NORMAL, VAL_NOP,
    VAL_NORMAL, VAL_NULL, VAL_OUTROW,
};
use super::format::{
    record_header_size, prepare_record_header, PendingRecord, Header, ALL_LOB_IN_ROW, CONTAINS_HASH_INDEX,
    CONTAIN_UNCOMMITTED_ROWS, FIXED_HEADER_SIZE, FLAT_ROW_STORE, HASH_INDEX_OFFSET_SHIFT, HAS_COLUMN_CHECKSUM,
    HAS_MIN_MERGED_TRANS_VERSION, HAS_STRING_OUT_ROW, IS_LAST_ROW_LAST_FLAG, SINGLE_VERSION_ROWS,
};
use super::hash_index;
use super::{AppendOutcome, Error, FlatRowInfo, Result};

const MAX_CLUSTER_COLUMN_COUNT: usize = 256;
const MAX_SPARSE_COLUMNS: usize = 3;
const SPARSE_NOP_THRESHOLD: usize = CLUSTER_COLUMNS - MAX_SPARSE_COLUMNS;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum FlatDatum<'a> {
    Bytes(&'a [u8]),
    /// Opaque binary data whose exact byte sequence must survive decoding.
    RawBytes(&'a [u8]),
    Outrow(&'a [u8]),
    Null,
    Nop,
}

#[derive(Clone, Copy, Debug)]
pub struct FlatWriterConfig {
    pub column_count: usize,
    pub rowkey_column_count: usize,
    pub micro_block_size_limit: usize,
    pub block_size_upper_bound: usize,
    pub need_column_checksums: bool,
    pub build_hash_index: bool,
}

#[derive(Clone, Copy, Debug)]
pub struct FlatFinishOptions {
    pub single_version_rows: bool,
    pub contain_uncommitted_rows: bool,
    pub is_last_row_last_flag: bool,
    pub has_string_out_row: bool,
    pub all_lob_in_row: bool,
    pub has_min_merged_trans_version: bool,
    pub min_merged_trans_version: i64,
    pub max_merged_trans_version: i64,
}

pub struct FlatAppendOptions {
    pub block_size_upper_bound: usize,
    pub skip_hash_index: bool,
    pub ends_rowkey: bool,
}

pub struct FlatWriter {
    config: FlatWriterConfig,
    header_size: usize,
    block: Vec<u8>,
    row_offsets: Vec<u32>,
    hash_index: Option<hash_index::Builder>,
    previous_row_ended_key: bool,
    finished_hash_index_size: usize,
    frozen: bool,
}

impl Default for FlatWriter {
    fn default() -> Self {
        Self {
            config: FlatWriterConfig {
                column_count: 0,
                rowkey_column_count: 0,
                micro_block_size_limit: 0,
                block_size_upper_bound: 0,
                need_column_checksums: false,
                build_hash_index: false,
            },
            header_size: FIXED_HEADER_SIZE,
            block: vec![0; FIXED_HEADER_SIZE],
            row_offsets: vec![0],
            hash_index: None,
            previous_row_ended_key: false,
            finished_hash_index_size: 0,
            frozen: false,
        }
    }
}

impl FlatWriter {
    pub fn new(config: FlatWriterConfig) -> Result<Self> {
        if config.column_count == 0
            || config.column_count > u16::MAX as usize
            || config.rowkey_column_count == 0
            || config.rowkey_column_count > config.column_count
            || config.rowkey_column_count > u8::MAX as usize
            || config.micro_block_size_limit == 0
            || config.block_size_upper_bound == 0
        {
            return Err(Error::InvalidArgument);
        }
        let header_size = record_header_size(config.column_count, config.need_column_checksums)?;
        let mut block = Vec::new();
        block.try_reserve_exact(header_size).map_err(|_| Error::SizeOverflow)?;
        block.resize(header_size, 0);
        Ok(Self {
            config,
            header_size,
            block,
            row_offsets: vec![0],
            hash_index: config.build_hash_index.then(hash_index::Builder::new),
            previous_row_ended_key: false,
            finished_hash_index_size: 0,
            frozen: false,
        })
    }

    pub fn row_count(&self) -> usize {
        self.row_offsets.len() - 1
    }

    pub(crate) fn row_data_size(&self) -> usize {
        // The last accepted row offset remains available after ownership of the
        // completed block has moved to the caller.
        *self.row_offsets.last().unwrap() as usize
    }

    pub(crate) fn empty_block_size(column_count: usize, need_column_checksums: bool) -> Result<usize> {
        let header_size = record_header_size(column_count, need_column_checksums)?;
        block_size(header_size, 0, 0, 0)
    }

    pub fn original_size(&self) -> Result<usize> {
        if 0 == self.row_count() {
            Ok(0)
        } else {
            Ok(self.block_size()? - self.header_size)
        }
    }

    pub fn block_size(&self) -> Result<usize> {
        block_size(
            self.header_size,
            self.row_data_size(),
            self.row_count(),
            self.hash_index_size(false),
        )
    }

    fn hash_index_size(&self, next_row: bool) -> usize {
        if self.frozen {
            self.finished_hash_index_size
        } else {
            self.hash_index
                .as_ref()
                .map_or(0, |index| index.estimated_size(next_row))
        }
    }

    pub fn append_row(
        &mut self,
        cells: &[FlatDatum<'_>],
        info: FlatRowInfo,
        options: FlatAppendOptions,
        hash: impl FnOnce() -> Result<u64>,
    ) -> Result<AppendOutcome> {
        if self.frozen {
            return Err(Error::Frozen);
        }
        if cells.len() != self.config.column_count
            || info.column_count != self.config.column_count
            || info.rowkey_column_count != self.config.rowkey_column_count
            || options.block_size_upper_bound == 0
            || self.row_count() >= u32::MAX as usize
        {
            return Err(Error::InvalidArgument);
        }
        let row_start = self.block.len();
        let result = self.append_encoded_row(cells, info, options, hash);
        if !matches!(&result, Ok(outcome) if !outcome.is_full) {
            self.block.truncate(row_start);
        }
        result
    }

    fn append_encoded_row(
        &mut self,
        cells: &[FlatDatum<'_>],
        info: FlatRowInfo,
        options: FlatAppendOptions,
        hash: impl FnOnce() -> Result<u64>,
    ) -> Result<AppendOutcome> {
        encode_row_into(cells, info, &mut self.block)?;
        let accepted_rows = self.row_count();
        let new_data_size = self.block.len() - self.header_size;
        let new_size = block_size(
            self.header_size,
            new_data_size,
            accepted_rows + 1,
            self.hash_index_size(true),
        )?;
        if (accepted_rows > 0 && new_size > self.config.micro_block_size_limit)
            || new_size > options.block_size_upper_bound
        {
            return Ok(AppendOutcome {
                accepted_rows,
                is_full: true,
            });
        }
        let new_offset = u32::try_from(new_data_size).map_err(|_| Error::SizeOverflow)?;
        self.row_offsets
            .try_reserve(1)
            .map_err(|_| Error::SizeOverflow)?;
        if let Some(index) = &mut self.hash_index {
            if !options.skip_hash_index && (self.previous_row_ended_key || index.is_empty()) {
                match index.append(hash()?, accepted_rows) {
                    Ok(()) => {}
                    Err(Error::Unsupported) => self.hash_index = None,
                    Err(error) => return Err(error),
                }
            }
        }
        self.previous_row_ended_key = options.ends_rowkey;
        self.row_offsets.push(new_offset);
        Ok(AppendOutcome {
            accepted_rows: accepted_rows + 1,
            is_full: false,
        })
    }

    pub fn finish(
        &mut self,
        options: FlatFinishOptions,
        column_checksums: &[u64],
    ) -> Result<Vec<u8>> {
        self.prepare_record(options, column_checksums)?
            .seal_original().map(|(bytes, _)| bytes)
    }

    pub(crate) fn prepare_record(
        &mut self,
        options: FlatFinishOptions,
        column_checksums: &[u64],
    ) -> Result<PendingRecord> {
        if self.frozen {
            return Err(Error::Frozen);
        }
        if self.row_count() == 0
            || (self.config.need_column_checksums
                && column_checksums.len() != self.config.column_count)
            || (!self.config.need_column_checksums && !column_checksums.is_empty())
        {
            return Err(Error::InvalidArgument);
        }
        let hash_index = self
            .hash_index
            .as_ref()
            .filter(|_| !options.contain_uncommitted_rows)
            .and_then(hash_index::Builder::build);
        let hash_index = hash_index.as_ref().map_or(&[][..], hash_index::Trailer::as_bytes);
        let header_size = self.header_size;
        let row_index_offset = self.block.len();
        let hash_offset = if hash_index.is_empty() {
            0
        } else {
            hash_index.len() as u16
        };
        let mut flags = if self.config.need_column_checksums {
            HAS_COLUMN_CHECKSUM
        } else {
            0
        };
        flags |= if options.has_string_out_row {
            HAS_STRING_OUT_ROW
        } else {
            0
        };
        flags |= if options.all_lob_in_row {
            ALL_LOB_IN_ROW
        } else {
            0
        };
        flags |= if hash_index.is_empty() {
            0
        } else {
            CONTAINS_HASH_INDEX | (hash_offset << HASH_INDEX_OFFSET_SHIFT)
        };
        flags |= if options.has_min_merged_trans_version {
            HAS_MIN_MERGED_TRANS_VERSION
        } else {
            0
        };
        let opt = (u8::from(options.single_version_rows) * SINGLE_VERSION_ROWS)
            | (u8::from(options.contain_uncommitted_rows) * CONTAIN_UNCOMMITTED_ROWS)
            | (u8::from(options.is_last_row_last_flag) * IS_LAST_ROW_LAST_FLAG);
        let total_size = block_size(
            header_size,
            row_index_offset - header_size,
            self.row_count(),
            hash_index.len(),
        )?;
        let data_length = total_size - header_size;
        let header = Header {
            header_size,
            column_count: self.config.column_count,
            rowkey_column_count: self.config.rowkey_column_count,
            flags,
            row_count: self.row_count(),
            row_store_type: FLAT_ROW_STORE,
            opt,
            var_column_count: 0,
            row_data_offset: row_index_offset,
            original_length: i32::try_from(data_length).map_err(|_| Error::SizeOverflow)?,
            max_merged_trans_version: options.max_merged_trans_version,
            data_length,
            data_zlength: data_length,
            data_checksum: 0,
        };
        self.block
            .try_reserve_exact(total_size - row_index_offset)
            .map_err(|_| Error::SizeOverflow)?;
        for offset in &self.row_offsets {
            self.block.extend_from_slice(&offset.to_le_bytes());
        }
        self.block.extend_from_slice(hash_index);
        if let Err(error) = prepare_record_header(
            &mut self.block,
            &header,
            column_checksums.iter().copied().map(Ok),
        ) {
            self.block.truncate(row_index_offset);
            return Err(error);
        }

        self.finished_hash_index_size = hash_index.len();
        self.frozen = true;
        Ok(PendingRecord {
            bytes: core::mem::take(&mut self.block),
            header,
            min_merged_trans_version: options.min_merged_trans_version,
        })
    }
}

fn block_size(
    header_size: usize,
    data_size: usize,
    row_count: usize,
    hash_index_size: usize,
) -> Result<usize> {
    let index_size = row_count
        .checked_add(1)
        .and_then(|count| count.checked_mul(4))
        .ok_or(Error::SizeOverflow)?;
    header_size
        .checked_add(data_size)
        .and_then(|size| size.checked_add(index_size))
        .and_then(|size| size.checked_add(hash_index_size))
        .ok_or(Error::SizeOverflow)
}

fn encode_row_into(
    cells: &[FlatDatum<'_>],
    info: FlatRowInfo,
    row: &mut Vec<u8>,
) -> Result<()> {
    let (single_cluster, sparse_whole_row) = choose_layout(cells, info.rowkey_column_count);
    let cluster_count = if single_cluster {
        1
    } else if (CLUSTER_COLUMNS..=ROWKEY_INDEPENDENT_MAX).contains(&info.rowkey_column_count) {
        1 + (cells.len() - info.rowkey_column_count).div_ceil(CLUSTER_COLUMNS)
    } else {
        cells.len().div_ceil(CLUSTER_COLUMNS)
    };
    let cell_bytes = cells.iter().try_fold(0usize, |size, cell| {
        let length = match cell {
            FlatDatum::Bytes(bytes) | FlatDatum::RawBytes(bytes) | FlatDatum::Outrow(bytes) => {
                bytes.len()
            }
            FlatDatum::Null | FlatDatum::Nop => 0,
        };
        size.checked_add(length).ok_or(Error::SizeOverflow)
    })?;
    let reserve = cell_bytes
        .checked_add(cells.len().checked_mul(6).ok_or(Error::SizeOverflow)?)
        .and_then(|size| size.checked_add(cluster_count * 16 + ROW_HEADER_SIZE))
        .ok_or(Error::SizeOverflow)?;
    let row_start = row.len();
    row.try_reserve(reserve)
        .map_err(|_| Error::SizeOverflow)?;
    let mut header = [0; ROW_HEADER_SIZE];
    header[1] = info.row_flag;
    header[2] = info.multi_version_flag;
    header[3] = info.rowkey_column_count as u8;
    header[4..6].copy_from_slice(&(info.column_count as u16).to_le_bytes());
    header[8..16].copy_from_slice(&info.trans_id.to_le_bytes());
    row.extend_from_slice(&header);
    if single_cluster {
        encode_cluster(row, cells, true, sparse_whole_row)?;
        let (offset_kind, offset_width) = integer_width(ROW_HEADER_SIZE);
        append_uint(row, ROW_HEADER_SIZE as u64, offset_width);
        row[row_start + 6] = offset_kind | 0x4;
        return Ok(());
    }
    let mut cluster_offsets = smallvec::SmallVec::<[usize; 4]>::new();
    cluster_offsets
        .try_reserve_exact(cluster_count)
        .map_err(|_| Error::SizeOverflow)?;
    let rowkey_independent =
        (CLUSTER_COLUMNS..=ROWKEY_INDEPENDENT_MAX).contains(&info.rowkey_column_count);
    let mut start = 0usize;
    for cluster in 0..cluster_count {
        cluster_offsets.push(row.len() - row_start);
        let end = if rowkey_independent && cluster == 0 {
            info.rowkey_column_count
        } else {
            (start + CLUSTER_COLUMNS).min(cells.len())
        };
        let sparse = !(rowkey_independent && cluster == 0)
            && cells[start..end]
                .iter()
                .filter(|cell| matches!(cell, FlatDatum::Nop))
                .count() >= SPARSE_NOP_THRESHOLD;
        encode_cluster(row, &cells[start..end], false, sparse)?;
        start = end;
    }
    let (offset_kind, offset_width) = integer_width(*cluster_offsets.last().unwrap());
    for offset in cluster_offsets {
        append_uint(row, offset as u64, offset_width);
    }
    row[row_start + 6] = offset_kind;
    Ok(())
}

fn choose_layout(cells: &[FlatDatum<'_>], rowkey_column_count: usize) -> (bool, bool) {
    if cells.len() <= ROWKEY_INDEPENDENT_MAX {
        return (true, false);
    }
    let rowkey_independent =
        (CLUSTER_COLUMNS..=ROWKEY_INDEPENDENT_MAX).contains(&rowkey_column_count);
    let nop_start = if rowkey_independent {
        rowkey_column_count
    } else {
        0
    };
    let nop_count = cells[nop_start..]
        .iter()
        .filter(|cell| matches!(cell, FlatDatum::Nop))
        .count();
    if cells.len() - nop_count <= MAX_SPARSE_COLUMNS && cells.len() < MAX_CLUSTER_COLUMN_COUNT {
        (true, true)
    } else {
        (false, false)
    }
}

fn encode_cluster(
    row: &mut Vec<u8>,
    cells: &[FlatDatum<'_>],
    single_cluster: bool,
    sparse: bool,
) -> Result<()> {
    let cluster_start = row.len();
    row.push(if single_cluster {
        u8::MAX
    } else {
        cells.len() as u8
    });
    let mask_position = row.len();
    row.push(0);
    let mut offsets = [0usize; ROWKEY_INDEPENDENT_MAX];
    let mut column_indices = [0u8; ROWKEY_INDEPENDENT_MAX];
    let mut special_values = [0u8; ROWKEY_INDEPENDENT_MAX];
    let mut serialized_count = 0usize;
    for (column, cell) in cells.iter().enumerate() {
        if sparse && matches!(cell, FlatDatum::Nop) {
            continue;
        }
        if serialized_count >= offsets.len() || (sparse && serialized_count >= MAX_SPARSE_COLUMNS) {
            return Err(Error::InvalidData);
        }
        offsets[serialized_count] = row.len() - cluster_start;
        if sparse {
            column_indices[serialized_count] = column as u8;
        }
        match cell {
            FlatDatum::Nop => special_values[serialized_count] = VAL_NOP,
            FlatDatum::Null => special_values[serialized_count] = VAL_NULL,
            FlatDatum::Bytes(bytes) => {
                special_values[serialized_count] = VAL_NORMAL;
                append_cell(row, bytes, &mut special_values[serialized_count]);
            }
            FlatDatum::RawBytes(bytes) => {
                special_values[serialized_count] = VAL_NORMAL;
                row.extend_from_slice(bytes);
            }
            FlatDatum::Outrow(bytes) => {
                special_values[serialized_count] = VAL_OUTROW;
                row.extend_from_slice(bytes);
            }
        }
        serialized_count += 1;
    }
    let column_index_kind = if sparse && serialized_count > 0 { 1 } else { 0 };
    if sparse {
        row.extend_from_slice(&column_indices[..serialized_count]);
    }
    let (offset_kind, offset_width) = if serialized_count == 0 {
        (0, 0)
    } else {
        integer_width(offsets[serialized_count - 1])
    };
    for offset in &offsets[..serialized_count] {
        append_uint(row, *offset as u64, offset_width);
    }
    for pair in special_values[..serialized_count].chunks(2) {
        let high = pair.get(1).copied().unwrap_or(0);
        row.push(pair[0] | (high << 4));
    }
    row[mask_position] = offset_kind
        | if sparse { 0x4 } else { 0 }
        | (column_index_kind << 3)
        | if sparse {
            (serialized_count as u8) << 4
        } else {
            0
        };
    Ok(())
}

fn append_cell(row: &mut Vec<u8>, bytes: &[u8], special: &mut u8) {
    if bytes.len() == 8 {
        let value = u64::from_le_bytes(bytes.try_into().unwrap());
        let width = integer_bytes(value);
        append_uint(row, value, width);
        if width < 8 {
            *special = VAL_ENCODING_NORMAL;
        }
    } else {
        row.extend_from_slice(bytes);
    }
}

fn integer_bytes(value: u64) -> usize {
    if value <= u8::MAX as u64 {
        1
    } else if value <= u16::MAX as u64 {
        2
    } else if value <= u32::MAX as u64 {
        4
    } else {
        8
    }
}

fn integer_width(value: usize) -> (u8, usize) {
    match integer_bytes(value as u64) {
        1 => (1, 1),
        2 => (2, 2),
        4 => (3, 4),
        _ => unreachable!(),
    }
}

fn append_uint(row: &mut Vec<u8>, value: u64, width: usize) {
    row.extend_from_slice(&value.to_le_bytes()[..width]);
}
