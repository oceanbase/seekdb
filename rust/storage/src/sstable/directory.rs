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
use super::codec::{Expanded, Reader, Scratch};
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
    filter: std::ops::Range<u32>,
}

struct Entries {
    keys: Vec<u8>,
    children: Vec<Child>,
    shared_len: usize,
    heads: Vec<u64>,
}

pub(super) struct Directory {
    entries: Entries,
    pub(super) reader: SpanReader,
    _charge: IndexCharge,
}

fn head(bytes: &[u8]) -> u64 {
    let mut prefix = [0; 8];
    let n = bytes.len().min(prefix.len());
    prefix[..n].copy_from_slice(&bytes[..n]);
    u64::from_be_bytes(prefix)
}

impl Entries {
    // The decoder rejects empty or unsorted directories, so every key
    // shares the common prefix of the first and last keys.
    fn new(keys: Vec<u8>, children: Vec<Child>) -> Self {
        let key = |child: &Child| &keys[child.key.start as usize..child.key.end as usize];
        let first = key(&children[0]);
        let last = key(children.last().unwrap());
        let shared_len = first.iter().zip(last).take_while(|(a, b)| a == b).count();
        let heads = children
            .iter()
            .map(|child| head(&key(child)[shared_len..]))
            .collect();
        Self {
            keys,
            children,
            shared_len,
            heads,
        }
    }

    fn lower_bound(&self, key: &[u8]) -> usize {
        let shared = &self.key(&self.children[0])[..self.shared_len];
        let Some(rest) = key.strip_prefix(shared) else {
            return if key < shared { 0 } else { self.children.len() };
        };
        // Big-endian heads preserve order, but truncation and zero padding
        // can both produce ties. Only full keys can resolve these.
        let target = head(rest);
        let start = self.heads.partition_point(|&h| h < target);
        if self.heads.get(start) != Some(&target) {
            return start;
        }
        start + self.children[start..].partition_point(|child| self.key(child) < key)
    }

    fn key(&self, child: &Child) -> &[u8] {
        &self.keys[child.key.start as usize..child.key.end as usize]
    }

    fn read(&self, reader: &SpanReader, lo: &[u8], probe: Probe<'_>) -> Result<Read> {
        let first = self.lower_bound(lo);
        if first == self.children.len() {
            return Ok(Read::Done);
        }
        let end = match probe {
            Probe::First(point, visit) => {
                let filter = &self.children[first].filter;
                if point.is_some_and(|row| {
                    !super::bloom::may_contain(
                        &self.keys[filter.start as usize..filter.end as usize],
                        row,
                    )
                }) {
                    return Ok(Read::Done);
                }
                if point.is_some() {
                    visit_point(reader, &self.children[first].span, visit)?;
                    return Ok(Read::Done);
                }
                first + 1
            }
            // Include the following child when a repeated physical key spans a fence.
            Probe::Through(hi) => {
                let last = self.children.partition_point(|child| self.key(child) <= hi);
                (last + 1).min(self.children.len())
            }
        };
        if first == 0 && end == self.children.len() {
            return Ok(Read::Whole);
        }
        let spans = self.children[first..end].iter().map(|child| &child.span);
        Ok(Read::Children(reader.read_spans(spans)?))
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
    let spans = std::iter::once(span);
    match cache.lookup(id, span) {
        // Admission opens and checks the exact expanded bytes before
        // publishing them. A hit pins that immutable allocation.
        Lookup::Hit(bytes) => visit(&Expanded::cached(&bytes).open()?),
        miss => {
            let batch = reader.read_spans(spans)?;
            let mut buffer = Vec::new();
            let plain = Expanded::from_span(batch.checked(0), &mut buffer, &mut Scratch::default())?;
            visit(&plain.open()?)?;
            if matches!(miss, Lookup::Admit) {
                cache.insert(id, span, plain.bytes());
            }
            Ok(())
        }
    }
}

pub(super) enum Probe<'a> {
    First(Option<&'a [u8]>, &'a mut dyn FnMut(&Reader<'_>) -> Result<()>),
    Through(&'a [u8]),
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
    let mut keys = Vec::new();
    let mut children = Vec::new();
    macro_block::directory(
        &suffix,
        item.object.reference().length.get() as usize,
        |key, span, filter| {
            let start = keys.len() as u32;
            keys.extend_from_slice(key);
            let end = keys.len() as u32;
            keys.extend_from_slice(filter);
            children.push(Child {
                key: start..end,
                filter: end..keys.len() as u32,
                span,
            });
        },
    )?;
    children.shrink_to_fit();
    keys.shrink_to_fit();
    let entries = Entries::new(keys, children);
    let bytes = size_of::<Directory>()
        + entries.heads.capacity() * size_of::<u64>()
        + entries.keys.capacity()
        + entries.children.capacity() * size_of::<Child>();
    // A failed reservation cannot make subsequent probes read the whole macroblock.
    let result = entries.read(&reader, lo, probe)?;
    let cost = bytes + size_of::<Slot>() + 2 * size_of::<usize>();
    // Publish only verified data. If another reader won the race, dropping
    // the unused directory returns its budget and block lease.
    // Reserve the next quarter for index pages shared by many directories.
    if item.directory.get().is_none() {
        if let Some(charge) = reader.object.charge_index(cost, INDEX_BUDGET, INDEX_BUDGET / 4) {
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

#[test]
fn directory_seek_matches_byte_order_across_equal_and_truncated_keys() {
    let keys: &[&[u8]] = &[
        b"prefix",
        b"prefix\0",
        b"prefix\0\0",
        b"prefix\0\xff",
        b"prefix\x01",
        b"prefix12345678",
        b"prefix12345678a",
        b"prefix12345678a",
        b"prefix12345678z",
        b"prefix\xff",
    ];
    // Exercise different common prefix lengths, including the single-child case.
    for start in 0..keys.len() {
        for end in start + 1..=keys.len() {
            let slice = &keys[start..end];
            let mut bytes = Vec::new();
            let mut children = Vec::new();
            for &key in slice {
                let offset = bytes.len() as u32;
                bytes.extend_from_slice(key);
                children.push(Child {
                    key: offset..bytes.len() as u32,
                    span: VerifiedSpan {
                        offset,
                        length: key.len() as u32,
                        checksum: 0,
                    },
                    filter: 0..0,
                });
            }
            let entries = Entries::new(bytes, children);
            let probes: &[&[u8]] = &[
                b"",
                b"pref",
                b"prefiy",
                b"prefix\0\x01",
                b"prefix1",
                b"prefix12345678b",
                b"prefix\xff\0",
                b"prefiyz",
                b"z",
            ];
            for &probe in keys.iter().chain(probes) {
                let expected = slice.iter().take_while(|&&key| key < probe).count();
                assert_eq!(entries.lower_bound(probe), expected);
            }
        }
    }
}

#[test]
fn point_reads_survive_directory_eviction_under_index_pressure() {
    use crate::io::{
        thread_block_reads, BlockConfig, FileSize, GrowthPolicy, IndexVictim, SpaceBudget,
        UnmarkedBlockFile,
    };
    use crate::sstable::{row_point_bounds, Projection, RowWriter, Writer};
    use std::ops::Bound::Excluded;
    use storage_row::{FrozenRowVersion, FrozenTabletData, TabletId};

    let path = std::env::temp_dir().join(format!("directory-cache-{}", std::process::id()));
    let file = UnmarkedBlockFile::open(
        &path,
        BlockConfig {
            block_size: 65536,
            initial_size: FileSize::Bytes(1 << 20),
            direct_io: false,
            punch_holes: false,
        },
        SpaceBudget::default(),
        file_io::DirectoryDurability::Required,
        &mut Default::default(),
    )
    .unwrap()
    .finish_marking()
    .unwrap();
    for pressure in [false, true] {
        let id = TabletId(1);
        let writer = Writer::new(
            &file,
            id,
            32768,
            GrowthPolicy {
                max_bytes: 1 << 20,
                next_bytes: 0,
            },
            SpaceBudget::default(),
        )
        .unwrap();
        let mut rows = RowWriter::new(writer, 4096).unwrap();
        for i in 0..256u32 {
            rows.append_version(
                &i.to_be_bytes(),
                FrozenRowVersion::Committed { version: 1 },
                &FrozenTabletData::Value(Arc::from([i as u8; 128])),
            )
            .unwrap();
        }
        let table = rows.finish().unwrap().unwrap();
        let _pressure = pressure.then(|| {
            table
                .root
                .charge_index(INDEX_BUDGET / 2, INDEX_BUDGET, INDEX_BUDGET)
                .unwrap()
        });
        let key = 17u32.to_be_bytes();
        let (lo, hi) = row_point_bounds(id, &key, 1);
        let read = || {
            let row = table
                .first_from(&lo, Excluded(&hi), &Projection::All)
                .unwrap()
                .unwrap();
            assert_eq!(row.key, key);
            assert_eq!(row.data, FrozenTabletData::Value(Arc::from([17; 128])));
        };
        read();
        read();
        let mut window = None;
        let (_, entry) = table.macros.entry(0, &mut window).unwrap();
        let slot = entry.directory.get().unwrap();
        assert!(!slot.try_evict());
        drop(entry);
        assert_eq!(slot.try_evict(), pressure);
        let before = thread_block_reads();
        read();
        assert_eq!(thread_block_reads() > before, pressure);
        let after = thread_block_reads();
        read();
        assert_eq!(thread_block_reads(), after);
    }
    std::fs::remove_file(path).unwrap();
}
