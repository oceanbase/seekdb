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

use crate::{
    build_helper::BuildHelperRegistry, AsyncTaskRegistry, IvfCacheRegistry, MemDataTaskRegistry,
    ScheduleState,
};
use std::collections::HashMap;
use std::sync::{Arc, PoisonError, RwLock};

pub struct VectorRuntime {
    pub(crate) adapters: IndexRegistry<HostLease>,
    pub(crate) build_helpers: BuildHelperRegistry,
    pub(crate) schedule: ScheduleState,
    pub(crate) memdata_tasks: MemDataTaskRegistry,
    pub(crate) async_tasks: AsyncTaskRegistry,
    pub(crate) ivf_caches: IvfCacheRegistry<HostLease>,
}

impl VectorRuntime {
    pub fn new() -> Self {
        Self {
            adapters: IndexRegistry::new(),
            build_helpers: BuildHelperRegistry::new(),
            schedule: ScheduleState::new(),
            memdata_tasks: MemDataTaskRegistry::new(),
            async_tasks: AsyncTaskRegistry::new(),
            ivf_caches: IvfCacheRegistry::new(),
        }
    }

    pub fn schedule(&self) -> &ScheduleState {
        &self.schedule
    }

    pub fn memdata_tasks(&self) -> &MemDataTaskRegistry {
        &self.memdata_tasks
    }

    pub fn async_tasks(&self) -> &AsyncTaskRegistry {
        &self.async_tasks
    }
}

impl Default for VectorRuntime {
    fn default() -> Self {
        Self::new()
    }
}

pub(crate) struct HostLease {
    host: usize,
    release: fn(usize),
}

impl HostLease {
    pub(crate) fn new(host: usize, release: fn(usize)) -> Self {
        Self { host, release }
    }

    pub(crate) fn host(&self) -> usize {
        self.host
    }
}

impl Drop for HostLease {
    fn drop(&mut self) {
        (self.release)(self.host);
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum RegistryError {
    AlreadyExists,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum RegistryKind {
    Partial,
    Complete,
}

pub(crate) struct IndexRegistry<T> {
    maps: RwLock<RegistryMaps<T>>,
}

struct RegistryMaps<T> {
    partial: HashMap<u64, Arc<T>>,
    complete: HashMap<u64, Arc<T>>,
}

pub(crate) struct RegistrySnapshot<T> {
    entries: Vec<(u64, Arc<T>)>,
}

impl<T> IndexRegistry<T> {
    pub(crate) fn new() -> Self {
        Self {
            maps: RwLock::new(RegistryMaps {
                partial: HashMap::new(),
                complete: HashMap::new(),
            }),
        }
    }

    #[cfg(test)]
    pub(crate) fn insert(
        &self,
        kind: RegistryKind,
        tablet_id: u64,
        value: T,
        overwrite: bool,
    ) -> Result<(), RegistryError> {
        self.insert_shared(kind, tablet_id, Arc::new(value), overwrite)
    }

    pub(crate) fn insert_shared(
        &self,
        kind: RegistryKind,
        tablet_id: u64,
        value: Arc<T>,
        overwrite: bool,
    ) -> Result<(), RegistryError> {
        let previous = {
            let mut maps = self.maps.write().unwrap_or_else(PoisonError::into_inner);
            let map = maps.map_mut(kind);
            if !overwrite && map.contains_key(&tablet_id) {
                return Err(RegistryError::AlreadyExists);
            }
            map.insert(tablet_id, value)
        };
        drop(previous);
        Ok(())
    }

    pub(crate) fn get(&self, tablet_id: u64) -> Option<Arc<T>> {
        let maps = self.maps.read().unwrap_or_else(PoisonError::into_inner);
        maps.partial
            .get(&tablet_id)
            .or_else(|| maps.complete.get(&tablet_id))
            .cloned()
    }

    pub(crate) fn get_from(&self, kind: RegistryKind, tablet_id: u64) -> Option<Arc<T>> {
        let maps = self.maps.read().unwrap_or_else(PoisonError::into_inner);
        maps.map(kind).get(&tablet_id).cloned()
    }

    pub(crate) fn find(&self, predicate: impl Fn(&T) -> bool) -> Option<Arc<T>> {
        let maps = self.maps.read().unwrap_or_else(PoisonError::into_inner);
        maps.partial
            .values()
            .chain(maps.complete.values())
            .find(|value| predicate(value))
            .cloned()
    }

    pub(crate) fn remove(&self, kind: RegistryKind, tablet_id: u64) -> Option<Arc<T>> {
        let mut maps = self.maps.write().unwrap_or_else(PoisonError::into_inner);
        maps.map_mut(kind).remove(&tablet_id)
    }

    pub(crate) fn snapshot(&self, kind: RegistryKind) -> RegistrySnapshot<T> {
        let maps = self.maps.read().unwrap_or_else(PoisonError::into_inner);
        let mut entries = maps
            .map(kind)
            .iter()
            .map(|(tablet_id, value)| (*tablet_id, Arc::clone(value)))
            .collect::<Vec<_>>();
        entries.sort_unstable_by_key(|(tablet_id, _)| *tablet_id);
        RegistrySnapshot { entries }
    }

    pub(crate) fn len(&self, kind: RegistryKind) -> usize {
        let maps = self.maps.read().unwrap_or_else(PoisonError::into_inner);
        maps.map(kind).len()
    }

    pub(crate) fn drain(&self) -> Vec<Arc<T>> {
        let mut maps = self.maps.write().unwrap_or_else(PoisonError::into_inner);
        let maps = &mut *maps;
        std::mem::take(&mut maps.partial)
            .into_iter()
            .chain(std::mem::take(&mut maps.complete))
            .map(|(_, value)| value)
            .collect()
    }
}

impl<T> RegistryMaps<T> {
    fn map(&self, kind: RegistryKind) -> &HashMap<u64, Arc<T>> {
        match kind {
            RegistryKind::Partial => &self.partial,
            RegistryKind::Complete => &self.complete,
        }
    }

    fn map_mut(&mut self, kind: RegistryKind) -> &mut HashMap<u64, Arc<T>> {
        match kind {
            RegistryKind::Partial => &mut self.partial,
            RegistryKind::Complete => &mut self.complete,
        }
    }
}

impl<T> RegistrySnapshot<T> {
    pub(crate) fn len(&self) -> usize {
        self.entries.len()
    }

    pub(crate) fn tablet_id(&self, index: usize) -> Option<u64> {
        self.entries.get(index).map(|(tablet_id, _)| *tablet_id)
    }

    pub(crate) fn get(&self, index: usize) -> Option<Arc<T>> {
        self.entries.get(index).map(|(_, value)| Arc::clone(value))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    struct DropProbe(Arc<AtomicUsize>);

    impl Drop for DropProbe {
        fn drop(&mut self) {
            self.0.fetch_add(1, Ordering::Relaxed);
        }
    }

    #[test]
    fn partial_entries_take_precedence_and_overwrite_is_explicit() {
        let registry = IndexRegistry::new();
        registry
            .insert(RegistryKind::Complete, 7, 1, false)
            .unwrap();
        assert_eq!(*registry.get(7).unwrap(), 1);

        registry.insert(RegistryKind::Partial, 7, 2, false).unwrap();
        assert_eq!(*registry.get(7).unwrap(), 2);
        assert_eq!(
            registry.insert(RegistryKind::Complete, 7, 3, false),
            Err(RegistryError::AlreadyExists)
        );
        assert_eq!(*registry.get(7).unwrap(), 2);

        registry.insert(RegistryKind::Complete, 7, 4, true).unwrap();
        assert_eq!(*registry.get(7).unwrap(), 2);
        assert_eq!(*registry.remove(RegistryKind::Partial, 7).unwrap(), 2);
        assert_eq!(*registry.get(7).unwrap(), 4);
    }

    #[test]
    fn kind_specific_lookup_does_not_fall_back() {
        let registry = IndexRegistry::new();
        registry.insert(RegistryKind::Partial, 7, 2, false).unwrap();
        registry
            .insert(RegistryKind::Complete, 7, 4, false)
            .unwrap();

        assert_eq!(*registry.get_from(RegistryKind::Complete, 7).unwrap(), 4);
        registry.remove(RegistryKind::Complete, 7);
        assert!(registry.get_from(RegistryKind::Complete, 7).is_none());
        assert_eq!(*registry.get(7).unwrap(), 2);
    }

    #[test]
    fn leases_and_snapshots_keep_removed_values_alive() {
        let counter = Arc::new(AtomicUsize::new(0));
        let drops = Arc::new(DropProbe(Arc::clone(&counter)));
        let registry = IndexRegistry::new();
        registry
            .insert(RegistryKind::Complete, 1, Arc::clone(&drops), false)
            .unwrap();
        let lease = registry.get(1).unwrap();
        let snapshot = registry.snapshot(RegistryKind::Complete);

        assert!(registry.remove(RegistryKind::Complete, 1).is_some());
        drop(registry.drain());
        assert_eq!(counter.load(Ordering::Relaxed), 0);
        assert_eq!(snapshot.len(), 1);
        assert!(Arc::ptr_eq(&lease, &snapshot.get(0).unwrap()));

        drop(snapshot);
        assert_eq!(counter.load(Ordering::Relaxed), 0);
        drop(lease);
        assert_eq!(counter.load(Ordering::Relaxed), 0);
        drop(drops);
        assert_eq!(counter.load(Ordering::Relaxed), 1);
    }

    #[test]
    fn host_is_released_once_after_the_last_shared_lease() {
        static RELEASES: AtomicUsize = AtomicUsize::new(0);
        fn release(host: usize) {
            assert_eq!(host, 42);
            RELEASES.fetch_add(1, Ordering::SeqCst);
        }

        let registry = IndexRegistry::new();
        let lease = Arc::new(HostLease::new(42, release));
        registry
            .insert_shared(RegistryKind::Partial, 1, Arc::clone(&lease), false)
            .unwrap();
        registry
            .insert_shared(RegistryKind::Partial, 2, Arc::clone(&lease), false)
            .unwrap();
        let found = registry.find(|candidate| candidate.host() == 42).unwrap();
        assert!(Arc::ptr_eq(&lease, &found));

        registry.remove(RegistryKind::Partial, 1);
        drop(found);
        drop(lease);
        assert_eq!(RELEASES.load(Ordering::SeqCst), 0);
        registry.remove(RegistryKind::Partial, 2);
        assert_eq!(RELEASES.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn snapshots_are_stable_and_ordered() {
        let registry = IndexRegistry::new();
        registry
            .insert(RegistryKind::Partial, 9, 90, false)
            .unwrap();
        registry
            .insert(RegistryKind::Partial, 3, 30, false)
            .unwrap();
        let snapshot = registry.snapshot(RegistryKind::Partial);

        registry.insert(RegistryKind::Partial, 3, 31, true).unwrap();
        registry.remove(RegistryKind::Partial, 9);

        assert_eq!(registry.len(RegistryKind::Partial), 1);
        assert_eq!(*registry.get(3).unwrap(), 31);
        assert_eq!(snapshot.len(), 2);
        assert_eq!(snapshot.tablet_id(0), Some(3));
        assert_eq!(snapshot.tablet_id(1), Some(9));
        assert_eq!(*snapshot.get(0).unwrap(), 30);
        assert_eq!(*snapshot.get(1).unwrap(), 90);
    }
}
