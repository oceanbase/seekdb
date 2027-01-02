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

//! Pack sealed microblocks and their end-key index into one macroblock.

use crate::sstable::micro_block::{
    Cell, Error, FlatAppendOptions, FlatBlock, FlatDatum, FlatFinishOptions, FlatRowInfo,
    FlatWriter, FlatWriterConfig, Result, RowRange,
};

use crate::io::VerifiedSpan;

const MAGIC: &[u8; 8] = b"STMACRO3";
const FOOTER_SIZE: usize = 16;
const INDEX_COLUMNS: usize = 5;

pub struct Writer {
    limit: usize,
    data: Vec<u8>,
    index: FlatWriter,
    last_key: Vec<u8>,
}

impl Writer {
    pub fn new(limit: usize) -> Result<Self> {
        let index_limit = limit
            .checked_sub(FOOTER_SIZE)
            .filter(|&limit| limit > 0)
            .ok_or(Error::InvalidArgument)?;
        Ok(Self {
            limit,
            data: Vec::new(),
            index: index_writer(INDEX_COLUMNS, index_limit)?,
            last_key: Vec::new(),
        })
    }

    /// A full macroblock leaves the incoming microblock untouched for a new writer.
    pub fn append(&mut self, bytes: &[u8]) -> Result<bool> {
        self.append_stored(bytes, bytes)
    }

    pub(crate) fn append_stored(&mut self, flat: &[u8], bytes: &[u8]) -> Result<bool> {
        let block = FlatBlock::new(flat)?;
        let first = key_cell(&block, 0)?;
        if self.index.row_count() > 0 && first < self.last_key.as_slice() {
            return Err(Error::InvalidArgument);
        }
        let mut filter = super::bloom::Builder::new(block.row_count());
        filter.add(first);
        let mut key = first;
        for row in 1..block.row_count() {
            let following = key_cell(&block, row)?;
            if following < key {
                return Err(Error::InvalidArgument);
            }
            key = following;
            filter.add(key);
        }
        self.append_encoded(key, bytes, filter.bytes())
    }

    pub(crate) fn append_encoded(&mut self, key: &[u8], bytes: &[u8], filter: &[u8]) -> Result<bool> {
        let available = self.limit - FOOTER_SIZE - self.data.len();
        let Some(index_limit) = available
            .checked_sub(bytes.len())
            .filter(|&limit| limit > 0)
        else {
            return Ok(false);
        };
        let offset = u32::try_from(self.data.len()).map_err(|_| Error::SizeOverflow)?;
        let length = u32::try_from(bytes.len()).map_err(|_| Error::SizeOverflow)?;
        let checksum = VerifiedSpan::checksum(bytes);
        self.data
            .try_reserve(bytes.len())
            .map_err(|_| Error::SizeOverflow)?;
        self.last_key
            .try_reserve(key.len().saturating_sub(self.last_key.len()))
            .map_err(|_| Error::SizeOverflow)?;
        let mut append = |filter: &[u8]| append_index(
            &mut self.index,
            &[
                FlatDatum::RawBytes(key),
                FlatDatum::Bytes(&offset.to_le_bytes()),
                FlatDatum::Bytes(&length.to_le_bytes()),
                FlatDatum::Bytes(&checksum.to_le_bytes()),
                FlatDatum::RawBytes(filter),
            ],
            index_limit,
        );
        if !append(filter)? && (filter.is_empty() || !append(&[])?) {
            return Ok(false);
        }
        self.last_key.clear();
        self.last_key.extend_from_slice(key);
        self.data.extend_from_slice(bytes);
        Ok(true)
    }

    pub fn finish(mut self) -> Result<Option<Vec<u8>>> {
        if self.index.row_count() == 0 {
            return Ok(None);
        }
        let index = finish_index(&mut self.index)?;
        let offset = (self.data.len() as u64).to_le_bytes();
        self.data
            .try_reserve_exact(index.len() + FOOTER_SIZE)
            .map_err(|_| Error::SizeOverflow)?;
        self.data.extend_from_slice(&index);
        self.data.extend_from_slice(&offset);
        self.data.extend_from_slice(MAGIC);
        Ok(Some(self.data))
    }

    pub(crate) fn end_key(&self) -> &[u8] {
        &self.last_key
    }
}

pub(crate) fn index_writer(columns: usize, limit: usize) -> Result<FlatWriter> {
    FlatWriter::new(FlatWriterConfig {
        column_count: columns,
        rowkey_column_count: 1,
        micro_block_size_limit: limit,
        block_size_upper_bound: limit,
        need_column_checksums: false,
        build_hash_index: false,
    })
}

pub(crate) fn append_index(
    index: &mut FlatWriter,
    cells: &[FlatDatum<'_>],
    limit: usize,
) -> Result<bool> {
    let outcome = index.append_row(
        cells,
        FlatRowInfo {
            row_flag: 0,
            multi_version_flag: 0,
            rowkey_column_count: 1,
            column_count: cells.len(),
            trans_id: 0,
        },
        FlatAppendOptions {
            block_size_upper_bound: limit,
            skip_hash_index: true,
            ends_rowkey: true,
        },
        || unreachable!("block index has no hash index"),
    )?;
    Ok(!outcome.is_full)
}

pub(crate) fn finish_index(index: &mut FlatWriter) -> Result<Vec<u8>> {
    index.finish(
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
}

pub struct Block<'a> {
    data: &'a [u8],
    index: FlatBlock<'a>,
}

fn index_start(bytes: &[u8]) -> Result<usize> {
    let footer = bytes.len().checked_sub(FOOTER_SIZE).ok_or(Error::InvalidData)?;
    let (offset, magic) = bytes[footer..].split_at(8);
    if magic != MAGIC {
        return Err(Error::InvalidData);
    }
    to_offset(u64::from_le_bytes(offset.try_into().unwrap()))
}

pub(crate) fn suffix_len(bytes: &[u8]) -> Result<u32> {
    let len = bytes
        .len()
        .checked_sub(index_start(bytes)?)
        .ok_or(Error::InvalidData)?;
    u32::try_from(len).map_err(|_| Error::SizeOverflow)
}

/// Validate the same fences and contiguous extents for both read paths.
pub(crate) fn directory<'a>(
    suffix: &'a [u8],
    total: usize,
    mut visit: impl FnMut(&'a [u8], VerifiedSpan, &'a [u8]),
) -> Result<FlatBlock<'a>> {
    let offset = index_start(suffix)?;
    if offset.checked_add(suffix.len()) != Some(total) {
        return Err(Error::InvalidData);
    }
    let index = FlatBlock::new(&suffix[..suffix.len() - FOOTER_SIZE])?;
    if index.row_count() == 0 || index.column_count() != INDEX_COLUMNS {
        return Err(Error::InvalidData);
    }
    let mut prior_key: &[u8] = &[];
    let mut end = 0;
    for row in 0..index.row_count() {
        let [key, start, length, checksum, filter] = index.cells(row)?;
        let key = checked_key(key)?;
        let extent = span(start, length, checksum)?;
        let next = extent
            .offset
            .checked_add(extent.length)
            .ok_or(Error::InvalidData)?;
        if key < prior_key || extent.offset != end || next as usize > offset {
            return Err(Error::InvalidData);
        }
        prior_key = key;
        end = next;
        visit(key, extent, filter.bytes()?);
    }
    if end as usize != offset {
        return Err(Error::InvalidData);
    }
    Ok(index)
}

/// Keep the validated directory beside the exact immutable bytes it describes.
/// Reborrow it for each child without reopening the directory or pinning a leaf.
pub(super) struct OwnedBlock {
    bytes: Vec<u8>,
    offset: usize,
    layout: super::micro_block::FlatLayout,
}

impl OwnedBlock {
    pub(super) fn new(data: super::Macroblock) -> Result<Self> {
        let block = Block::open(&data.0)?;
        let offset = block.data.len();
        let layout = block.index.layout();
        Ok(Self { bytes: data.0, offset, layout })
    }

    pub(super) fn bytes(&self) -> &[u8] { &self.bytes }

    pub(super) fn view(&self) -> Block<'_> {
        let (data, suffix) = self.bytes.split_at(self.offset);
        let index = FlatBlock::from_pinned_layout(&suffix[..suffix.len() - FOOTER_SIZE], self.layout);
        Block { data, index }
    }
}

impl<'a> Block<'a> {
    pub fn open(bytes: &'a [u8]) -> Result<Self> {
        let offset = index_start(bytes)?;
        let (data, suffix) = bytes.split_at_checked(offset).ok_or(Error::InvalidData)?;
        let index = directory(suffix, bytes.len(), |_, _, _| {})?;
        Ok(Self { data, index })
    }

    pub(crate) fn child_end(&self, index: usize) -> Result<&[u8]> {
        key_cell(&self.index, index)
    }

    pub(crate) fn child_filter(&self, index: usize) -> Result<&[u8]> {
        self.index.cell(index, 4)?.bytes()
    }

    pub(crate) fn child_range(&self, index: usize) -> Result<(usize, usize)> {
        let row = self.index.row(index)?;
        let extent = span(row.cell(1)?, row.cell(2)?, row.cell(3)?)?;
        Ok((extent.offset as usize, (extent.offset + extent.length) as usize))
    }

    pub fn microblock_count(&self) -> usize {
        self.index.row_count()
    }

    pub(crate) fn end_key(&self) -> Result<&'a [u8]> {
        key_cell(&self.index, self.microblock_count() - 1)
    }

    /// The first microblock whose end key can cover the search key.
    pub fn lower_bound(&self, key: &[u8]) -> Result<Option<usize>> {
        let count = self.microblock_count();
        let position = self
            .index
            .find_rowkey_bound_by::<Error>(1, true, RowRange::new(0, count)?, |row| {
                Ok(key.cmp(row.get(0)?.bytes()?))
            })?
            .row;
        Ok((position < count).then_some(position))
    }

    pub fn microblock<'b>(&'b self, position: usize, scratch: &'b mut Vec<u8>) -> Result<crate::sstable::Micro<'b>> {
        self.projected(position, scratch, None)
    }

    pub fn projected<'b>(&'b self, position: usize, scratch: &'b mut Vec<u8>, columns: Option<&[u32]>) -> Result<crate::sstable::Micro<'b>> {
        self.reader(position, scratch, &mut super::codec::Scratch::default())?.project(columns)
    }

    pub(super) fn reader<'b>(
        &'b self,
        position: usize,
        buffer: &'b mut Vec<u8>,
        scratch: &mut super::codec::Scratch,
    ) -> Result<super::codec::Reader<'b>> {
        self.reader_with_bytes(position, buffer, scratch).map(|(reader, _)| reader)
    }

    pub(super) fn reader_with_bytes<'b>(
        &'b self,
        position: usize,
        buffer: &'b mut Vec<u8>,
        scratch: &mut super::codec::Scratch,
    ) -> Result<(super::codec::Reader<'b>, &'b [u8])> {
        let (start, end) = self.child_range(position)?;
        let (block, bytes) = super::codec::Reader::open_with_bytes(
            self.data.get(start..end).ok_or(Error::InvalidData)?, buffer,
        )?;
        // Fence validation is independent of the caller's row and column selection.
        let last = block.row_count().checked_sub(1).ok_or(Error::InvalidData)?;
        let end = key_cell(&self.index, position)?;
        scratch.reset();
        let mut row = block.row(0, scratch)?;
        let first = row.cell(0)?.bytes()?;
        if first.is_empty() || first > end
            || (position > 0 && first < key_cell(&self.index, position - 1)?)
            || block.row(last, scratch)?.cell(0)?.bytes()? != end
        {
            return Err(Error::InvalidData);
        }
        Ok((block, bytes))
    }
}

fn key_cell<'a>(block: &FlatBlock<'a>, row: usize) -> Result<&'a [u8]> {
    checked_key(block.cell(row, 0)?)
}

fn checked_key(cell: Cell<'_>) -> Result<&[u8]> {
    match cell {
        Cell::Bytes(key) if !key.is_empty() => Ok(key),
        _ => Err(Error::InvalidData),
    }
}

fn span(offset: Cell<'_>, length: Cell<'_>, checksum: Cell<'_>) -> Result<VerifiedSpan> {
    let field = |cell: Cell<'_>| u32::try_from(cell.as_u64()?).map_err(|_| Error::InvalidData);
    let length = field(length)?;
    if length == 0 {
        return Err(Error::InvalidData);
    }
    Ok(VerifiedSpan {
        offset: field(offset)?,
        length,
        checksum: field(checksum)?,
    })
}

fn to_offset(value: u64) -> Result<usize> {
    usize::try_from(value).map_err(|_| Error::InvalidData)
}
