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

//! Reclamation after storage installs a tablet publication. Eviction takes the
//! state write lock, then the pin mutex. It publishes new read requirements
//! under both locks before releasing either. A physical reader checks the
//! mirrored requirement and registers its lease under the pin mutex alone.

use super::{Engine, Error, PhysicalReadLease, Result, Snapshot, State, TabletId, TxId};
use crate::TabletPublication;
use std::{
    collections::{BTreeMap, btree_map::Entry},
    num::NonZeroUsize,
    sync::{Arc, Mutex, atomic::Ordering},
};

#[derive(Default)]
pub(super) struct PhysicalReadPins(Mutex<PhysicalReadPinState>);

#[derive(Default)]
struct PhysicalReadPinState {
    leases: BTreeMap<TabletId, BTreeMap<Option<TabletPublication>, usize>>,
    dependencies: BTreeMap<TabletId, TabletPublication>,
}

impl PhysicalReadPins {
    pub(super) fn from_state(state: &State) -> Self {
        Self(Mutex::new(PhysicalReadPinState {
            dependencies: state.physical_dependencies.clone(),
            ..Default::default()
        }))
    }
}

fn require_coverage(required: Option<&TabletPublication>, supplied: Option<TabletPublication>) -> Result<()> {
    if required.is_some_and(|required| !supplied.is_some_and(|proof| proof.covers(*required))) {
        return Err(Error::PhysicalMergeRequired);
    }
    Ok(())
}

pub(super) struct PendingPublication {
    coverage: TabletPublication,
    writes: BTreeMap<TxId, u64>,
    after: Option<Arc<[u8]>>,
}

impl State {
    pub(super) fn require_physical_coverage(
        &self,
        tablet: TabletId,
        coverage: Option<TabletPublication>,
    ) -> Result<()> {
        require_coverage(self.physical_dependencies.get(&tablet), coverage)
    }

    pub(super) fn published_writes(&self, tablet: TabletId) -> Option<&BTreeMap<TxId, u64>> {
        self.live
            .pending_publications
            .get(&tablet)
            .map(|publication| &publication.writes)
    }
}

impl Snapshot {
    /// Bind a live read to the exact pinned physical tables that back it.
    /// Use `None` when the loaded tables have no certified transaction coverage.
    pub fn pin_physical(
        &self,
        tablet: TabletId,
        coverage: Option<TabletPublication>,
    ) -> Result<PhysicalReadLease> {
        if coverage.is_some_and(|proof| {
            proof.tablet != tablet || proof.from_exclusive >= proof.through || proof.replay_lsn == 0
        }) {
            return Err(Error::InvalidVersion);
        }
        if self.handles.reader.fenced.load(Ordering::Acquire) {
            return Err(Error::Fenced);
        }
        let _view = self.validate_view()?;
        let mut pins = self.handles.reader.physical_read_pins.0.lock().unwrap();
        if self.handles.reader.fenced.load(Ordering::Acquire) {
            return Err(Error::Fenced);
        }
        require_coverage(pins.dependencies.get(&tablet), coverage)?;
        *pins
            .leases
            .entry(tablet)
            .or_default()
            .entry(coverage)
            .or_default() += 1;
        Ok(PhysicalReadLease {
            snapshot: self.clone(),
            tablet,
            coverage,
            projection: Vec::new(),
            prefetched: Mutex::new(None),
        })
    }
}

impl Drop for PhysicalReadLease {
    fn drop(&mut self) {
        let mut all_pins = self.snapshot.handles.reader.physical_read_pins.0.lock().unwrap();
        let pins = all_pins.leases.get_mut(&self.tablet).unwrap();
        let Entry::Occupied(mut pin) = pins.entry(self.coverage) else {
            unreachable!("a physical read lease owns a pin");
        };
        *pin.get_mut() -= 1;
        if *pin.get() == 0 {
            pin.remove();
        }
        if pins.is_empty() {
            all_pins.leases.remove(&self.tablet);
        }
    }
}

impl Engine {
    /// Remove all covered versions through the oldest live snapshot.
    /// This preserves the in-memory conflict checks of existing writers.
    /// The storage owner must preserve history through `oldest_readable_version`
    /// and supply a pinned physical base for subsequent reads. The result
    /// contains the number of removed versions and whether this pass has more
    /// keys to examine. Run another pass after a blocked reader releases.
    pub fn evict_published_tablet_rows(
        &self,
        boundary: &crate::TabletFreezeBoundary,
        installed: TabletPublication,
        budget: NonZeroUsize,
    ) -> Result<(usize, bool)> {
        if installed.tablet.0 == 0 {
            return Err(Error::InvalidVersion);
        }
        self.validate_tablet_publication(boundary, installed)?;
        if installed.through == boundary.position.prev_scn {
            let mut pending = boundary.pending.lock().unwrap();
            if !pending.is_empty() {
                let mut state = self.state.write().unwrap();
                state.running()?;
                let publication = state
                    .live
                    .pending_publications
                    .entry(installed.tablet)
                    .or_insert_with(|| PendingPublication {
                        coverage: installed,
                        writes: BTreeMap::new(),
                        after: None,
                    });
                if installed.covers(publication.coverage) {
                    publication.coverage = installed;
                }
                for (id, sequence) in std::mem::take(&mut *pending) {
                    let last = publication.writes.entry(id).or_default();
                    *last = (*last).max(sequence);
                }
                publication.after = None;
            }
        }
        self.evict_installed_tablet_rows(installed, budget)
    }

    /// Resume eviction from the durable Tablet root, including after restart.
    /// The storage owner must supply coverage read directly from the installed
    /// root and preserve its history for physically backed reads.
    pub fn evict_installed_tablet_rows(
        &self,
        installed: TabletPublication,
        budget: NonZeroUsize,
    ) -> Result<(usize, bool)> {
        let position = self.wal.applied_tail().map_err(Error::Wal)?;
        if installed.tablet.0 == 0
            || installed.from_exclusive >= installed.through
            || installed.replay_lsn == 0
            || installed.replay_lsn > position.curr_lsn
            || installed.through > position.prev_scn
            || (installed.replay_lsn == position.curr_lsn) != (installed.through == position.prev_scn)
        {
            return Err(Error::InvalidVersion);
        }
        let (reclaimed, more) = {
            let mut state = self.state.write().unwrap();
            state.running()?;
            if state.retired_tablets.contains_key(&installed.tablet) {
                state.live.pending_publications.remove(&installed.tablet);
                return Ok((0, false));
            }
            let through = state
                .latest_version
                .min(installed.through)
                .min(self.snapshots.oldest().unwrap_or(u64::MAX));
            let mut pins = self.physical_read_pins.0.lock().unwrap();
            if pins.leases.get(&installed.tablet).is_some_and(|pins| {
                pins.keys()
                    .any(|proof| !proof.is_some_and(|proof| proof.covers(installed)))
            }) {
                return Ok((0, false));
            }
            state.require_physical_coverage(installed.tablet, Some(installed))?;
            let State { live, rows, .. } = &mut *state;
            let mut pending_images = Vec::new();
            let mut more_pending = false;
            if let Entry::Occupied(mut entry) = live.pending_publications.entry(installed.tablet) {
                let publication = entry.get_mut();
                if installed.covers(publication.coverage) && !rows.scan_images_are_borrowed() {
                    pending_images = rows.release_published_images(
                        installed.tablet,
                        &publication.writes,
                        &mut publication.after,
                        budget,
                    );
                    more_pending = publication.after.is_some();
                    if !more_pending {
                        entry.remove();
                    }
                }
            }
            let State {
                rows,
                transactions,
                discarded_versions,
                physical_dependencies,
                ..
            } = &mut *state;
            let mut discarded = 0;
            let mut reclaimed = if through > installed.from_exclusive {
                rows.reclaim_committed(
                    installed.tablet,
                    through,
                    installed.from_exclusive,
                    budget,
                    transactions,
                    &mut discarded,
                )
            } else {
                Vec::new()
            };
            if !reclaimed.is_empty() {
                let prior = discarded_versions.entry(installed.tablet).or_default();
                *prior = (*prior).max(discarded);
            }
            if !pending_images.is_empty() || !reclaimed.is_empty() {
                physical_dependencies.insert(installed.tablet, installed);
                pins.dependencies.insert(installed.tablet, installed);
            }
            reclaimed.append(&mut pending_images);
            (
                reclaimed,
                more_pending || rows.has_pending_committed_reclaim(installed.tablet),
            )
        };
        Ok((reclaimed.len(), more))
    }

    fn validate_tablet_publication(
        &self,
        boundary: &crate::TabletFreezeBoundary,
        installed: TabletPublication,
    ) -> Result<()> {
        self.check_owner(&boundary.owner)?;
        let position = boundary.position;
        let installs_export =
            installed.through == position.prev_scn && installed.replay_lsn == position.curr_lsn;
        let covers_base =
            installed.through == boundary.lower_exclusive && installed.replay_lsn <= position.curr_lsn;
        if installed.tablet != boundary.tablet
            || installed.from_exclusive > boundary.lower_exclusive
            || installed.from_exclusive >= installed.through
            || installed.replay_lsn == 0
            || !(installs_export || covers_base)
        {
            return Err(Error::InvalidVersion);
        }
        Ok(())
    }
}
