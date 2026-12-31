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

//! Bounded multi-pass merge. Each pass holds only its current readers and
//! one head per run, even when a small work_mem produces thousands of runs.

use super::{compare, sift, SortContext};
use crate::operator::spill::{RunFile, RunReader, SortRow, SpillBudget};
use crate::{MemoryLimit, Reservation};
use physical_expr::Error;
use physical_plan::BoundSortKey;
use sql_types::RowLayout;

const MAX_FAN_IN: usize = 512;

pub(super) struct SortRuns {
    file: RunFile,
    readers: Vec<RunReader>,
    heads: Vec<SortRow>,
    remaining: usize,
    reserved: usize,
}

impl SortRuns {
    pub(super) fn new(budget: &SpillBudget) -> Result<Self, Error> {
        Ok(Self {
            file: RunFile::new(budget)?,
            readers: Vec::new(),
            heads: Vec::new(),
            remaining: 0,
            reserved: 0,
        })
    }

    pub(super) fn write<E: From<Error>>(
        &mut self,
        rows: Vec<SortRow>,
        check: &dyn Fn() -> Result<(), E>,
    ) -> Result<(), E> {
        self.file.write(rows, check)
    }

    pub(super) fn prepare<E: From<Error> + From<MemoryLimit>>(
        &mut self,
        peak: usize,
        memory: &mut Reservation,
        context: &SortContext<'_, E>,
    ) -> Result<(), E> {
        let input = context.layout;
        let keys = &context.keys;
        let check = context.check;
        if input.is_empty() {
            return Err(Error::InvalidRow.into());
        }
        // The heads and the replacement row all come from distinct input
        // rows. Charge the largest once and the second largest per reader,
        // including when two rows tie for the maximum.
        let layout = self.file.layout(input.len())?;
        let replacement = layout.replacement;
        let overhead = size_of::<RunReader>() + size_of::<SortRow>();
        let head = layout.retained.saturating_add(overhead);
        // A value wider than work_mem still needs two readers to make
        // progress. Reserve real blocks even when the soft target is spent.
        let minimum = head.saturating_add(1024).saturating_mul(2);
        let available = peak
            .saturating_sub(replacement)
            .max(minimum)
            .min(memory.remaining_bytes().saturating_sub(replacement));
        let fan_in = (available / head.saturating_add(layout.stride.max(1024))).clamp(2, MAX_FAN_IN);
        let block = layout.block_size((available / fan_in).saturating_sub(head));
        let capacity = self.file.count().min(fan_in);
        // Singleton runs have no replacement. Live rows cannot exceed
        // the entire input of this group, even across intermediate passes.
        let rows = capacity.saturating_mul(layout.retained).saturating_add(replacement).min(layout.total);
        memory.grow(capacity.saturating_mul(overhead + block).saturating_add(rows))?;
        self.readers
            .try_reserve_exact(capacity)
            .map_err(|_| MemoryLimit)?;
        self.heads
            .try_reserve_exact(capacity)
            .map_err(|_| MemoryLimit)?;
        while self.file.count() > fan_in {
            let mut output = self.file.next_pass()?;
            let mut offset = 0;
            for start in (0..self.file.count()).step_by(fan_in) {
                check()?;
                let runs = (self.file.count() - start).min(fan_in);
                let length = self.open(&mut offset, runs, block, keys, input)?;
                output.write_run(length, check, || self.next(keys, input).map_err(E::from))?;
            }
            self.file = output;
        }
        self.open(&mut 0, self.file.count(), block, keys, input)?;
        self.remaining = layout.total;
        self.reserved = rows;
        Ok(())
    }

    fn open(
        &mut self,
        offset: &mut u64,
        count: usize,
        block: usize,
        keys: &[BoundSortKey<'_>],
        input: &RowLayout,
    ) -> Result<u64, Error> {
        self.readers.clear();
        let mut total = 0u64;
        for ordinal in 0..count {
            let (mut reader, length) = self.file.open(offset, block)?;
            total = total.checked_add(length).ok_or(Error::InvalidRow)?;
            self.heads.push(
                reader
                    .next(&mut self.file, input, ordinal)?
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

    pub(super) fn is_empty(&self) -> bool {
        self.heads.is_empty()
    }

    // During final delivery the remaining input bounds the reader heads
    // and their replacements. A singleton run never needs a replacement.
    pub(super) fn consumed(&mut self, bytes: usize) -> usize {
        self.remaining = self.remaining.saturating_sub(bytes);
        let release = self.reserved.saturating_sub(self.remaining);
        self.reserved -= release;
        release
    }

    pub(super) fn head_bytes(&self) -> usize {
        self.heads.first().map_or(0, SortRow::restored_bytes)
    }

    pub(super) fn next(
        &mut self,
        keys: &[BoundSortKey<'_>],
        input: &RowLayout,
    ) -> Result<Option<SortRow>, Error> {
        let Some(first) = self.heads.first_mut() else {
            return Ok(None);
        };
        let ordinal = first.ordinal;
        let row = match self.readers[ordinal].next(&mut self.file, input, ordinal)? {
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
