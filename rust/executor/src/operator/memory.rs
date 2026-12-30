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
use std::sync::{Arc, Mutex, atomic::{AtomicUsize, Ordering}};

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
    used: Arc<AtomicUsize>,
    caches: Arc<Mutex<Vec<column_batch::IdleCache>>>,
    pub(super) spill: Option<super::spill::SpillBudget>,
}

impl MemoryBudget {
    pub fn new(limit: usize, spill: Option<u64>) -> Self {
        Self { limit, sort_target: None, used: Arc::default(), caches: Arc::default(), spill: spill.map(super::spill::SpillBudget::new) }
    }

    /// Suspended portals share session accounting. A statement or parallel
    /// participant may further restrict the limits without resetting usage.
    pub fn for_execution(&self, control: crate::operator::ExecContext<'_>) -> Self {
        let mut budget = self.clone();
        budget.limit = budget.limit.min(control.memory_budget_bytes());
        budget.sort_target = control.sort_target;
        if let Some(limit) = control.spill_limit() {
            budget.spill = Some(match budget.spill {
                Some(shared) => shared.capped(limit),
                None => super::spill::SpillBudget::new(limit),
            });
        }
        budget
    }

    fn try_acquire(&self, extra: usize) -> Result<(), MemoryLimit> {
        self.used.try_update(Ordering::Relaxed, Ordering::Relaxed, |used| {
            used.checked_add(extra).filter(|n| *n <= self.limit)
        }).map(|_| ()).map_err(|_| MemoryLimit)
    }

    fn acquire(&self, extra: usize) -> Result<(), MemoryLimit> {
        if self.try_acquire(extra).is_ok() {
            return Ok(());
        }
        // Never lock a cache or run a reservation destructor with the
        // registry locked. A statement can have several suspended streams.
        let count = self.caches.lock().unwrap_or_else(|e| e.into_inner()).len();
        for index in 0..count {
            let cache = self.caches.lock().unwrap_or_else(|e| e.into_inner()).get(index).cloned();
            if let Some(cache) = cache {
                cache.reclaim();
            }
        }
        if self.try_acquire(extra).is_ok() {
            return Ok(());
        }
        let retry = || self.try_acquire(extra).map_err(|_| {
            self.used.load(Ordering::Relaxed).saturating_add(extra).saturating_sub(self.limit)
        });
        for index in 0..count {
            let cache = self.caches.lock().unwrap_or_else(|e| e.into_inner()).get(index).cloned();
            if cache.is_some_and(|cache| cache.trim_until(retry)) {
                return Ok(());
            }
        }
        Err(MemoryLimit)
    }

    pub fn reserve(&self) -> Reservation {
        Reservation { budget: self.clone(), bytes: 0 }
    }
}

impl column_batch::MemoryAccount for MemoryBudget {
    fn capacity_limit(&self) -> usize { self.limit }

    fn available_bytes(&self, include_prefixes: bool) -> usize {
        let free = self.limit.saturating_sub(self.used.load(Ordering::Relaxed));
        let mut available = free;
        let count = self.caches.lock().unwrap_or_else(|e| e.into_inner()).len();
        for index in 0..count {
            let cache = self.caches.lock().unwrap_or_else(|e| e.into_inner()).get(index).cloned();
            if let Some(cache) = cache {
                available = available.saturating_add(cache.idle_bytes());
                if include_prefixes {
                    available = available.saturating_add(cache.prefix_slack());
                }
            }
        }
        available.min(self.limit)
    }

    fn register_cache(&self, cache: column_batch::IdleCache) {
        let mut caches = self.caches.lock().unwrap_or_else(|e| e.into_inner());
        caches.retain(column_batch::IdleCache::is_alive);
        if caches.try_reserve(1).is_ok() {
            caches.push(cache);
        }
    }

    fn reserve_bytes(&self, bytes: usize) -> Result<Box<dyn column_batch::CapacityReservation>, column_batch::BatchError> {
        let mut reservation = self.reserve();
        reservation.grow(bytes).map_err(|_| column_batch::BatchError::MemoryLimit)?;
        Ok(Box::new(reservation))
    }
}

impl column_batch::CapacityReservation for Reservation {
    fn resize(&mut self, bytes: usize) -> Result<(), column_batch::BatchError> {
        Reservation::resize(self, bytes).map_err(|_| column_batch::BatchError::MemoryLimit)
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

/// The row producer and its column writer share this only for the duration of
/// a pull. An emitted row can still use payloads released by the join state.
/// Move their original charge without a gap or a second acquisition.
#[derive(Default)]
pub(super) struct RowHandoff(std::cell::Cell<Option<PendingRows>>);

pub(super) struct PendingRows {
    charge: Reservation,
    // The last output using each payload, in delivery order. A single
    // probe can back several matches, including across batch boundaries.
    releases: Vec<(usize, usize)>,
    slots: Reservation,
    next: usize,
}

impl RowHandoff {
    pub(super) fn transfer(
        &self, source: &mut Reservation, bytes: usize, through: usize,
    ) -> Result<(), MemoryLimit> {
        let mut pending = self.0.take().unwrap_or_else(|| PendingRows {
            charge: source.budget.reserve(),
            slots: source.budget.reserve(),
            releases: Vec::new(),
            next: 0,
        });
        debug_assert!(Arc::ptr_eq(&source.budget.used, &pending.charge.budget.used));
        debug_assert!(through > 0 && pending.releases.last().is_none_or(|&(row, _)| row <= through));
        pending.slots.reserve_slot(&mut pending.releases)?;
        source.bytes -= bytes;
        pending.charge.bytes += bytes;
        pending.releases.push((through, bytes));
        self.0.set(Some(pending));
        Ok(())
    }

    pub(super) fn take(&self) -> Option<PendingRows> {
        self.0.take()
    }
}

impl PendingRows {
    pub(super) fn copied(&mut self, count: usize) {
        while let Some(&(through, bytes)) = self.releases.get(self.next) {
            if through > count { break; }
            self.charge.release(bytes);
            self.next += 1;
        }
    }

    pub(super) fn into_charge(self) -> Reservation {
        self.charge
    }
}

impl Reservation {
    pub(super) fn bytes(&self) -> usize { self.bytes }

    pub(super) fn exceeds_sort_target(&self, additional: usize) -> bool {
        self.budget.sort_target.is_some_and(|limit| self.bytes.saturating_add(additional) > limit)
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
            self.budget.acquire(extra)?;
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
