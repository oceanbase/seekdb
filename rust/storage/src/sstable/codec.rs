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

//! A sealed child carries its own format. The read policy never depends on
//! the current writer settings. Raw Flat children need no envelope.
use compression::{zlib, zstd};
pub use crate::sstable::micro_block::RowStoreType;
use crate::sstable::micro_block::{
    Block, BlockWriter, BorrowedDatum, Cell, ColumnSpec, Error, FlatBlock, Projection, Result,
    WriterConfig,
};
use std::{borrow::Cow, ops::Bound};
use storage_row::{Layout, StorageType};

const MAGIC: &[u8; 4] = b"SBC1";
const HEADER: usize = 10;
const MAX_BYTES: usize = 64 * 1024;
const MAX_CELLS: usize = 4096;

#[derive(Clone, Copy, Debug, Default)]
#[repr(u8)]
pub enum Compression {
    Off = 0,
    #[default]
    Zstd = 1,
    Zlib = 2,
}

#[derive(Clone, Copy, Debug)]
pub struct BlockPolicy {
    pub encoding: Option<RowStoreType>,
    pub compression: Compression,
}

impl Default for BlockPolicy {
    fn default() -> Self {
        Self {
            encoding: Some(RowStoreType::Encoding),
            compression: Compression::Zstd,
        }
    }
}

fn encode(bytes: &[u8], layout: Option<&Layout>, mode: RowStoreType) -> Result<Option<Vec<u8>>> {
    let flat = FlatBlock::new(bytes)?;
    let width = flat.column_count();
    if flat.row_count() < 4 || width > 128 || flat.row_count().saturating_mul(width) > MAX_CELLS {
        return Ok(None);
    }
    let mut specs = vec![ColumnSpec::variable(22); width];
    if let Some(layout) = layout {
        for (spec, col) in specs[2..].iter_mut().zip(&layout.columns()[1..]) {
            if col.storage_type == StorageType::I64 {
                *spec = ColumnSpec::fixed(5, size_of::<i64>());
                spec.enable_bit_packing = true;
            }
        }
    }
    let mut config = WriterConfig::new(specs, 1);
    config.row_store_type = mode;
    config.block_size_limit = MAX_BYTES;
    config.block_size_upper_bound = MAX_BYTES;
    let mut writer = BlockWriter::new(config)?;
    let mut cells = Vec::with_capacity(width);
    for row in 0..flat.row_count() {
        cells.clear();
        if flat.cell(row, 1)?.bytes()? == [1] {
            return Ok(None);
        }
        for col in 0..width {
            cells.push(match flat.cell(row, col)? {
                Cell::Bytes(bytes)
                    if col >= 2
                        && layout
                            .and_then(|l| l.columns().get(col - 1))
                            .is_some_and(|c| c.storage_type == StorageType::I64) =>
                {
                    BorrowedDatum::UInt(u64::from_le_bytes(
                        bytes.try_into().map_err(|_| Error::InvalidData)?,
                    ))
                }
                Cell::Bytes(bytes) => BorrowedDatum::Bytes(bytes),
                Cell::Null => BorrowedDatum::Null,
                Cell::Nop => BorrowedDatum::Nop,
                Cell::Outrow(_) | Cell::UInt(_) => return Ok(None),
            });
        }
        if writer.append_borrowed_row(&cells)?.is_full {
            return Ok(None);
        }
    }
    match writer.finish() {
        Ok(encoded) => Ok((encoded.len() + HEADER < bytes.len()).then_some(encoded)),
        Err(Error::Unsupported | Error::OutputTooSmall) => Ok(None),
        Err(error) => Err(error),
    }
}

impl BlockPolicy {
    pub(crate) fn seal<'a>(self, flat: &'a [u8], layout: Option<&Layout>) -> Result<Cow<'a, [u8]>> {
        if !(256..=MAX_BYTES).contains(&flat.len()) {
            return Ok(Cow::Borrowed(flat));
        }
        let encoded = self
            .encoding
            .map(|mode| encode(flat, layout, mode))
            .transpose()?
            .flatten();
        if encoded.is_none() && matches!(self.compression, Compression::Off) {
            return Ok(Cow::Borrowed(flat));
        }
        let raw = encoded.as_deref().unwrap_or(flat);
        let mut out = vec![0; HEADER + raw.len()];
        let dst = &mut out[HEADER..];
        let size = match self.compression {
            Compression::Off => None,
            Compression::Zstd => zstd::compress(raw, dst).ok(),
            Compression::Zlib => zlib::zlib_compress(raw, dst, 1).ok(),
        };
        let compression =
            if let Some(size) = size.filter(|&n| n < raw.len() && n + HEADER < flat.len()) {
                out.truncate(HEADER + size);
                self.compression
            } else if encoded.is_some() {
                out[HEADER..].copy_from_slice(raw);
                Compression::Off
            } else {
                return Ok(Cow::Borrowed(flat));
            };
        out[..4].copy_from_slice(MAGIC);
        out[4] = encoded.is_some() as u8;
        out[5] = compression as u8;
        out[6..HEADER].copy_from_slice(&(raw.len() as u32).to_le_bytes());
        Ok(Cow::Owned(out))
    }
}

pub enum Micro<'a> {
    Flat(FlatBlock<'a>),
    Encoded {
        width: usize,
        columns: Vec<u32>,
        data: Projection<'a>,
    },
}

pub(super) enum Selection<'a> {
    // A verified directory has already selected the only candidate child.
    // The cursor still checks the upper bound before returning this row.
    First(&'a [u8]),
    Range((Bound<&'a [u8]>, Bound<&'a [u8]>)),
}

fn key_bound(block: &Block<'_>, key: &[u8], lower: bool, start: usize) -> Result<usize> {
    let range = crate::sstable::micro_block::RowRange::new(start, block.row_count())?;
    block.find_rowkey_bound_by::<Error>(1, lower, range, |row| Ok(key.cmp(row.get(0)?.bytes()?)))
        .map(|bound| bound.row)
}

/// Narrow the payload projection before decoding non-key columns. Keep both
/// physical endpoints for macro-index validation. The row cursor enforces
/// the exact range for both flat and encoded blocks before emitting rows.
fn projection_rows(block: &Block<'_>, bounds: (Bound<&[u8]>, Bound<&[u8]>)) -> Result<Vec<u32>> {
    let count = block.row_count();
    if count < 4 || matches!(bounds, (Bound::Unbounded, Bound::Unbounded)) {
        return Ok((0..count as u32).collect());
    }
    let first = match bounds.0 {
        Bound::Included(key) => key_bound(block, key, true, 0)?,
        Bound::Excluded(key) => key_bound(block, key, false, 0)?,
        Bound::Unbounded => 0,
    };
    let end = match bounds.1 {
        Bound::Included(key) => key_bound(block, key, false, first)?,
        Bound::Excluded(key) => key_bound(block, key, true, first)?,
        Bound::Unbounded => count,
    };
    let last = count as u32 - 1;
    Ok(std::iter::once(0).chain((first as u32).max(1)..(end as u32).min(last)).chain([last]).collect())
}

/// Keep the encoding tag but normalize compressed children to the plain
/// envelope so the cache is independent of the calling query's selection.
pub(super) fn expand<'a>(bytes: &'a [u8], scratch: &'a mut Vec<u8>) -> Result<&'a [u8]> {
    if !bytes.starts_with(MAGIC) {
        return Ok(bytes);
    }
    let body = bytes.get(HEADER..).ok_or(Error::InvalidData)?;
    let len = u32::from_le_bytes(bytes[6..HEADER].try_into().unwrap()) as usize;
    if !(1..=MAX_BYTES).contains(&len) || bytes[4] > 1 || body.len() > len {
        return Err(Error::InvalidData);
    }
    match bytes[5] {
        0 if len == body.len() => Ok(bytes),
        kind @ (1 | 2) => {
            scratch.resize(HEADER + len, 0);
            scratch[..HEADER].copy_from_slice(&bytes[..HEADER]);
            scratch[5] = 0;
            let output = &mut scratch[HEADER..];
            let actual = if kind == 1 {
                zstd::decompress(body, output).map_err(|_| Error::InvalidData)?
            } else {
                zlib::zlib_decompress_complete(body, output).map_err(|_| Error::InvalidData)?
            };
            if actual != len {
                return Err(Error::InvalidData);
            }
            Ok(scratch)
        }
        _ => Err(Error::InvalidData),
    }
}

impl<'a> Micro<'a> {
    pub(super) fn open(
        bytes: &'a [u8],
        scratch: &'a mut Vec<u8>,
        selected: Option<&[u32]>,
        selection: Selection<'_>,
    ) -> Result<Self> {
        let bytes = expand(bytes, scratch)?;
        if !bytes.starts_with(MAGIC) {
            return FlatBlock::new(bytes).map(Self::Flat);
        }
        let raw = &bytes[HEADER..];
        if bytes[4] == 0 {
            return FlatBlock::new(raw).map(Self::Flat);
        }
        let block = Block::new(raw)?.with_decode_limit(MAX_BYTES * 2);
        let width = block.column_count();
        if width < 3 || width > 128 || block.row_count().saturating_mul(width) > MAX_CELLS {
            return Err(Error::InvalidData);
        }
        let columns =
            selected.map_or_else(|| (0..width as u32).collect::<Vec<_>>(), |ids| ids.to_vec());
        let data = match selection {
            Selection::First(key) => {
                let row = key_bound(&block, key, true, 0)?;
                if row == block.row_count() {
                    block.project(&[], &columns)?
                } else {
                    block.project(&[row as u32], &columns)?
                }
            }
            Selection::Range(bounds) => block.project(&projection_rows(&block, bounds)?, &columns)?,
        };
        Ok(Self::Encoded {
            width,
            columns,
            data,
        })
    }
    pub fn row_count(&self) -> usize {
        match self {
            Self::Flat(b) => b.row_count(),
            Self::Encoded { data, .. } => data.row_count(),
        }
    }
    pub fn column_count(&self) -> usize {
        match self {
            Self::Flat(b) => b.column_count(),
            Self::Encoded { width, .. } => *width,
        }
    }
    pub fn cell(&self, row: usize, column: usize) -> Result<Cell<'_>> {
        match self {
            Self::Flat(b) => b.cell(row, column),
            Self::Encoded { data, columns, .. } => data.get(
                row,
                if columns.get(column) == Some(&(column as u32)) {
                    column
                } else {
                    columns.binary_search(&(column as u32)).map_err(|_| Error::InvalidArgument)?
                },
            ),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::ops::Bound::{Excluded, Included, Unbounded};

    #[test]
    fn encoded_projection_keeps_endpoints_and_only_matching_interior_rows() {
        let mut config = WriterConfig::new(vec![ColumnSpec::variable(22); 3], 1);
        config.row_store_type = RowStoreType::Encoding;
        let mut writer = BlockWriter::new(config).unwrap();
        for id in 0u8..64 {
            let key = [id / 2];
            let payload = [id];
            let row = [BorrowedDatum::Bytes(&key), BorrowedDatum::Bytes(&[0]), BorrowedDatum::Bytes(&payload)];
            assert!(!writer.append_borrowed_row(&row).unwrap().is_full);
        }
        let raw = writer.finish().unwrap();
        let mut bytes = MAGIC.to_vec();
        bytes.extend([1, Compression::Off as u8]);
        bytes.extend((raw.len() as u32).to_le_bytes());
        bytes.extend(raw);
        for (key, expected) in [(0, Some(0)), (7, Some(14)), (31, Some(62)), (32, None)] {
            let mut scratch = Vec::new();
            let first = Micro::open(&bytes, &mut scratch, Some(&[0, 2]), Selection::First(&[key])).unwrap();
            assert_eq!(first.row_count(), usize::from(expected.is_some()));
            if let Some(payload) = expected {
                assert_eq!(first.cell(0, 2).unwrap().bytes().unwrap(), [payload]);
            }
        }
        let read = |lo: Bound<&[u8]>, hi: Bound<&[u8]>| {
            let mut scratch = Vec::new();
            let micro = Micro::open(&bytes, &mut scratch, Some(&[0, 2]), Selection::Range((lo, hi))).unwrap();
            (0..micro.row_count()).map(|i| micro.cell(i, 2).unwrap().bytes().unwrap()[0]).collect::<Vec<_>>()
        };
        assert_eq!(read(Included(&[7]), Included(&[7])), [0, 14, 15, 63]);
        assert_eq!(read(Excluded(&[7]), Excluded(&[9])), [0, 16, 17, 63]);
        assert_eq!(read(Unbounded, Excluded(&[1])), [0, 1, 63]);
        assert_eq!(read(Included(&[31]), Unbounded), [0, 62, 63]);
        assert_eq!(read(Included(&[32]), Unbounded), [0, 63]);
        assert_eq!(read(Unbounded, Unbounded), (0..64).collect::<Vec<_>>());
    }
}
