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

//! Outstanding WAL coverage is independent of physical memory generations.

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

    pub fn remaining(mut self, through: u64, replay_lsn: u64) -> Option<Self> {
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

#[derive(Default)]
pub(crate) struct DirtyTablets(BTreeMap<TabletId, RedoRange>);

impl DirtyTablets {
    pub fn record(&mut self, tablet: TabletId, lsn: u64, scn: u64, last_scn: u64) {
        let range = RedoRange {
            first: RedoStart { lsn, scn },
            last_scn,
        };
        self.0
            .entry(tablet)
            .and_modify(|r| r.include(range))
            .or_insert(range);
    }

    pub fn covered_by(&self, tablet: TabletId, through: u64) -> bool {
        self.0.get(&tablet).is_none_or(|r| r.last_scn <= through)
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

    pub fn iter(&self) -> impl Iterator<Item = (TabletId, RedoRange)> + '_ {
        self.0.iter().map(|(&tablet, &pending)| (tablet, pending))
    }

    /// None drops retired or fully reclaimed tablets. (0, 0) keeps all redo.
    pub fn acknowledge(&mut self, coverage: impl Fn(TabletId) -> Option<(u64, u64)>) {
        self.0.retain(|&tablet, pending| {
            let Some((through, replay_lsn)) = coverage(tablet) else {
                return false;
            };
            let Some(range) = pending.remaining(through, replay_lsn) else {
                return false;
            };
            *pending = range;
            true
        });
    }
}
