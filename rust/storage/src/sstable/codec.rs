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
    Block, BlockWriter, BorrowedDatum, Cell, ColumnSpec, Error, FlatBlock, FlatRow,
    Projection, ProjectionCell, Result, RowRange, RowRef, WriterConfig,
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

impl Compression {
    /// Only compressed payloads carry a codec tag.
    pub(super) fn from_tag(tag: u8) -> Result<Self> {
        match tag {
            1 => Ok(Self::Zstd),
            2 => Ok(Self::Zlib),
            _ => Err(Error::InvalidData),
        }
    }

    pub(super) fn compress(self, raw: &[u8], dst: &mut [u8]) -> Option<usize> {
        match self {
            Self::Off => None,
            Self::Zstd => zstd::compress(raw, dst).ok(),
            Self::Zlib => zlib::zlib_compress(raw, dst, 1).ok(),
        }
    }

    pub(super) fn expand_into(self, body: &[u8], output: &mut [u8]) -> Result<()> {
        let actual = match self {
            Self::Zstd => decode_frame(body, output)?,
            Self::Zlib => zlib::zlib_decompress_complete(body, output).map_err(|_| Error::InvalidData)?,
            Self::Off => return Err(Error::InvalidData),
        };
        if actual != output.len() {
            return Err(Error::InvalidData);
        }
        Ok(())
    }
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
        let size = self.compression.compress(raw, dst);
        // Pay the per-read decompression cost only for at least 1/8 savings.
        // Compare complete representations: only plain Flat omits the envelope.
        let plain = if encoded.is_some() { HEADER + raw.len() } else { flat.len() };
        let compression = if let Some(size) = size.filter(|&n| HEADER + n <= plain * 7 / 8) {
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

/// A scan borrows one physical row at a time. Keep the decoded byte budget
/// across the whole micro-block, including nested column references.
#[derive(Default)]
pub(super) struct Scratch {
    decoded: Vec<u8>,
    visiting: Vec<usize>,
}

impl Scratch {
    pub(super) fn decoded(&self) -> &[u8] {
        &self.decoded
    }

    pub(super) fn reset(&mut self) {
        self.decoded.clear();
        self.visiting.clear();
    }
}

pub(super) enum Row<'b, 'a> {
    Flat(FlatRow<'a>),
    // A key, tag and value share one cluster on narrow index rows.
    Triple([Cell<'a>; 3]),
    Encoded(&'b Block<'a>, RowRef<'a>, &'b mut Scratch),
}

impl<'a> Row<'_, 'a> {
    #[inline(always)]
    pub(super) fn project(&mut self, column: usize) -> Result<ProjectionCell<'a>> {
        match self {
            Self::Flat(row) => row.cell(column).map(ProjectionCell::Borrowed),
            Self::Triple(cells) => Ok(ProjectionCell::Borrowed(cells.get(column).copied().unwrap_or(Cell::Nop))),
            Self::Encoded(block, row, scratch) => block.project_cell_with_scratch(
                *row, column, &mut scratch.decoded, &mut scratch.visiting,
            ),
        }
    }

    #[inline(always)]
    pub(super) fn cell(&mut self, column: usize) -> Result<Cell<'_>> {
        let cell = self.project(column)?;
        cell.resolve(match self {
            Self::Flat(_) | Self::Triple(_) => &[],
            Self::Encoded(_, _, scratch) => scratch.decoded(),
        })
    }
}

pub(super) enum Reader<'a> {
    Flat(FlatBlock<'a>),
    Encoded(Block<'a>),
}

// A posting lookup can open many short-lived cursors on one thread. A
// complete frame borrows no bytes afterwards, so share one native workspace
// across those cursors. Never return a failed decoder to the cache.
fn decode_frame(body: &[u8], output: &mut [u8]) -> Result<usize> {
    use std::cell::Cell;

    thread_local! {
        static IDLE: Cell<Option<zstd::Decoder>> = const { Cell::new(None) };
    }

    let mut decoder = IDLE.try_with(Cell::take).ok().flatten().unwrap_or_default();
    let size = decoder.decode_frame(body, output).map_err(|_| Error::InvalidData)?;
    let _ = IDLE.try_with(|idle| idle.set(Some(decoder)));
    Ok(size)
}

/// Keep the encoding tag but normalize compressed children to the plain
/// envelope so the cache is independent of the calling query's selection.
fn expand<'a>(
    bytes: &'a [u8],
    scratch: &'a mut Vec<u8>,
) -> Result<&'a [u8]> {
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
            Compression::from_tag(kind)?.expand_into(body, &mut scratch[HEADER..])?;
            Ok(scratch)
        }
        _ => Err(Error::InvalidData),
    }
}

impl<'a> Reader<'a> {
    pub(super) fn open(
        bytes: &'a [u8],
        buffer: &'a mut Vec<u8>,
    ) -> Result<Self> {
        Self::open_with_bytes(bytes, buffer).map(|(reader, _)| reader)
    }

    /// The point cache retains the expanded envelope, independent of the projection.
    pub(super) fn open_with_bytes(
        bytes: &'a [u8],
        buffer: &'a mut Vec<u8>,
    ) -> Result<(Self, &'a [u8])> {
        let bytes = expand(bytes, buffer)?;
        Ok((Self::expanded(bytes)?, bytes))
    }

    fn expanded(bytes: &'a [u8]) -> Result<Self> {
        if !bytes.starts_with(MAGIC) {
            return FlatBlock::new(bytes).map(Self::Flat);
        }
        let raw = bytes.get(HEADER..).ok_or(Error::InvalidData)?;
        if bytes[4] == 0 {
            return FlatBlock::new(raw).map(Self::Flat);
        }
        let block = Block::new(raw)?.with_decode_limit(MAX_BYTES * 2);
        let width = block.column_count();
        if !(3..=128).contains(&width) || block.row_count().saturating_mul(width) > MAX_CELLS {
            return Err(Error::InvalidData);
        }
        Ok(Self::Encoded(block))
    }

    pub(super) fn row_count(&self) -> usize {
        match self {
            Self::Flat(block) => block.row_count(),
            Self::Encoded(block) => block.row_count(),
        }
    }

    pub(super) fn column_count(&self) -> usize {
        match self {
            Self::Flat(block) => block.column_count(),
            Self::Encoded(block) => block.column_count(),
        }
    }

    #[inline(always)]
    pub(super) fn row<'b>(&'b self, id: usize, scratch: &'b mut Scratch) -> Result<Row<'b, 'a>> {
        match self {
            Self::Flat(block) if block.column_count() == 3 => Ok(Row::Triple(block.cells(id)?)),
            Self::Flat(block) => Ok(Row::Flat(block.row(id)?)),
            Self::Encoded(block) => Ok(Row::Encoded(block, block.row(id)?, scratch)),
        }
    }

    pub(super) fn positions(&self, selection: Selection<'_>) -> Result<std::ops::Range<usize>> {
        let count = self.row_count();
        // Both layouts store the complete physical key in the first binary
        // column. Restrict the boundary blocks before decoding payload cells.
        let bound = |key: &[u8], lower, start| {
            let range = RowRange::new(start, count)?;
            let compare = |row: &crate::sstable::micro_block::RowkeyCells<'_>| Ok::<_, Error>(key.cmp(row.get(0)?.bytes()?));
            match self {
                Self::Flat(block) => block.find_rowkey_bound_by(1, lower, range, compare),
                Self::Encoded(block) => block.find_rowkey_bound_by(1, lower, range, compare),
            }.map(|bound| bound.row)
        };
        let (lo, hi) = match selection {
            Selection::First(key) => {
                let row = bound(key, true, 0)?;
                return Ok(row..(row + 1).min(count));
            }
            Selection::Range(bounds) => bounds,
        };
        let first = match lo {
            Bound::Included(key) => bound(key, true, 0)?,
            Bound::Excluded(key) => bound(key, false, 0)?,
            Bound::Unbounded => 0,
        };
        let end = match hi {
            Bound::Included(key) => bound(key, false, first)?,
            Bound::Excluded(key) => bound(key, true, first)?,
            Bound::Unbounded => count,
        };
        Ok(first..end)
    }

    /// Index inspection and physical block reuse require random access.
    pub(super) fn project(self, selected: Option<&[u32]>) -> Result<Micro<'a>> {
        let block = match self {
            Self::Flat(block) => return Ok(Micro::Flat(block)),
            Self::Encoded(block) => block,
        };
        let width = block.column_count();
        let columns = selected.map_or_else(|| (0..width as u32).collect(), <[u32]>::to_vec);
        let rows = (0..block.row_count() as u32).collect::<Vec<_>>();
        let data = block.project(&rows, &columns)?;
        Ok(Micro::Encoded { width, columns, data })
    }
}

impl Micro<'_> {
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
