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

use crate::runtime::{HostLease, RegistryError};
use std::collections::HashMap;
use std::sync::{Arc, Mutex, PoisonError, RwLock};

pub(crate) struct BuildHelperRegistry {
    entries: RwLock<HashMap<(u64, u64), Arc<HostLease>>>,
}

impl BuildHelperRegistry {
    pub(crate) fn new() -> Self {
        Self {
            entries: RwLock::new(HashMap::new()),
        }
    }

    pub(crate) fn insert(
        &self,
        tablet_id: u64,
        context_id: u64,
        helper: Arc<HostLease>,
        overwrite: bool,
    ) -> Result<(), RegistryError> {
        let previous = {
            let mut entries = self.entries.write().unwrap_or_else(PoisonError::into_inner);
            if !overwrite && entries.contains_key(&(tablet_id, context_id)) {
                return Err(RegistryError::AlreadyExists);
            }
            entries.insert((tablet_id, context_id), helper)
        };
        drop(previous);
        Ok(())
    }

    pub(crate) fn get(&self, tablet_id: u64, context_id: u64) -> Option<Arc<HostLease>> {
        self.entries
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .get(&(tablet_id, context_id))
            .cloned()
    }

    pub(crate) fn remove(&self, tablet_id: u64, context_id: u64) -> Option<Arc<HostLease>> {
        self.entries
            .write()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(&(tablet_id, context_id))
    }

    pub(crate) fn drain(&self) -> Vec<Arc<HostLease>> {
        std::mem::take(&mut *self.entries.write().unwrap_or_else(PoisonError::into_inner))
            .into_values()
            .collect()
    }
}

enum Initialization {
    New,
    Ready,
    Failed(i32),
}

pub struct VectorBuildHelper {
    initialization: Mutex<Initialization>,
}

impl VectorBuildHelper {
    pub(crate) fn new() -> Self {
        Self {
            initialization: Mutex::new(Initialization::New),
        }
    }

    pub(crate) fn initialize_with(&self, initialize: impl FnOnce() -> i32) -> i32 {
        let mut initialization = self
            .initialization
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        match &*initialization {
            Initialization::Ready => return 0,
            Initialization::Failed(code) => return *code,
            Initialization::New => {}
        }
        let code = initialize();
        *initialization = if code == 0 {
            Initialization::Ready
        } else {
            Initialization::Failed(code)
        };
        code
    }

    pub(crate) fn initialized(&self) -> bool {
        matches!(
            &*self
                .initialization
                .lock()
                .unwrap_or_else(PoisonError::into_inner),
            Initialization::Ready
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicI32, AtomicUsize, Ordering};

    #[test]
    fn initialization_is_idempotent_and_failures_are_sticky() {
        let helper = VectorBuildHelper::new();
        let calls = AtomicUsize::new(0);
        let result = AtomicI32::new(17);
        let initialize = || {
            calls.fetch_add(1, Ordering::SeqCst);
            result.load(Ordering::SeqCst)
        };

        assert_eq!(helper.initialize_with(initialize), 17);
        assert_eq!(helper.initialize_with(initialize), 17);
        assert_eq!(calls.load(Ordering::SeqCst), 1);

        let ready = VectorBuildHelper::new();
        result.store(0, Ordering::SeqCst);
        assert_eq!(ready.initialize_with(initialize), 0);
        result.store(23, Ordering::SeqCst);
        assert_eq!(ready.initialize_with(initialize), 0);
        assert_eq!(calls.load(Ordering::SeqCst), 2);
    }

    #[test]
    fn concurrent_initialization_runs_the_host_once() {
        let helper = Arc::new(VectorBuildHelper::new());
        let calls = Arc::new(AtomicUsize::new(0));
        let mut workers = Vec::new();
        for _ in 0..8 {
            let helper = Arc::clone(&helper);
            let calls = Arc::clone(&calls);
            workers.push(std::thread::spawn(move || {
                helper.initialize_with(|| {
                    calls.fetch_add(1, Ordering::SeqCst);
                    0
                })
            }));
        }
        for worker in workers {
            assert_eq!(worker.join().unwrap(), 0);
        }
        assert_eq!(calls.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn registry_distinguishes_contexts_and_releases_removed_entries() {
        static RELEASES: AtomicUsize = AtomicUsize::new(0);
        fn release(_: usize) {
            RELEASES.fetch_add(1, Ordering::SeqCst);
        }

        let registry = BuildHelperRegistry::new();
        registry
            .insert(7, 1, Arc::new(HostLease::new(11, release)), false)
            .unwrap();
        registry
            .insert(7, 2, Arc::new(HostLease::new(12, release)), false)
            .unwrap();
        let lease = registry.get(7, 1).unwrap();
        assert_eq!(
            registry.insert(7, 1, Arc::new(HostLease::new(13, release)), false),
            Err(RegistryError::AlreadyExists)
        );
        assert_eq!(RELEASES.load(Ordering::SeqCst), 1);

        registry.remove(7, 1);
        assert_eq!(RELEASES.load(Ordering::SeqCst), 1);
        drop(lease);
        assert_eq!(RELEASES.load(Ordering::SeqCst), 2);
        drop(registry.drain());
        assert_eq!(RELEASES.load(Ordering::SeqCst), 3);
    }
}
