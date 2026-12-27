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

//! Shared routing for repeated point batches at a published snapshot.
//! New keys cannot become visible at that version. The physical lease
//! protects uncovered history, and every lookup still applies MVCC.
use super::{project_change, PointChange, ReadView, Result, Rows, TabletId, Versions};
use crate::TabletPublication;
use std::ops::Bound::{Excluded, Included, Unbounded};
use std::sync::{
    atomic::{AtomicUsize, Ordering},
    Arc, Mutex, OnceLock, Weak,
};

// Across all tablets and snapshots of this engine. Slots share the existing
// keys. A weak chain never keeps a removed row image alive.
const INDEX_BYTES: usize = 4 << 20;
type Slot = (Arc<[u8]>, Weak<Mutex<Versions>>);

struct Charge {
    bytes: Arc<AtomicUsize>,
    cost: usize,
}

impl Charge {
    fn reserve(bytes: &Arc<AtomicUsize>, cost: usize) -> Option<Self> {
        let available = INDEX_BYTES.checked_sub(cost)?;
        bytes
            .try_update(Ordering::Relaxed, Ordering::Relaxed, |used| {
                (used <= available).then_some(used + cost)
            })
            .ok()?;
        Some(Self {
            bytes: bytes.clone(),
            cost,
        })
    }
}

impl Drop for Charge {
    fn drop(&mut self) {
        self.bytes.fetch_sub(self.cost, Ordering::Relaxed);
    }
}

struct Page {
    slots: Box<[Slot]>,
    _charge: Charge,
}

impl Page {
    fn last(&self) -> &[u8] {
        &self.slots.last().unwrap().0
    }
}

#[derive(Default)]
struct Partition {
    pending: Mutex<Vec<Page>>,
    // None inside the cell declines caching this range for this snapshot.
    complete: OnceLock<Option<Vec<Page>>>,
}

pub(crate) struct Index {
    upper: Box<[Arc<[u8]>]>,
    parts: Box<[Partition]>,
    charge: Charge,
}

// Keep sample updates off the cache line containing the published directory.
#[repr(align(64))]
#[derive(Default)]
struct Samples(AtomicUsize);

pub(crate) struct PointReads {
    pub(crate) version: u64,
    samples: Samples,
    index: OnceLock<Option<Index>>,
}

impl PointReads {
    pub(crate) fn new(version: u64) -> Self {
        Self {
            version,
            samples: Samples::default(),
            index: OnceLock::new(),
        }
    }

    pub(crate) fn index(&self) -> Option<&Index> {
        self.index.get()?.as_ref()
    }

    /// Sample on the ordinary read path. Different key ranges can warm
    /// independently, without waiting for an unrelated builder.
    pub(crate) fn observe(
        self: &Arc<Self>,
        rows: &Rows,
        tablet: TabletId,
        local: &AtomicUsize,
        keys: &[&[u8]],
    ) {
        const SAMPLE: usize = 32;
        if keys.is_empty()
            || Arc::strong_count(self) == 1
            || !(local.fetch_add(1, Ordering::Relaxed) + 1).is_multiple_of(SAMPLE)
        {
            return;
        }
        let Some(table) = rows.tablets.get(&tablet) else {
            return;
        };
        if self.index.get().is_none() {
            let batches = self.samples.0.fetch_add(SAMPLE, Ordering::Relaxed) + SAMPLE;
            if batches < 1024 || !batches.is_power_of_two() {
                return;
            }
            if table.older().next().is_some() {
                let _ = self.index.set(None);
                return;
            }
            // Amortize the key walk over the estimated binary search work.
            let source = table.read_active();
            let len = source.slot_count();
            let probes = len.checked_ilog2().unwrap_or(0) as usize + 1;
            if batches.saturating_mul(probes) < len {
                return;
            }
            self.index
                .get_or_init(|| Index::new(&source, &rows.point_index_bytes));
        }
        let Some(index) = self.index() else { return };
        let Some(i) = keys
            .iter()
            .map(|key| index.part(key))
            .find(|&i| index.parts[i].complete.get().is_none())
        else {
            return;
        };
        // Rotation may require a merge. Never publish a partial range.
        if table.older().next().is_none() {
            index.extend(i, &table.read_active());
        }
    }
}

impl Index {
    fn new(
        source: &memtable::ActiveRead<'_, super::VersionChain>,
        bytes: &Arc<AtomicUsize>,
    ) -> Option<Self> {
        // Samples choose split points only. Every range is walked in key
        // order, regardless of slot order, skew or later inserts.
        let len = source.slot_count();
        let n = len.div_ceil(1024).clamp(1, 64);
        let charge = Charge::reserve(
            bytes,
            n * size_of::<Partition>() + (n - 1) * size_of::<Arc<[u8]>>(),
        )?;
        let mut upper: Box<[_]> = (1..n).map(|i| source.slot(i * len / n).0.clone()).collect();
        upper.sort_unstable();
        Some(Self {
            upper,
            parts: (0..n).map(|_| Partition::default()).collect(),
            charge,
        })
    }

    fn part(&self, key: &[u8]) -> usize {
        self.upper.partition_point(|k| k.as_ref() < key)
    }

    fn extend(&self, i: usize, source: &memtable::ActiveRead<'_, super::VersionChain>) {
        const PAGE: usize = 512;
        let part = &self.parts[i];
        let Ok(mut pages) = part.pending.try_lock() else {
            return;
        };
        if part.complete.get().is_some() {
            return;
        }
        let (slots, done) = {
            let after = pages
                .last()
                .map(Page::last)
                .or_else(|| i.checked_sub(1).map(|j| self.upper[j].as_ref()));
            let lower = after.map_or(Unbounded, Excluded);
            let upper = self
                .upper
                .get(i)
                .map_or(Unbounded, |k| Included(k.as_ref()));
            let mut entries = source.range((lower, upper));
            let slots: Box<[Slot]> = entries
                .by_ref()
                .take(PAGE)
                .map(|(key, chain)| (key.clone(), Arc::downgrade(chain)))
                .collect();
            (slots, entries.next().is_none())
        };
        if !slots.is_empty() {
            let cost = size_of_val(&*slots) + 2 * size_of::<Page>();
            let Some(charge) = Charge::reserve(&self.charge.bytes, cost) else {
                *pages = Vec::new();
                let _ = part.complete.set(None);
                return;
            };
            pages.push(Page {
                slots,
                _charge: charge,
            });
        }
        if done {
            let _ = part.complete.set(Some(std::mem::take(&mut *pages)));
        }
    }

    /// A missing page in a completed range is a true miss. An unfinished
    /// range or reclaimed chain makes the whole batch use the ordinary path.
    pub(crate) fn read(
        &self,
        view: ReadView,
        keys: &[&[u8]],
        coverage: Option<TabletPublication>,
        projection: &[u32],
    ) -> Result<Option<Vec<Option<PointChange>>>> {
        let mut result = Vec::with_capacity(keys.len());
        for &key in keys {
            let Some(Some(pages)) = self.parts[self.part(key)].complete.get() else {
                return Ok(None);
            };
            let i = pages.partition_point(|page| page.last() < key);
            let Some(page) = pages.get(i) else {
                result.push(None);
                continue;
            };
            let Ok(slot) = page.slots.binary_search_by(|(k, _)| k.as_ref().cmp(key)) else {
                result.push(None);
                continue;
            };
            let Some(chain) = page.slots[slot].1.upgrade() else {
                return Ok(None);
            };
            result.push(Rows::project_history(
                std::iter::once(&chain),
                view,
                coverage,
                |row, older, version| {
                    project_change(row, older, version, view, coverage, projection, true).map(Some)
                },
            )?);
        }
        Ok(Some(result))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn exhausting_the_budget_discards_unfinished_pages_and_keeps_complete_ranges() {
        let tablet = memtable::Tablet::<super::super::VersionChain>::default();
        let mut rows = tablet.write_active();
        for n in 0..1200_u16 {
            rows.reserve(&n.to_be_bytes(), true);
        }
        drop(rows);
        let rows = tablet.read_active();
        let bytes = Arc::new(AtomicUsize::new(0));
        let index = Index::new(&rows, &bytes).unwrap();
        let view = ReadView {
            version: 0,
            transaction: None,
        };
        let probe = |n: u16| index.read(view, &[&n.to_be_bytes()], None, &[]).unwrap();
        index.extend(0, &rows);
        assert!(probe(600).is_none());
        index.extend(0, &rows);
        assert!(matches!(probe(600).as_deref(), Some([None])));
        let complete = bytes.load(Ordering::Relaxed);
        index.extend(1, &rows);
        let remaining = INDEX_BYTES - bytes.load(Ordering::Relaxed);
        let other = Charge::reserve(&bytes, remaining).unwrap();
        index.extend(1, &rows);
        assert!(probe(601).is_none());
        assert!(probe(1199).is_none());
        assert!(matches!(probe(600).as_deref(), Some([None])));
        drop(other);
        assert_eq!(bytes.load(Ordering::Relaxed), complete);
        drop(index);
        assert_eq!(bytes.load(Ordering::Relaxed), 0);
    }
}
