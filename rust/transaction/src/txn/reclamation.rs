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

//! Reclamation after storage installs a tablet publication. A new dependency takes the
//! state write lock, then the tablet’s pin shard. It publishes new read requirements
//! under both locks before releasing either. A physical reader checks the
//! mirrored requirement and registers its lease under the same shard.

use super::{Engine, Error, PhysicalReadLease, Result, Snapshot, Publication, TabletId, TxId};
use crate::TabletPublication;
use std::{
    collections::{BTreeMap, btree_map::Entry},
    num::NonZeroUsize,
    sync::{Arc, RwLock, atomic::Ordering},
};

#[derive(Default)]
pub(super) struct PhysicalReadPins([RwLock<PhysicalReadPinState>; 32]);

#[derive(Default)]
struct PhysicalReadPinState {
    leases: BTreeMap<(TabletId, Option<TabletPublication>), usize>,
    // An absent entry uses the checkpoint. An explicit None keeps a resident-only view.
    dependencies: BTreeMap<TabletId, Option<TabletPublication>>,
}

impl PhysicalReadPinState {
    fn has_lease(&self, tablet: TabletId) -> bool {
        self.leases.range((tablet, None)..).next().is_some_and(|((id, _), _)| *id == tablet)
    }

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

    pub(super) fn from_state(state: &Publication) -> Self {
        let pins = Self::default();
        for (&tablet, &root) in &state.tablets.physical_dependencies {
            pins.shard(tablet).write().unwrap().dependencies.insert(tablet, Some(root));
        }
        pins
    }
}

#[derive(Clone, Copy)]
enum Eviction {
    SnapshotFloor,
    Resume,
    DurableHistory,
    PublishedHistory { floor: u64 },
}

pub(super) fn validate_publication(tablet: TabletId, coverage: Option<TabletPublication>) -> Result<()> {
    if coverage.is_some_and(|proof| {
        proof.tablet != tablet || proof.from_exclusive >= proof.through || proof.replay_lsn == 0
    }) {
        return Err(Error::InvalidVersion);
    }
    Ok(())
}

pub(super) fn require_coverage(required: Option<&TabletPublication>, supplied: Option<TabletPublication>) -> Result<()> {
    if required.is_some_and(|required| !supplied.is_some_and(|proof| proof.covers(*required))) {
        return Err(Error::PhysicalMergeRequired);
    }
    Ok(())
}

pub(super) struct DeferredEviction {
    installed: TabletPublication,
    position: wal::BaseInfo,
    ready_after: u64,
    // A complete export is certified for this publication only. A restart
    // or a different cutoff must fall back to the ordinary snapshot floor.
    published_floor: Option<u64>,
    full_pass: bool,
}

pub(super) struct PendingPublication {
    coverage: TabletPublication,
    writes: BTreeMap<TxId, u64>,
    after: Option<Arc<[u8]>>,
}

pub(super) struct InsertCoverage {
    tablet: TabletId,
    generation: u64,
    discarded: Option<u64>,
    required: Option<TabletPublication>,
}

impl Publication {
    fn defer_eviction(
        &mut self, installed: TabletPublication, position: wal::BaseInfo,
        ready_after: u64, published_floor: Option<u64>,
    ) {
        let entry = self.tablets.deferred_evictions.entry(installed.tablet).or_insert(DeferredEviction {
            installed, position, ready_after, published_floor: None, full_pass: false,
        });
        if installed.covers(entry.installed) {
            entry.published_floor = published_floor;
            entry.installed = installed;
            entry.position = position;
            entry.ready_after = entry.ready_after.max(ready_after);
            entry.full_pass = false;
        }
    }

    pub(crate) fn required_root(&self, id: TabletId) -> Result<Option<TabletPublication>> {
        if let Some(&root) = self.tablets.physical_dependencies.get(&id) { return Ok(Some(root)); }
        if self.tablets.resident_only.contains(&id) { return Ok(None); }
        self.tablets.pages.dependency(id)
    }

    pub(super) fn discarded_through(&self, id: TabletId) -> Result<Option<u64>> {
        match self.tablets.discarded_versions.get(&id) {
            Some(&version) => Ok(Some(version)),
            None => self.tablets.pages.discarded(id),
        }
    }

    // Only the selected pages are immutable between installations. Eviction
    // and older physical leases can override their answers under Publication at any
    // time, including between admission retries in the same statement.
    pub(super) fn insert_coverage(
        &self, tablet: TabletId, entry: &super::TxEntry,
    ) -> Result<(Option<u64>, Option<TabletPublication>)> {
        if !self.tablets.pages.has_coverage_pages()
            || self.tablets.physical_dependencies.contains_key(&tablet)
            || self.tablets.resident_only.contains(&tablet)
            || self.tablets.discarded_versions.contains_key(&tablet)
        {
            return Ok((self.discarded_through(tablet)?, self.required_root(tablet)?));
        }

        let generation = self.checkpoints.installed_page_generation;
        let writer = &entry.workspace().writer;
        if let Some(hit) = writer.lock().unwrap().insert_coverage.as_ref()
            .filter(|c| c.tablet == tablet && c.generation == generation)
        {
            return Ok((hit.discarded, hit.required));
        }
        let discarded = self.tablets.pages.discarded(tablet)?;
        let required = self.tablets.pages.dependency(tablet)?;
        let coverage = InsertCoverage { tablet, generation, discarded, required };
        match &mut writer.lock().unwrap().insert_coverage {
            Some(slot) => **slot = coverage,
            empty @ None => *empty = Some(Box::new(coverage)),
        }
        Ok((discarded, required))
    }

    pub(super) fn require_physical_coverage(
        &self,
        tablet: TabletId,
        coverage: Option<TabletPublication>,
    ) -> Result<()> {
        require_coverage(self.required_root(tablet)?.as_ref(), coverage)
    }

    pub(crate) fn published_write(&self, tablet: TabletId, id: TxId, sequence: u64) -> Option<TabletPublication> {
        let publication = self.tablets.pending_publications.get(&tablet)?;
        (sequence <= *publication.writes.get(&id)?).then_some(publication.coverage)
    }

    pub(crate) fn checkpoint_requires_tablet(&self, tablet: TabletId) -> bool {
        self.checkpoints.selected_tablets.contains_key(&tablet)
    }

    pub(super) fn published_writes(&self, tablet: TabletId) -> Option<&BTreeMap<TxId, u64>> {
        self.tablets.pending_publications
            .get(&tablet)
            .map(|publication| &publication.writes)
    }
}

impl super::Reader {
    /// Selection may run ahead of eviction. A lease on an older view must
    /// keep its prior read requirement until eviction actually succeeds.
    pub(super) fn install_pages(&self, state: &mut Publication, records: &crate::CheckpointRecords) -> Result<()> {
        let mut shards = self.physical_read_pins.0.each_ref().map(|s| s.write().unwrap());
        // Resolve every fallible page read before acknowledging the dirty
        // set. If a page fails to load the previous cut stays intact, including
        // the dependencies seen by physical readers. Only blocked roots need
        // temporary storage. Pin shards keep their set stable through install.
        let mut blocked = Vec::new();
        for &root in records.required_publications() {
            let id = root.tablet;
            if shards[id.0 as usize % shards.len()].blocks(root) {
                blocked.push((id, state.required_root(id)?));
            }
        }
        state.transactions.records.acknowledge(records)?;
        let mut blocked = blocked.into_iter().peekable();
        for &root in records.required_publications() {
            let id = root.tablet;
            let shard = &mut shards[id.0 as usize % self.physical_read_pins.0.len()];
            if let Some((_, prior)) = blocked.next_if(|&(tablet, _)| tablet == id) {
                shard.dependencies.insert(id, prior);
                if let Some(old) = prior {
                    state.tablets.physical_dependencies.insert(id, old);
                } else {
                    state.tablets.resident_only.insert(id);
                }
            } else if state.transactions.records.clean_storage_page(id.0 >> crate::checkpoint::PAGE_BITS) {
                state.tablets.physical_dependencies.remove(&id);
                state.tablets.resident_only.remove(&id);
                shard.dependencies.remove(&id);
            }
        }
        state.tablets.pages.acknowledge(records);
        state.checkpoints.installed_page_generation = records.checkpoint().generation;
        drop(shards);
        for page in records.physical_pages() {
            if state.transactions.records.clean_storage_page(page) {
                state.tablets.discarded_versions.extract_if(crate::checkpoint::page_range(page), |_,_| true).for_each(drop);
            }
        }
        for page in records.live_pages() {
            if state.transactions.records.clean_topology_page(page) {
                state.tablets.live_tablets.extract_if(crate::checkpoint::page_range(page), |_| true).for_each(drop);
            }
        }
        Ok(())
    }

    pub(crate) fn require_replay_coverage(&self, state: &mut Publication, root: TabletPublication) {
        state.transactions.records.mark_storage(root.tablet);
        state.tablets.physical_dependencies.insert(root.tablet, root);
        self.physical_read_pins.shard(root.tablet).write().unwrap().dependencies.insert(root.tablet, Some(root));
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
        validate_publication(tablet, coverage)?;
        if self.handles.reader.fenced.load(Ordering::Acquire) {
            return Err(Error::Fenced);
        }
        let _view = self.validate_view()?;
        let shard = self.handles.reader.physical_read_pins.shard(tablet);
        let mut pins = shard.write().unwrap();
        if self.handles.reader.fenced.load(Ordering::Acquire) {
            return Err(Error::Fenced);
        }
        let required = match pins.dependencies.get(&tablet) {
            Some(&root) => root,
            None => self.handles.reader.pages.dependency(tablet)?,
        };
        require_coverage(required.as_ref(), coverage)?;
        *pins.leases.entry((tablet, coverage)).or_default() += 1;
        Ok(PhysicalReadLease {
            snapshot: self.clone(),
            tablet,
            coverage,
            projection: Vec::new(),
            points: Default::default(),
            live_at_snapshot: Default::default(),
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
        self.evict_published_rows(boundary, installed, budget, Eviction::SnapshotFloor)
    }

    /// The installed root contains committed history down to `floor`. Readers
    /// must pin that root or a covering successor before relying on the disk image.
    pub fn evict_published_history(
        &self, boundary: &crate::TabletFreezeBoundary, installed: TabletPublication,
        budget: NonZeroUsize, floor: u64,
    ) -> Result<(usize, bool)> {
        if !boundary.complete_prefix || boundary.omitted_retired_history
            || installed.through != boundary.position.prev_scn || installed.from_exclusive != 0
        {
            return Err(Error::InvalidVersion);
        }
        self.evict_published_rows(boundary, installed, budget, Eviction::PublishedHistory { floor })
    }

    fn evict_published_rows(
        &self, boundary: &crate::TabletFreezeBoundary, installed: TabletPublication,
        budget: NonZeroUsize, policy: Eviction,
    ) -> Result<(usize, bool)> {
        if installed.tablet.0 == 0 {
            return Err(Error::InvalidVersion);
        }
        self.validate_tablet_publication(boundary, installed)?;
        if let Some(writes) = boundary.pending.as_ref().filter(|_| installed.through == boundary.position.prev_scn) {
            let mut pending = writes.lock().unwrap();
            if !pending.is_empty() {
                let mut state = self.reader.state.write().unwrap();
                state.running()?;
                let publication = state
                    .tablets.pending_publications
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
        self.evict_at_applied_position(installed, budget, Some(boundary.position), policy)
    }

    /// Resume eviction from the durable Tablet root, including after restart.
    /// The storage owner must supply coverage read directly from the installed
    /// root and preserve its history for physically backed reads.
    pub fn evict_installed_tablet_rows(
        &self,
        installed: TabletPublication,
        budget: NonZeroUsize,
    ) -> Result<(usize, bool)> {
        self.evict_at_applied_position(installed, budget, None, Eviction::Resume)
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
    /// Limit entries examined, including blocked leases. Keep the end of
    /// the pass fixed so new publications cannot keep a worker awake forever.
    pub fn tablets_for_eviction(
        &self,
        remaining: &mut Option<std::ops::RangeInclusive<TabletId>>,
        limit: NonZeroUsize,
    ) -> Vec<TabletId> {
        let state = self.reader.state.read().unwrap();
        let pending = &state.tablets.deferred_evictions;
        let range = remaining.take();
        if pending.is_empty() || state.fenced {
            return Vec::new();
        }
        let range = range.unwrap_or_else(|| {
            *pending.first_key_value().unwrap().0..=*pending.last_key_value().unwrap().0
        });
        let end = *range.end();
        let mut entries = pending.range(range);
        let floor = state.snapshots.oldest().unwrap_or(u64::MAX);
        let readable = (state.transactions.active_count() == 0)
            .then(|| state.read_floor());
        let ready = entries.by_ref().take(limit.get()).filter_map(|(&id, work)| {
            let covered = work.published_floor.zip(readable).is_some_and(|(from, oldest)| from <= oldest);
            ((work.ready_after <= floor || covered)
                && !self.reader.physical_read_pins.shard(id).read().unwrap().blocks(work.installed)
                && !state.tablets.rows.export_pinned(id)).then_some(id)
        }).collect();
        *remaining = entries.next().map(|(&next, _)| next..=end);
        ready
    }

    // Once the full interval is already marked discarded, further removals
    // do not change the checkpoint, coverage or lease requirements. Existing
    // leases were checked when the root was published; new leases must cover
    // that root. A shared guard keeps the generation and proof stable.
    fn resume_covered(
        &self, installed: TabletPublication, budget: NonZeroUsize,
        policy: Eviction, batch: &mut memtable::ReclaimBatch<crate::mvcc::VersionChain>,
    ) -> Result<Option<(usize, bool)>> {
        let id = installed.tablet;
        let state = self.reader.state.read().unwrap();
        state.running()?;
        if state.tablets.physical_dependencies.get(&id) != Some(&installed)
            || state.tablets.discarded_versions.get(&id).is_none_or(|&v| v < installed.through)
            || state.tablets.retired_tablets.contains_key(&id)
            || state.tablets.pending_publications.contains_key(&id)
            || state.tablets.deferred_evictions.contains_key(&id)
            || !state.tablets.rows.has_pending_committed_reclaim(installed)
            || matches!(policy, Eviction::DurableHistory) && state.transactions.active_count() != 0
            || state.snapshots.oldest().is_some_and(|v| v < installed.through)
        {
            return Ok(None);
        }
        let Some((result, more)) = state.tablets.rows.resume_covered(batch, installed, budget) else {
            return Ok(None);
        };
        drop(state);
        let removed = result.removed_versions();
        drop(result);
        if !more || batch.emptied() {
            let mut state = self.reader.state.write().unwrap();
            if !more { state.tablets.rows.retire_completed_pass(id); }
            if batch.emptied() { state.tablets.rows.forget_empty_tablet(id); }
        }
        Ok(Some((removed, more)))
    }

    fn evict_at_applied_position(
        &self, installed: TabletPublication, budget: NonZeroUsize, certified: Option<wal::BaseInfo>,
        policy: Eviction,
    ) -> Result<(usize, bool)> {
        // An unrelated append after the installed root cannot invalidate its
        // coverage. A root ahead of the prefix still needs its exact certificate.
        let position = match self.wal.applied_tail() {
            Err(wal::Error::ApplyPending) => {
                let prefix = self.wal.applied_boundary().map_err(Error::Wal)?;
                if installed.through <= prefix.prev_scn && installed.replay_lsn <= prefix.curr_lsn {
                    prefix
                } else {
                    certified.or_else(|| {
                        let state = self.reader.state.read().unwrap();
                        state.tablets.deferred_evictions.get(&installed.tablet)
                            .filter(|work| work.installed == installed).map(|work| work.position)
                    }).ok_or(Error::Wal(wal::Error::ApplyPending))?
                }
            }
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
        let mut batch = memtable::ReclaimBatch::default();
        if let Some(progress) = self.resume_covered(installed, budget, policy, &mut batch)? {
            return Ok(progress);
        }
        let retired;
        let (result, more) = {
            let mut state = self.reader.state.write().unwrap();
            state.running()?;
            if state.tablets.retired_tablets.contains_key(&installed.tablet) {
                state.tablets.pending_publications.remove(&installed.tablet);
                return Ok((0, false));
            }
            let target = state.latest_version.min(installed.through);
            // Check writer admission and snapshot retention while holding the same
            // state lock that publishes the eviction. Keep normal reclamation
            // progressing if a writer entered after the flush was staged.
            let snapshot_limit = || target.min(state.snapshots.oldest().unwrap_or(u64::MAX));
            let no_writers = || state.transactions.active_count() == 0;
            let published_floor = match policy {
                Eviction::PublishedHistory { floor } => Some(floor),
                Eviction::Resume => state.tablets.deferred_evictions.get(&installed.tablet)
                    .filter(|work| work.installed == installed)
                    .and_then(|work| work.published_floor),
                _ => None,
            };
            let through = match policy {
                Eviction::DurableHistory if no_writers() => target,
                Eviction::DurableHistory => return Ok((0, false)),
                _ if no_writers() && published_floor.is_some_and(|floor| {
                    floor <= state.read_floor()
                }) => target,
                _ => snapshot_limit(),
            };
            // Publication and eviction run under different locks. A later
            // publisher may have already reclaimed against a newer root.
            // Only that root can authorize further eviction in this case.
            let required = state.required_root(installed.tablet)?;
            if required.is_some_and(|root| root.through > installed.through && root.covers(installed)) {
                return Ok((0, false));
            }
            require_coverage(required.as_ref(), Some(installed))?;
            let mut pins = self.reader.physical_read_pins.shard(installed.tablet).write().unwrap();
            if pins.blocks(installed) || state.tablets.rows.export_pinned(installed.tablet) {
                state.defer_eviction(installed, position, through, published_floor);
                return Ok((0, false));
            }
            let at_start = !state.tablets.rows.has_pending_committed_reclaim(installed);
            // Detachment preserves the old view. Only in-place edits must
            // wait for reservations that may still be reading its chains.
            retired = state.tablets.rows.detach_decided(installed, through);
            let writing = state.tablets.rows.writing(installed.tablet);
            let super::TabletDirectory { pending_publications, rows, .. } = &mut state.tablets;
            let mut pending_images = Vec::new();
            let mut more_pending = false;
            if let Entry::Occupied(mut entry) = pending_publications.entry(installed.tablet) {
                let publication = entry.get_mut();
                if !writing && installed.covers(publication.coverage) {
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
            let Publication {
                transactions,
                tablets: super::TabletDirectory { rows, discarded_versions, physical_dependencies, .. },
                ..
            } = &mut *state;
            let mut result = if writing {
                crate::mvcc::CommittedReclaim::default()
            } else {
                rows.reclaim_versions(&mut batch, installed, target, through, budget)
            };
            if retired.is_some() {
                result.discarded_through = through;
            }
            if retired.is_some() || result.removed_versions() > 0 {
                let prior = discarded_versions.entry(installed.tablet).or_default();
                *prior = (*prior).max(result.discarded_through);
            }
            if retired.is_some() || !pending_images.is_empty() || result.removed_versions() > 0 {
                transactions.records.mark_storage(installed.tablet);
                physical_dependencies.insert(installed.tablet, installed);
                pins.dependencies.insert(installed.tablet, Some(installed));
            }
            result.images.append(&mut pending_images);
            let more = !writing && (more_pending || rows.has_pending_committed_reclaim(installed));
            if writing {
                state.defer_eviction(installed, position, through, published_floor);
            } else if result.protected_through > through {
                state.defer_eviction(installed, position, result.protected_through, published_floor);
            } else if let Some(entry) = state.tablets.deferred_evictions.get_mut(&installed.tablet) {
                if at_start {
                    entry.full_pass = through >= entry.ready_after && installed.covers(entry.installed);
                }
                if entry.full_pass && !more {
                    state.tablets.deferred_evictions.remove(&installed.tablet);
                }
            }
            (result, more)
        };
        // Visibility is published. Release the index before reacquiring Publication.
        let removed = result.removed_versions();
        drop(result);
        if batch.emptied() {
            self.reader.state.write().unwrap().tablets.rows.forget_empty_tablet(installed.tablet);
        }
        let detached = retired.map_or(0, crate::mvcc::RetiredTables::release);
        Ok((detached + removed, more))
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

impl Engine {
    /// Called under the storage owner's checkpoint selection guard. A captured
    /// but not yet selected checkpoint cannot authorize losing the old rows.
    pub fn prepare_retirement(&self, tablet: TabletId, version: u64) -> Result<bool> {
        let detached = {
            let mut state = self.reader.state.write().unwrap();
            state.running()?;
            if state.tablets.retired_tablets.get(&tablet) != Some(&version)
                || version > state.checkpoints.selected_read_floor
                || version > state.read_floor()
                || state.checkpoint_requires_tablet(tablet)
                || state.tablets.pages.dependency(tablet)?.is_some()
            {
                return Ok(false);
            }
            let mut pins = self.reader.physical_read_pins.shard(tablet).write().unwrap();
            if pins.has_lease(tablet) {
                return Ok(false);
            }
            let Some(detached) = state.tablets.rows.detach_retired(tablet) else { return Ok(false) };
            pins.dependencies.remove(&tablet);
            state.tablets.physical_dependencies.remove(&tablet);
            state.tablets.discarded_versions.remove(&tablet);
            state.tablets.pending_publications.remove(&tablet);
            state.tablets.resident_only.remove(&tablet);
            detached
        };
        detached.release();
        Ok(true)
    }

    /// Only after successful physical deletion, while selection is still pinned.
    /// A crash before the next checkpoint repeats the idempotent deletion.
    pub fn finish_retirement(&self, tablet: TabletId, version: u64) -> Result<()> {
        let mut state = self.reader.state.write().unwrap();
        state.running()?;
        if state.tablets.retired_tablets.get(&tablet) != Some(&version)
            || version > state.checkpoints.selected_read_floor || state.tablets.rows.contains_tablet(tablet)
        {
            return Err(Error::InvalidCheckpoint);
        }
        // A lease may have been acquired after prepare but before physical
        // removal. Its overlay must keep reporting an empty tablet until drop.
        let pins = self.reader.physical_read_pins.shard(tablet).read().unwrap();
        if pins.has_lease(tablet) {
            return Ok(());
        }
        state.tablets.retired_tablets.remove(&tablet);
        state.tablets.retirement_floors.remove(&(version, tablet));
        state.transactions.records.mark_topology(tablet);
        state.transactions.records.mark_storage(tablet);
        Ok(())
    }
}
