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

use std::{cell::Cell, collections::VecDeque, mem::size_of, ops::Deref, rc::Rc};

use values::ScalarValue;

pub(super) const DEFAULT_MEMORY_BUDGET_BYTES: usize = 64 * 1024 * 1024;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct MemoryLimit;

impl From<MemoryLimit> for error::Error {
    fn from(_: MemoryLimit) -> Self {
        sql_error::Diagnostic::error(sql_error::SqlState::OUT_OF_MEMORY, "query memory limit exceeded").into()
    }
}

pub struct MemoryBudget {
    limit: usize,
    used: Cell<usize>,
    pub(super) spill: Option<super::spill::SpillBudget>,
}

impl MemoryBudget {
    pub(super) fn new(limit: usize, spill: Option<u64>) -> Self {
        Self { limit, used: Cell::new(0), spill: spill.map(super::spill::SpillBudget::new) }
    }

    pub(super) fn reserve(&self) -> Reservation<'_> {
        Reservation { budget: self, bytes: 0 }
    }
}

pub(super) type Reservation<'a> = Charge<&'a MemoryBudget>;

pub(super) struct Charge<B: Deref<Target = MemoryBudget>> {
    budget: B,
    bytes: usize,
}

impl<B: Deref<Target = MemoryBudget>> Charge<B> {
    pub(super) fn grow(&mut self, bytes: usize) -> Result<(), MemoryLimit> {
        self.resize(self.bytes.checked_add(bytes).ok_or(MemoryLimit)?)
    }

    pub(super) fn resize(&mut self, bytes: usize) -> Result<(), MemoryLimit> {
        let other = self.budget.used.get() - self.bytes;
        let used = other.checked_add(bytes).filter(|used| *used <= self.budget.limit).ok_or(MemoryLimit)?;
        self.budget.used.set(used);
        self.bytes = bytes;
        Ok(())
    }

    pub(super) fn release(&mut self, bytes: usize) {
        self.bytes -= bytes;
        self.budget.used.set(self.budget.used.get() - bytes);
    }
}

impl<B: Deref<Target = MemoryBudget>> Drop for Charge<B> {
    fn drop(&mut self) {
        self.release(self.bytes);
    }
}

/// A session function returns an owned iterator. Keep the same execution
/// budget alive until its last buffered row is consumed or the scan closes.
pub struct RoutineRows {
    rows: VecDeque<Vec<ScalarValue>>,
    memory: Charge<Rc<MemoryBudget>>,
}

impl RoutineRows {
    pub fn new(budget: Rc<MemoryBudget>) -> Self {
        Self { rows: VecDeque::new(), memory: Charge { budget, bytes: 0 } }
    }

    pub fn push(&mut self, row: Vec<ScalarValue>) -> Result<(), MemoryLimit> {
        self.memory.grow(row_bytes(&row))?;
        if self.rows.len() == self.rows.capacity() {
            let before = self.rows.capacity();
            let extra = before.max(4);
            let width = size_of::<Vec<ScalarValue>>();
            self.memory.grow(extra.saturating_mul(width))?;
            self.rows.try_reserve_exact(extra).map_err(|_| MemoryLimit)?;
            self.memory.grow((self.rows.capacity() - before - extra).saturating_mul(width))?;
        }
        self.rows.push_back(row);
        Ok(())
    }
}

impl Iterator for RoutineRows {
    type Item = Vec<ScalarValue>;

    fn next(&mut self) -> Option<Self::Item> {
        let row = self.rows.pop_front()?;
        self.memory.release(row_bytes(&row));
        Some(row)
    }

    fn size_hint(&self) -> (usize, Option<usize>) {
        self.rows.iter().size_hint()
    }
}

impl ExactSizeIterator for RoutineRows {}

pub(super) fn row_bytes(row: &Vec<ScalarValue>) -> usize {
    retained_bytes(row, row.capacity())
}

pub(super) fn retained_bytes(row: &[ScalarValue], capacity: usize) -> usize {
    row.iter().fold(
        capacity.saturating_mul(size_of::<ScalarValue>()),
        |bytes, value| bytes.saturating_add(value.retained_payload_bytes()),
    )
}
