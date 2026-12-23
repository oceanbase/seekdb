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

    #[cfg(any(test, feature = "test-support"))]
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
        assert!(ids.reserve(NonZeroU64::MIN, |_| Ok(3..6)).is_err());
        assert!(ids
            .reserve(NonZeroU64::new(2).unwrap(), |_| Ok(4..5))
            .is_err());
        assert_eq!(
            ids.reserve(NonZeroU64::MIN, |_| Ok(42..52)).unwrap(),
            42..43
        );
    }

    #[test]
    fn oid_refill_is_contiguous_and_rejects_invalid_leases() {
        let ids = OidAllocator::new();
        let first = ids.reserve(NonZeroU64::MIN, 24, |min, next, end| {
            assert_eq!((min, next, end), (1, 0, 0));
            Ok(Some(10..16))
        });
        assert_eq!(first.unwrap(), Some(10..11));
        let large = NonZeroU64::new(6).unwrap();
        for result in [
            Err(Error::DeadlineExpired),
            Ok(None),
            Ok(Some(9..17)),
            Ok(Some(13..21)),
            Ok(Some(11..16)),
            Ok(Some(11..25)),
        ] {
            let unavailable = matches!(result, Ok(None));
            let got = ids.reserve(large, 24, |min, next, end| {
                assert_eq!((min, next, end), (6, 11, 16));
                result
            });
            if unavailable {
                assert_eq!(got.unwrap(), None);
            } else {
                assert!(got.is_err());
            }
        }
        let got = ids.reserve(large, 24, |min, next, end| {
            assert_eq!((min, next, end), (6, 11, 16));
            Ok(Some(next..21))
        });
        assert_eq!(got.unwrap(), Some(11..17));
        assert_eq!(
            ids.reserve(NonZeroU64::MIN, 17, |_, _, _| unreachable!())
                .unwrap(),
            None
        );
        assert_eq!(
            ids.reserve(NonZeroU64::MIN, 18, |_, _, _| unreachable!())
                .unwrap(),
            Some(17..18)
        );
        assert_eq!(
            ids.reserve(large, 32, |_, _, _| Ok(Some(23..32))).unwrap(),
            Some(23..29)
        );
    }

    #[test]
    fn final_lease_stops_at_the_exclusive_end_without_wraparound() {
        let end = u64::MAX;
        let initial = end - 3;
        let one = NonZeroU64::MIN;
        let two = NonZeroU64::new(2).unwrap();
        let three = NonZeroU64::new(3).unwrap();
        let oids = OidAllocator::new();
        assert_eq!(
            oids.reserve(one, end, |_, _, _| Ok(Some(initial..end)))
                .unwrap(),
            Some(initial..initial + 1)
        );
        assert_eq!(
            oids.reserve(three, end, |_, _, _| unreachable!()).unwrap(),
            None
        );
        assert_eq!(
            oids.reserve(two, end, |_, _, _| unreachable!()).unwrap(),
            Some(initial + 1..end)
        );
        assert_eq!(
            oids.reserve(one, end, |_, _, _| unreachable!()).unwrap(),
            None
        );
        let rows = RangeAllocator::new();
        assert_eq!(
            rows.reserve(one, |_| Ok(initial..end)).unwrap(),
            initial..initial + 1
        );
        assert!(rows.reserve(three, |_| Err(Error::RowIdExhausted)).is_err());
        assert_eq!(
            rows.reserve(two, |_| unreachable!()).unwrap(),
            initial + 1..end
        );
        assert!(rows.reserve(one, |_| Err(Error::RowIdExhausted)).is_err());
    }

    #[test]
    fn contended_oid_refills_do_not_skip_or_reissue_a_tail() {
        let ids = OidAllocator::new();
        let durable = AtomicU64::new(1);
        let mut allocations = thread::scope(|scope| {
            let handles = (0..12)
                .map(|worker| {
                    let ids = &ids;
                    let durable = &durable;
                    scope.spawn(move || {
                        (0..4096)
                            .map(|i| {
                                let n = [1, 1, 2, 9, 1, 17, 1, 33][(i + worker) % 8];
                                let batch = ids
                                    .reserve(
                                        NonZeroU64::new(n).unwrap(),
                                        u64::MAX,
                                        |min, next, end| {
                                            let frontier = durable.load(Ordering::Relaxed);
                                            assert_eq!(frontier, end.max(1));
                                            thread::yield_now();
                                            let next = next.max(1);
                                            let through = (frontier + 32).max(next + min);
                                            durable.store(through, Ordering::Relaxed);
                                            Ok(Some(next..through))
                                        },
                                    )
                                    .unwrap()
                                    .unwrap();
                                assert_eq!(batch.end - batch.start, n);
                                batch
                            })
                            .collect::<Vec<_>>()
                    })
                })
                .collect::<Vec<_>>();
            handles
                .into_iter()
                .flat_map(|worker| worker.join().unwrap())
                .collect::<Vec<_>>()
        });
        allocations.sort_unstable_by_key(|batch| batch.start);
        assert_eq!(allocations[0].start, 1);
        assert!(allocations.windows(2).all(|w| w[0].end == w[1].start));
        assert!(allocations.last().unwrap().end <= durable.into_inner());
    }

    #[test]
    fn row_id_memory_depends_on_cpu_count_not_the_number_of_borrowers() {
        let ids = RangeAllocator::new();
        let (shards, bytes) = ids.footprint();
        assert!((1..=MAX_SHARDS).contains(&shards));
        assert!(bytes <= 128 * shards + 128);
        let durable = AtomicU64::new(1);
        for _ in 0..100_000 {
            let batch = ids
                .reserve(NonZeroU64::MIN, |_| {
                    let start = durable.fetch_add(65536, Ordering::Relaxed);
                    Ok(start..start + 65536)
                })
                .unwrap();
            assert!(batch.end <= durable.load(Ordering::Relaxed));
        }
        assert_eq!(ids.footprint(), (shards, bytes));
    }

    /// Pure allocator cost, including the refill protocol but no disk or WAL.
    #[test]
    #[ignore = "run --release -- --ignored --nocapture on a quiet host"]
    fn benchmark_database_ranges() {
        use std::{hint::black_box, sync::Barrier, time::Instant};

        fn bench(
            kind: &str,
            threads: usize,
            count: NonZeroU64,
            reserve: impl Fn(NonZeroU64) -> Range<u64> + Sync,
        ) {
            const CALLS: usize = 1_000_000;
            let barrier = Barrier::new(threads + 1);
            let elapsed = thread::scope(|scope| {
                for _ in 0..threads {
                    scope.spawn(|| {
                        barrier.wait();
                        for _ in 0..CALLS / threads {
                            let ids = reserve(count);
                            black_box(ids);
                        }
                    });
                }
                let start = Instant::now();
                barrier.wait();
                start
            })
            .elapsed();
            let nanos = elapsed.as_nanos() as f64 / (CALLS / threads * threads) as f64;
            println!(
                "{kind} threads={threads} batch={count} {nanos:.2} ns/call {:.3} ns/id",
                nanos / count.get() as f64
            );
        }
        for threads in [1, 8] {
            for width in [1, 256] {
                let count = NonZeroU64::new(width).unwrap();
                let rows = RangeAllocator::new();
                let durable = AtomicU64::new(1);
                bench("rowid", threads, count, |n| {
                    rows.reserve(n, |_| {
                        let start = durable.fetch_add(65536, Ordering::Relaxed);
                        Ok(start..start + 65536)
                    })
                    .unwrap()
                });
                let oids = OidAllocator::new();
                bench("oid", threads, count, |n| {
                    oids.reserve(n, 1u64 << 32, |_, next, end| {
                        Ok(Some(next.max(1)..end.max(1) + 8192))
                    })
                    .unwrap()
                    .unwrap()
                });
            }
        }
    }
}
