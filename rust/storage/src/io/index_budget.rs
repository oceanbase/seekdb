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

pub(super) enum Admission {
    Resident(usize),
    Replaceable(Victim),
}

#[derive(Default)]
pub(super) struct Budget {
    bytes: AtomicUsize,
    resident: AtomicUsize,
    victims: Mutex<VecDeque<Victim>>,
}

/// Dropping a view returns its charge, including during eviction.
pub struct IndexCharge {
    budget: Arc<Budget>,
    bytes: usize,
    resident: bool,
}

impl Drop for IndexCharge {
    fn drop(&mut self) {
        self.budget.bytes.fetch_sub(self.bytes, Ordering::Relaxed);
        if self.resident {
            self.budget
                .resident
                .fetch_sub(self.bytes, Ordering::Relaxed);
        }
    }
}

impl Budget {
    pub(super) fn bytes(&self) -> usize {
        self.bytes.load(Ordering::Relaxed)
    }

    pub(super) fn reserve(
        self: &Arc<Self>,
        bytes: usize,
        limit: usize,
        admission: Admission,
    ) -> Option<IndexCharge> {
        // Count the queue even when its weak entries have expired. Allow
        // for spare capacity as the deque doubles. No data file is pinned.
        const SLOT: usize = 2 * size_of::<Victim>();
        let mut available = limit.checked_sub(bytes)?;
        // Only admissions increase either counter. Drops may race and
        // conservatively leave less space available for this request.
        let mut queue = self.victims.try_lock().ok()?;
        match &admission {
            Admission::Resident(cap) => {
                // Replaceable directories may borrow unused space. They
                // cannot permanently block admission of later index pages.
                if self.resident.load(Ordering::Relaxed) > cap.checked_sub(bytes)? {
                    return None;
                }
            }
            Admission::Replaceable(_) => available = available.checked_sub(SLOT)?,
        }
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
            let oldest = queue.pop_front()?;
            if oldest.upgrade().is_some_and(|slot| !slot.try_evict()) {
                queue.push_back(oldest);
            }
        }
        let resident = matches!(admission, Admission::Resident(_));
        match admission {
            Admission::Resident(_) => {
                self.resident.fetch_add(bytes, Ordering::Relaxed);
            }
            Admission::Replaceable(slot) => queue.push_back(slot),
        }
        self.bytes.fetch_add(bytes, Ordering::Relaxed);
        Some(IndexCharge {
            budget: self.clone(),
            bytes,
            resident,
        })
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
    fn replaceable_entries_can_borrow_and_return_resident_space() {
        let budget = Arc::new(Budget::default());
        let slot = Arc::new(Slot::default());
        let victim = Arc::downgrade(&slot) as Victim;
        *slot.0.lock().unwrap() = budget.reserve(7000, 8192, Admission::Replaceable(victim));
        let admit = |bytes| budget.reserve(bytes, 8192, Admission::Resident(4096));
        let pin = slot.0.lock().unwrap();
        assert!(pin.is_some());
        assert!(admit(4096).is_none());
        drop(pin);
        assert!(admit(4097).is_none());
        assert!(slot.0.lock().unwrap().is_some());
        let page = admit(4096).unwrap();
        assert!(slot.0.lock().unwrap().is_none());
        assert!(admit(1).is_none());
        drop(page);
        assert!(admit(4096).is_some());
    }

    #[test]
    fn new_indexes_can_replace_cold_directories_but_not_pinned_reads() {
        let budget = Arc::new(Budget::default());
        let admit = || {
            let slot = Arc::new(Slot::default());
            let charge = budget.reserve(
                4096,
                9216,
                Admission::Replaceable(Arc::downgrade(&slot) as Victim),
            )?;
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
        let page = budget
            .reserve(9216, 9216, Admission::Resident(9216))
            .unwrap();
        assert!(admit().is_none());
        drop(page);
        assert!(admit().is_some());
    }
}
