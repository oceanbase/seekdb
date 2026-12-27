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

//! A file-local cache of immutable, verified spans in their uncompressed form.
//! Entries keep no leases or file handles. A new allocation at the same address
//! has a different generation. Readers reapply their own projection and bounds.

use super::{BlockId, VerifiedSpan};
use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, OnceLock, RwLock};

const SHARDS: usize = 32;
const SHARD_BYTES: usize = (4 << 20) / SHARDS;
// Leave room for two spans per page before the linear lookup bound kicks in.
// Charge the entire directory against the same budget as the pinned bytes.
const ENTRIES: usize = SHARD_BYTES / (super::HEADER_PAGE_SIZE / 2);
const LIMIT: usize = SHARD_BYTES
    - size_of::<RwLock<Shard>>()
    - ENTRIES * (size_of::<Entry>() + 2 * size_of::<usize>());

#[derive(Default)]
pub(crate) struct SpanCache(OnceLock<Box<[RwLock<Shard>]>>);

#[derive(Default)]
struct Shard {
    entries: VecDeque<Entry>,
    bytes: usize,
    recent: [AtomicU64; 32],
}

struct Entry {
    id: BlockId,
    span: VerifiedSpan,
    bytes: Arc<[u8]>,
    // Only the eviction pass needs to know whether a hit occurred.
    referenced: AtomicBool,
}

pub(crate) struct CachePin(Arc<[u8]>);

impl CachePin {
    pub(crate) fn bytes(&self) -> &[u8] {
        &self.0
    }
}

pub(crate) enum Lookup {
    Hit(CachePin),
    Admit,
    Bypass,
}

impl SpanCache {
    /// Count payloads without initializing an unused cache or blocking a writer.
    pub(super) fn try_bytes(&self) -> Option<usize> {
        let Some(shards) = self.0.get() else { return Some(0) };
        let mut bytes = 0;
        for shard in shards {
            bytes += shard.try_read().ok()?.bytes;
        }
        Some(bytes)
    }

    fn shard(&self, span: &VerifiedSpan) -> &RwLock<Shard> {
        let shards = self
            .0
            .get_or_init(|| (0..SHARDS).map(|_| RwLock::default()).collect());
        &shards[span.checksum as usize % SHARDS]
    }

    pub(crate) fn lookup(&self, id: BlockId, span: &VerifiedSpan) -> Lookup {
        let Ok(shard) = self.shard(span).try_read() else {
            return Lookup::Bypass;
        };
        if let Some(entry) = shard.entries.iter().find(|e| e.id == id && e.span == *span) {
            if !entry.referenced.load(Ordering::Relaxed) {
                entry.referenced.store(true, Ordering::Relaxed);
            }
            return Lookup::Hit(CachePin(entry.bytes.clone()));
        }
        // Only the second observation is eligible for admission. A collision
        // or a race can change this hint, never the identity of a cached span.
        let slot = &shard.recent[span.checksum as usize / SHARDS % shard.recent.len()];
        let tag = u64::from(span.checksum) + 1;
        if slot.swap(tag, Ordering::Relaxed) == tag {
            slot.store(0, Ordering::Relaxed);
            Lookup::Admit
        } else {
            Lookup::Bypass
        }
    }

    pub(crate) fn insert(&self, id: BlockId, span: &VerifiedSpan, data: &[u8]) {
        if data.len() > LIMIT / 2 {
            return;
        }
        let Ok(mut shard) = self.shard(span).try_write() else {
            return;
        };
        if shard.entries.iter().any(|e| e.id == id && e.span == *span) {
            return;
        }
        if shard.entries.capacity() == 0 {
            shard.entries = VecDeque::with_capacity(ENTRIES);
        }
        // A second pass can reclaim entries given a second chance on
        // the first pass. Pinned bytes remain charged on both passes.
        let mut remaining = 2 * shard.entries.len();
        while shard.entries.len() == ENTRIES || shard.bytes + data.len() > LIMIT {
            if remaining == 0 {
                return;
            }
            remaining -= 1;
            let mut entry = shard.entries.pop_back().unwrap();
            if Arc::strong_count(&entry.bytes) > 1 || std::mem::take(entry.referenced.get_mut()) {
                shard.entries.push_front(entry);
            } else {
                shard.bytes -= entry.bytes.len();
            }
        }
        shard.entries.push_front(Entry {
            id,
            span: *span,
            bytes: Arc::from(data),
            referenced: AtomicBool::new(false),
        });
        shard.bytes += data.len();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cache_usage_skips_an_incomplete_sample() {
        let cache = SpanCache::default();
        assert_eq!(cache.try_bytes(), Some(0));
        let id = BlockId::new(1, 1).unwrap();
        let first = VerifiedSpan { offset: 0, length: 64, checksum: 0 };
        let second = VerifiedSpan { offset: 64, length: 32, checksum: 1 };
        cache.insert(id, &first, &[17; 64]);
        cache.insert(id, &second, &[18; 32]);
        let updating = cache.shard(&second).write().unwrap();
        assert_eq!(cache.try_bytes(), None);
        drop(updating);
        assert_eq!(cache.try_bytes(), Some(96));
    }

    #[test]
    fn concurrent_readers_share_warm_spans_without_bypassing() {
        let cache = SpanCache::default();
        let id = BlockId::new(1, 1).unwrap();
        let span = VerifiedSpan {
            offset: 0,
            length: 64,
            checksum: 0,
        };
        assert!(matches!(cache.lookup(id, &span), Lookup::Bypass));
        assert!(matches!(cache.lookup(id, &span), Lookup::Admit));
        cache.insert(id, &span, &[17; 64]);
        let start = std::sync::Barrier::new(8);
        std::thread::scope(|scope| {
            for _ in 0..8 {
                scope.spawn(|| {
                    start.wait();
                    for _ in 0..1024 {
                        let Lookup::Hit(pin) = cache.lookup(id, &span) else {
                            panic!("a warm span was bypassed without a competing writer");
                        };
                        assert_eq!(pin.bytes(), [17; 64]);
                    }
                });
            }
        });
    }

    #[test]
    fn a_second_chance_protects_hot_spans_for_one_eviction_pass() {
        let cache = SpanCache::default();
        let id = BlockId::new(1, 1).unwrap();
        let size = LIMIT / 3;
        let span = |i| VerifiedSpan {
            offset: i * size as u32,
            length: size as u32,
            checksum: 42,
        };
        let add = |i| cache.insert(id, &span(i), &vec![i as u8; size]);
        let check = |i| {
            let Lookup::Hit(pin) = cache.lookup(id, &span(i)) else {
                panic!("missing span {i}")
            };
            assert_eq!(pin.bytes(), vec![i as u8; size]);
        };
        for i in 0..3 {
            add(i);
        }
        check(0);
        add(3);
        assert!(!matches!(cache.lookup(id, &span(1)), Lookup::Hit(_)));
        check(0);
        check(2);
        check(3);
        // When every unpinned entry was used, insertion must still progress.
        add(4);
        check(4);
        assert!(!matches!(cache.lookup(id, &span(2)), Lookup::Hit(_)));
    }

    #[test]
    fn a_shard_can_retain_a_working_set_of_subpage_spans() {
        let cache = SpanCache::default();
        let id = BlockId::new(1, 1).unwrap();
        let data = vec![7; 3 << 10];
        // Identical data at different offsets shares a checksum and a shard.
        let spans = (0..32).map(|i| VerifiedSpan {
            offset: i * data.len() as u32,
            length: data.len() as u32,
            checksum: VerifiedSpan::checksum(&data),
        });
        for span in spans.clone() {
            cache.insert(id, &span, &data);
        }
        for span in spans {
            let Lookup::Hit(bytes) = cache.lookup(id, &span) else {
                panic!("evicted span at offset {}", span.offset);
            };
            assert_eq!(bytes.bytes(), data);
        }
    }

    #[test]
    fn reused_addresses_and_pinned_victims_do_not_alias_or_exceed_capacity() {
        let cache = SpanCache::default();
        let span = VerifiedSpan {
            offset: 0,
            length: 64,
            checksum: 42,
        };
        let id = |generation| BlockId::new(1, generation).unwrap();
        let pin = |generation| {
            let Lookup::Hit(bytes) = cache.lookup(id(generation), &span) else {
                panic!("missing generation {generation}");
            };
            bytes
        };
        let data = vec![7; 60 << 10];
        cache.insert(id(1), &span, &data);
        let first = pin(1);
        assert!(!matches!(cache.lookup(id(2), &span), Lookup::Hit(_)));
        cache.insert(id(2), &span, &data);
        let second = pin(2);
        cache.insert(id(3), &span, &data);
        assert!(!matches!(cache.lookup(id(3), &span), Lookup::Hit(_)));
        drop(first);
        cache.insert(id(3), &span, &data);
        assert_eq!(pin(3).bytes(), data);
        assert_eq!(second.bytes(), data);
        assert!(!matches!(cache.lookup(id(1), &span), Lookup::Hit(_)));
    }
}
