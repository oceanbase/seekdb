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

//! Optional cache of a macroblock's independently checked on-disk directory.
use super::codec::Reader;
use crate::io::{IndexCharge, SpanReader, VerifiedSpan};
use crate::sstable::{index::Entry, macro_block, Result};

use std::sync::{Arc, RwLock};

pub(super) const INDEX_BUDGET: usize = 4 << 20;

// The owning index already pins the block. Share its budget for immutable
// directories, leaving at least half the file budget available for eviction.
pub(super) enum Slot {
    Resident(Box<Directory>),
    Replaceable(RwLock<Option<Box<Directory>>>),
}

impl crate::io::IndexVictim for Slot {
    fn try_evict(&self) -> bool {
        let Self::Replaceable(lock) = self else {
            return false;
        };
        let Ok(mut guard) = lock.try_write() else {
            return false;
        };
        guard.take();
        true
    }
}

pub(super) enum Cached<'a> {
    Resident(&'a Directory),
    Replaceable(std::sync::RwLockReadGuard<'a, Option<Box<Directory>>>),
}

impl std::ops::Deref for Cached<'_> {
    type Target = Directory;

    fn deref(&self) -> &Directory {
        match self {
            Self::Resident(dir) => dir,
            Self::Replaceable(guard) => guard.as_ref().unwrap(),
        }
    }
}

impl Slot {
    pub(super) fn get(&self) -> Option<Cached<'_>> {
        match self {
            Self::Resident(dir) => Some(Cached::Resident(dir)),
            Self::Replaceable(lock) => {
                let guard = lock.read().unwrap();
                guard.is_some().then_some(Cached::Replaceable(guard))
            }
        }
    }
}

struct Child {
    key: std::ops::Range<u32>,
    span: VerifiedSpan,
}

struct Entries {
    keys: Vec<u8>,
    children: Vec<Child>,
}

pub(super) struct Directory {
    entries: Entries,
    pub(super) reader: SpanReader,
    _charge: IndexCharge,
}

impl Entries {
    fn decode(suffix: &[u8], total: usize) -> Result<Self> {
        let mut rows = Vec::new();
        let mut bytes = 0;
        macro_block::directory(suffix, total, |key, span, filter| {
            bytes += key.len() + filter.len();
            rows.push((key, span, filter));
        })?;
        // The directory validator guarantees a nonempty sorted run. Its
        // first and last keys determine the prefix shared by every fence.
        let first = rows[0].0;
        let last = rows[rows.len() - 1].0;
        let shared = first.iter().zip(last).take_while(|(a, b)| a == b).count();
        let mut keys = Vec::with_capacity(bytes - shared * (rows.len() - 1));
        keys.extend_from_slice(&first[..shared]);
        let mut children = Vec::with_capacity(rows.len());
        for (key, span, filter) in rows {
            let start = keys.len() as u32;
            keys.extend_from_slice(&key[shared..]);
            children.push(Child {
                key: start..keys.len() as u32,
                span,
            });
            // A filter occupies the gap up to the next fence or the end.
            keys.extend_from_slice(filter);
        }
        Ok(Self { keys, children })
    }

    fn partition(&self, bound: &[u8], inclusive: bool) -> usize {
        let prefix = &self.keys[..self.children[0].key.start as usize];
        let Some(tail) = bound.strip_prefix(prefix) else {
            return if bound < prefix {
                0
            } else {
                self.children.len()
            };
        };
        self.children.partition_point(|child| {
            let key = &self.keys[child.key.start as usize..child.key.end as usize];
            if inclusive {
                key <= tail
            } else {
                key < tail
            }
        })
    }

    fn filter(&self, index: usize) -> &[u8] {
        let start = self.children[index].key.end as usize;
        let end = self
            .children
            .get(index + 1)
            .map_or(self.keys.len(), |child| child.key.start as usize);
        &self.keys[start..end]
    }

    fn read(&self, reader: &SpanReader, lo: &[u8], probe: Probe<'_>) -> Result<Read> {
        let first = self.partition(lo, false);
        if first == self.children.len() {
            return Ok(Read::Done);
        }
        // A version range needs every candidate child, including the next
        // child when a repeated physical key spans a fence. Only a single
        // child can be rejected by one Bloom test or served by one pin.
        let end = match probe.through {
            None => first + 1,
            Some(hi) => {
                let last = self.partition(hi, true);
                (last + 1).min(self.children.len())
            }
        };
        if let Some(row) = probe.point.filter(|_| end == first + 1) {
            if super::bloom::may_contain(self.filter(first), row) {
                visit_point(reader, &self.children[first].span, probe.visit)?;
            }
            return Ok(Read::Done);
        }
        if first == 0 && end == self.children.len() {
            return Ok(Read::Whole);
        }
        let spans = self.children[first..end].iter().map(|child| &child.span);
        Ok(Read::Children(reader.read_spans(spans)?))
    }
}

// Only single-key probes share this cache. Range scans keep coalesced reads.
fn visit_point(
    reader: &SpanReader,
    span: &VerifiedSpan,
    visit: impl FnOnce(&Reader<'_>) -> Result<()>,
) -> Result<()> {
    use crate::io::span_cache::Lookup;

    let id = reader.object.reference().first;
    let cache = reader.cache();
    let mut buffer = Vec::new();
    match cache.lookup(id, span) {
        Lookup::Hit(bytes) => visit(&Reader::open(&bytes, &mut buffer)?),
        miss => {
            let batch = reader.read_spans(std::iter::once(span))?;
            let (block, plain) = Reader::open_with_bytes(batch.get(0), &mut buffer)?;
            visit(&block)?;
            if matches!(miss, Lookup::Admit) {
                cache.insert(id, span, plain);
            }
            Ok(())
        }
    }
}

pub(super) struct Probe<'a> {
    /// None selects the first child only.
    pub through: Option<&'a [u8]>,
    pub point: Option<&'a [u8]>,
    pub visit: &'a mut dyn FnMut(&Reader<'_>) -> Result<()>,
}

pub(super) enum Read {
    Whole,
    Children(crate::io::SpanBatch),
    // Point probes consume their only candidate while the cache pin is live.
    Done,
}

pub(super) fn read(item: &Entry<'_>, lo: &[u8], probe: Probe<'_>) -> Result<Read> {
    if let super::index::Object::Cached(dir) = &item.object {
        return dir.entries.read(&dir.reader, lo, probe);
    }
    let Some(reader) = item.object.span_reader()? else {
        return Ok(Read::Whole);
    };
    let Some(suffix) = reader.read_suffix()? else {
        return Ok(Read::Whole);
    };
    let entries = Entries::decode(&suffix, item.object.reference().length.get() as usize)?;
    let bytes = size_of::<Directory>()
        + entries.keys.capacity()
        + entries.children.capacity() * size_of::<Child>();
    // A failed reservation cannot make subsequent probes read the whole macroblock.
    let result = entries.read(&reader, lo, probe)?;
    let cost = bytes + size_of::<Slot>() + 2 * size_of::<usize>();
    // Publish only verified data. If another reader won the race, dropping
    // the unused directory returns its budget and block lease.
    // Reserve the next quarter for index pages shared by many directories.
    if item.directory.get().is_none() {
        if let Some(charge) = reader
            .object
            .charge_index(cost, INDEX_BUDGET, INDEX_BUDGET / 4)
        {
            let dir = Directory {
                entries,
                reader,
                _charge: charge,
            };
            let _ = item.directory.set(Arc::new(Slot::Resident(Box::new(dir))));
            return Ok(result);
        }
    }
    let slot = item
        .directory
        .get_or_init(|| Arc::new(Slot::Replaceable(RwLock::default())));
    let Slot::Replaceable(lock) = slot.as_ref() else {
        return Ok(result);
    };
    let Ok(mut guard) = lock.try_write() else {
        return Ok(result);
    };
    if guard.is_none() {
        let victim = Arc::downgrade(slot);
        if let Some(charge) = reader.cache_charge(cost, INDEX_BUDGET, victim) {
            *guard = Some(Box::new(Directory {
                entries,
                reader,
                _charge: charge,
            }));
        }
    }
    Ok(result)
}
