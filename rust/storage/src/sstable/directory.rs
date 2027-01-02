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
use super::codec::{Reader, Scratch};
use crate::io::{IndexCharge, SpanReader, VerifiedSpan};
use crate::sstable::{index::Entry, macro_block, Result};

use std::sync::{Arc, RwLock};

// Per file, charged on admission. Allow the working set to grow without
// increasing the amount an immutable view can pin until retirement.
pub(super) const INDEX_BUDGET: usize = 16 << 20;
pub(super) const RESIDENT_BUDGET: usize = 2 << 20;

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
    prefix_len: usize,
    // The first four bytes after the common prefix, in fence order.
    heads: Vec<u32>,
    keys: Vec<u8>,
    children: Vec<Child>,
}

pub(super) struct Directory {
    entries: Entries,
    pub(super) reader: SpanReader,
    _charge: IndexCharge,
}

impl Entries {
    fn head(bytes: &[u8]) -> u32 {
        if let Some(word) = bytes.first_chunk() {
            return u32::from_be_bytes(*word);
        }
        let mut word = [0; 4];
        word[..bytes.len()].copy_from_slice(bytes);
        u32::from_be_bytes(word)
    }

    fn bound(&self, key: &[u8], upper: bool) -> usize {
        use std::cmp::Ordering;
        let prefix = &self.keys[..self.prefix_len];
        match prefix.cmp(&key[..key.len().min(prefix.len())]) {
            Ordering::Greater => return 0,
            Ordering::Less => return self.children.len(),
            Ordering::Equal => {}
        }
        // Search the small contiguous array first. Padding and truncation
        // preserve order, but ties always need the full suffix comparison.
        let key = &key[self.prefix_len..];
        let head = Self::head(key);
        let first = self.heads.partition_point(|&v| v < head);
        if self.heads.get(first) != Some(&head) {
            return first;
        }
        let count = self.heads[first..].partition_point(|&v| v == head);
        first + self.children[first..first + count].partition_point(|child| {
            let fence = &self.keys[child.key.start as usize..child.key.end as usize];
            if upper { fence <= key } else { fence < key }
        })
    }

    fn read(&self, reader: &SpanReader, lo: &[u8], probe: Probe<'_>) -> Result<Read> {
        let first = self.bound(lo, false);
        if first == self.children.len() {
            return Ok(Read::Done);
        }
        let (end, point, visit) = match probe {
            Probe::First(point, visit) => (first + 1, point, Some(visit)),
            // Include the following child when a repeated physical key spans a fence.
            Probe::Through { hi, point } => {
                let last = self.bound(hi, true);
                ((last + 1).min(self.children.len()), point, None)
            }
        };
        // One child's filter cannot rule out versions in another child.
        if let Some(row) = point.filter(|_| end == first + 1) {
            let child = &self.children[first];
            // Each filter immediately follows its fence and ends at the
            // next fence. An empty range denotes an unfiltered child.
            let next = self.children.get(first + 1)
                .map_or(self.keys.len(), |next| next.key.start as usize);
            let bits = &self.keys[child.key.end as usize..next];
            if !super::bloom::may_contain(bits, row) {
                return Ok(Read::Done);
            }
            if let Some(visit) = visit {
                visit_point(reader, &child.span, |block| visit(first, block))?;
                return Ok(Read::Done);
            }
        }
        if first == 0 && end == self.children.len() {
            return Ok(Read::Whole);
        }
        let spans = self.children[first..end].iter().map(|child| &child.span);
        Ok(Read::Children { first, spans: reader.read_spans(spans)? })
    }
}

// Scans retain their coalesced reads and cannot displace a point working set.
fn visit_point(
    reader: &SpanReader,
    span: &VerifiedSpan,
    visit: impl FnOnce(&Reader<'_>) -> Result<()>,
) -> Result<()> {
    use crate::io::span_cache::Lookup;

    let id = reader.object.reference().first;
    let cache = reader.cache();
    let mut buffer = Vec::new();
    let mut scratch = Scratch::default();
    match cache.lookup(id, span) {
        Lookup::Hit(bytes) => visit(&Reader::open(&bytes, &mut buffer, &mut scratch)?),
        miss => {
            let batch = reader.read_spans(std::iter::once(span))?;
            let (block, plain) = Reader::open_with_bytes(batch.get(0), &mut buffer, &mut scratch)?;
            visit(&block)?;
            if matches!(miss, Lookup::Admit) {
                cache.insert(id, span, plain);
            }
            Ok(())
        }
    }
}

pub(super) enum Probe<'a> {
    First(
        Option<&'a [u8]>,
        &'a mut dyn FnMut(usize, &Reader<'_>) -> Result<()>,
    ),
    Through {
        hi: &'a [u8],
        point: Option<&'a [u8]>,
    },
}

pub(super) enum Read {
    Whole,
    Children { first: usize, spans: crate::io::SpanBatch },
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
    // The checked suffix bounds all key and filter bytes in this directory.
    let mut fences = Vec::new();
    let mut bytes = 0;
    macro_block::directory(
        &suffix,
        item.object.reference().length.get() as usize,
        |key, span, filter| {
            bytes += key.len() + filter.len();
            fences.push((key, span, filter));
        },
    )?;
    // The validated fences are sorted. Their extremes determine the
    // prefix shared by every key, including keys with multiple versions.
    let prefix = match (fences.first(), fences.last()) {
        (Some((first, ..)), Some((last, ..))) => {
            let len = first.iter().zip(*last).take_while(|(a, b)| a == b).count();
            &first[..len]
        }
        _ => &[][..],
    };
    let prefix_len = prefix.len();
    let mut keys = Vec::with_capacity(bytes - prefix_len * fences.len() + prefix_len);
    keys.extend_from_slice(prefix);
    let mut children = Vec::with_capacity(fences.len());
    let mut heads = Vec::with_capacity(fences.len());
    for (key, span, filter) in fences {
        let suffix = &key[prefix_len..];
        heads.push(Entries::head(suffix));
        let start = keys.len() as u32;
        keys.extend_from_slice(suffix);
        let end = keys.len() as u32;
        keys.extend_from_slice(filter);
        children.push(Child { key: start..end, span });
    }
    let entries = Entries { prefix_len, heads, keys, children };
    let bytes = size_of::<Directory>()
        + entries.heads.capacity() * size_of::<u32>()
        + entries.keys.capacity()
        + entries.children.capacity() * size_of::<Child>();
    // A failed reservation cannot make subsequent probes read the whole macroblock.
    let result = entries.read(&reader, lo, probe)?;
    let cost = bytes + size_of::<Slot>() + 2 * size_of::<usize>();
    // Publish only verified data. If another reader won the race, dropping
    // the unused directory returns its budget and block lease.
    // Leave half the resident allowance for shared index pages.
    if item.directory.get().is_none() {
        if let Some(charge) = reader.object.charge_index(cost, INDEX_BUDGET, RESIDENT_BUDGET / 2) {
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
