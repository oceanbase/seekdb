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

//! A second-chance cache. A view or an independently pinned table can
//! participate in publication and retirement, so its identity must survive.
use super::*;
use std::ops::Bound::{Excluded, Unbounded};
use std::sync::atomic::{AtomicBool, Ordering};

struct Entry {
    view: Arc<TabletView>,
    charge: usize,
    recent: AtomicBool,
}

pub(super) struct Cache {
    entries: BTreeMap<TabletId, Entry>,
    hand: TabletId,
    bytes: usize,
    limit: usize,
}

impl Cache {
    pub fn new(limit: usize) -> Self {
        Self {
            entries: BTreeMap::new(),
            hand: TabletId(0),
            bytes: 0,
            limit,
        }
    }

    pub fn get(&self, id: TabletId) -> Option<Arc<TabletView>> {
        let entry = self.entries.get(&id)?;
        entry.recent.store(true, Ordering::Relaxed);
        Some(entry.view.clone())
    }

    pub fn replace(
        &mut self,
        id: TabletId,
        view: Option<Arc<TabletView>>,
        old: &mut Vec<Arc<TabletView>>,
    ) {
        if let Some(entry) = self.entries.remove(&id) {
            self.bytes -= entry.charge;
            old.push(entry.view);
        }
        if let Some(view) = view {
            // Estimate root metadata, not the data reachable from the root.
            let charge = size_of::<Entry>()
                + size_of::<TabletView>()
                + view
                    .tables
                    .iter()
                    .map(|t| t.metadata_size())
                    .sum::<usize>();
            self.bytes += charge;
            self.entries.insert(
                id,
                Entry {
                    view,
                    charge,
                    recent: AtomicBool::new(false),
                },
            );
        }
    }

    // Keep lock hold time bounded even when every entry is pinned.
    pub fn trim(&mut self, old: &mut Vec<Arc<TabletView>>) {
        for _ in 0..64.min(self.entries.len() * 2) {
            if self.bytes <= self.limit {
                break;
            }
            let Some((&id, entry)) = self
                .entries
                .range((Excluded(self.hand), Unbounded))
                .next()
                .or_else(|| self.entries.first_key_value())
            else {
                break;
            };
            self.hand = id;
            if Arc::strong_count(&entry.view) == 1
                && !entry.recent.swap(false, Ordering::Relaxed)
                && entry.view.tables.iter().all(|t| t.has_single_owner())
            {
                self.replace(id, None, old);
            }
        }
    }

    pub fn views(&self) -> impl Iterator<Item = &Arc<TabletView>> {
        self.entries.values().map(|entry| &entry.view)
    }
}
