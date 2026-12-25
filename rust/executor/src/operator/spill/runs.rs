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

//! Stable external sort for the fixed-width signed row representation.
//! Each run starts with a row count. A merge pass can therefore open just
//! its current input runs, even when a small work_mem produces thousands.

use super::{BoundSortKey, Error, RowData, SortRow, Spill, SpillBudget};
use crate::operator::sort::{compare, sift};
use crate::{MemoryLimit, Reservation};

const FIELD_BYTES: usize = 1 + size_of::<i64>();
const MAX_FAN_IN: usize = 256;
const BLOCK_BYTES: usize = 8192;

pub(crate) struct SignedRuns {
    file: Spill,
    count: usize,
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
    fn next(
        &mut self,
        file: &mut Spill,
        width: usize,
        ordinal: usize,
    ) -> Result<Option<SortRow>, Error> {
        if self.position == self.block.len() {
            if self.offset == self.end {
                return Ok(None);
            }
            let length = (self.end - self.offset).min(self.block.len() as u64) as usize;
            self.block.truncate(length);
            file.read_into(self.offset, &mut self.block)?;
            self.offset += length as u64;
            self.position = 0;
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
            .map(|field| {
                (field[0] != 0).then(|| i64::from_ne_bytes(field[1..].try_into().unwrap()))
            })
            .collect();
        Ok(Some(SortRow {
            ordinal,
            data: RowData::Signed(values),
        }))
    }
}

impl SignedRuns {
    pub(crate) fn new(budget: &SpillBudget) -> Result<Self, Error> {
        Ok(Self {
            file: Spill::create(budget)?,
            count: 0,
            readers: Vec::new(),
            heads: Vec::new(),
        })
    }

    pub(crate) fn write<E: From<Error>>(
        &mut self,
        count: usize,
        check: &dyn Fn() -> Result<(), E>,
        mut next: impl FnMut() -> Result<Option<SortRow>, E>,
    ) -> Result<(), E> {
        self.file.append(&(count as u64).to_ne_bytes())?;
        let mut buffer = [0; FIELD_BYTES * 256];
        let mut used = 0;
        while let Some(row) = next()? {
            check()?;
            let RowData::Signed(values) = row.data else {
                return Err(Error::InvalidRow.into());
            };
            for value in values.iter() {
                if used == buffer.len() {
                    self.file.append(&buffer)?;
                    used = 0;
                }
                buffer[used] = u8::from(value.is_some());
                buffer[used + 1..used + FIELD_BYTES]
                    .copy_from_slice(&value.unwrap_or_default().to_ne_bytes());
                used += FIELD_BYTES;
            }
        }
        self.file.append(&buffer[..used])?;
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
        let row_bytes = width * FIELD_BYTES;
        let head = size_of::<Reader>() + size_of::<SortRow>() + width * size_of::<Option<i64>>();
        // Budget a whole number of rows per reader and cap the number of
        // simultaneous readers. A two-way merge is the minimum for progress.
        let fan_in = (peak / (head + row_bytes.max(1024))).clamp(2, MAX_FAN_IN);
        let block = (peak / fan_in).saturating_sub(head).min(BLOCK_BYTES);
        let block = (block / row_bytes).max(1) * row_bytes;
        let capacity = self.count.min(fan_in);
        memory.grow(capacity.saturating_mul(head + block))?;
        self.readers
            .try_reserve_exact(capacity)
            .map_err(|_| MemoryLimit)?;
        self.heads
            .try_reserve_exact(capacity)
            .map_err(|_| MemoryLimit)?;
        while self.count > fan_in {
            let mut output = Self::new(&self.file.budget)?;
            let mut offset = 0;
            for start in (0..self.count).step_by(fan_in) {
                check()?;
                let runs = (self.count - start).min(fan_in);
                let rows = self.open(&mut offset, runs, width, block, keys)?;
                output.write(rows, check, || self.next(keys).map_err(E::from))?;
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
    ) -> Result<usize, Error> {
        self.readers.clear();
        let mut total = 0;
        for ordinal in 0..count {
            let mut header = [0; size_of::<u64>()];
            self.file.read_into(*offset, &mut header)?;
            *offset += header.len() as u64;
            let rows = u64::from_ne_bytes(header);
            total += rows as usize;
            let mut reader = Reader {
                offset: *offset,
                end: *offset + rows * (width * FIELD_BYTES) as u64,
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
                    .next(&mut self.file, width, ordinal)?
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

    pub(crate) fn next(&mut self, keys: &[BoundSortKey<'_>]) -> Result<Option<SortRow>, Error> {
        let Some(first) = self.heads.first_mut() else {
            return Ok(None);
        };
        let ordinal = first.ordinal;
        let RowData::Signed(values) = &first.data else {
            return Err(Error::InvalidRow);
        };
        let row = match self.readers[ordinal].next(&mut self.file, values.len(), ordinal)? {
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
