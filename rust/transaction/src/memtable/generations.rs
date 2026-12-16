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

//! Dirty generations are created only by confirmed WAL writes. The caller
//! serializes rotation with visibility changes and checkpoint selection.

use std::collections::BTreeMap;

use storage_row::TabletId;

#[derive(Clone, Copy, Debug, Eq, PartialEq, Ord, PartialOrd)]
pub(crate) struct RedoStart {
    pub lsn: u64,
    pub scn: u64,
}

#[derive(Clone, Copy)]
pub(crate) struct RedoRange {
    pub first: RedoStart,
    pub last_scn: u64,
}

impl RedoRange {
    pub fn include(&mut self, other: Self) {
        // WAL callbacks can arrive in a different order from reservations.
        self.first = self.first.min(other.first);
        self.last_scn = self.last_scn.max(other.last_scn);
    }

    fn after(mut self, through: u64, replay_lsn: u64) -> Option<Self> {
        if self.last_scn <= through {
            return None;
        }
        if self.first.scn <= through {
            // Writes straddle the installed cutoff. Its successor is safe even
            // when the next record belongs to a different tablet.
            self.first = RedoStart {
                lsn: replay_lsn,
                scn: through + 1,
            };
        }
        Some(self)
    }
}

/// Concurrent exports can overlap. Keep their combined redo until durable
/// coverage is selected. The next generation starts at its actual first redo.
#[derive(Clone, Copy, Default)]
pub(crate) struct Generations {
    frozen: Option<RedoRange>,
    active: Option<RedoRange>,
}

impl Generations {
    pub fn remaining(self, through: u64, replay_lsn: u64) -> Option<RedoRange> {
        [self.frozen, self.active]
            .into_iter()
            .flatten()
            .filter_map(|range| range.after(through, replay_lsn))
            .reduce(|mut earlier, later| {
                earlier.include(later);
                earlier
            })
    }

    fn trim(&mut self, through: u64, replay_lsn: u64) {
        for pending in [&mut self.frozen, &mut self.active] {
            *pending = pending.and_then(|range| range.after(through, replay_lsn));
        }
    }
}

#[derive(Default)]
pub(crate) struct DirtyTablets(BTreeMap<TabletId, Generations>);

impl DirtyTablets {
    pub fn record(&mut self, tablet: TabletId, lsn: u64, scn: u64, last_scn: u64) {
        let range = RedoRange {
            first: RedoStart { lsn, scn },
            last_scn,
        };
        let active = &mut self.0.entry(tablet).or_default().active;
        match active {
            None => *active = Some(range),
            Some(pending) => pending.include(range),
        }
    }

    /// An incomplete prefix cannot seal this tablet. A cancelled export
    /// leaves both the resident versions and their WAL dependency intact.
    pub fn freeze(&mut self, tablet: TabletId, through: u64) -> bool {
        let Some(generation) = self.0.get_mut(&tablet) else {
            return true;
        };
        if generation
            .active
            .is_some_and(|range| range.last_scn > through)
            || generation
                .frozen
                .is_some_and(|range| range.last_scn > through)
        {
            return false;
        }
        if let Some(active) = generation.active.take() {
            match &mut generation.frozen {
                None => generation.frozen = Some(active),
                Some(frozen) => frozen.include(active),
            }
        }
        true
    }

    pub fn last_tablet(&self) -> Option<TabletId> {
        self.0.last_key_value().map(|(&id, _)| id)
    }

    pub fn after_tablet(&self, after: Option<TabletId>) -> impl Iterator<Item = TabletId> + '_ {
        use std::ops::Bound::{Excluded, Unbounded};
        self.0
            .range((after.map_or(Unbounded, Excluded), Unbounded))
            .map(|(&id, _)| id)
    }

    pub fn iter(&self) -> impl Iterator<Item = (TabletId, Generations)> + '_ {
        self.0.iter().map(|(&tablet, &pending)| (tablet, pending))
    }

    /// None drops retired or fully reclaimed tablets. (0, 0) keeps all redo.
    pub fn acknowledge(&mut self, coverage: impl Fn(TabletId) -> Option<(u64, u64)>) {
        self.0.retain(|&tablet, pending| {
            let Some((through, replay_lsn)) = coverage(tablet) else {
                return false;
            };
            pending.trim(through, replay_lsn);
            pending.frozen.is_some() || pending.active.is_some()
        });
    }
}
