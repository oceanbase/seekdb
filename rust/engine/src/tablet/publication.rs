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

//! Atomic publication of durable tablet SSTables and coverage.

use std::num::NonZeroU64;
use std::sync::{Arc, MutexGuard};

use transaction::{
    FrozenRowVersion, FrozenTablet, FrozenTabletData, FrozenTabletRow, SnapshotId,
    TabletFreezeBoundary, TabletId, TabletPublication,
};

use super::{
    PinnedTable, BackfillAttempt, Error, InstalledFlush, PhysicalRow, PhysicalTablet, TabletView, TabletStore, sstable_manifest::Change,
    backfill_log, metadata::Key,
};

/// Check the SCN interval and WAL position of a publication replacing the pinned root.
fn extends_publication(
    previous: Option<TabletPublication>,
    next: TabletPublication,
    physical_start: u64,
    physical_end: u64,
) -> bool {
    if next.through != physical_end || next.from_exclusive >= next.through || next.replay_lsn == 0 {
        return false;
    }
    previous.map_or(physical_start <= next.from_exclusive, |previous| {
        previous.tablet == next.tablet
            && previous.from_exclusive == next.from_exclusive
            && previous.through == physical_start
            && previous.through < next.through
            && previous.replay_lsn < next.replay_lsn
    })
}

/// Owns the new blocks until the metadata transaction selects them. Pin the
/// exact input generation without retaining a KV snapshot across other writes.
pub(super) struct StagedFlush {
    prior: Arc<super::TabletView>,
    tables: Vec<PinnedTable>,
    coverage: TabletPublication,
    boundary: TabletFreezeBoundary,
    committed_floor: Option<u64>,
}

impl StagedFlush {
    fn tablet(&self) -> TabletId {
        self.coverage.tablet
    }

    pub(super) fn new_bytes(&self) -> u64 {
        // A flush appends at most one table. A coverage-only publication
        // keeps exactly the prior manifest, regardless of its total size.
        self.tables
            .get(self.prior.tables.len())
            .map_or(0, |t| t.encoded_bytes())
    }

    fn installed(self) -> InstalledFlush {
        tracing::debug!(
            tablet_id = self.coverage.tablet.0, through_scn = self.coverage.through,
            replay_lsn = self.coverage.replay_lsn, "tablet flush published"
        );
        InstalledFlush {
            coverage: self.coverage,
            boundary: self.boundary,
            committed_floor: self.committed_floor,
        }
    }
}

/// Build identity and the source version installed in the initial root.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Backfill {
    Reserved,
    Pending(SnapshotId),
    Published { source: SnapshotId, version: NonZeroU64 },
}

impl Backfill {
    pub(crate) fn matches_root(self, coverage: Option<TabletPublication>, history_floor: u64) -> bool {
        match self {
            Self::Published { version, .. } => coverage.is_some() && version.get() <= history_floor,
            Self::Reserved | Self::Pending(_) => coverage.is_none(),
        }
    }

    pub(crate) fn source(self) -> Option<SnapshotId> {
        match self {
            Self::Reserved => None,
            Self::Pending(source) | Self::Published { source, .. } => Some(source),
        }
    }

    pub(crate) fn is_pending(self) -> bool {
        !matches!(self, Self::Published { .. })
    }

    pub(crate) fn encode(self) -> [u8; 16] {
        let (source, version) = match self {
            // A zero source and nonzero flag reserves a root before DDL
            // allocates the snapshot hold. All zeroes mean no backfill.
            Self::Reserved => (0, 1),
            Self::Pending(source) => (source.0.get(), 0),
            Self::Published { source, version } => (source.0.get(), version.get()),
        };
        let mut bytes = [0; 16];
        bytes[..8].copy_from_slice(&source.to_be_bytes());
        bytes[8..].copy_from_slice(&version.to_be_bytes());
        bytes
    }

    pub(crate) fn decode(bytes: &[u8; 16]) -> Result<Option<Self>, Error> {
        let (id, version) = bytes.split_at(8);
        let source = NonZeroU64::new(u64::from_be_bytes(id.try_into().unwrap())).map(SnapshotId);
        let version = u64::from_be_bytes(version.try_into().unwrap());
        match (source, version) {
            (None, 0) => Ok(None),
            (None, 1) => Ok(Some(Self::Reserved)),
            (None, _) => Err(Error::Corrupt),
            (Some(source), 0) => Ok(Some(Self::Pending(source))),
            (Some(source), version) => Ok(Some(Self::Published { source, version: NonZeroU64::new(version).unwrap() })),
        }
    }
}

/// Coverage and history from the same pinned root as a tablet version stream.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct TabletRestorePoint {
    pub tablet: TabletId,
    pub coverage: Option<TabletPublication>,
    pub history_floor: u64,
    pub backfill: Option<Backfill>,
    pub attempt: Option<BackfillAttempt>,
}


impl super::TabletView {
    fn pending_delta_base(
        &self,
        key: &[u8],
        earlier: Option<(transaction::TxId, u64)>,
        through: u64,
    ) -> Result<Arc<[u8]>, Error> {
        let data = if let Some((transaction, sequence)) = earlier {
            let mut encoded = super::row_prefix(self.tablet, key);
            super::append_pending_identity(&mut encoded, transaction, sequence);
            let range = crate::kv::Range {
                start: std::ops::Bound::Included(encoded.clone()),
                end: std::ops::Bound::Included(encoded),
            };
            self.tables.iter().rev().find_map(|table| table.version_rows(range.clone(), false).next())
                .transpose().map_err(Error::sstable)?.map(|row| row.data)
        } else {
            self.read_version_at(key, through)?.map(|row| row.data)
        };
        match data {
            Some(FrozenTabletData::Value(base)) => Ok(base),
            _ => Err(Error::transaction(transaction::Error::PhysicalMergeRequired)),
        }
    }

    pub fn major_baseline(&self) -> Result<Option<u64>, Error> {
        Ok(self.major_baseline)
    }

    /// Read the row at the installed major baseline, even after the normal
    /// snapshot floor has passed it. History compaction retains that anchor.
    pub fn major_row(&self, key: &[u8]) -> Result<Option<super::VisibleRow>, Error> {
        match self.major_baseline()? {
            Some(version) => Ok(self.read_version_at(key, version)?.and_then(super::visible_row)),
            None => Ok(None),
        }
    }

    pub fn restore_point(&self) -> TabletRestorePoint {
        TabletRestorePoint {
            tablet: self.tablet,
            coverage: self.coverage,
            history_floor: self.history_floor,
            backfill: self.backfill,
            attempt: self.attempt,
        }
    }
}

impl TabletStore {
    pub(crate) fn bind_pending_transactions(&self, reader: &transaction::Reader) -> Result<(), Error> {
        self.tables.bind_pending(reader)?;
        Ok(())
    }

    /// Freeze and atomically publish applied versions for one tablet.
    /// The returned receipt authorizes eviction of the corresponding resident rows.
    pub fn flush(
        &self,
        engine: &transaction::Engine,
        tablet: TabletId,
    ) -> Result<Option<InstalledFlush>, Error> {
        let _guard = self.lock_publisher(tablet)?;
        self.flush_locked(engine, tablet)
    }

    pub(crate) fn flush_locked(&self, engine: &transaction::Engine, tablet: TabletId) -> Result<Option<InstalledFlush>, Error> {
        self.stage_flush_locked(engine, tablet)?
            .map(|staged| self.install_one_locked(staged))
            .transpose()
    }

    pub(super) fn stage_flush_locked(
        &self,
        engine: &transaction::Engine,
        tablet: TabletId,
    ) -> Result<Option<StagedFlush>, Error> {
        let physical = self.pin(tablet)?;
        if physical.backfill.is_some_and(Backfill::is_pending) {
            return Ok(None);
        }
        let lower = physical.flushed_through();
        let (boundary, rows) = engine.freeze_for_publication(tablet, lower).map_err(Error::transaction)?;
        self.stage_frozen(engine, physical, transaction::FrozenMemtable { boundary, rows })
    }

    pub(super) fn stage_frozen(
        &self, engine: &transaction::Engine, physical: PhysicalTablet,
        frozen: transaction::FrozenMemtable,
    ) -> Result<Option<StagedFlush>, Error> {
        let transaction::FrozenMemtable { boundary, rows } = frozen;
        let tablet = boundary.tablet_id();
        let lower = boundary.lower_exclusive();
        if physical.tablet != tablet || physical.flushed_through() != lower
            || physical.backfill.is_some_and(Backfill::is_pending)
        {
            return Err(Error::StaleRoot);
        }
        if boundary.applied_position().prev_scn == lower {
            return Ok(None);
        }
        let layout = self.committed_layout(engine, tablet)?;
        self.stage_rows(boundary, rows, physical, Some(engine.reader()), layout)
            .map(Some)
    }

    // Take the snapshot after freeze or merge decision selection. Later layouts
    // retain the column lifetimes needed by every committed input generation.
    pub(super) fn committed_layout(&self, engine: &transaction::Engine, tablet: TabletId)
        -> Result<Option<Arc<storage_row::Layout>>, Error>
    {
        Ok(match self.layout.root {
            Some((root, fixed)) if tablet == root => fixed.cloned().map(Arc::new),
            Some((root, _)) => {
                // Database metadata consists of private key/value records.
                // It has no row layout to look up in itself.
                let root = if root == crate::METADATA_TABLET {
                    crate::layout::metadata_for(tablet)
                } else {
                    root
                };
                if tablet == root { return Ok(None); }
                let snapshot = engine.snapshot(None).map_err(Error::transaction)?;
                self.read_layout(root, tablet, &snapshot)?.map(Arc::new)
            }
            None => None,
        })
    }

    pub fn publish(&self, frozen: FrozenTablet) -> Result<InstalledFlush, Error> {
        if !frozen.boundary.includes_retired_history() || !frozen.boundary.covers_redo_prefix() {
            return Err(Error::InvalidExport);
        }
        let tablet = frozen.tablet_id();
        let _guard = self.lock_publisher(tablet)?;
        let physical = self.pin(tablet)?;
        if physical.backfill.is_some_and(Backfill::is_pending) {
            return Err(Error::StaleRoot);
        }
        let staged = self.stage_rows(frozen.boundary, frozen.rows.map(Ok), physical, None, None)?;
        self.install_one_locked(staged)
    }

    /// Reserve an unavailable index before its DDL task holds a snapshot.
    pub fn register_pending_backfill(&self, tablet: TabletId) -> Result<(), Error> {
        self.register_roots(&[tablet], Some(Backfill::Reserved))
    }

    /// Apply one durable backfill effect. Pending versions stay hidden behind
    /// the reserved root. A newer attempt replaces an interrupted attempt.
    pub(super) fn apply_backfill_record(&self, payload: &[u8], commit_version: u64) -> Result<(), Error> {
        let (attempt, payload) = BackfillAttempt::decode(payload)?;
        if attempt.base_version.get() >= commit_version {
            return Err(Error::InvalidExport);
        }
        let rows = backfill_log::decode_rows(payload)?;
        let tablet = attempt.tablet;
        let _guard = self.lock_publisher(tablet)?;
        let old = self.pin(tablet)?;
        let backfill = old.backfill.ok_or(Error::StaleRoot)?;
        if backfill.source().is_some_and(|source| source != attempt.source) {
            return Err(Error::StaleRoot);
        }
        if let Backfill::Published { version, .. } = backfill {
            return if version == attempt.base_version { Ok(()) } else { Err(Error::StaleRoot) };
        }

        let current = old.attempt;
        if let Some(current) = current {
            if current.base_version != attempt.base_version {
                return Err(Error::StaleRoot);
            }
            if current.attempt > attempt.attempt || (current == attempt && rows.is_empty()) {
                return Ok(());
            }
        }
        if rows.is_empty() {
            // Replacing the attempt and retiring its provisional tables must
            // take effect together. WAL can replay either selected generation.
            let mut next = old.with_tables(Vec::new());
            next.backfill = Some(Backfill::Pending(attempt.source));
            next.attempt = Some(attempt);
            self.tables.publish(Change::Replace(old.view, next))?;
        } else {
            if current != Some(attempt) {
                return Err(Error::StaleRoot);
            }
            let version = attempt.base_version.get();
            let mut writer = self.row_writer(tablet)?;
            for (key, value) in rows {
                if let Some(previous) = old.read_version_at(key, version)? {
                    if previous.version != version
                        || !matches!(previous.data, FrozenTabletData::Value(bytes) if bytes.as_ref() == value)
                    {
                        return Err(Error::Corrupt);
                    }
                    continue;
                }
                writer.append(&PhysicalRow {
                    key: key.to_vec(),
                    version,
                    data: FrozenTabletData::Value(Arc::from(value)),
                }).map_err(Error::sstable)?;
            }
            if let Some(table) = writer.finish().map_err(Error::sstable)?.map(PinnedTable::new) {
                let mut tables = old.tables.clone();
                tables.push(table);
                let next = old.with_tables(tables);
                self.tables.publish(Change::Replace(old.view, next))?;
            }
        }
        Ok(())
    }

    /// Publish the staged tablets at one WAL cutoff and in one KV commit.
    pub(super) fn apply_backfill_finish(
        &self,
        payload: &[u8],
        commit_version: u64,
        commit_lsn: u64,
        mut source_rows: impl FnMut(TabletId, u64, u64) -> transaction::Result<transaction::FrozenRows>,
    ) -> Result<(), Error> {
        let group = backfill_log::decode_finish(payload, commit_version, commit_lsn)?;
        let _guards = self.lock_publishers(group.iter().map(|(attempt, _)| attempt.tablet))?;
        let mut updates = Vec::with_capacity(group.len());
        for (attempt, coverage) in group {
            if let Some(staged) = self.stage_backfill_root(attempt, coverage, &mut source_rows)? {
                updates.push(staged);
            }
        }
        if updates.is_empty() {
            return Ok(());
        }
        self.tables.publish_group(updates)?;
        Ok(())
    }

    fn stage_backfill_root(
        &self,
        attempt: BackfillAttempt,
        coverage: TabletPublication,
        source_rows: impl FnOnce(TabletId, u64, u64) -> transaction::Result<transaction::FrozenRows>,
    ) -> Result<Option<Change>, Error> {
        let old = self.pin(attempt.tablet)?;
        let backfill = old.backfill.ok_or(Error::StaleRoot)?;
        if backfill.source() != Some(attempt.source)
            || matches!(backfill, Backfill::Published { version, .. } if version != attempt.base_version)
        {
            return Err(Error::StaleRoot);
        }
        if let Some(root) = old.coverage {
            if (root.through, root.replay_lsn) == (coverage.through, coverage.replay_lsn)
                || (root.through > coverage.through && root.replay_lsn > coverage.replay_lsn)
            {
                return Ok(None);
            }
            if root.through >= coverage.through || root.replay_lsn >= coverage.replay_lsn {
                return Err(Error::StaleRoot);
            }
        } else if old.attempt != Some(attempt) {
            return Err(Error::StaleRoot);
        }
        let lower = old.flushed_through().max(attempt.base_version.get());
        let changes = source_rows(attempt.tablet, lower, coverage.through)
            .map_err(Error::transaction)?;
        let mut writer = self.row_writer(attempt.tablet)?;
        for row in changes {
            writer.append(&prepare_row(&old, row.map_err(Error::transaction)?, lower, coverage.through)?).map_err(Error::sstable)?;
        }
        let mut tables = old.tables.clone();
        if let Some(table) = writer.finish().map_err(Error::sstable)?.map(PinnedTable::new) {
            tables.push(table);
        }
        let mut next = old.with_tables(tables);
        next.history_floor = old.history_floor.max(attempt.base_version.get());
        next.attempt = None;
        next.coverage = Some(coverage);
        next.backfill = Some(Backfill::Published { source: attempt.source, version: attempt.base_version });
        Ok(Some(Change::Replace(old.view, next)))
    }

    /// Restore one unregistered tablet from an ordered, complete version stream.
    /// A transport must surface a missing end marker as an iterator error.
    /// Failed imports can be retried even after reopening the store.
    pub fn restore_tablet(
        &self,
        point: TabletRestorePoint,
        rows: impl IntoIterator<Item = Result<PhysicalRow, Error>>,
    ) -> Result<(), Error> {
        self.restore_tablet_image(point, 1, None, &[], rows)
    }

    pub(crate) fn restore_tablet_image(
        &self,
        point: TabletRestorePoint,
        sequence: u64,
        major_baseline: Option<u64>,
        major_sums: &[super::MajorColumnSum],
        rows: impl IntoIterator<Item = Result<PhysicalRow, Error>>,
    ) -> Result<(), Error> {
        let tablet = point.tablet;
        let attempt = point.attempt;
        let through = point.coverage.map_or(0, |root| root.through);
        self.restore_tablet_tables(point, sequence, major_baseline, major_sums, || {
            let mut writer = self.row_writer(tablet)?;
            let mut previous: Option<(Vec<u8>, u64)> = None;
            for row in rows {
                let row = row?;
                let valid = if let Some(attempt) = attempt {
                    row.version == attempt.base_version.get() && matches!(&row.data, FrozenTabletData::Value(_))
                } else {
                    row.version != 0 && row.version <= through
                };
                if !valid || previous.as_ref().is_some_and(|(key, version)| {
                    key > &row.key || (key == &row.key && *version <= row.version)
                }) {
                    return Err(Error::InvalidExport);
                }
                if !matches!(row.data, FrozenTabletData::Value(_) | FrozenTabletData::Delete(_)) {
                    return Err(Error::UnsupportedRow);
                }
                writer.append(&row).map_err(Error::sstable)?;
                previous = Some((row.key, row.version));
            }
            Ok(writer.finish().map_err(Error::sstable)?.map(PinnedTable::new).into_iter().collect())
        })
    }

    pub(crate) fn restore_tablet_tables(
        &self,
        point: TabletRestorePoint,
        sequence: u64,
        major_baseline: Option<u64>,
        major_sums: &[super::MajorColumnSum],
        materialize: impl FnOnce() -> Result<Vec<PinnedTable>, Error>,
    ) -> Result<(), Error> {
        let TabletRestorePoint { tablet, coverage, history_floor, backfill, attempt } = point;
        let mut view = TabletView {
            tablet, coverage, history_floor, backfill, attempt, major_baseline, tables: Vec::new(),
        };
        if sequence == 0 || view.validate().is_err() {
            return Err(Error::InvalidExport);
        }
        let _guard = self.lock_publisher(tablet)?;
        // Avoid materializing a restore over an existing or retired tablet.
        let snapshot = self.store.snapshot()?;
        if self.tables.logical_only(tablet)? || snapshot.get(&Key::Root.for_tablet(tablet))?.is_some() || snapshot.get(&Key::Retired.for_tablet(tablet))?.is_some() {
            return Err(Error::StaleRoot);
        }
        drop(snapshot);
        view.tables = materialize()?;
        self.tables.publish_with([Change::Create(view)], |write| {
            let key = Key::InitialBound.for_tablet(tablet);
            if sequence != 1 { write.put(&key, &sequence.to_be_bytes())?; }
            for sum in major_sums {
                write.put(&super::major_sum::sum_key(tablet, sum.version), &sum.encode())?;
            }
            Ok(())
        })?;
        Ok(())
    }

    pub(crate) fn lock_publisher(&self, tablet: TabletId) -> Result<MutexGuard<'_, ()>, Error> {
        // A second flush must observe the published root before capturing rows.
        self.publisher(tablet)?.lock().map_err(|_| crate::kv::Error::Poisoned.into())
    }

    pub(crate) fn publisher(&self, tablet: TabletId) -> Result<&std::sync::Mutex<()>, Error> {
        Ok(&self.publishers[self.publisher_index(tablet)?])
    }

    pub(crate) fn lock_publishers(
        &self,
        tablets: impl IntoIterator<Item = TabletId>,
    ) -> Result<Vec<MutexGuard<'_, ()>>, Error> {
        let mut selected = self.publishers.each_ref().map(|_| false);
        for tablet in tablets {
            selected[self.publisher_index(tablet)?] = true;
        }
        // Lock each shard once, always in shard order.
        self.publishers
            .iter()
            .zip(selected)
            .filter(|(_, selected)| *selected)
            .map(|(publisher, _)| publisher.lock().map_err(|_| crate::kv::Error::Poisoned.into()))
            .collect()
    }

    fn publisher_index(&self, tablet: TabletId) -> Result<usize, Error> {
        if tablet.0 == 0 {
            return Err(Error::InvalidTablet);
        }
        Ok(tablet.0 as usize % self.publishers.len())
    }

    fn stage_rows(
        &self,
        boundary: TabletFreezeBoundary,
        mut rows: impl Iterator<Item = transaction::Result<FrozenTabletRow>>,
        old: PhysicalTablet,
        reader: Option<&transaction::Reader>,
        layout: Option<Arc<storage_row::Layout>>,
    ) -> Result<StagedFlush, Error> {
        let tablet = boundary.tablet_id();
        let lower = boundary.lower_exclusive();
        let position = boundary.applied_position();
        if tablet.0 == 0 || lower >= position.prev_scn || position.curr_lsn == 0 {
            return Err(Error::InvalidExport);
        }

        let coverage = TabletPublication {
            tablet,
            from_exclusive: old.coverage.map_or(0, |root| root.from_exclusive),
            through: position.prev_scn,
            replay_lsn: position.curr_lsn,
        };
        if !extends_publication(old.coverage, coverage, lower, position.prev_scn) {
            return Err(Error::StaleRoot);
        }

        let columnar = layout.is_some();
        let mut writer = self.row_writer(tablet)?.with_layout(layout).map_err(Error::sstable)?;
        let mut pending = None;
        for row in rows.by_ref() {
            let row = row.map_err(Error::transaction)?;
            if matches!(row.version, FrozenRowVersion::Pending { .. }) {
                let data = match &row.data {
                    FrozenTabletData::Delta(delta) => {
                        let base = old.pending_delta_base(&row.key, row.physical_base, coverage.through)?;
                        let value = transaction::apply_column_delta(&base, delta).map_err(Error::transaction)?;
                        FrozenTabletData::Value(value.into())
                    }
                    _ => row.data,
                };
                // A writer can see its own uncommitted ALTER TABLE. Preserve
                // its complete row image until that layout is committed.
                if columnar && pending.is_none() {
                    pending = Some(self.row_writer(tablet)?);
                }
                pending.as_mut().unwrap_or(&mut writer)
                    .append_version(&row.key, row.version, &data).map_err(Error::sstable)?;
            } else {
                writer.append(&prepare_row(&old, row, lower, coverage.through)?).map_err(Error::sstable)?;
            }
        }
        let mut tables = old.tables.clone();
        for run in std::iter::once(writer).chain(pending) {
            let Some(table) = run.finish().map_err(Error::sstable)?.map(PinnedTable::new) else { continue };
            if table.has_pending() {
                table.bind_transactions(reader.ok_or(Error::InvalidExport)?).map_err(Error::transaction)?;
            }
            tables.push(table);
        }
        // The replacement appends the complete export to the pinned history.
        // Do not infer this from a watermark alone for imports or pending runs.
        let committed_floor = (coverage.from_exclusive == 0
            && old.backfill.is_none()
            && boundary.covers_redo_prefix()
            && boundary.includes_retired_history()
            && tables.iter().all(|table| !table.needs_sequence_merge()))
            .then_some(old.history_floor);
        Ok(StagedFlush {
            committed_floor,
            prior: old.view,
            tables,
            coverage,
            boundary,
        })
    }

    fn install_one_locked(&self, mut staged: StagedFlush) -> Result<InstalledFlush, Error> {
        self.install_locked(std::slice::from_mut(&mut staged))?;
        Ok(staged.installed())
    }

    fn install_locked(&self, staged: &mut [StagedFlush]) -> Result<(), Error> {
        let updates = staged.iter_mut().map(|s| {
            let mut next = s.prior.with_tables(std::mem::take(&mut s.tables));
            next.coverage = Some(s.coverage);
            Change::Replace(s.prior.clone(), next)
        });
        self.tables.publish_group(updates)?;
        Ok(())
    }

    /// Recheck under the publisher locks. Another flush may have advanced
    /// coverage without changing the manifest, so comparing SSTables alone
    /// would allow a stale batch to overwrite the new root.
    pub(super) fn install_batch(
        &self,
        staged: &mut Vec<StagedFlush>,
    ) -> Result<(Vec<InstalledFlush>, Vec<TabletId>), Error> {
        let guards = self.lock_publishers(staged.iter().map(StagedFlush::tablet))?;
        let mut retry = Vec::new();
        for i in (0..staged.len()).rev() {
            let tablet = staged[i].tablet();
            if !Arc::ptr_eq(&staged[i].prior, &self.tables.pin(tablet)?) {
                retry.push(tablet);
                staged.swap_remove(i);
            }
        }
        if !staged.is_empty() {
            self.install_locked(staged)?;
        }
        drop(guards);
        Ok((staged.drain(..).map(StagedFlush::installed).collect(), retry))
    }
}

fn prepare_row(
    old: &PhysicalTablet,
    row: FrozenTabletRow,
    lower: u64,
    through: u64,
) -> Result<PhysicalRow, Error> {
    let FrozenRowVersion::Committed { version } = row.version else {
        return Err(Error::UnsupportedRow);
    };
    if version <= lower || version > through {
        return Err(Error::InvalidExport);
    }
    let data = match row.data {
        data @ (FrozenTabletData::Value(_) | FrozenTabletData::Delete(_)) => data,
        FrozenTabletData::Delta(delta) => {
            old.check_history(lower)?;
            let base = old
                .read_version_at(&row.key, version)?
                .and_then(super::visible_row)
                .ok_or(Error::transaction(
                    transaction::Error::PhysicalMergeRequired,
                ))?;
            let value =
                transaction::apply_column_delta(&base.value, &delta).map_err(Error::transaction)?;
            FrozenTabletData::Value(Arc::from(value))
        }
        FrozenTabletData::Sparse(_) => return Err(Error::UnsupportedRow),
    };
    Ok(PhysicalRow { key: row.key.to_vec(), version, data })
}
