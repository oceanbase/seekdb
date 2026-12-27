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

//! File-local budget shared by index pages and evictable block directories.

use std::collections::VecDeque;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, Weak};

pub(crate) trait IndexVictim: Send + Sync {
    /// Return false if the entry is in use. Never wait for a reader.
    fn try_evict(&self) -> bool;
}

pub(super) type Victim = Weak<dyn IndexVictim>;

#[derive(Default)]
pub(super) struct Budget {
    bytes: AtomicUsize,
    victims: Mutex<VecDeque<Victim>>,
}

/// Dropping a view returns its charge, including during eviction.
pub struct IndexCharge(Arc<Budget>, usize);

impl Drop for IndexCharge {
    fn drop(&mut self) {
        self.0.bytes.fetch_sub(self.1, Ordering::Relaxed);
    }
}

impl Budget {
    pub(super) fn reserve(
        self: &Arc<Self>,
        bytes: usize,
        limit: usize,
        victim: Option<Victim>,
    ) -> Option<IndexCharge> {
        // Count the queue even when its weak entries have expired. Allow
        // for spare capacity as the deque doubles. No data file is pinned.
        const SLOT: usize = 2 * size_of::<Victim>();
        let available =
            limit
                .checked_sub(bytes)?
                .checked_sub(if victim.is_some() { SLOT } else { 0 })?;
        // Permanent reservations must never force busy files to discard
        // their working set to meet a lower admission threshold.
        if victim.is_none() && self.bytes.load(Ordering::Relaxed) > available {
            return None;
        }
        // The caller already has the decoded page. If another miss is
        // reclaiming space, use this page once without waiting to cache it.
        let mut queue = self.victims.try_lock().ok()?;
        // Only admissions serialize. Hits never touch this queue. A single
        // FIFO pass skips busy slots and bounds work when all are pinned.
        let mut remaining = queue.len();
        while self
            .bytes
            .load(Ordering::Relaxed)
            .saturating_add(queue.len() * SLOT)
            > available
        {
            remaining = remaining.checked_sub(1)?;
            if victim.is_none() && queue.front()?.strong_count() != 0 {
                return None;
            }
            let oldest = queue.pop_front()?;
            if oldest.upgrade().is_some_and(|slot| !slot.try_evict()) {
                queue.push_back(oldest);
            }
        }
        if let Some(slot) = victim {
            queue.push_back(slot);
        }
        self.bytes.fetch_add(bytes, Ordering::Relaxed);
        Some(IndexCharge(self.clone(), bytes))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Default)]
    struct Slot(Mutex<Option<IndexCharge>>);

    impl IndexVictim for Slot {
        fn try_evict(&self) -> bool {
            self.0
                .try_lock()
                .is_ok_and(|mut value| value.take().is_some())
        }
    }

    #[test]
    fn new_indexes_can_replace_cold_directories_but_not_pinned_reads() {
        let budget = Arc::new(Budget::default());
        let admit = || {
            let slot = Arc::new(Slot::default());
            let charge = budget.reserve(4096, 9216, Some(Arc::downgrade(&slot) as Victim))?;
            *slot.0.lock().unwrap() = Some(charge);
            Some(slot)
        };
        let hot = admit().unwrap();
        let cold = admit().unwrap();
        let pin = hot.0.lock().unwrap();
        let next = std::thread::scope(|scope| scope.spawn(admit).join().unwrap().unwrap());
        assert!(cold.0.lock().unwrap().is_none());
        assert!(pin.is_some());
        let other = next.0.lock().unwrap();
        assert!(admit().is_none());
        drop(pin);
        let last = admit().unwrap();
        assert!(hot.0.lock().unwrap().is_none());
        assert!(other.is_some());
        drop(other);
        drop((next, last));
        // Expired queue entries must not strand even part of the budget.
        let page = budget.reserve(9216, 9216, None).unwrap();
        assert!(admit().is_none());
        drop(page);
        assert!(admit().is_some());
    }
}
