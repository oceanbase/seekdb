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
//! state write lock, then the tablet’s pin shard. It publishes new read requirements
//! under both locks before releasing either. A physical reader checks the
//! mirrored requirement and registers its lease under the same shard.

use super::{Engine, Error, PhysicalReadLease, Result, Snapshot, State, TabletId, TxId};
use crate::TabletPublication;
use std::{
    collections::{BTreeMap, btree_map::Entry},
    num::NonZeroUsize,
    sync::{Arc, Mutex, RwLock, atomic::Ordering},
};

#[derive(Default)]
pub(super) struct PhysicalReadPins([RwLock<PhysicalReadPinState>; 32]);

#[derive(Default)]
struct PhysicalReadPinState {
    leases: BTreeMap<(TabletId, Option<TabletPublication>), usize>,
    dependencies: BTreeMap<TabletId, TabletPublication>,
}

impl PhysicalReadPinState {
    fn blocks(&self, root: TabletPublication) -> bool {
        self.leases.range((root.tablet, None)..)
            .take_while(|((tablet, _), _)| *tablet == root.tablet)
            .any(|((_, proof), _)| !proof.is_some_and(|proof| proof.covers(root)))
    }
}

impl PhysicalReadPins {
    fn shard(&self, tablet: TabletId) -> &RwLock<PhysicalReadPinState> {
        &self.0[tablet.0 as usize % self.0.len()]
    }

    pub(super) fn from_state(state: &State) -> Self {
        let pins = Self::default();
        for (&tablet, &root) in &state.physical_dependencies {
            pins.shard(tablet).write().unwrap().dependencies.insert(tablet, root);
        }
        pins
    }
}

#[derive(Clone, Copy)]
enum Eviction {
    SnapshotFloor { no_pending_sstables: bool },
    DurableHistory,
}

fn require_coverage(required: Option<&TabletPublication>, supplied: Option<TabletPublication>) -> Result<()> {
    if required.is_some_and(|required| !supplied.is_some_and(|proof| proof.covers(*required))) {
        return Err(Error::PhysicalMergeRequired);
    }
    Ok(())
}

pub(super) struct DeferredEviction {
    installed: TabletPublication,
    position: wal::BaseInfo,
    ready_after: u64,
    full_pass: bool,
}

pub(super) struct PendingPublication {
    coverage: TabletPublication,
    writes: BTreeMap<TxId, u64>,
    after: Option<Arc<[u8]>>,
}

impl State {
    fn defer_eviction(&mut self, installed: TabletPublication, position: wal::BaseInfo, ready_after: u64) {
        let entry = self.live.deferred_evictions.entry(installed.tablet).or_insert(DeferredEviction {
            installed, position, ready_after, full_pass: false,
        });
        if installed.covers(entry.installed) {
            entry.installed = installed;
            entry.position = position;
            entry.ready_after = entry.ready_after.max(ready_after);
            entry.full_pass = false;
        }
    }

    pub(super) fn require_physical_coverage(
        &self,
        tablet: TabletId,
        coverage: Option<TabletPublication>,
    ) -> Result<()> {
        require_coverage(self.physical_dependencies.get(&tablet), coverage)
    }

    pub(crate) fn published_write_is_covered(&self, root: TabletPublication, id: TxId, sequence: u64) -> bool {
        self.live.pending_publications.get(&root.tablet).is_some_and(|publication| {
            root.covers(publication.coverage) && publication.writes.get(&id).is_some_and(|last| sequence <= *last)
        })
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
        let shard = self.handles.reader.physical_read_pins.shard(tablet);
        let mut pins = shard.write().unwrap();
        if self.handles.reader.fenced.load(Ordering::Acquire) {
            return Err(Error::Fenced);
        }
        require_coverage(pins.dependencies.get(&tablet), coverage)?;
        *pins.leases.entry((tablet, coverage)).or_default() += 1;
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
        let mut pins = self.snapshot.handles.reader.physical_read_pins.shard(self.tablet).write().unwrap();
        let Entry::Occupied(mut pin) = pins.leases.entry((self.tablet, self.coverage)) else {
            unreachable!("a physical read lease owns a pin");
        };
        *pin.get_mut() -= 1;
        if *pin.get() == 0 {
            pin.remove();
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
        self.evict_published_rows(boundary, installed, budget, false)
    }

    pub(crate) fn evict_published_rows(
        &self, boundary: &crate::TabletFreezeBoundary, installed: TabletPublication,
        budget: NonZeroUsize, no_pending_sstables: bool,
    ) -> Result<(usize, bool)> {
        if installed.tablet.0 == 0 {
            return Err(Error::InvalidVersion);
        }
        self.validate_tablet_publication(boundary, installed)?;
        if installed.through == boundary.position.prev_scn {
            let mut pending = boundary.pending.lock().unwrap();
            if !pending.is_empty() {
                let mut state = self.reader.state.write().unwrap();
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
        self.evict_at_applied_position(installed, budget, Some(boundary.position), Eviction::SnapshotFloor { no_pending_sstables })
    }

    /// Resume eviction from the durable Tablet root, including after restart.
    /// The storage owner must supply coverage read directly from the installed
    /// root and preserve its history for physically backed reads.
    pub fn evict_installed_tablet_rows(
        &self,
        installed: TabletPublication,
        budget: NonZeroUsize,
    ) -> Result<(usize, bool)> {
        self.evict_at_applied_position(installed, budget, None, Eviction::SnapshotFloor { no_pending_sstables: false })
    }

    /// Release rows after their complete committed MVCC history has been
    /// installed on disk. The storage owner must serve older snapshots from
    /// those versions and retain them through the oldest admitted snapshot.
    /// A transaction still using resident write-conflict history or a physical
    /// lease predating this root keeps its rows. Retry after it completes.
    pub fn evict_installed_history(
        &self, installed: TabletPublication, budget: NonZeroUsize,
    ) -> Result<(usize, bool)> {
        self.evict_at_applied_position(installed, budget, None, Eviction::DurableHistory)
    }

    /// Nominate installed tablets once their previously protected interval is readable from disk.
    /// The storage owner reopens the current root before authorizing any removal.
    pub fn tablets_for_eviction(&self) -> Vec<TabletId> {
        let state = self.reader.state.read().unwrap();
        if state.live.deferred_evictions.is_empty() || state.live.fenced {
            return Vec::new();
        }
        let floor = self.reader.snapshots.oldest().unwrap_or(u64::MAX);
        state.live.deferred_evictions.iter().filter_map(|(&id, work)| {
            (work.ready_after <= floor && !self.reader.physical_read_pins.shard(id).read().unwrap().blocks(work.installed) && !state.rows.tablet_images_are_borrowed(id)).then_some(id)
        }).collect()
    }

    fn evict_at_applied_position(
        &self, installed: TabletPublication, budget: NonZeroUsize, certified: Option<wal::BaseInfo>,
        policy: Eviction,
    ) -> Result<(usize, bool)> {
        // A live export certifies its applied position even while later
        // appends are pending. Recovery must establish its own applied cutoff.
        let position = match self.wal.applied_tail() {
            Err(wal::Error::ApplyPending) => certified.or_else(|| {
                // A retry must confirm the exact root certified by the earlier publication.
                let state = self.reader.state.read().unwrap();
                state.live.deferred_evictions.get(&installed.tablet)
                    .filter(|work| work.installed == installed).map(|work| work.position)
            }).ok_or(Error::Wal(wal::Error::ApplyPending))?,
            result => result.map_err(Error::Wal)?,
        };
        if installed.tablet.0 == 0
            || installed.from_exclusive >= installed.through
            || installed.replay_lsn == 0
            || installed.replay_lsn > position.curr_lsn
            || installed.through > position.prev_scn
            || (installed.replay_lsn == position.curr_lsn) != (installed.through == position.prev_scn)
        {
            return Err(Error::InvalidVersion);
        }
        let index;
        let mut tablet_rows;
        let (mut result, more) = {
            let mut state = self.reader.state.write().unwrap();
            state.running()?;
            if state.retired_tablets.contains_key(&installed.tablet) {
                state.live.pending_publications.remove(&installed.tablet);
                return Ok((0, false));
            }
            let target = state.latest_version.min(installed.through);
            let (through, no_pending_sstables) = match policy {
                Eviction::DurableHistory if state.live.undecided.load(Ordering::Relaxed) == 0 => (target, false),
                Eviction::DurableHistory => return Ok((0, false)),
                Eviction::SnapshotFloor { no_pending_sstables } => (
                    target.min(self.reader.snapshots.oldest().unwrap_or(u64::MAX)), no_pending_sstables,
                ),
            };
            let mut pins = self.reader.physical_read_pins.shard(installed.tablet).write().unwrap();
            state.require_physical_coverage(installed.tablet, Some(installed))?;
            if pins.blocks(installed) || state.rows.tablet_images_are_borrowed(installed.tablet) {
                state.defer_eviction(installed, position, through);
                return Ok((0, false));
            }
            let at_start = !state.rows.has_pending_committed_reclaim(installed);
            let State { live, rows, .. } = &mut *state;
            let mut pending_images = Vec::new();
            let mut more_pending = false;
            if let Entry::Occupied(mut entry) = live.pending_publications.entry(installed.tablet) {
                let publication = entry.get_mut();
                if installed.covers(publication.coverage) {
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
            index = if through > installed.from_exclusive {
                rows.reclaim_index(installed.tablet)
            } else {
                None
            };
            tablet_rows = index.as_ref().map(|index| index.write().unwrap());
            let mut result = if let Some(tablet_rows) = tablet_rows.as_mut() {
                rows.reclaim_versions(tablet_rows, installed, through, budget, transactions, no_pending_sstables)
            } else {
                // The entire interval is still protected; leave the index untouched.
                crate::mvcc::CommittedReclaim {
                    protected_through: if rows.contains_tablet(installed.tablet) { target } else { 0 },
                    ..Default::default()
                }
            };
            if result.removed_versions() > 0 {
                let prior = discarded_versions.entry(installed.tablet).or_default();
                *prior = (*prior).max(result.discarded_through);
            }
            if !pending_images.is_empty() || result.removed_versions() > 0 {
                physical_dependencies.insert(installed.tablet, installed);
                pins.dependencies.insert(installed.tablet, installed);
            }
            result.images.append(&mut pending_images);
            let more = more_pending || rows.has_pending_committed_reclaim(installed);
            if result.protected_through > through {
                state.defer_eviction(installed, position, result.protected_through);
            } else if let Some(entry) = state.live.deferred_evictions.get_mut(&installed.tablet) {
                if at_start {
                    entry.full_pass = through >= entry.ready_after && installed.covers(entry.installed);
                }
                if entry.full_pass && !more {
                    state.live.deferred_evictions.remove(&installed.tablet);
                }
            }
            (result, more)
        };
        // The tablet latch still excludes new reservations on these slots.
        // The coverage and visibility changes above are already published.
        let empty = tablet_rows.as_mut().is_some_and(|rows| rows.unlink_reclaimed(&mut result));
        drop(tablet_rows);
        drop(index);
        if empty {
            self.reader.state.write().unwrap().rows.forget_empty_tablet(installed.tablet);
        }
        Ok((result.removed_versions(), more))
    }

    fn validate_tablet_publication(
        &self,
        boundary: &crate::TabletFreezeBoundary,
        installed: TabletPublication,
    ) -> Result<()> {
        self.reader.check_owner(&boundary.owner)?;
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
