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

use crate::tablet::Error;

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

#[repr(align(128))]
struct Shard(Cursor);

#[derive(Default)]
struct Cursor {
    next: AtomicU64,
    end: AtomicU64,
}

impl Cursor {
    fn take(&self, count: u64, limit: u64) -> Option<Range<u64>> {
        let mut next = self.next.load(Ordering::Relaxed);
        loop {
            let through = next.checked_add(count)?;
            if through > limit || through > self.end.load(Ordering::Acquire) {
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
        // Refillers are serialized. The next unissued ID never retreats.
        // A reader combining an old cursor with the new limit fails its CAS
        // because the cursor has already advanced before the release store.
        self.next.store(block.start, Ordering::Relaxed);
        self.end.store(block.end, Ordering::Release);
    }
}

/// One monotonic cursor per catalog. A refill may extend a partially consumed
/// lease in place to keep an allocation contiguous across the durable boundary.
pub(super) struct OidAllocator {
    cursor: Cursor,
    refill: Mutex<()>,
}

impl OidAllocator {
    pub(super) fn new() -> Self {
        Self {
            cursor: Cursor::default(),
            refill: Mutex::new(()),
        }
    }

    /// The first lease receives (minimum, 0, 0). Subsequent leases receive
    /// (minimum, next, cached_end). Return the entire usable range including
    /// the cached tail, or a fresh range if the durable frontier has advanced.
    #[inline]
    pub(super) fn reserve(
        &self,
        count: NonZeroU64,
        exclusive_end: u64,
        lease: impl FnOnce(u64, u64, u64) -> Result<Option<Range<u64>>, Error>,
    ) -> Result<Option<Range<u64>>, Error> {
        let count = count.get();
        if let Some(ids) = self.cursor.take(count, exclusive_end) {
            return Ok(Some(ids));
        }
        self.reserve_slow(count, exclusive_end, lease)
    }

    // Keep mutex setup and the persistence callback out of the hit path.
    #[inline(never)]
    fn reserve_slow(
        &self,
        count: u64,
        exclusive_end: u64,
        lease: impl FnOnce(u64, u64, u64) -> Result<Option<Range<u64>>, Error>,
    ) -> Result<Option<Range<u64>>, Error> {
        let _guard = self.refill.lock().map_err(|_| crate::kv::Error::Poisoned)?;
        if let Some(ids) = self.cursor.take(count, exclusive_end) {
            return Ok(Some(ids));
        }

        // Only a refiller may replace the cached end. It must also exclude
        // smaller reservations from the tail while the lease is in flight.
        // No positive count fits at MAX, so every fast-path CAS now fails.
        let next = self.cursor.next.swap(u64::MAX, Ordering::Relaxed);
        let end = self.cursor.end.load(Ordering::Relaxed);
        let result = if next.checked_add(count).is_none_or(|n| n > exclusive_end) {
            Ok(None)
        } else {
            lease(count, next, end)
        };
        match result {
            Ok(Some(block))
                if block.start > 0
                    && (block.start == next || block.start >= end)
                    && block.end <= exclusive_end
                    && block
                        .end
                        .checked_sub(block.start)
                        .is_some_and(|n| n >= count) =>
            {
                let through = block.start + count;
                self.cursor.publish(through..block.end);
                Ok(Some(block.start..through))
            }
            other => {
                self.cursor.next.store(next, Ordering::Relaxed);
                match other {
                    Ok(Some(_)) => Err(Error::Corrupt),
                    _ => other,
                }
            }
        }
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
            shards: (0..count).map(|_| Shard(Cursor::default())).collect(),
            available: Mutex::new(1..1),
        }
    }

    #[cfg(feature = "test-support")]
    pub(super) fn footprint(&self) -> (usize, usize) {
        (
            self.shards.len(),
            size_of_val(self) + size_of_val(&*self.shards),
        )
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
            shard.0.next.fetch_max(floor, Ordering::Relaxed);
        }
        pool.start = pool.start.max(floor);
        pool.end = pool.end.max(floor);
        Ok(())
    }

    #[inline]
    pub(super) fn reserve(
        &self,
        count: NonZeroU64,
        lease: impl FnOnce(u64) -> Result<Range<u64>, Error>,
    ) -> Result<Range<u64>, Error> {
        let shard = &self.shards[ROUTE.with(|&index| index) % self.shards.len()].0;
        let count = count.get();
        if let Some(ids) = shard.take(count, u64::MAX) {
            return Ok(ids);
        }
        self.reserve_slow(shard, count, lease)
    }

    // Keep mutex setup and the persistence callback out of the hit path.
    #[inline(never)]
    fn reserve_slow(
        &self,
        shard: &Cursor,
        count: u64,
        lease: impl FnOnce(u64) -> Result<Range<u64>, Error>,
    ) -> Result<Range<u64>, Error> {
        let mut pool = self
            .available
            .lock()
            .map_err(|_| crate::kv::Error::Poisoned)?;
        if let Some(ids) = shard.take(count, u64::MAX) {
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
