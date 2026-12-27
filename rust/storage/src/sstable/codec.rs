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
    Block, BlockWriter, BorrowedDatum, Cell, ColumnSpec, Error, ExpandedSource, FlatBlock, FlatRow,
    Projection, Result, RowRef, WriterConfig,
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
    decoder: zstd::Decoder,
    decoded: Vec<u8>,
    visiting: Vec<usize>,
}

impl Scratch {
    pub(super) fn reset(&mut self) {
        self.decoded.clear();
        self.visiting.clear();
    }
}

pub(super) enum Row<'b, 'a> {
    Flat(FlatRow<'a>),
    Encoded(&'b Block<'a>, RowRef<'a>, &'b mut Scratch),
}

impl Row<'_, '_> {
    #[inline(always)]
    pub(super) fn cell(&mut self, column: usize) -> Result<Cell<'_>> {
        match self {
            Self::Flat(row) => row.cell(column),
            Self::Encoded(block, row, scratch) => {
                let cell = block.project_cell_with_scratch(
                    *row, column, &mut scratch.decoded, &mut scratch.visiting,
                )?;
                cell.resolve(&scratch.decoded)
            }
        }
    }
}

pub(super) enum Reader<'a> {
    Flat(FlatBlock<'a>),
    Encoded(Block<'a>),
}

/// Keep the encoding tag but normalize compressed children to the plain
/// envelope so the cache is independent of the calling query's selection.
fn expand<'a>(
    bytes: &'a [u8],
    scratch: &'a mut Vec<u8>,
    decoder: &mut zstd::Decoder,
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
            let output = &mut scratch[HEADER..];
            let actual = if kind == 1 {
                decoder.decode_frame(body, output).map_err(|_| Error::InvalidData)?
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

/// Expanded bytes and their integrity evidence must stay together until open.
pub(super) struct Expanded<'a> {
    bytes: &'a [u8],
    source: ExpandedSource<'a>,
}

impl<'a> Expanded<'a> {
    pub(super) fn from_span(
        span: crate::io::CheckedSpan<'a>,
        buffer: &'a mut Vec<u8>,
        scratch: &mut Scratch,
    ) -> Result<Self> {
        let (stored, checksum) = span.parts();
        let bytes = expand(stored, buffer, &mut scratch.decoder)?;
        // Only unchanged input has the verified span's checksum.
        let source = if std::ptr::eq(stored, bytes) {
            ExpandedSource::Span { stored, checksum }
        } else {
            ExpandedSource::Unchecked
        };
        Ok(Self { bytes, source })
    }

    pub(super) fn cached(pin: &'a crate::io::span_cache::CachePin) -> Self {
        Self { bytes: pin.bytes(), source: ExpandedSource::Cached }
    }

    pub(super) fn bytes(&self) -> &'a [u8] {
        self.bytes
    }

    pub(super) fn open(&self) -> Result<Reader<'a>> {
        Reader::expanded(self.bytes, self.source)
    }
}

impl<'a> Reader<'a> {
    pub(super) fn open(
        bytes: &'a [u8],
        buffer: &'a mut Vec<u8>,
        scratch: &mut Scratch,
    ) -> Result<Self> {
        let bytes = expand(bytes, buffer, &mut scratch.decoder)?;
        Self::expanded(bytes, ExpandedSource::Unchecked)
    }

    fn expanded(bytes: &'a [u8], source: ExpandedSource<'_>) -> Result<Self> {
        if !bytes.starts_with(MAGIC) {
            return FlatBlock::open_expanded(bytes, source).map(Self::Flat);
        }
        let raw = bytes.get(HEADER..).ok_or(Error::InvalidData)?;
        if bytes[4] == 0 {
            return FlatBlock::open_expanded(raw, source).map(Self::Flat);
        }
        let block = Block::open_expanded(raw, source)?.with_decode_limit(MAX_BYTES * 2);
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
            Self::Flat(block) => Ok(Row::Flat(block.row(id)?)),
            Self::Encoded(block) => Ok(Row::Encoded(block, block.row(id)?, scratch)),
        }
    }

    pub(super) fn positions(&self, selection: Selection<'_>) -> Result<std::ops::Range<usize>> {
        let Self::Encoded(block) = self else {
            // The cursor applies both exact bounds to flat rows.
            return Ok(0..self.row_count());
        };
        let count = block.row_count();
        let (lo, hi) = match selection {
            Selection::First(key) => {
                let row = block.binary_key_bound(key, true, 0)?;
                return Ok(row..(row + 1).min(count));
            }
            Selection::Range(bounds) => bounds,
        };
        let first = match lo {
            Bound::Included(key) => block.binary_key_bound(key, true, 0)?,
            Bound::Excluded(key) => block.binary_key_bound(key, false, 0)?,
            Bound::Unbounded => 0,
        };
        let end = match hi {
            Bound::Included(key) => block.binary_key_bound(key, false, first)?,
            Bound::Excluded(key) => block.binary_key_bound(key, true, first)?,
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

#[cfg(test)]
mod tests {
    use super::*;
    use std::ops::Bound::{Excluded, Included, Unbounded};

    fn checked(data: &[u8]) -> crate::io::CheckedSpan<'_> {
        crate::io::CheckedSpan::verify(data, crate::io::VerifiedSpan::checksum(data)).unwrap()
    }

    #[test]
    fn valid_outer_checksum_does_not_hide_inner_corruption() {
        use crate::sstable::macro_block::{append_index, finish_index, index_writer};
        use crate::sstable::micro_block::FlatDatum::RawBytes;

        let mut writer = index_writer(3, MAX_BYTES).unwrap();
        for key in 0u64..32 {
            let key = key.to_be_bytes();
            let cells = [RawBytes(&key), RawBytes(&[0]), RawBytes(&[7; 256])];
            assert!(append_index(&mut writer, &cells, MAX_BYTES).unwrap());
        }
        let flat = finish_index(&mut writer).unwrap();
        for encoding in [None, Some(RowStoreType::Encoding)] {
            let policy = BlockPolicy { encoding, compression: Compression::Off };
            let plain = policy.seal(&flat, None).unwrap();
            let start = if plain.starts_with(MAGIC) { HEADER } else { 0 };
            assert_eq!(start != 0, encoding.is_some());
            for offset in [start + 8, plain.len() - 1] {
                let mut bad = plain.to_vec();
                bad[offset] ^= 1;
                let mut scratch = Scratch::default();
                let mut buffer = Vec::new();
                assert!(matches!(
                    Reader::open(&bad, &mut buffer, &mut scratch),
                    Err(Error::ChecksumMismatch)
                ));
                let expanded = Expanded::from_span(checked(&bad), &mut buffer, &mut scratch).unwrap();
                assert!(matches!(expanded.open(), Err(Error::ChecksumMismatch)));
            }
        }
    }

    #[test]
    fn compression_must_save_space_over_the_best_uncompressed_block() {
        use crate::sstable::macro_block::{append_index, finish_index, index_writer};
        use crate::sstable::micro_block::FlatDatum::RawBytes;

        // Keep the keys and tag compressible by the column encoder. Vary
        // only the redundancy within each otherwise unrelated value.
        let mut seed = 7u32;
        for repeated in [16, 384] {
            let mut writer = index_writer(3, MAX_BYTES).unwrap();
            let mut values = Vec::new();
            for key in 0u64..16 {
                let mut value = [0; 512];
                for byte in &mut value {
                    seed ^= seed << 13;
                    seed ^= seed >> 17;
                    seed ^= seed << 5;
                    *byte = seed as u8;
                }
                value[64..64 + repeated].fill(key as u8);
                let key = key.to_be_bytes();
                let cells = [RawBytes(&key), RawBytes(&[0]), RawBytes(&value)];
                assert!(append_index(&mut writer, &cells, MAX_BYTES).unwrap());
                values.push(value);
            }
            let flat = finish_index(&mut writer).unwrap();
            for encoding in [None, Some(RowStoreType::Encoding)] {
                let plain = BlockPolicy { encoding, compression: Compression::Off }
                    .seal(&flat, None).unwrap();
                assert_eq!(plain.starts_with(MAGIC), encoding.is_some());
                for compression in [Compression::Zstd, Compression::Zlib] {
                    let stored = BlockPolicy { encoding, compression }.seal(&flat, None).unwrap();
                    if repeated == 16 {
                        assert!(stored == plain);
                    } else {
                        assert!(stored.len() < plain.len() / 2, "{encoding:?} {compression:?}");
                    }
                    let mut buffer = Vec::new();
                    let mut scratch = Scratch::default();
                    let expanded = Expanded::from_span(checked(&stored), &mut buffer, &mut scratch).unwrap();
                    let mut other = Vec::new();
                    for block in [
                        Reader::open(&stored, &mut other, &mut scratch).unwrap(),
                        expanded.open().unwrap(),
                    ] {
                        for (i, expected) in values.iter().enumerate() {
                            let mut row = block.row(i, &mut scratch).unwrap();
                            assert_eq!(row.cell(2).unwrap().bytes().unwrap(), expected);
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn encoded_scans_decode_only_candidates_and_random_access_keeps_endpoints() {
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
        let mut buffer = Vec::new();
        let reader = Reader::open(&bytes, &mut buffer, &mut Scratch::default()).unwrap();
        let read = |selection: Selection<'_>| {
            let mut scratch = Scratch::default();
            reader.positions(selection).unwrap().map(|id| {
                let mut row = reader.row(id, &mut scratch).unwrap();
                let key = row.cell(0).unwrap().bytes().unwrap()[0];
                let payload = row.cell(2).unwrap().bytes().unwrap()[0];
                assert_eq!(key, payload / 2);
                payload
            }).collect::<Vec<_>>()
        };
        for (key, expected) in [(0, Some(0)), (7, Some(14)), (31, Some(62)), (32, None)] {
            assert_eq!(read(Selection::First(&[key])), expected.into_iter().collect::<Vec<_>>());
        }
        let range = |lo, hi| read(Selection::Range((lo, hi)));
        assert_eq!(range(Included(&[7]), Included(&[7])), [14, 15]);
        assert_eq!(range(Excluded(&[7]), Excluded(&[9])), [16, 17]);
        assert_eq!(range(Unbounded, Excluded(&[1])), [0, 1]);
        assert_eq!(range(Included(&[31]), Unbounded), [62, 63]);
        assert!(range(Included(&[32]), Unbounded).is_empty());
        assert_eq!(range(Unbounded, Unbounded), (0..64).collect::<Vec<_>>());
        let projected = reader.project(Some(&[0, 2])).unwrap();
        assert_eq!(projected.cell(0, 2).unwrap().bytes().unwrap(), [0]);
        assert_eq!(projected.cell(63, 2).unwrap().bytes().unwrap(), [63]);
    }
}
