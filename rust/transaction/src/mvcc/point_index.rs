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
use std::ops::Bound::{Excluded, Unbounded};
use std::sync::{
    atomic::{AtomicUsize, Ordering},
    Arc, Mutex, OnceLock, Weak,
};

// Across all tablets and snapshots of this engine. Slots share the existing
// keys. A weak chain never keeps a removed row image alive.
const INDEX_BYTES: usize = 4 << 20;
type Slot = (Arc<[u8]>, Weak<Mutex<Versions>>);

pub(crate) struct Index {
    slots: Vec<Slot>,
    bytes: Arc<AtomicUsize>,
}

impl Drop for Index {
    fn drop(&mut self) {
        self.bytes
            .fetch_sub(self.slots.capacity() * size_of::<Slot>(), Ordering::Relaxed);
    }
}

enum Progress {
    More,
    Complete,
    OutOfSpace,
}

#[derive(Default)]
struct Build {
    batches: usize,
    pending: Option<Index>,
}

// Keep the contended builder latch off the cache lines that readers
// poll for the lease count and the completed index.
#[repr(align(64))]
#[derive(Default)]
struct SharedBuild(Mutex<Build>);

pub(crate) struct PointReads {
    pub(crate) version: u64,
    build: SharedBuild,
    index: OnceLock<Option<Index>>,
}

impl PointReads {
    pub(crate) fn new(version: u64) -> Self {
        Self {
            version,
            build: SharedBuild::default(),
            index: OnceLock::new(),
        }
    }

    pub(crate) fn index(&self) -> Option<&Index> {
        self.index.get()?.as_ref()
    }

    /// A single lease can use the existing tree without building another index.
    /// Sample locally so concurrent readers do not update one shared counter.
    pub(crate) fn observe(self: &Arc<Self>, rows: &Rows, tablet: TabletId, local: &AtomicUsize) {
        const SAMPLE: usize = 32;
        if self.index.get().is_some()
            || Arc::strong_count(self) == 1
            || !(local.fetch_add(1, Ordering::Relaxed) + 1).is_multiple_of(SAMPLE)
        {
            return;
        }
        let Ok(mut build) = self.build.0.try_lock() else {
            return;
        };
        if self.index.get().is_some() {
            return;
        }
        build.batches += SAMPLE;
        if build.pending.is_none() && (build.batches < 1024 || !build.batches.is_power_of_two()) {
            return;
        }
        let Some(table) = rows.tablets.get(&tablet) else {
            return;
        };
        let sources = table.read();
        // Rotation may require merging chains from several generations.
        let Some(source) = sources.single() else {
            build.pending = None;
            let _ = self.index.set(None);
            return;
        };
        if build.pending.is_none() {
            let len = source.slots().len();
            // Wait until the estimated work of binary searches covers
            // a full key walk. Large tables should stay cheap to sample.
            let probes = len.checked_ilog2().unwrap_or(0) as usize + 1;
            if build.batches.saturating_mul(probes) < len {
                return;
            }
            build.pending = Index::reserve(len, &rows.point_index_bytes);
        }
        let Some(index) = build.pending.as_mut() else {
            let _ = self.index.set(None);
            return;
        };
        // Only the elected reader walks a bounded page under the index
        // latch. Publish only when the whole ordered view is available.
        match index.extend(source) {
            Progress::More => return,
            Progress::Complete => {}
            Progress::OutOfSpace => build.pending = None,
        }
        let _ = self.index.set(build.pending.take());
    }
}

impl Index {
    fn reserve(len: usize, bytes: &Arc<AtomicUsize>) -> Option<Self> {
        let cost = len.checked_mul(size_of::<Slot>())?;
        let available = INDEX_BYTES.checked_sub(cost)?;
        bytes
            .try_update(Ordering::Relaxed, Ordering::Relaxed, |used| {
                (used <= available).then_some(used + cost)
            })
            .ok()?;
        Some(Self {
            slots: Vec::with_capacity(len),
            bytes: bytes.clone(),
        })
    }

    fn extend(&mut self, source: &super::TabletRows) -> Progress {
        let after = self.slots.last().map(|(k, _)| k.clone());
        let lower = after.as_deref().map_or(Unbounded, Excluded);
        let mut entries = source.range((lower, Unbounded));
        for _ in 0..512 {
            let Some((key, chain)) = entries.next() else {
                return Progress::Complete;
            };
            // Writers can insert after the snapshot. Abandon the build
            // if new keys would exceed the reserved number of slots.
            if self.slots.len() == self.slots.capacity() {
                return Progress::OutOfSpace;
            }
            self.slots.push((key.clone(), Arc::downgrade(chain)));
        }
        Progress::More
    }

    /// Fall back for the entire batch if reclamation removed any chain.
    pub(crate) fn read(
        &self,
        view: ReadView,
        keys: &[&[u8]],
        coverage: Option<TabletPublication>,
        projection: &[u32],
    ) -> Result<Option<Vec<Option<PointChange>>>> {
        let mut result = Vec::with_capacity(keys.len());
        for &key in keys {
            let Ok(slot) = self.slots.binary_search_by(|(k, _)| k.as_ref().cmp(key)) else {
                result.push(None);
                continue;
            };
            let Some(chain) = self.slots[slot].1.upgrade() else {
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
