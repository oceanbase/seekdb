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

use crate::{Error, Result};
use std::sync::{
    atomic::{AtomicU64, Ordering},
    Arc,
};

#[derive(Clone, Debug)]
pub struct MemoryBudget {
    inner: Arc<Inner>,
}

#[derive(Debug)]
struct Inner {
    limit: AtomicU64,
    used: AtomicU64,
}

impl MemoryBudget {
    pub fn new(limit: Option<u64>) -> Self {
        Self {
            inner: Arc::new(Inner {
                limit: AtomicU64::new(limit.unwrap_or(u64::MAX)),
                used: AtomicU64::new(0),
            }),
        }
    }

    pub fn set_limit(&self, limit: Option<u64>) {
        self.inner
            .limit
            .store(limit.unwrap_or(u64::MAX), Ordering::Release);
    }

    pub fn used(&self) -> u64 {
        self.inner.used.load(Ordering::Acquire)
    }

    pub(crate) fn is_idle_and_unowned(&self) -> bool {
        self.used() == 0 && Arc::strong_count(&self.inner) == 1
    }

    pub fn remaining(&self) -> Option<u64> {
        let limit = self.inner.limit.load(Ordering::Acquire);
        (limit != u64::MAX).then(|| limit.saturating_sub(self.used()))
    }

    pub fn reserve(&self, bytes: u64) -> Result<Reservation> {
        self.charge(bytes)?;
        Ok(Reservation {
            budget: self.clone(),
            bytes,
        })
    }

    pub(crate) fn charge(&self, bytes: u64) -> Result<()> {
        let mut used = self.inner.used.load(Ordering::Acquire);
        loop {
            let updated = used.checked_add(bytes).ok_or(Error::OutOfMemory)?;
            if updated > self.inner.limit.load(Ordering::Acquire) {
                return Err(Error::OutOfMemory);
            }
            match self.inner.used.compare_exchange_weak(
                used,
                updated,
                Ordering::AcqRel,
                Ordering::Acquire,
            ) {
                Ok(_) => return Ok(()),
                Err(observed) => used = observed,
            }
        }
    }

    pub(crate) fn release(&self, bytes: u64) -> bool {
        let mut used = self.inner.used.load(Ordering::Acquire);
        loop {
            let Some(updated) = used.checked_sub(bytes) else {
                return false;
            };
            match self.inner.used.compare_exchange_weak(
                used,
                updated,
                Ordering::AcqRel,
                Ordering::Acquire,
            ) {
                Ok(_) => return true,
                Err(observed) => used = observed,
            }
        }
    }
}

impl Default for MemoryBudget {
    fn default() -> Self {
        Self::new(None)
    }
}

#[derive(Debug)]
pub struct Reservation {
    budget: MemoryBudget,
    bytes: u64,
}

impl Reservation {
    pub fn bytes(&self) -> u64 {
        self.bytes
    }
}

impl Drop for Reservation {
    fn drop(&mut self) {
        let released = self.budget.release(self.bytes);
        debug_assert!(released);
    }
}
