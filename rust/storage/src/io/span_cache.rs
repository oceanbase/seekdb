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
use std::sync::{Arc, Mutex, OnceLock};

const SHARDS: usize = 32;
const SHARD_BYTES: usize = (4 << 20) / SHARDS;
// Leave room for two spans per page before the linear lookup bound kicks in.
// Charge the entire directory against the same budget as the pinned bytes.
const ENTRIES: usize = SHARD_BYTES / (super::HEADER_PAGE_SIZE / 2);
const LIMIT: usize = SHARD_BYTES
    - size_of::<Mutex<Shard>>()
    - ENTRIES * (size_of::<Entry>() + 2 * size_of::<usize>());

#[derive(Default)]
pub(crate) struct SpanCache(OnceLock<Box<[Mutex<Shard>]>>);

#[derive(Default)]
struct Shard {
    entries: VecDeque<Entry>,
    bytes: usize,
    recent: [Option<u32>; 32],
}

struct Entry {
    id: BlockId,
    span: VerifiedSpan,
    bytes: Arc<[u8]>,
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
    fn shard(&self, span: &VerifiedSpan) -> &Mutex<Shard> {
        let shards = self
            .0
            .get_or_init(|| (0..SHARDS).map(|_| Mutex::default()).collect());
        &shards[span.checksum as usize % SHARDS]
    }

    pub(crate) fn lookup(&self, id: BlockId, span: &VerifiedSpan) -> Lookup {
        let Ok(mut shard) = self.shard(span).try_lock() else {
            return Lookup::Bypass;
        };
        if let Some(i) = shard
            .entries
            .iter()
            .position(|e| e.id == id && e.span == *span)
        {
            let hit = shard.entries.remove(i).unwrap();
            let bytes = hit.bytes.clone();
            shard.entries.push_front(hit);
            return Lookup::Hit(CachePin(bytes));
        }
        // A checksum collision only affects admission, never identity. Wait
        // for a repeat before spending memory or evicting an existing entry.
        let slot = span.checksum as usize / SHARDS % shard.recent.len();
        if shard.recent[slot].replace(span.checksum) == Some(span.checksum) {
            shard.recent[slot] = None;
            Lookup::Admit
        } else {
            Lookup::Bypass
        }
    }

    pub(crate) fn insert(&self, id: BlockId, span: &VerifiedSpan, data: &[u8]) {
        if data.len() > LIMIT / 2 {
            return;
        }
        let Ok(mut shard) = self.shard(span).try_lock() else {
            return;
        };
        if shard.entries.iter().any(|e| e.id == id && e.span == *span) {
            return;
        }
        if shard.entries.capacity() == 0 {
            shard.entries = VecDeque::with_capacity(ENTRIES);
        }
        while shard.entries.len() == ENTRIES || shard.bytes + data.len() > LIMIT {
            // In-flight readers remain charged until their last pin is gone.
            let Some(i) = shard
                .entries
                .iter()
                .rposition(|e| Arc::strong_count(&e.bytes) == 1)
            else {
                return;
            };
            shard.bytes -= shard.entries.remove(i).unwrap().bytes.len();
        }
        shard.entries.push_front(Entry {
            id,
            span: *span,
            bytes: Arc::from(data),
        });
        shard.bytes += data.len();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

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
