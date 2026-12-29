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
    FrozenRowVersion, FrozenTablet, FrozenTabletData, FrozenTabletRow,
    TabletFreezeBoundary, TabletId, TabletPublication,
};

use super::{
    PinnedTable, Error, InstalledFlush, PhysicalRow, PhysicalTablet, TabletStore, sstable_manifest::Change,
    backfill_log,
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

/// Redo coverage advances independently in every state. Only a complete
/// baseline supersedes projections committed before the source snapshot.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Backfill {
    Reserved,
    Registered,
    Pending(NonZeroU64),
    Ready(NonZeroU64),
    Published(NonZeroU64),
}

impl Backfill {
    pub(crate) fn is_pending(self) -> bool {
        !matches!(self, Self::Published(_))
    }

    fn version(self) -> Option<NonZeroU64> {
        match self {
            Self::Reserved | Self::Registered => None,
            Self::Pending(v) | Self::Ready(v) | Self::Published(v) => Some(v),
        }
    }

    pub(super) fn baseline(self) -> Option<NonZeroU64> {
        match self {
            Self::Ready(v) | Self::Published(v) => Some(v),
            _ => None,
        }
    }

    pub(crate) fn encode(self) -> [u8; 16] {
        let mut bytes = [0; 16];
        bytes[0] = match self {
            Self::Reserved => 1,
            Self::Registered => 5,
            Self::Pending(_) => 2,
            Self::Ready(_) => 3,
            Self::Published(_) => 4,
        };
        if let Some(version) = self.version() {
            bytes[8..].copy_from_slice(&version.get().to_be_bytes());
        }
        bytes
    }

    pub(crate) fn decode(bytes: &[u8; 16]) -> Result<Option<Self>, Error> {
        if bytes[1..8] != [0; 7] {
            return Err(Error::Corrupt);
        }
        let version = NonZeroU64::new(u64::from_be_bytes(bytes[8..].try_into().unwrap()));
        Ok(match (bytes[0], version) {
            (0, None) => None,
            (1, None) => Some(Self::Reserved),
            (5, None) => Some(Self::Registered),
            (2, Some(v)) => Some(Self::Pending(v)),
            (3, Some(v)) => Some(Self::Ready(v)),
            (4, Some(v)) => Some(Self::Published(v)),
            _ => return Err(Error::Corrupt),
        })
    }
}

impl super::TabletView {
    /// Check only the exact baseline SCN. During replay pending transactions
    /// in other runs have not yet been bound to the recovered reader.
    pub(super) fn baseline_value(&self, key: &[u8], version: NonZeroU64) -> Result<Option<Arc<[u8]>>, Error> {
        let mut encoded = super::row_prefix(self.tablet, key);
        encoded.extend_from_slice(&(!version.get()).to_be_bytes());
        let range = crate::kv::Range {
            start: std::ops::Bound::Included(encoded.clone()),
            end: std::ops::Bound::Included(encoded),
        };
        for table in &self.tables {
            if let Some(row) = table.version_rows(range.clone(), false).next() {
                let row = row.map_err(Error::sstable)?;
                if let FrozenTabletData::Value(value) = row.data {
                    return Ok(Some(value));
                }
                return Err(Error::Corrupt);
            }
        }
        Ok(None)
    }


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
        let staged = self.stage_rows(frozen.boundary, frozen.rows.map(Ok), physical, None, None)?;
        self.install_one_locked(staged)
    }

    pub(crate) fn baseline_complete(&self, tablet: TabletId) -> Result<bool, Error> {
        Ok(self.pin(tablet)?.backfill.and_then(Backfill::baseline).is_some())
    }

    pub(super) fn start_backfill(&self, tablet: TabletId, commit: u64) -> Result<(), Error> {
        let version = NonZeroU64::new(commit).ok_or(Error::InvalidExport)?;
        let _guard = self.lock_publisher(tablet)?;
        let old = self.pin(tablet)?;
        if old.backfill.and_then(Backfill::version) == Some(version) {
            return Ok(());
        }
        // Never let a stale request install a baseline on an ordinary
        // table or an index that has already started a scan.
        if !matches!(old.backfill, Some(Backfill::Reserved | Backfill::Registered)) {
            return Err(Error::StaleRoot);
        }
        let mut next = old.with_tables(old.tables.clone());
        next.backfill = Some(Backfill::Pending(version));
        self.tables.publish(Change::Replace(old.view, next))?;
        Ok(())
    }

    /// Serialize the manifest append with ordinary flushes. Their pending
    /// rows and WAL coverage belong to the incremental stream, even when
    /// the redo precedes the snapshot and the commit follows it.
    pub(super) fn apply_backfill_record(
        &self, payload: &[u8], commit: u64, last: bool,
    ) -> Result<(), Error> {
        let (base, payload) = backfill_log::Baseline::decode(payload, commit)?;
        let rows = backfill_log::decode_rows(payload)?;
        let _guard = self.lock_publisher(base.tablet)?;
        let old = self.pin(base.tablet)?;
        if old.backfill.and_then(Backfill::baseline) == Some(base.version) {
            return Ok(());
        }
        if old.backfill != Some(Backfill::Pending(base.version)) {
            return Err(Error::StaleRoot);
        }
        let mut writer = self.row_writer(base.tablet)?;
        for (key, value) in rows {
            if let Some(previous) = old.baseline_value(key, base.version)? {
                if previous.as_ref() != value {
                    return Err(Error::Corrupt);
                }
                continue;
            }
            writer.append(&PhysicalRow {
                key: key.to_vec(),
                version: base.version.get(),
                data: FrozenTabletData::Value(Arc::from(value)),
            }).map_err(Error::sstable)?;
        }
        let mut tables = old.tables.clone();
        if let Some(table) = writer.finish().map_err(Error::sstable)? {
            tables.push(PinnedTable::new(table));
        } else if !last {
            return Ok(());
        }
        let mut next = old.with_tables(tables);
        if last {
            next.backfill = Some(Backfill::Ready(base.version));
        }
        self.tables.publish(Change::Replace(old.view, next))?;
        Ok(())
    }

    /// The owner decision changes metadata only. Unflushed projections
    /// remain in the ordinary transaction log and MemTable.
    pub(super) fn apply_backfill_finish(&self, payload: &[u8], commit: u64) -> Result<(), Error> {
        let (base, rest) = backfill_log::Baseline::decode(payload, commit)?;
        if !rest.is_empty() {
            return Err(Error::InvalidExport);
        }
        let _guard = self.lock_publisher(base.tablet)?;
        let old = self.pin(base.tablet)?;
        if old.backfill == Some(Backfill::Published(base.version)) {
            return Ok(());
        }
        if old.backfill != Some(Backfill::Ready(base.version)) {
            return Err(Error::StaleRoot);
        }
        let mut next = old.with_tables(old.tables.clone());
        next.history_floor = old.history_floor.max(base.version.get());
        next.backfill = Some(Backfill::Published(base.version));
        self.tables.publish(Change::Replace(old.view, next))?;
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
