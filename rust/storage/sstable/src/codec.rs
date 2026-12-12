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
pub use micro_block::RowStoreType;
use micro_block::{
    Block, BlockWriter, BorrowedDatum, Cell, ColumnSpec, Error, FlatBlock, Projection, Result,
    WriterConfig,
};
use std::borrow::Cow;
use storage_row::{Kind, Layout};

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
            if col.kind == Kind::Signed64 {
                *spec = ColumnSpec::fixed(5, 8);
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
                            .is_some_and(|c| c.kind == Kind::Signed64) =>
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

impl<'a> Micro<'a> {
    pub(crate) fn open(
        bytes: &'a [u8],
        scratch: &'a mut Vec<u8>,
        selected: Option<&[u32]>,
    ) -> Result<Self> {
        if !bytes.starts_with(MAGIC) {
            return FlatBlock::new(bytes).map(Self::Flat);
        }
        let body = bytes.get(HEADER..).ok_or(Error::InvalidData)?;
        let len = u32::from_le_bytes(bytes[6..HEADER].try_into().unwrap()) as usize;
        if !(1..=MAX_BYTES).contains(&len) || bytes[4] > 1 || body.len() > len {
            return Err(Error::InvalidData);
        }
        let raw = match bytes[5] {
            0 if len == body.len() => body,
            kind @ (1 | 2) => {
                scratch.resize(len, 0);
                let actual = if kind == 1 {
                    zstd::decompress(body, scratch.as_mut_slice())
                        .map_err(|_| Error::InvalidData)?
                } else {
                    zlib::zlib_decompress_complete(body, scratch).map_err(|_| Error::InvalidData)?
                };
                if actual != len {
                    return Err(Error::InvalidData);
                }
                scratch.as_slice()
            }
            _ => return Err(Error::InvalidData),
        };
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
        let rows = (0..block.row_count() as u32).collect::<Vec<_>>();
        let data = block.project(&rows, &columns)?;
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
                columns
                    .binary_search(&(column as u32))
                    .map_err(|_| Error::InvalidArgument)?,
            ),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::macro_block::{append_index, finish_index, index_writer};
    use micro_block::FlatDatum;
    use storage_row::Column;

    fn sample(pattern: &str) -> (Layout, Vec<u8>) {
        let columns = [Kind::Bytes, Kind::Signed64, Kind::Bytes]
            .into_iter()
            .enumerate()
            .map(|(i, kind)| Column {
                id: i as u32 + 1,
                kind,
                nullable: i != 0,
                added: 0,
                dropped: None,
                missing: None,
            })
            .collect();
        let mut flat = index_writer(4, MAX_BYTES).unwrap();
        let mut seed = 123456789u64;
        for i in 0..64i64 {
            let mut bytes = vec![42; if pattern == "wide" { 768 } else { 64 }];
            match pattern {
                "sorted" => bytes[..8].copy_from_slice(&i.to_be_bytes()),
                "random" => {
                    for chunk in bytes.chunks_exact_mut(8) {
                        seed ^= seed << 13;
                        seed ^= seed >> 7;
                        seed ^= seed << 17;
                        chunk.copy_from_slice(&seed.to_le_bytes());
                    }
                }
                _ => (),
            }
            let cells = [
                FlatDatum::RawBytes(&i.to_be_bytes()),
                FlatDatum::RawBytes(&[0; 5]),
                FlatDatum::RawBytes(&(i - 32).to_le_bytes()),
                if i == 1 {
                    FlatDatum::Null
                } else {
                    FlatDatum::RawBytes(&bytes)
                },
            ];
            assert!(append_index(&mut flat, &cells, MAX_BYTES).unwrap());
        }
        (
            Layout::new(0, columns).unwrap(),
            finish_index(&mut flat).unwrap(),
        )
    }

    #[test]
    fn mixed_codecs_read_projected_signed_and_nullable_values() {
        let mut scratch = Vec::new();
        for pattern in ["sorted", "repeated", "random", "wide"] {
            let (layout, flat) = sample(pattern);
            let original = FlatBlock::new(&flat).unwrap();
            for encoding in [
                None,
                Some(RowStoreType::Encoding),
                Some(RowStoreType::Selective),
            ] {
                for compression in [Compression::Off, Compression::Zstd, Compression::Zlib] {
                    let policy = BlockPolicy {
                        encoding,
                        compression,
                    };
                    let stored = policy.seal(&flat, Some(&layout)).unwrap();
                    assert!(stored.len() <= flat.len());
                    if pattern == "repeated" {
                        if encoding.is_some() {
                            assert_eq!(stored[4], 1);
                        }
                        if !matches!(compression, Compression::Off) {
                            assert_eq!(stored[5], compression as u8);
                        }
                    }
                    for cols in [&[0, 2][..], &[0, 1, 2, 3][..]] {
                        let child = Micro::open(&stored, &mut scratch, Some(cols)).unwrap();
                        assert_eq!(child.row_count(), 64);
                        for row in 0..64 {
                            for &column in cols {
                                let value = child.cell(row, column as usize).unwrap();
                                if column == 2 {
                                    assert_eq!(value.as_i64().unwrap(), row as i64 - 32);
                                } else {
                                    assert_eq!(value, original.cell(row, column as usize).unwrap());
                                }
                            }
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn reject_invalid_size_before_growing_scratch() {
        let (layout, flat) = sample("repeated");
        let mut bytes = BlockPolicy::default()
            .seal(&flat, Some(&layout))
            .unwrap()
            .into_owned();
        let mut scratch = Vec::new();
        assert!(Micro::open(&bytes[..bytes.len() - 1], &mut scratch, None).is_err());
        bytes[6..10].fill(255);
        let mut scratch = Vec::new();
        assert!(Micro::open(&bytes, &mut scratch, None).is_err());
        assert_eq!(scratch.capacity(), 0);
    }

    #[test]
    #[ignore = "release measurement, run with --ignored --nocapture"]
    fn measure_child_formats() {
        use std::{hint::black_box, time::Instant};
        for pattern in ["sorted", "repeated", "random", "wide"] {
            let (layout, flat) = sample(pattern);
            for encoding in [
                None,
                Some(RowStoreType::Encoding),
                Some(RowStoreType::Selective),
            ] {
                for compression in [Compression::Off, Compression::Zstd, Compression::Zlib] {
                    let policy = BlockPolicy {
                        encoding,
                        compression,
                    };
                    let mut scratch = Vec::new();
                    let stored = policy.seal(&flat, Some(&layout)).unwrap();
                    let start = Instant::now();
                    for _ in 0..200 {
                        black_box(policy.seal(black_box(&flat), Some(&layout)).unwrap());
                    }
                    let write = start.elapsed().as_nanos() / 200;
                    let start = Instant::now();
                    for _ in 0..200 {
                        let block =
                            Micro::open(black_box(&stored), &mut scratch, Some(&[0, 2])).unwrap();
                        assert_eq!(black_box(block.cell(5, 2).unwrap()).as_i64().unwrap(), -27);
                    }
                    let read = start.elapsed().as_nanos() / 200;
                    println!(
                        "{pattern} {encoding:?} {compression:?} {} {} {write} {read} {}",
                        flat.len(),
                        stored.len(),
                        scratch.capacity()
                    );
                }
            }
        }
    }
}
