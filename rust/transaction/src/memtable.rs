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

//! Resident key directory shared by active writes and pinned generations.
//! The owner supplies the chain type and interprets visibility.

use std::{
    collections::{btree_map::Entry, BTreeMap},
    ops::{Bound::Included, Deref, RangeBounds},
    sync::{
        atomic::{AtomicBool, AtomicUsize, Ordering},
        Arc, RwLock,
    },
};

mod generations;
pub(crate) use generations::{DirtyTablets, RedoRange, RedoStart};

type Slot<C> = (Arc<[u8]>, C);

#[derive(Default)]
pub(crate) struct Index<C> {
    rows: RwLock<Rows<C>>,
    exports: AtomicUsize,
}

impl<C> Deref for Index<C> {
    type Target = RwLock<Rows<C>>;
    fn deref(&self) -> &Self::Target {
        &self.rows
    }
}

impl<C> Index<C> {
    pub fn pinned(&self) -> bool {
        self.exports.load(Ordering::Acquire) != 0
    }

    /// The caller serializes pin acquisition with the eviction decision.
    pub fn pin(self: &Arc<Self>) -> Option<Cursor<C>> {
        let rows = self.read().unwrap();
        let first = Arc::clone(rows.by_key.first_key_value()?.0);
        let last = Arc::clone(rows.last_key()?);
        self.exports.fetch_add(1, Ordering::Relaxed);
        Some(Cursor {
            index: Arc::clone(self),
            last,
            next: Some(first),
        })
    }
}

/// Slot numbers are stable until removal. Keys and slot numbers always move together.
#[derive(Default)]
pub(crate) struct Rows<C> {
    writes_since_sample: AtomicBool,
    by_key: BTreeMap<Arc<[u8]>, usize>,
    slots: Vec<Slot<C>>,
}

impl<C> Rows<C> {
    pub fn slots(&self) -> &[Slot<C>] {
        &self.slots
    }
    pub fn slot_mut(&mut self, n: usize) -> (&Arc<[u8]>, &mut C) {
        let (key, chain) = &mut self.slots[n];
        (key, chain)
    }
    pub fn take_activity(&self) -> bool {
        self.writes_since_sample.swap(false, Ordering::Relaxed)
    }
    pub fn last_key(&self) -> Option<&Arc<[u8]>> {
        self.by_key.last_key_value().map(|(key, _)| key)
    }
    pub fn get(&self, key: &[u8]) -> Option<&C> {
        Some(&self.slots[*self.by_key.get(key)?].1)
    }

    /// Return the chain and whether the reservation also owns a new key.
    pub fn reserve(&mut self, key: &[u8], likely_new: bool) -> (C, bool)
    where
        C: Default + Clone,
    {
        *self.writes_since_sample.get_mut() = true;
        if !likely_new {
            if let Some(chain) = self.get(key) {
                return (chain.clone(), false);
            }
        }
        match self.by_key.entry(Arc::from(key)) {
            Entry::Occupied(slot) => (self.slots[*slot.get()].1.clone(), false),
            Entry::Vacant(entry) => {
                let chain = C::default();
                self.slots.push((Arc::clone(entry.key()), chain.clone()));
                entry.insert(self.slots.len() - 1);
                (chain, true)
            }
        }
    }

    pub fn remove(&mut self, key: &[u8]) -> Slot<C> {
        let slot = self.by_key.remove(key).unwrap();
        self.remove_slot(slot)
    }

    fn remove_slot(&mut self, slot: usize) -> Slot<C> {
        let removed = self.slots.swap_remove(slot);
        if let Some((moved_key, _)) = self.slots.get(slot) {
            *self.by_key.get_mut(moved_key).unwrap() = slot;
        }
        if self.slots.len() >= 16 && self.slots.len() == self.slots.capacity() / 4 {
            self.slots.shrink_to_fit();
        }
        removed
    }

    /// Detach in descending order. Destructors can run outside the latch.
    pub fn unlink(&mut self, slots: &[usize], detached: &mut Vec<Slot<C>>) -> bool {
        debug_assert!(slots.windows(2).all(|pair| pair[0] > pair[1]));
        detached.reserve(slots.len());
        for &slot in slots {
            let removed = self.remove_slot(slot);
            self.by_key.remove(&removed.0);
            detached.push(removed);
        }
        self.slots.is_empty()
    }

    pub fn range<R: RangeBounds<[u8]>>(
        &self,
        bounds: R,
    ) -> impl DoubleEndedIterator<Item = (&Arc<[u8]>, &C)> {
        self.by_key
            .range::<[u8], _>(bounds)
            .map(|(key, &slot)| (key, &self.slots[slot].1))
    }
}

/// Pins resident history while paging. The caller filters newer versions.
pub(crate) struct Cursor<C> {
    index: Arc<Index<C>>,
    last: Arc<[u8]>,
    next: Option<Arc<[u8]>>,
}

impl<C> Drop for Cursor<C> {
    fn drop(&mut self) {
        self.index.exports.fetch_sub(1, Ordering::Release);
    }
}

impl<C: Clone> Cursor<C> {
    pub fn page(&mut self, max_keys: usize) -> Option<Vec<Slot<C>>> {
        assert!(max_keys > 0);
        let start = self.next.take()?;
        let rows = self.index.read().unwrap();
        let mut keys = rows.range((Included(start.as_ref()), Included(self.last.as_ref())));
        let batch = keys
            .by_ref()
            .take(max_keys)
            .map(|(key, chain)| (Arc::clone(key), chain.clone()))
            .collect();
        self.next = keys.next().map(|(key, _)| Arc::clone(key));
        Some(batch)
    }
}
