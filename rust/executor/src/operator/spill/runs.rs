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

//! Stable external sort for signed and mixed scalar rows.
//! Each run starts with its encoded byte length. A merge pass opens just
//! its current input runs, even when a small work_mem produces thousands.

mod scalars;

use super::signed::{decode, SignedBlock, FIELD_BYTES};
use super::{BoundSortKey, Error, RowData, SortRow, Spill, SpillBudget};
use crate::operator::sort::{compare, sift};
use crate::{MemoryLimit, Reservation};

const MAX_FAN_IN: usize = 512;
const BLOCK_BYTES: usize = 8192;

pub(crate) struct SortRuns {
    file: Spill,
    count: usize,
    // Fixed-width signed runs do not need row size measurements.
    scalar_heads: Option<scalars::HeadSizes>,
    readers: Vec<Reader>,
    heads: Vec<SortRow>,
}

struct Reader {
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

    fn next(
        &mut self,
        file: &mut Spill,
        width: usize,
        ordinal: usize,
        scalar_heads: Option<scalars::HeadSizes>,
    ) -> Result<Option<SortRow>, Error> {
        if !self.fill(file)? {
            return Ok(None);
        }
        if let Some(heads) = scalar_heads {
            return self
                .read_scalars(file, width, ordinal, heads.largest)
                .map(Some);
        }
        let end = self.position + width * FIELD_BYTES;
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

impl SortRuns {
    pub(crate) fn new(budget: &SpillBudget) -> Result<Self, Error> {
        Ok(Self {
            file: Spill::create(budget)?,
            count: 0,
            scalar_heads: None,
            readers: Vec::new(),
            heads: Vec::new(),
        })
    }

    pub(crate) fn write<E: From<Error>>(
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

    fn write_run<E: From<Error>>(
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

    pub(crate) fn prepare<E: From<Error> + From<MemoryLimit>>(
        &mut self,
        width: usize,
        peak: usize,
        memory: &mut Reservation,
        keys: &[BoundSortKey<'_>],
        check: &dyn Fn() -> Result<(), E>,
    ) -> Result<(), E> {
        if width == 0 {
            return Err(Error::InvalidRow.into());
        }
        // The heads and the replacement row all come from distinct input
        // rows. Charge the largest once and the second largest per reader,
        // including when two rows tie for the maximum.
        let (stride, retained, replacement) = match self.scalar_heads {
            Some(heads) => (1, heads.second, heads.largest),
            None => (
                width.checked_mul(FIELD_BYTES).ok_or(MemoryLimit)?,
                width.saturating_mul(size_of::<Option<i64>>()),
                0,
            ),
        };
        let overhead = size_of::<Reader>() + size_of::<SortRow>();
        let head = retained.saturating_add(overhead);
        // A value wider than work_mem still needs two readers to make
        // progress. Reserve real blocks even when the soft target is spent.
        let minimum = head.saturating_add(1024).saturating_mul(2);
        let available = peak
            .saturating_sub(replacement)
            .max(minimum)
            .min(memory.remaining_bytes().saturating_sub(replacement));
        let fan_in = (available / head.saturating_add(stride.max(1024))).clamp(2, MAX_FAN_IN);
        let block = (available / fan_in).saturating_sub(head).min(BLOCK_BYTES);
        let block = (block / stride).max(1) * stride;
        let capacity = self.count.min(fan_in);
        // Singleton runs have no replacement. Even across intermediate
        // passes, live rows cannot exceed the entire input of this group.
        let rows = capacity.saturating_mul(retained).saturating_add(replacement);
        let rows = self.scalar_heads.map_or(rows, |heads| rows.min(heads.total));
        memory.grow(capacity.saturating_mul(overhead + block).saturating_add(rows))?;
        self.readers
            .try_reserve_exact(capacity)
            .map_err(|_| MemoryLimit)?;
        self.heads
            .try_reserve_exact(capacity)
            .map_err(|_| MemoryLimit)?;
        while self.count > fan_in {
            let mut output = Self::new(&self.file.budget)?;
            output.scalar_heads = self.scalar_heads;
            let mut offset = 0;
            for start in (0..self.count).step_by(fan_in) {
                check()?;
                let runs = (self.count - start).min(fan_in);
                let length = self.open(&mut offset, runs, width, block, keys)?;
                output.write_run(length, check, || self.next(keys).map_err(E::from))?;
            }
            self.file = output.file;
            self.count = output.count;
        }
        self.open(&mut 0, self.count, width, block, keys)?;
        Ok(())
    }

    fn open(
        &mut self,
        offset: &mut u64,
        count: usize,
        width: usize,
        block: usize,
        keys: &[BoundSortKey<'_>],
    ) -> Result<u64, Error> {
        self.readers.clear();
        let mut total = 0u64;
        for ordinal in 0..count {
            let mut header = [0; size_of::<u64>()];
            self.file.read_into(*offset, &mut header)?;
            *offset = offset
                .checked_add(header.len() as u64)
                .ok_or(Error::InvalidRow)?;
            let length = u64::from_ne_bytes(header);
            total = total.checked_add(length).ok_or(Error::InvalidRow)?;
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
            self.heads.push(
                reader
                    .next(&mut self.file, width, ordinal, self.scalar_heads)?
                    .ok_or(Error::InvalidRow)?,
            );
            self.readers.push(reader);
        }
        for root in (0..self.heads.len() / 2).rev() {
            sift(&mut self.heads, root, &mut |left, right| {
                earlier(left, right, keys)
            })?;
        }
        Ok(total)
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.heads.is_empty()
    }

    pub(crate) fn head_bytes(&self) -> usize {
        self.heads.first().map_or(0, |head| match &head.data {
            RowData::Signed(values) => values
                .len()
                .saturating_mul(size_of::<values::ScalarValue>())
                .saturating_add(size_of::<Vec<values::ScalarValue>>()),
            RowData::Scalars { .. } => head.restored_bytes(),
        })
    }

    pub(crate) fn next(&mut self, keys: &[BoundSortKey<'_>]) -> Result<Option<SortRow>, Error> {
        let Some(first) = self.heads.first_mut() else {
            return Ok(None);
        };
        let ordinal = first.ordinal;
        let width = match &first.data {
            RowData::Signed(values) => values.len(),
            RowData::Scalars { values, .. } => values.len(),
        };
        let row =
            match self.readers[ordinal].next(&mut self.file, width, ordinal, self.scalar_heads)? {
                Some(next) => std::mem::replace(first, next),
                None => self.heads.swap_remove(0),
            };
        // Long stretches of peers often come from one run. Avoid walking the
        // whole heap when that run remains the first.
        if self.heads.len() > 1
            && (earlier(&self.heads[1], &self.heads[0], keys)?
                || self.heads.len() > 2 && earlier(&self.heads[2], &self.heads[0], keys)?)
        {
            sift(&mut self.heads, 0, &mut |left, right| {
                earlier(left, right, keys)
            })?;
        }
        Ok(Some(row))
    }
}

// Each run covers consecutive input, so its position breaks peer ties in
// arrival order even after intermediate passes. No per-row tag goes to disk.
fn earlier(left: &SortRow, right: &SortRow, keys: &[BoundSortKey<'_>]) -> Result<bool, Error> {
    Ok(compare(left, right, keys)?
        .then_with(|| left.ordinal.cmp(&right.ordinal))
        .is_lt())
}
