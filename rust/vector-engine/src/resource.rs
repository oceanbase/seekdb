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

use crate::{MemoryBudget, Reservation, Result};
use std::collections::HashMap;
use std::sync::{Mutex, MutexGuard, OnceLock};

#[derive(Debug, Default)]
pub struct ResourceManager {
    budgets: Mutex<HashMap<u64, MemoryBudget>>,
}

impl ResourceManager {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn global() -> &'static Self {
        static MANAGER: OnceLock<ResourceManager> = OnceLock::new();
        MANAGER.get_or_init(Self::new)
    }

    pub fn budget(&self, resource_group: u64, limit: Option<u64>) -> MemoryBudget {
        let mut budgets = self.lock();
        Self::prune(&mut budgets);
        let budget = budgets
            .entry(resource_group)
            .or_insert_with(|| MemoryBudget::new(limit))
            .clone();
        budget.set_limit(limit);
        budget
    }

    pub fn reserve(
        &self,
        resource_group: u64,
        limit: Option<u64>,
        bytes: u64,
    ) -> Result<Reservation> {
        self.budget(resource_group, limit).reserve(bytes)
    }

    pub fn charge(&self, resource_group: u64, limit: Option<u64>, bytes: u64) -> Result<()> {
        self.budget(resource_group, limit).charge(bytes)
    }

    pub fn release(&self, resource_group: u64, bytes: u64) -> bool {
        let mut budgets = self.lock();
        let released = budgets
            .get(&resource_group)
            .is_some_and(|budget| budget.release(bytes));
        if released {
            Self::prune(&mut budgets);
        }
        released
    }

    pub fn used(&self, resource_group: u64) -> u64 {
        self.lock()
            .get(&resource_group)
            .map_or(0, MemoryBudget::used)
    }

    pub fn prune_unused(&self) -> usize {
        Self::prune(&mut self.lock())
    }

    fn prune(budgets: &mut HashMap<u64, MemoryBudget>) -> usize {
        let previous = budgets.len();
        budgets.retain(|_, budget| !budget.is_idle_and_unowned());
        previous - budgets.len()
    }

    fn lock(&self) -> MutexGuard<'_, HashMap<u64, MemoryBudget>> {
        self.budgets
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }
}
