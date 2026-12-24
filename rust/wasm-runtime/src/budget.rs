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

//! Live stores share a statement cap. SQL reservations belong to a single invocation.
use std::sync::{
    Arc, OnceLock,
    atomic::{AtomicUsize, Ordering::Relaxed},
};
use wasmtime::{ResourceLimiter, StoreLimits};

const MEMORY: usize = 64 << 20;
const IMAGE_ALLOWANCE: usize = 2 << 20;

#[derive(Default)]
pub struct StatementBudget(OnceLock<Arc<AtomicUsize>>);
impl StatementBudget {
    pub fn call(&self, reserve: impl FnMut(usize) -> bool + Send + Sync + 'static) -> CallBudget {
        let shared = self.0.get_or_init(Default::default);
        CallBudget {
            shared: shared.clone(),
            reserve: Box::new(reserve),
        }
    }
}

pub struct CallBudget {
    shared: Arc<AtomicUsize>,
    reserve: Box<dyn FnMut(usize) -> bool + Send + Sync>,
}

impl Default for CallBudget {
    fn default() -> Self {
        StatementBudget::default().call(|_| true)
    }
}

impl CallBudget {
    pub(crate) fn limits(self, bytes: usize) -> Limits {
        Limits {
            budget: self,
            limits: super::engine::limits(bytes),
            held: 0,
            denied: false,
        }
    }
}

pub(crate) struct Limits {
    budget: CallBudget,
    limits: StoreLimits,
    held: usize,
    pub denied: bool,
}
impl Limits {
    // Idle instances must not retain a SQL reservation or its execution control.
    // The statement charge remains live until the Store itself is dropped.
    pub(crate) fn park(&mut self) -> bool {
        if self.denied || self.held > IMAGE_ALLOWANCE {
            return false;
        }
        self.budget.reserve = Box::new(|_| false);
        true
    }

    pub(crate) fn same_statement(&self, budget: &CallBudget) -> bool {
        Arc::ptr_eq(&self.budget.shared, &budget.shared)
    }

    pub(crate) fn resume(&mut self, budget: CallBudget) {
        debug_assert!(self.same_statement(&budget));
        self.budget = budget;
    }
}

impl ResourceLimiter for Limits {
    fn memory_growing(
        &mut self,
        current: usize,
        desired: usize,
        maximum: Option<usize>,
    ) -> wasmtime::Result<bool> {
        let delta = desired.saturating_sub(current);
        if self.limits.memory_growing(current, desired, maximum)?
            && self
                .budget
                .shared
                .try_update(Relaxed, Relaxed, |n| {
                    n.checked_add(delta).filter(|v| *v <= MEMORY)
                })
                .is_ok()
        {
            self.held += delta;
            // Charge all memory to the statement cap. Only heap growth beyond
            // the fixed image allowance competes with SQL result buffers.
            let extra = desired.saturating_sub(current.max(IMAGE_ALLOWANCE));
            if extra == 0 || (self.budget.reserve)(extra) {
                return Ok(true);
            }
        }
        self.denied = true;
        wasmtime::bail!("Wasm memory limit exceeded")
    }
    fn table_growing(
        &mut self,
        current: usize,
        desired: usize,
        maximum: Option<usize>,
    ) -> wasmtime::Result<bool> {
        self.limits.table_growing(current, desired, maximum)
    }
    fn instances(&self) -> usize {
        self.limits.instances()
    }
    fn tables(&self) -> usize {
        self.limits.tables()
    }
    fn memories(&self) -> usize {
        self.limits.memories()
    }
}
impl Drop for Limits {
    fn drop(&mut self) {
        self.budget.shared.fetch_sub(self.held, Relaxed);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn live_stores_share_the_cap_and_release_it_on_unwind() {
        let stmt = StatementBudget::default();
        let mut parent = stmt.call(|_| true).limits(MEMORY);
        assert!(parent.memory_growing(0, MEMORY / 2, None).unwrap());
        {
            let mut nested = stmt.call(|_| true).limits(MEMORY);
            assert!(nested.memory_growing(0, MEMORY / 2, None).unwrap());
            assert!(
                nested
                    .memory_growing(MEMORY / 2, MEMORY / 2 + 65536, None)
                    .is_err()
            );
        }
        assert!(parent.memory_growing(MEMORY / 2, MEMORY, None).unwrap());
        let mut other = StatementBudget::default().call(|_| true).limits(MEMORY);
        assert!(other.memory_growing(0, MEMORY, None).unwrap());
    }

    #[test]
    fn parking_keeps_the_charge_but_releases_the_call_reservation() {
        let statement = StatementBudget::default();
        let token = Arc::new(());
        let reservation = token.clone();
        let mut limits = statement
            .call(move |_| Arc::strong_count(&reservation) == 2)
            .limits(MEMORY);
        assert!(limits.memory_growing(0, IMAGE_ALLOWANCE, None).unwrap());
        assert!(limits.park());
        assert_eq!(Arc::strong_count(&token), 1);
        let mut other = statement.call(|_| true).limits(MEMORY);
        assert!(other.memory_growing(0, MEMORY, None).is_err());
        assert!(!limits.same_statement(&CallBudget::default()));
        limits.resume(statement.call(|n| n == 65536));
        assert!(
            limits
                .memory_growing(IMAGE_ALLOWANCE, IMAGE_ALLOWANCE + 65536, None)
                .unwrap()
        );
        assert!(!limits.park());
        drop(limits);
        let mut next = statement.call(|_| true).limits(MEMORY);
        assert!(next.memory_growing(0, MEMORY, None).unwrap());
    }

    #[test]
    fn query_reservation_can_refuse_guest_heap_growth() {
        let stmt = StatementBudget::default();
        let mut store = stmt.call(|n| n < 65536).limits(MEMORY);
        assert!(store.memory_growing(0, IMAGE_ALLOWANCE, None).unwrap());
        assert!(
            store
                .memory_growing(IMAGE_ALLOWANCE, IMAGE_ALLOWANCE + 65536, None)
                .is_err()
        );
        drop(store);
        let mut fresh = stmt.call(|_| true).limits(MEMORY);
        assert!(fresh.memory_growing(0, MEMORY, None).unwrap());
    }
}
