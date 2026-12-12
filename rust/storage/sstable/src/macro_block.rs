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

use micro_block::{
    Cell, Error, FlatAppendOptions, FlatBlock, FlatDatum, FlatFinishOptions, FlatRowInfo,
    FlatWriter, FlatWriterConfig, Result, RowRange,
};

const MAGIC: &[u8; 8] = b"STMACRO1";
const FOOTER_SIZE: usize = 16;
const INDEX_COLUMNS: usize = 3;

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
        let mut key = first;
        for row in 1..block.row_count() {
            let following = key_cell(&block, row)?;
            if following < key {
                return Err(Error::InvalidArgument);
            }
            key = following;
        }
        self.append_encoded(key, bytes)
    }

    pub(crate) fn append_encoded(&mut self, key: &[u8], bytes: &[u8]) -> Result<bool> {
        let available = self.limit - FOOTER_SIZE - self.data.len();
        let Some(index_limit) = available
            .checked_sub(bytes.len())
            .filter(|&limit| limit > 0)
        else {
            return Ok(false);
        };
        let offset = (self.data.len() as u64).to_le_bytes();
        let length = (bytes.len() as u64).to_le_bytes();
        self.data
            .try_reserve(bytes.len())
            .map_err(|_| Error::SizeOverflow)?;
        self.last_key
            .try_reserve(key.len().saturating_sub(self.last_key.len()))
            .map_err(|_| Error::SizeOverflow)?;
        let accepted = append_index(
            &mut self.index,
            &[
                FlatDatum::RawBytes(key),
                FlatDatum::Bytes(&offset),
                FlatDatum::Bytes(&length),
            ],
            index_limit,
        )?;
        if !accepted {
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

impl<'a> Block<'a> {
    pub fn open(bytes: &'a [u8]) -> Result<Self> {
        let footer_at = bytes
            .len()
            .checked_sub(FOOTER_SIZE)
            .ok_or(Error::InvalidData)?;
        let (offset, magic) = bytes[footer_at..].split_at(8);
        if magic != MAGIC {
            return Err(Error::InvalidData);
        }
        let offset = to_offset(u64::from_le_bytes(offset.try_into().unwrap()))?;
        let index = FlatBlock::new(bytes.get(offset..footer_at).ok_or(Error::InvalidData)?)?;
        if index.row_count() == 0 || index.column_count() != INDEX_COLUMNS {
            return Err(Error::InvalidData);
        }
        let mut prior_key: &[u8] = &[];
        let mut end = 0;
        for row in 0..index.row_count() {
            let key = key_cell(&index, row)?;
            let (start, next) = range(&index, row)?;
            if key < prior_key || start != end || next > offset {
                return Err(Error::InvalidData);
            }
            prior_key = key;
            end = next;
        }
        if end != offset {
            return Err(Error::InvalidData);
        }
        Ok(Self {
            data: &bytes[..offset],
            index,
        })
    }

    pub(crate) fn child_end(&self, index: usize) -> Result<&[u8]> {
        key_cell(&self.index, index)
    }

    pub(crate) fn child_range(&self, index: usize) -> Result<(usize, usize)> {
        range(&self.index, index)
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

    pub fn microblock<'b>(&'b self, position: usize, scratch: &'b mut Vec<u8>) -> Result<crate::Micro<'b>> {
        self.projected(position, scratch, None)
    }

    pub fn projected<'b>(&'b self, position: usize, scratch: &'b mut Vec<u8>, columns: Option<&[u32]>) -> Result<crate::Micro<'b>> {
        let (start, end) = range(&self.index, position)?;
        let block = crate::Micro::open(self.data.get(start..end).ok_or(Error::InvalidData)?, scratch, columns)?;
        let last = block.row_count().checked_sub(1).ok_or(Error::InvalidData)?;
        let first = block.cell(0, 0)?.bytes()?;
        let end = key_cell(&self.index, position)?;
        if first.is_empty() || block.cell(last, 0)?.bytes()? != end
            || first > end
            || (position > 0 && first < key_cell(&self.index, position - 1)?)
        {
            return Err(Error::InvalidData);
        }
        Ok(block)
    }
}

fn key_cell<'a>(block: &FlatBlock<'a>, row: usize) -> Result<&'a [u8]> {
    match block.cell(row, 0)? {
        Cell::Bytes(key) if !key.is_empty() => Ok(key),
        _ => Err(Error::InvalidData),
    }
}

fn range(index: &FlatBlock<'_>, row: usize) -> Result<(usize, usize)> {
    let start = to_offset(index.cell(row, 1)?.as_u64()?)?;
    let length = to_offset(index.cell(row, 2)?.as_u64()?)?;
    let end = start
        .checked_add(length)
        .filter(|&end| end > start)
        .ok_or(Error::InvalidData)?;
    Ok((start, end))
}

fn to_offset(value: u64) -> Result<usize> {
    usize::try_from(value).map_err(|_| Error::InvalidData)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn microblock(keys: &[&[u8]]) -> Vec<u8> {
        let mut writer = FlatWriter::new(FlatWriterConfig {
            column_count: 2,
            rowkey_column_count: 1,
            micro_block_size_limit: 1024,
            block_size_upper_bound: 1024,
            need_column_checksums: false,
            build_hash_index: false,
        })
        .unwrap();
        for key in keys {
            assert!(
                !writer
                    .append_row(
                        &[FlatDatum::RawBytes(key), FlatDatum::RawBytes(b"value")],
                        FlatRowInfo {
                            row_flag: 3,
                            multi_version_flag: 0,
                            column_count: 2,
                            rowkey_column_count: 1,
                            trans_id: 0,
                        },
                        FlatAppendOptions {
                            block_size_upper_bound: 1024,
                            skip_hash_index: true,
                            ends_rowkey: true,
                        },
                        || unreachable!(),
                    )
                    .unwrap()
                    .is_full
            );
        }
        writer
            .finish(
                FlatFinishOptions {
                    single_version_rows: true,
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
            .unwrap()
    }

    #[test]
    fn seeks_to_the_first_microblock_covering_a_binary_key() {
        let one = microblock(&[b"a", b"d"]);
        let two = microblock(&[b"d", b"d\0"]);
        let three = microblock(&[b"d\0z", b"z"]);
        let mut writer = Writer::new(1024).unwrap();
        assert!(writer.append(&one).unwrap());
        assert!(writer.append(&two).unwrap());
        assert!(writer.append(&three).unwrap());
        let bytes = writer.finish().unwrap().unwrap();
        let block = Block::open(&bytes).unwrap();
        assert_eq!(block.microblock_count(), 3);
        assert_eq!(block.lower_bound(b"d").unwrap(), Some(0));
        assert_eq!(block.lower_bound(b"d\0").unwrap(), Some(1));
        assert_eq!(block.lower_bound(b"d\x01").unwrap(), Some(2));
        assert_eq!(block.lower_bound(b"zz").unwrap(), None);
        let mut scratch = Vec::new();
        let child = block.microblock(1, &mut scratch).unwrap();
        assert_eq!(child.cell(1, 0).unwrap(), Cell::Bytes(b"d\0"));
        assert_eq!(child.cell(1, 1).unwrap(), Cell::Bytes(b"value"));
    }

    #[test]
    fn a_full_macroblock_preserves_accepted_children() {
        let one = microblock(&[b"a", b"d"]);
        let two = microblock(&[b"e", b"f"]);
        let mut writer = Writer::new(1024).unwrap();
        assert!(writer.append(&one).unwrap());
        let limit = writer.finish().unwrap().unwrap().len();
        let mut writer = Writer::new(limit).unwrap();
        assert!(writer.append(&one).unwrap());
        assert!(!writer.append(&two).unwrap());
        let bytes = writer.finish().unwrap().unwrap();
        assert_eq!(bytes.len(), limit);
        let block = Block::open(&bytes).unwrap();
        assert_eq!(block.microblock_count(), 1);
        assert_eq!(block.lower_bound(b"e").unwrap(), None);

        let mut writer = Writer::new(limit).unwrap();
        assert!(writer.append(&two).unwrap());
        let bytes = writer.finish().unwrap().unwrap();
        assert_eq!(
            Block::open(&bytes).unwrap().lower_bound(b"e").unwrap(),
            Some(0)
        );
    }

    #[test]
    fn rejects_overlapping_keys_and_damaged_children() {
        let one = microblock(&[b"a", b"d"]);
        let two = microblock(&[b"c", b"f"]);
        let unsorted = microblock(&[b"e", b"g", b"f", b"h"]);
        let mut writer = Writer::new(1024).unwrap();
        assert!(writer.append(&one).unwrap());
        assert!(matches!(writer.append(&two), Err(Error::InvalidArgument)));
        assert!(matches!(
            writer.append(&unsorted),
            Err(Error::InvalidArgument)
        ));
        let mut bytes = writer.finish().unwrap().unwrap();
        bytes[one.len() - 1] ^= 1;
        let block = Block::open(&bytes).unwrap();
        assert!(matches!(block.microblock(0, &mut Vec::new()), Err(Error::ChecksumMismatch)));
    }
}
