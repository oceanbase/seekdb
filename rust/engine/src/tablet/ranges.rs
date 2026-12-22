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

//! Monotonically leased positive IDs. The durable namespace and its limit
//! belong to the caller. Only a range refill consults persistent state.
use std::{
    hash::{DefaultHasher, Hash, Hasher},
    num::NonZeroU64,
    ops::Range,
    sync::{
        atomic::{AtomicU64, Ordering},
        Mutex,
    },
    thread,
};

use super::Error;

const BLOCK: u64 = 1024;
const MAX_SHARDS: usize = 128;

thread_local! {
    // Immutable per-thread routing hint, shared by all allocator namespaces.
    static ROUTE: usize = {
        let mut hash = DefaultHasher::new();
        thread::current().id().hash(&mut hash);
        hash.finish() as usize
    };
}

#[derive(Default)]
#[repr(align(128))]
struct Shard {
    next: AtomicU64,
    end: AtomicU64,
}

impl Shard {
    fn take(&self, count: u64) -> Option<Range<u64>> {
        let mut next = self.next.load(Ordering::Relaxed);
        loop {
            let through = next.checked_add(count)?;
            if through > self.end.load(Ordering::Acquire) {
                return None;
            }
            match self.next.compare_exchange_weak(
                next,
                through,
                Ordering::Relaxed,
                Ordering::Relaxed,
            ) {
                Ok(_) => return Some(next..through),
                Err(actual) => next = actual,
            }
        }
    }

    fn publish(&self, block: Range<u64>) {
        // Refillers are serialized. Every new start is >= the previous end.
        // A reader combining an old cursor with the new limit fails its CAS
        // because the cursor has already advanced before the release store.
        self.next.store(block.start, Ordering::Relaxed);
        self.end.store(block.end, Ordering::Release);
    }
}

pub(super) struct RangeAllocator {
    shards: Box<[Shard]>,
    available: Mutex<Range<u64>>,
}

impl RangeAllocator {
    pub(super) fn new() -> Self {
        let cpus = thread::available_parallelism().map_or(1, |n| n.get());
        Self::with_shards(cpus.min(MAX_SHARDS))
    }

    fn with_shards(count: usize) -> Self {
        Self {
            shards: (0..count).map(|_| Shard::default()).collect(),
            available: Mutex::new(1..1),
        }
    }

    /// Publish an imported high-water mark after it is durable. Refillers
    /// cannot race the barrier and a concurrent fast reservation linearizes at
    /// its CAS, either before this shard's fetch_max or above the new floor.
    pub(super) fn advance(
        &self,
        floor: u64,
        persist: impl FnOnce() -> Result<(), Error>,
    ) -> Result<(), Error> {
        let mut pool = self
            .available
            .lock()
            .map_err(|_| crate::kv::Error::Poisoned)?;
        persist()?;
        for shard in &self.shards {
            shard.next.fetch_max(floor, Ordering::Relaxed);
        }
        pool.start = pool.start.max(floor);
        pool.end = pool.end.max(floor);
        Ok(())
    }

    pub(super) fn reserve(
        &self,
        count: NonZeroU64,
        lease: impl FnOnce(u64) -> Result<Range<u64>, Error>,
    ) -> Result<Range<u64>, Error> {
        let shard = &self.shards[ROUTE.with(|&index| index) % self.shards.len()];
        let count = count.get();
        if let Some(ids) = shard.take(count) {
            return Ok(ids);
        }

        let mut pool = self
            .available
            .lock()
            .map_err(|_| crate::kv::Error::Poisoned)?;
        if let Some(ids) = shard.take(count) {
            return Ok(ids);
        }
        if pool.end - pool.start < count {
            let new = lease(count)?;
            if new.start < pool.end || new.end.checked_sub(new.start).is_none_or(|n| n < count) {
                return Err(Error::Corrupt);
            }
            *pool = new;
        }
        let start = pool.start;
        let through = start + count;
        pool.start = through;
        // A large batch takes a full slice without replacing a partially used shard.
        if count < BLOCK {
            let limit = start.saturating_add(BLOCK).min(pool.end);
            shard.publish(through..limit);
            pool.start = limit;
        }
        Ok(start..through)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn concurrent_batches_never_overlap_even_when_threads_share_one_shard() {
        for shards in [1, 3, 16] {
            let allocator = RangeAllocator::with_shards(shards);
            let high_water = AtomicU64::new(1);
            let lease = |n: u64| {
                let width = n.max(BLOCK * 4);
                let start = high_water.fetch_add(width, Ordering::Relaxed);
                Ok(start..start + width)
            };
            let mut batches = thread::scope(|scope| {
                let handles = (0..12)
                    .map(|i| {
                        let worker = &allocator;
                        scope.spawn(move || {
                            let mut ranges = Vec::new();
                            for step in 0..8000 {
                                let count = match (step + i) % 127 {
                                    1 => BLOCK - 1,
                                    2 => BLOCK,
                                    3 => 8 * BLOCK + 1,
                                    4 => 9,
                                    _ => 1,
                                };
                                let ids = worker
                                    .reserve(NonZeroU64::new(count).unwrap(), lease)
                                    .unwrap();
                                assert_eq!(ids.end - ids.start, count);
                                ranges.push(ids);
                            }
                            ranges
                        })
                    })
                    .collect::<Vec<_>>();
                handles
                    .into_iter()
                    .flat_map(|w| w.join().unwrap())
                    .collect::<Vec<_>>()
            });
            batches.sort_unstable_by_key(|range| range.start);
            assert_eq!(batches[0].start, 1);
            assert!(batches.windows(2).all(|w| w[0].end <= w[1].start));
            assert!(batches.last().unwrap().end <= high_water.into_inner());
        }
    }

    #[test]
    fn advance_skips_cached_ranges_and_cannot_rewind() {
        let ids = RangeAllocator::with_shards(4);
        let take = || {
            ids.reserve(NonZeroU64::MIN, |_| unreachable!())
                .unwrap()
                .start
        };
        assert_eq!(ids.reserve(NonZeroU64::MIN, |_| Ok(1..8193)).unwrap(), 1..2);
        assert!(ids.advance(1024, || Err(Error::DeadlineExpired)).is_err());
        assert_eq!(take(), 2);
        ids.advance(100, || Ok(())).unwrap();
        assert_eq!(take(), 100);
        ids.advance(1, || Ok(())).unwrap();
        assert_eq!(take(), 101);
        ids.advance(4096, || Ok(())).unwrap();
        assert_eq!(take(), 4096);
        ids.advance(10_000, || Ok(())).unwrap();
        assert!(ids.reserve(NonZeroU64::MIN, |_| Ok(8193..11_000)).is_err());
        assert_eq!(
            ids.reserve(NonZeroU64::MIN, |_| Ok(10_000..11_000))
                .unwrap(),
            10_000..10_001
        );
    }

    #[test]
    fn failure_cannot_publish_a_lease_or_consume_the_previous_tail() {
        let ids = RangeAllocator::with_shards(1);
        assert!(ids
            .reserve(NonZeroU64::MIN, |_| Err(Error::DeadlineExpired))
            .is_err());
        assert_eq!(ids.reserve(NonZeroU64::MIN, |_| Ok(1..4)).unwrap(), 1..2);
        assert!(ids
            .reserve(NonZeroU64::new(10).unwrap(), |_| Err(
                Error::DeadlineExpired
            ))
            .is_err());
        assert_eq!(
            ids.reserve(NonZeroU64::new(2).unwrap(), |_| unreachable!())
                .unwrap(),
            2..4
        );
        assert!(ids.reserve(NonZeroU64::MIN, |_| Ok(2..6)).is_err());
        assert!(ids
            .reserve(NonZeroU64::new(2).unwrap(), |_| Ok(4..5))
            .is_err());
        assert_eq!(
            ids.reserve(NonZeroU64::MIN, |_| Ok(42..52)).unwrap(),
            42..43
        );
    }
}

#[cfg(feature = "test-support")]
impl super::TabletStore {
    pub(crate) fn hidden_id_footprint(&self) -> (usize, usize) {
        use std::mem::size_of_val;
        let allocator = &self.hidden_ids;
        let bytes = size_of_val(allocator) + size_of_val(&*allocator.shards);
        (allocator.shards.len(), bytes)
    }
}
