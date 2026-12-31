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

//! Run framing and block I/O for signed and mixed scalar sort rows.
//! Each run starts with its encoded byte length.

mod scalars;

use super::signed::{decode, SignedBlock, FIELD_BYTES};
use super::{Error, RowData, SortRow, Spill, SpillBudget};
use crate::MemoryLimit;
use sql_types::RowLayout;

const BLOCK_BYTES: usize = 8192;

pub(in crate::operator) struct RunFile {
    file: Spill,
    count: usize,
    // Fixed-width signed runs do not need row size measurements.
    scalar_heads: Option<scalars::HeadSizes>,
}

pub(in crate::operator) struct RunLayout {
    pub(in crate::operator) stride: usize,
    pub(in crate::operator) retained: usize,
    pub(in crate::operator) replacement: usize,
    pub(in crate::operator) total: usize,
}

impl RunLayout {
    pub(in crate::operator) fn block_size(&self, available: usize) -> usize {
        (available.min(BLOCK_BYTES) / self.stride).max(1) * self.stride
    }
}

pub(in crate::operator) struct Reader {
    offset: u64,
    end: u64,
    block: Vec<u8>,
    position: usize,
}

impl Reader {
    fn fill(&mut self, file: &mut Spill) -> Result<bool, Error> {
        if self.position == self.block.len() {
            if self.offset == self.end {
                return Ok(false);
            }
            let length = (self.end - self.offset).min(self.block.len() as u64) as usize;
            self.block.truncate(length);
            file.read_into(self.offset, &mut self.block)?;
            self.offset += length as u64;
            self.position = 0;
        }
        Ok(true)
    }

    pub(in crate::operator) fn next(
        &mut self,
        runs: &mut RunFile,
        layout: &RowLayout,
        ordinal: usize,
    ) -> Result<Option<SortRow>, Error> {
        let file = &mut runs.file;
        if !self.fill(file)? {
            return Ok(None);
        }
        if let Some(heads) = runs.scalar_heads {
            return self
                .read_scalars(file, layout, ordinal, heads.largest)
                .map(Some);
        }
        let end = self.position + layout.len() * FIELD_BYTES;
        let bytes = self
            .block
            .get(self.position..end)
            .ok_or(Error::InvalidRow)?;
        self.position = end;
        let values = bytes
            .as_chunks::<FIELD_BYTES>()
            .0
            .iter()
            .map(decode)
            .collect();
        Ok(Some(SortRow {
            ordinal,
            data: RowData::Signed(values),
        }))
    }
}

impl RunFile {
    pub(in crate::operator) fn new(budget: &SpillBudget) -> Result<Self, Error> {
        Ok(Self {
            file: Spill::create(budget)?,
            count: 0,
            scalar_heads: None,
        })
    }

    pub(in crate::operator) fn write<E: From<Error>>(
        &mut self,
        rows: Vec<SortRow>,
        check: &dyn Fn() -> Result<(), E>,
    ) -> Result<(), E> {
        let length = match &rows.first().ok_or(Error::InvalidRow)?.data {
            RowData::Signed(values) => rows
                .len()
                .checked_mul(values.len())
                .and_then(|n| n.checked_mul(FIELD_BYTES))
                .ok_or(Error::SpillLimit)? as u64,
            RowData::Scalars { .. } => {
                scalars::measure(&rows, self.scalar_heads.get_or_insert_default(), check)?
            }
        };
        let mut rows = rows.into_iter();
        self.write_run(length, check, || Ok(rows.next()))
    }

    pub(in crate::operator) fn write_run<E: From<Error>>(
        &mut self,
        length: u64,
        check: &dyn Fn() -> Result<(), E>,
        mut next: impl FnMut() -> Result<Option<SortRow>, E>,
    ) -> Result<(), E> {
        self.file.append(&length.to_ne_bytes())?;
        let start = self.file.length;
        if self.scalar_heads.is_some() {
            let mut block = scalars::Block::new();
            while let Some(row) = next()? {
                check()?;
                block.push(&mut self.file, &row)?;
            }
            block.flush(&mut self.file)?;
        } else {
            let mut block = SignedBlock::new();
            while let Some(row) = next()? {
                check()?;
                let RowData::Signed(values) = row.data else {
                    return Err(Error::InvalidRow.into());
                };
                for value in values.iter() {
                    block.push(&mut self.file, *value)?;
                }
            }
            block.flush(&mut self.file)?;
        }
        if self.file.length - start != length {
            return Err(Error::InvalidRow.into());
        }
        self.count += 1;
        Ok(())
    }

    pub(in crate::operator) fn count(&self) -> usize {
        self.count
    }

    // Merging preserves the input rows and their sizes. Charge both files
    // to the same budget until the pass has finished reading its input.
    pub(in crate::operator) fn next_pass(&self) -> Result<Self, Error> {
        Ok(Self { scalar_heads: self.scalar_heads, ..Self::new(&self.file.budget)? })
    }

    pub(in crate::operator) fn layout(&self, width: usize) -> Result<RunLayout, MemoryLimit> {
        Ok(match self.scalar_heads {
            Some(heads) => RunLayout {
                stride: 1,
                retained: heads.second,
                replacement: heads.largest,
                total: heads.total,
            },
            None => RunLayout {
                stride: width.checked_mul(FIELD_BYTES).ok_or(MemoryLimit)?,
                retained: width.saturating_mul(size_of::<Option<i64>>()),
                replacement: 0,
                total: usize::MAX,
            },
        })
    }

    pub(in crate::operator) fn open(
        &mut self,
        offset: &mut u64,
        block: usize,
    ) -> Result<(Reader, u64), Error> {
        let mut header = [0; size_of::<u64>()];
        self.file.read_into(*offset, &mut header)?;
        *offset = offset
            .checked_add(header.len() as u64)
            .ok_or(Error::InvalidRow)?;
        let length = u64::from_ne_bytes(header);
        let mut reader = Reader {
            offset: *offset,
            end: offset
                .checked_add(length)
                .filter(|&end| end <= self.file.length)
                .ok_or(Error::InvalidRow)?,
            block: Vec::new(),
            position: block,
        };
        reader
            .block
            .try_reserve_exact(block)
            .map_err(|_| Error::SpillMemory)?;
        reader.block.resize(block, 0);
        *offset = reader.end;
        Ok((reader, length))
    }
}
