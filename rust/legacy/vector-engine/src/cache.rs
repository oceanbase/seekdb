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

use crate::{Error, MemoryBudget, Reservation, Result};
use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, AtomicU8, AtomicUsize, Ordering};
use std::sync::{Arc, PoisonError, RwLock};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum CacheRegistryError {
    AlreadyExists,
}

pub type CacheLease<T> = Arc<T>;

pub struct IvfCacheRegistry<T> {
    entries: RwLock<HashMap<u64, CacheLease<T>>>,
}

impl<T> IvfCacheRegistry<T> {
    pub fn new() -> Self {
        Self {
            entries: RwLock::new(HashMap::new()),
        }
    }

    pub fn insert(&self, tablet_id: u64, value: T) -> std::result::Result<(), CacheRegistryError> {
        let value = Arc::new(value);
        let mut entries = self.entries.write().unwrap_or_else(PoisonError::into_inner);
        if entries.contains_key(&tablet_id) {
            return Err(CacheRegistryError::AlreadyExists);
        }
        entries.insert(tablet_id, value);
        Ok(())
    }

    pub fn get(&self, tablet_id: u64) -> Option<CacheLease<T>> {
        self.entries
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .get(&tablet_id)
            .cloned()
    }

    pub fn remove(&self, tablet_id: u64) -> Option<CacheLease<T>> {
        self.entries
            .write()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(&tablet_id)
    }

    pub fn clear(&self) {
        let removed = {
            let mut entries = self.entries.write().unwrap_or_else(PoisonError::into_inner);
            entries.drain().map(|(_, value)| value).collect::<Vec<_>>()
        };
        drop(removed);
    }

    pub fn tablet_ids(&self) -> Vec<u64> {
        let entries = self.entries.read().unwrap_or_else(PoisonError::into_inner);
        let mut tablet_ids = entries.keys().copied().collect::<Vec<_>>();
        tablet_ids.sort_unstable();
        tablet_ids
    }

    #[cfg(test)]
    fn len(&self) -> usize {
        self.entries
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .len()
    }
}

impl<T> Default for IvfCacheRegistry<T> {
    fn default() -> Self {
        Self::new()
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum CacheKind {
    Centroid,
    PqCentroid,
    PqPrecomputeTable,
}

#[derive(Clone, Copy, Debug)]
pub struct CacheConfig {
    pub kind: CacheKind,
    pub lists: usize,
    pub dim: usize,
    pub subspaces: usize,
    pub nbits: u32,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[repr(u8)]
pub enum CacheStatus {
    Idle = 0,
    Writing = 1,
    Completed = 2,
}

#[derive(Debug)]
pub struct IvfCentroidCache {
    values: Vec<f32>,
    reservation: Reservation,
    capacity: usize,
    vector_dim: usize,
    lists: usize,
    count: AtomicUsize,
    center_prefix: AtomicU64,
    status: AtomicU8,
}

impl IvfCentroidCache {
    pub fn new(config: CacheConfig, host_bytes: u64, budget: MemoryBudget) -> Result<Self> {
        let (capacity, vector_dim, lists, value_count) = layout(config)?;
        let data_bytes = (value_count * std::mem::size_of::<f32>()) as u64;
        let reservation = budget.reserve(
            data_bytes
                .checked_add(host_bytes)
                .ok_or(Error::OutOfMemory)?,
        )?;
        let mut values = Vec::new();
        values
            .try_reserve_exact(value_count)
            .map_err(|_| Error::OutOfMemory)?;
        values.resize(value_count, 0.0);
        Ok(Self {
            values,
            reservation,
            capacity,
            vector_dim,
            lists,
            count: AtomicUsize::new(0),
            center_prefix: AtomicU64::new(0),
            status: AtomicU8::new(CacheStatus::Idle as u8),
        })
    }

    pub fn capacity(&self) -> usize {
        self.capacity
    }

    pub fn vector_dim(&self) -> usize {
        self.vector_dim
    }

    pub fn lists(&self) -> usize {
        self.lists
    }

    pub fn count(&self) -> usize {
        self.count.load(Ordering::Acquire)
    }

    pub fn is_full(&self) -> bool {
        self.count() == self.capacity
    }

    pub fn memory_used(&self) -> u64 {
        self.reservation.bytes()
    }

    pub fn values(&self) -> &[f32] {
        &self.values
    }

    pub fn centroid(&self, index: usize) -> Result<&[f32]> {
        if self.status() != CacheStatus::Completed {
            return Err(Error::InvalidState("centroid cache is not completed"));
        }
        let start = index
            .checked_mul(self.vector_dim)
            .filter(|_| index < self.capacity)
            .ok_or(Error::InvalidConfiguration("centroid index out of bounds"))?;
        Ok(&self.values[start..start + self.vector_dim])
    }

    pub fn write(&mut self, index: usize, centroid: &[f32]) -> Result<()> {
        if index >= self.capacity {
            return Err(Error::IndexOutOfBounds);
        }
        if centroid.len() != self.vector_dim {
            return Err(Error::DimensionMismatch {
                expected: self.vector_dim,
                actual: centroid.len(),
            });
        }
        let start = index * self.vector_dim;
        self.values[start..start + self.vector_dim].copy_from_slice(centroid);
        self.count.fetch_add(1, Ordering::AcqRel);
        Ok(())
    }

    pub fn reuse(&mut self) {
        self.values.fill(0.0);
        self.count.store(0, Ordering::Release);
        self.center_prefix.store(0, Ordering::Release);
        self.status
            .store(CacheStatus::Idle as u8, Ordering::Release);
    }

    pub fn status(&self) -> CacheStatus {
        match self.status.load(Ordering::Acquire) {
            1 => CacheStatus::Writing,
            2 => CacheStatus::Completed,
            _ => CacheStatus::Idle,
        }
    }

    pub fn set_writing_if_idle(&self) -> bool {
        self.status
            .compare_exchange(
                CacheStatus::Idle as u8,
                CacheStatus::Writing as u8,
                Ordering::AcqRel,
                Ordering::Acquire,
            )
            .is_ok()
    }

    pub fn set_completed(&self) {
        self.status
            .store(CacheStatus::Completed as u8, Ordering::Release);
    }

    pub fn set_idle(&self) {
        self.status
            .store(CacheStatus::Idle as u8, Ordering::Release);
    }

    pub fn center_prefix(&self) -> u64 {
        self.center_prefix.load(Ordering::Acquire)
    }

    pub fn set_center_prefix(&self, center_prefix: u64) {
        self.center_prefix.store(center_prefix, Ordering::Release);
    }
}

fn layout(config: CacheConfig) -> Result<(usize, usize, usize, usize)> {
    if config.lists == 0 || config.dim == 0 {
        return Err(Error::InvalidConfiguration("empty IVF cache"));
    }
    let checked_values = |count: usize| {
        count
            .checked_mul(std::mem::size_of::<f32>())
            .filter(|bytes| *bytes <= u64::MAX as usize)
            .map(|_| count)
            .ok_or(Error::OutOfMemory)
    };
    match config.kind {
        CacheKind::Centroid => {
            let values = config
                .lists
                .checked_mul(config.dim)
                .ok_or(Error::OutOfMemory)?;
            Ok((
                config.lists,
                config.dim,
                config.lists,
                checked_values(values)?,
            ))
        }
        CacheKind::PqCentroid => {
            if config.subspaces == 0 || !config.dim.is_multiple_of(config.subspaces) {
                return Err(Error::InvalidConfiguration("invalid PQ subspaces"));
            }
            let lists = 1usize
                .checked_shl(config.nbits)
                .ok_or(Error::InvalidConfiguration("invalid PQ nbits"))?;
            let capacity = lists
                .checked_mul(config.subspaces)
                .ok_or(Error::OutOfMemory)?;
            let values = lists.checked_mul(config.dim).ok_or(Error::OutOfMemory)?;
            Ok((
                capacity,
                config.dim / config.subspaces,
                lists,
                checked_values(values)?,
            ))
        }
        CacheKind::PqPrecomputeTable => {
            if config.subspaces == 0 {
                return Err(Error::InvalidConfiguration("invalid PQ subspaces"));
            }
            let ksub = 1usize
                .checked_shl(config.nbits)
                .ok_or(Error::InvalidConfiguration("invalid PQ nbits"))?;
            let capacity = config
                .lists
                .checked_mul(config.subspaces)
                .and_then(|count| count.checked_mul(ksub))
                .ok_or(Error::OutOfMemory)?;
            Ok((capacity, 1, 1, checked_values(capacity)?))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Barrier;

    struct DropProbe(Arc<AtomicUsize>);

    impl Drop for DropProbe {
        fn drop(&mut self) {
            self.0.fetch_add(1, Ordering::SeqCst);
        }
    }

    #[test]
    fn removed_cache_survives_until_its_last_lease() {
        let drops = Arc::new(AtomicUsize::new(0));
        let registry = IvfCacheRegistry::new();
        registry.insert(7, DropProbe(Arc::clone(&drops))).unwrap();
        let lease = registry.get(7).unwrap();

        let removed = registry.remove(7).unwrap();
        assert!(Arc::ptr_eq(&lease, &removed));
        assert_eq!(drops.load(Ordering::SeqCst), 0);
        drop(removed);
        assert_eq!(drops.load(Ordering::SeqCst), 0);

        registry.insert(9, DropProbe(Arc::clone(&drops))).unwrap();
        let surviving_lease = registry.get(9).unwrap();
        registry.clear();
        assert_eq!(registry.len(), 0);
        assert_eq!(drops.load(Ordering::SeqCst), 0);
        drop(surviving_lease);
        assert_eq!(drops.load(Ordering::SeqCst), 1);

        drop(lease);
        assert_eq!(drops.load(Ordering::SeqCst), 2);
    }

    #[test]
    fn concurrent_creation_publishes_one_cache_and_releases_losers() {
        const THREADS: usize = 8;
        let registry = Arc::new(IvfCacheRegistry::new());
        let barrier = Arc::new(Barrier::new(THREADS));
        let drops = Arc::new(AtomicUsize::new(0));
        let winners = Arc::new(AtomicUsize::new(0));
        let threads = (0..THREADS)
            .map(|_| {
                let registry = Arc::clone(&registry);
                let barrier = Arc::clone(&barrier);
                let drops = Arc::clone(&drops);
                let winners = Arc::clone(&winners);
                std::thread::spawn(move || {
                    barrier.wait();
                    if registry.insert(7, DropProbe(drops)).is_ok() {
                        winners.fetch_add(1, Ordering::SeqCst);
                    }
                })
            })
            .collect::<Vec<_>>();
        for thread in threads {
            thread.join().unwrap();
        }

        assert_eq!(winners.load(Ordering::SeqCst), 1);
        assert_eq!(drops.load(Ordering::SeqCst), THREADS - 1);
        assert_eq!(registry.len(), 1);
        drop(registry.remove(7));
        assert_eq!(drops.load(Ordering::SeqCst), THREADS);
    }
}
