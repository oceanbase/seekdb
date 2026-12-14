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

use crate::runtime::HostLease;
use std::collections::{hash_map::Entry, HashMap};
use std::sync::atomic::{AtomicBool, AtomicI64, Ordering};
use std::sync::{Arc, PoisonError, RwLock};

#[derive(Default)]
pub(crate) struct AsyncTaskSnapshot {
    entries: Vec<(u64, Arc<HostLease>)>,
}

impl AsyncTaskSnapshot {
    pub(crate) fn len(&self) -> usize {
        self.entries.len()
    }

    pub(crate) fn tablet_id(&self, index: usize) -> Option<u64> {
        self.entries.get(index).map(|entry| entry.0)
    }

    pub(crate) fn get(&self, index: usize) -> Option<Arc<HostLease>> {
        self.entries.get(index).map(|entry| Arc::clone(&entry.1))
    }
}

#[derive(Default)]
pub struct AsyncTaskRegistry {
    entries: RwLock<HashMap<u64, Arc<HostLease>>>,
    processing_task_count: AtomicI64,
    stop: AtomicBool,
}

impl AsyncTaskRegistry {
    pub fn new() -> Self {
        Self::default()
    }

    pub(crate) fn insert(&self, tablet_id: u64, task: Arc<HostLease>) -> bool {
        let mut entries = self.entries.write().unwrap_or_else(PoisonError::into_inner);
        match entries.entry(tablet_id) {
            Entry::Vacant(entry) => {
                entry.insert(task);
                true
            }
            Entry::Occupied(_) => false,
        }
    }

    pub(crate) fn remove(&self, tablet_id: u64) -> Option<Arc<HostLease>> {
        self.entries
            .write()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(&tablet_id)
    }

    pub(crate) fn contains(&self, tablet_id: u64) -> bool {
        self.entries
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .contains_key(&tablet_id)
    }

    pub(crate) fn snapshot(&self) -> AsyncTaskSnapshot {
        let entries = self.entries.read().unwrap_or_else(PoisonError::into_inner);
        let mut entries = entries
            .iter()
            .map(|(tablet_id, task)| (*tablet_id, Arc::clone(task)))
            .collect::<Vec<_>>();
        entries.sort_unstable_by_key(|entry| entry.0);
        AsyncTaskSnapshot { entries }
    }

    pub(crate) fn clear(&self) {
        drop(std::mem::take(
            &mut *self.entries.write().unwrap_or_else(PoisonError::into_inner),
        ));
    }

    pub fn inc_processing_task_count(&self) {
        self.processing_task_count.fetch_add(1, Ordering::AcqRel);
    }

    pub fn dec_processing_task_count(&self) {
        self.processing_task_count.fetch_sub(1, Ordering::AcqRel);
    }

    pub fn processing_task_count(&self) -> i64 {
        self.processing_task_count.load(Ordering::Acquire)
    }

    pub fn set_stop(&self) {
        self.stop.store(true, Ordering::Release);
    }

    pub fn is_stop(&self) -> bool {
        self.stop.load(Ordering::Acquire)
    }
}

#[cfg(test)]
mod tests {
    use super::AsyncTaskRegistry;
    use crate::runtime::HostLease;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;
    use std::thread;

    #[test]
    fn registry_deduplicates_and_releases_tasks_after_the_final_lease() {
        static RELEASES: AtomicUsize = AtomicUsize::new(0);
        fn release(_: usize) {
            RELEASES.fetch_add(1, Ordering::AcqRel);
        }

        let registry = AsyncTaskRegistry::new();
        assert!(registry.insert(2, Arc::new(HostLease::new(20, release))));
        assert!(!registry.insert(2, Arc::new(HostLease::new(21, release))));
        assert_eq!(RELEASES.load(Ordering::Acquire), 1);
        assert!(registry.insert(1, Arc::new(HostLease::new(10, release))));
        assert!(registry.contains(1));

        let snapshot = registry.snapshot();
        assert_eq!(snapshot.len(), 2);
        assert_eq!(snapshot.tablet_id(0), Some(1));
        let retained = snapshot.get(1).unwrap();
        drop(registry.remove(2));
        assert_eq!(RELEASES.load(Ordering::Acquire), 1);
        drop(snapshot);
        assert_eq!(RELEASES.load(Ordering::Acquire), 1);
        drop(retained);
        assert_eq!(RELEASES.load(Ordering::Acquire), 2);
        registry.clear();
        assert_eq!(RELEASES.load(Ordering::Acquire), 3);
    }

    #[test]
    fn execution_count_and_stop_are_shared_by_registry_consumers() {
        let registry = AsyncTaskRegistry::new();
        assert_eq!(registry.processing_task_count(), 0);
        registry.inc_processing_task_count();
        registry.inc_processing_task_count();
        registry.dec_processing_task_count();
        assert_eq!(registry.processing_task_count(), 1);
        assert!(!registry.is_stop());
        registry.set_stop();
        assert!(registry.is_stop());
    }

    #[test]
    fn concurrent_registration_has_one_owner_and_snapshot_extends_lifetime() {
        static RELEASES: AtomicUsize = AtomicUsize::new(0);
        fn release(_: usize) {
            RELEASES.fetch_add(1, Ordering::AcqRel);
        }

        const WORKER_COUNT: usize = 8;
        let registry = Arc::new(AsyncTaskRegistry::new());
        let workers = (0..WORKER_COUNT)
            .map(|task| {
                let registry = Arc::clone(&registry);
                thread::spawn(move || registry.insert(7, Arc::new(HostLease::new(task, release))))
            })
            .collect::<Vec<_>>();
        let inserted = workers
            .into_iter()
            .map(|worker| worker.join().unwrap())
            .filter(|inserted| *inserted)
            .count();
        assert_eq!(inserted, 1);
        assert_eq!(RELEASES.load(Ordering::Acquire), WORKER_COUNT - 1);

        let snapshot = registry.snapshot();
        assert_eq!(snapshot.len(), 1);
        registry.clear();
        assert!(!registry.contains(7));
        assert_eq!(RELEASES.load(Ordering::Acquire), WORKER_COUNT - 1);
        drop(snapshot);
        assert_eq!(RELEASES.load(Ordering::Acquire), WORKER_COUNT);
    }
}
