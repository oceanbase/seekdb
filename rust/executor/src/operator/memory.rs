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

use std::mem::size_of;
use std::sync::{Arc, atomic::{AtomicBool, AtomicUsize, Ordering}};

use values::ScalarValue;

pub(super) use sql_function::DEFAULT_MEMORY_BUDGET_BYTES;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct MemoryLimit;

impl From<MemoryLimit> for error::Error {
    fn from(_: MemoryLimit) -> Self {
        sql_error::Diagnostic::error(sql_error::SqlState::OUT_OF_MEMORY, "query memory limit exceeded").into()
    }
}

#[derive(Clone)]
pub struct MemoryBudget {
    limit: usize,
    pub(super) sort_target: Option<usize>,
    pub(super) hash_target: Option<usize>,
    used: Arc<AtomicUsize>,
    exhausted: Option<Arc<AtomicBool>>,
    pub(super) spill: Option<super::spill::SpillBudget>,
}

impl MemoryBudget {
    pub fn new(limit: usize, spill: Option<u64>) -> Self {
        Self { limit, sort_target: None, hash_target: None, used: Arc::default(), exhausted: None, spill: spill.map(super::spill::SpillBudget::new) }
    }

    pub(super) fn from_context(control: crate::operator::ExecContext<'_>) -> Self {
        Self {
            sort_target: control.sort_target,
            hash_target: control.hash_target,
            ..Self::new(control.memory_budget_bytes(), control.spill_limit())
        }
    }

    pub(super) fn private_count_worker(&self, participants: usize, control: crate::operator::ExecContext<'_>)
        -> (Self, Arc<AtomicBool>) {
        let mut worker = Self::from_context(control);
        worker.limit = worker.limit.min(self.reserve().remaining_bytes() / participants);
        let exhausted = Arc::new(AtomicBool::new(false));
        worker.exhausted = Some(exhausted.clone());
        (worker, exhausted)
    }

    /// Keep the same counter while restricting how much of it this user may fill.
    pub fn capped(&self, limit: usize) -> Self {
        let mut budget = self.clone();
        budget.limit = budget.limit.min(limit);
        budget
    }

    /// Suspended portals share session accounting. A statement or parallel
    /// participant may further restrict the limits without resetting usage.
    pub fn for_execution(&self, control: crate::operator::ExecContext<'_>) -> Self {
        let mut budget = self.capped(control.memory_budget_bytes());
        budget.sort_target = control.sort_target;
        budget.hash_target = control.hash_target;
        if let Some(limit) = control.spill_limit() {
            budget.spill = Some(match budget.spill {
                Some(shared) => shared.capped(limit),
                None => super::spill::SpillBudget::new(limit),
            });
        }
        budget
    }

    /// Keep the statement counter shared, but detect only reservation
    /// failures in this speculative build and leave space for its consumer.
    pub(super) fn for_inner_build(&self) -> (Self, Arc<AtomicBool>) {
        let mut build = self.clone();
        let allowance = physical_plan::InnerReuse::buffer_limit(self.limit);
        let used = self.used.load(Ordering::Relaxed);
        build.limit = self.limit.min(used.saturating_add(allowance));
        let exhausted = Arc::new(AtomicBool::new(false));
        build.exhausted = Some(exhausted.clone());
        (build, exhausted)
    }

    /// Optional reuse must leave room for subsequent operators. As with
    /// cached inner queries, admit entries within a quarter of the limit.
    /// The counter is still shared with the rest of the execution.
    pub fn for_optional_cache(&self, control: crate::operator::ExecContext<'_>) -> Self {
        let mut budget = self.for_execution(control);
        budget.limit /= 4;
        budget
    }

    /// Admission hint only. A reservation still checks the shared counter.
    pub fn remaining(&self) -> usize {
        self.limit.saturating_sub(self.used.load(Ordering::Relaxed))
    }

    pub fn reserve(&self) -> Reservation {
        Reservation { budget: self.clone(), bytes: 0 }
    }
}

impl Default for MemoryBudget {
    fn default() -> Self {
        Self::new(DEFAULT_MEMORY_BUDGET_BYTES, None)
    }
}

/// A suspended operator can outlive the borrow that created its reservation.
/// Cloned budgets share one counter. Only the byte total is synchronized.
pub struct Reservation {
    budget: MemoryBudget,
    bytes: usize,
}

impl Reservation {
    /// The bytes still charged to the shared budget by this reservation.
    pub fn bytes(&self) -> usize { self.bytes }

    pub(super) fn exceeds_sort_target(&self, additional: usize) -> bool {
        self.budget.sort_target.is_some_and(|limit| self.bytes.saturating_add(additional) > limit)
    }

    pub(super) fn remaining_bytes(&self) -> usize {
        self.budget.limit.saturating_sub(self.budget.used.load(Ordering::Relaxed))
    }

    pub(super) fn exceeds_hash_target(&self, additional: usize) -> bool {
        self.budget.hash_target.is_some_and(|limit| self.bytes.saturating_add(additional) > limit)
    }

    pub fn reserve_slot<T>(&mut self, buffer: &mut Vec<T>) -> Result<(), MemoryLimit> {
        if buffer.len() == buffer.capacity() {
            let before = buffer.capacity();
            let extra = before.max(4);
            self.grow(extra.saturating_mul(size_of::<T>()))?;
            buffer.try_reserve_exact(extra).map_err(|_| MemoryLimit)?;
            self.grow((buffer.capacity() - before - extra).saturating_mul(size_of::<T>()))?;
        }
        Ok(())
    }

    pub fn grow(&mut self, bytes: usize) -> Result<(), MemoryLimit> {
        self.resize(self.bytes.checked_add(bytes).ok_or(MemoryLimit)?)
    }

    pub(super) fn resize(&mut self, bytes: usize) -> Result<(), MemoryLimit> {
        if bytes > self.bytes {
            let extra = bytes - self.bytes;
            self.budget.used.try_update(Ordering::Relaxed, Ordering::Relaxed, |used| {
                used.checked_add(extra).filter(|n| *n <= self.budget.limit)
            }).map_err(|_| {
                if let Some(exhausted) = &self.budget.exhausted {
                    exhausted.store(true, Ordering::Relaxed);
                }
                MemoryLimit
            })?;
        } else {
            self.release(self.bytes - bytes);
        }
        self.bytes = bytes;
        Ok(())
    }

    pub(super) fn release(&mut self, bytes: usize) {
        if bytes != 0 {
            self.bytes -= bytes;
            self.budget.used.fetch_sub(bytes, Ordering::Relaxed);
        }
    }
}

impl Drop for Reservation {
    fn drop(&mut self) {
        self.release(self.bytes);
    }
}

pub(super) fn row_bytes(row: &Vec<ScalarValue>) -> usize {
    retained_bytes(row, row.capacity())
}

pub(super) fn retained_bytes(row: &[ScalarValue], capacity: usize) -> usize {
    row.iter().fold(
        capacity.saturating_mul(size_of::<ScalarValue>()),
        |bytes, value| bytes.saturating_add(value.retained_payload_bytes()),
    )
}
