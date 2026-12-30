// Copyright (c) 2025 OceanBase.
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

//! SQL cursor storage. Logical positions never change when an exhausted
//! prefix is discarded. Each entry owns a compact Arrow batch.
use column_batch::DataChunk;
use sql_types::RowLayout;
use std::collections::VecDeque;
use values::ScalarValue;

pub(super) struct Batches {
    layout: RowLayout,
    chunks: VecDeque<(usize, DataChunk, executor::Reservation)>,
    budget: executor::MemoryBudget,
    end: usize,
}

impl Batches {
    pub(super) fn new(layout: RowLayout, budget: executor::MemoryBudget) -> Self {
        Self {
            layout,
            budget,
            chunks: VecDeque::new(),
            end: 0,
        }
    }

    pub(super) fn len(&self) -> usize {
        self.end
    }

    /// Already emitted rows advance the absolute position without pinning arrays.
    pub(super) fn consumed(&mut self, count: usize) -> error::Result<()> {
        self.end = self.end.checked_add(count).ok_or(executor::MemoryLimit)?;
        Ok(())
    }

    pub(super) fn append(&mut self, batch: DataChunk) -> error::Result<()> {
        let next = self
            .end
            .checked_add(batch.logical_len())
            .ok_or(executor::MemoryLimit)?;
        // Array allocations are already charged to their original owner.
        // Account for the portal directory and non-array payloads here.
        let mut held = self.budget.reserve();
        held.grow(size_of::<(usize, DataChunk, executor::Reservation)>())?;
        held.grow(batch.retained_metadata_bytes())?;
        self.chunks
            .try_reserve(1)
            .map_err(|_| executor::MemoryLimit)?;
        self.chunks.push_back((self.end, batch, held));
        self.end = next;
        Ok(())
    }

    pub(super) fn discard_before(&mut self, first: usize) {
        while self
            .chunks
            .front()
            .is_some_and(|(base, chunk, _)| *base + chunk.logical_len() <= first)
        {
            self.chunks.pop_front();
        }
    }

    pub(super) fn row(&self, index: usize) -> error::Result<Vec<ScalarValue>> {
        let after = self.chunks.partition_point(|(start, _, _)| *start <= index);
        let (base, chunk, _) = self
            .chunks
            .get(after.checked_sub(1).ok_or_else(sql_error::invalid_row)?)
            .ok_or_else(sql_error::invalid_row)?;
        let mut row = Vec::new();
        chunk
            .row(&self.layout, index - base, &mut row)
            .map_err(physical_expr::Error::from)?;
        Ok(row)
    }
}
