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

//! Stores belong to one invocation. Only counters survive across nested calls.
use std::sync::{
    Arc, OnceLock,
    atomic::{AtomicU64, AtomicUsize, Ordering::Relaxed},
};
use wasmtime::{ResourceLimiter, Store, StoreLimits};

const MEMORY: usize = 64 << 20;
const FUEL: u64 = 20_000_000_000;
const IMAGE_ALLOWANCE: usize = 2 << 20;

#[derive(Default)]
pub struct StatementBudget(OnceLock<Arc<Counters>>);
struct Counters {
    fuel: AtomicU64,
    memory: AtomicUsize,
}

impl StatementBudget {
    pub fn call(&self, reserve: impl FnMut(usize) -> bool + Send + Sync + 'static) -> CallBudget {
        let shared = self.0.get_or_init(|| {
            Arc::new(Counters {
                fuel: AtomicU64::new(FUEL),
                memory: AtomicUsize::new(0),
            })
        });
        CallBudget {
            shared: shared.clone(),
            reserve: Box::new(reserve),
        }
    }
}

pub struct CallBudget {
    shared: Arc<Counters>,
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
    /// Debit before entering SPI so nested Stores see their parent's consumption.
    /// Clamp again on return because the nested invocation also consumed fuel.
    pub fn meter<T: 'static>(
        store: &mut Store<T>,
        limits: fn(&T) -> &Self,
        fuel: u64,
    ) -> wasmtime::Result<()> {
        let shared = limits(store.data()).budget.shared.clone();
        store.set_fuel(fuel)?;
        let mut assigned = 0u64;
        store.call_hook(move |mut cx, event| {
            let left = cx.get_fuel()?;
            if event.entering_host() {
                let used = assigned.saturating_sub(left);
                shared
                    .fuel
                    .try_update(Relaxed, Relaxed, |n| n.checked_sub(used))
                    .map_err(|_| wasmtime::format_err!("statement fuel exhausted"))?;
                assigned = 0;
            } else {
                assigned = left.min(shared.fuel.load(Relaxed));
                if assigned != left {
                    cx.set_fuel(assigned)?;
                }
            }
            Ok(())
        });
        Ok(())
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
                .memory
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
        self.budget.shared.memory.fetch_sub(self.held, Relaxed);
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
