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

use std::num::{NonZeroU64, NonZeroUsize};
use std::sync::{Arc, MutexGuard};
use std::time::Instant;

use transaction::{
    FrozenRowVersion, FrozenTablet, FrozenTabletData, FrozenTabletRow, SnapshotId,
    TabletFreezeBoundary, TabletId, TabletPublication,
};

use crate::{
    BackfillAttempt, Error, InstalledFlush, PhysicalRow, PhysicalTablet, TabletRoot, TabletStore,
    backfill_log, prefix, sstable, table_set,
};

const RECLAIM_BUDGET: NonZeroUsize = NonZeroUsize::new(256).unwrap();

struct StagedBackfill {
    expected: Vec<storage_io::BlockObjectRef>,
    tables: Vec<Arc<sstable::Sstable>>,
    floor: u64,
    clear_attempt: bool,
}

/// Build identity and the source version installed in the initial root.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Backfill {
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

pub struct FlushOutcome {
    /// Newly published coverage after the resident reclamation pass succeeds.
    pub published_through: u64,
    /// The current coverage after maintenance, or the error from that pass.
    pub result: Result<u64, Error>,
}

/// Coverage and history from the same pinned root as a tablet version stream.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TabletRestorePoint {
    pub tablet: TabletId,
    pub coverage: Option<TabletPublication>,
    pub history_floor: u64,
    pub backfill: Option<Backfill>,
    pub attempt: Option<BackfillAttempt>,
}

pub(crate) const MAJOR_BASELINE_KEY: u8 = 9;

impl PhysicalTablet {
    pub fn major_baseline(&self) -> Result<Option<u64>, Error> {
        self.snapshot.get(&prefix(MAJOR_BASELINE_KEY, self.tablet))?.map(|value| {
            let bytes = value.as_slice().try_into().map_err(|_| Error::Corrupt)?;
            let version = u64::from_be_bytes(bytes);
            if version == 0 || version > self.published_through() {
                return Err(Error::Corrupt);
            }
            Ok(version)
        }).transpose()
    }

    /// Read the row at the installed major baseline, even after the normal
    /// snapshot floor has passed it. History compaction retains that anchor.
    pub fn major_row(&self, key: &[u8]) -> Result<Option<crate::VisibleRow>, Error> {
        match self.major_baseline()? {
            Some(version) => Ok(self.read_version_at(key, version)?.and_then(PhysicalRow::into_visible)),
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
    /// Record a major cutoff only after its rows have been published.
    pub fn install_major_baseline(&self, tablet: TabletId, version: u64) -> Result<(), Error> {
        if version == 0 {
            return Err(Error::InvalidExport);
        }
        let _guard = self.lock_publisher(tablet)?;
        let physical = self.pin(tablet)?;
        if physical.major_baseline()?.is_some_and(|installed| installed >= version) {
            return Ok(());
        }
        if physical.published_through() < version {
            return Err(Error::CutoffPending);
        }
        physical.check_history(version)?;
        let mut write = self.store.begin()?;
        write.put(&prefix(MAJOR_BASELINE_KEY, tablet), &version.to_be_bytes())?;
        write.commit()?;
        Ok(())
    }

    /// Publish all applied changes, then reclaim resident and physical history.
    /// A nonzero minimum requires durable storage through that WAL cutoff.
    /// A timeout during reclamation leaves the durable publication installed.
    pub fn flush_and_reclaim(
        &self,
        engine: &transaction::Engine,
        tablet: TabletId,
        minimum: u64,
        deadline: Instant,
    ) -> FlushOutcome {
        let mut published_through = 0;
        let result = (|| {
            check_deadline(deadline)?;
            if minimum != 0 {
                let through = self.pin(tablet)?.published_through();
                if through >= minimum {
                    return Ok(through);
                }
                engine.seal_freeze_boundary(minimum).map_err(Error::Transaction)?;
                if engine.applied_wal_position(minimum).map_err(Error::Transaction)?.prev_scn < minimum {
                    return Err(Error::CutoffPending);
                }
            }
            let through = match self.flush(engine, tablet)? {
                Some(installed) => {
                    published_through = installed.coverage().through;
                    reclaim_until(deadline, || installed.evict(engine, RECLAIM_BUDGET))?;
                    published_through
                }
                None => self.resume_reclamation(engine, tablet, deadline)?,
            };
            if Instant::now() < deadline {
                self.compact_history(engine, tablet, RECLAIM_BUDGET)?;
            }
            if through < minimum { Err(Error::CutoffPending) } else { Ok(through) }
        })();
        FlushOutcome { published_through, result }
    }

    pub fn resume_reclamation(
        &self,
        engine: &transaction::Engine,
        tablet: TabletId,
        deadline: Instant,
    ) -> Result<u64, Error> {
        let Some(coverage) = self.pin(tablet)?.coverage() else {
            return Ok(0);
        };
        reclaim_until(deadline, || {
            match engine.evict_installed_tablet_rows(coverage, RECLAIM_BUDGET) {
                // Another publisher may advance the root during reclamation.
                Err(transaction::Error::PhysicalMergeRequired) => Ok((0, false)),
                result => result.map_err(Error::Transaction),
            }
        })?;
        Ok(coverage.through)
    }

    pub fn flush(
        &self,
        engine: &transaction::Engine,
        tablet: TabletId,
    ) -> Result<Option<InstalledFlush>, Error> {
        let _guard = self.lock_publisher(tablet)?;
        let physical = self.pin(tablet)?;
        if physical.backfill.is_some_and(Backfill::is_pending) {
            return Ok(None);
        }
        let lower = physical.published_through();
        let (boundary, rows) = engine
            .freeze_committed_tablet(tablet, lower)
            .map_err(Error::Transaction)?
            .into_rows();
        if boundary.applied_position().prev_scn == lower {
            return Ok(None);
        }
        self.publish_locked(boundary, rows, physical).map(Some)
    }

    pub fn publish(&self, frozen: FrozenTablet) -> Result<InstalledFlush, Error> {
        let tablet = frozen.tablet_id();
        let _guard = self.lock_publisher(tablet)?;
        let physical = self.pin(tablet)?;
        if physical.backfill.is_some_and(Backfill::is_pending) {
            return Err(Error::StaleRoot);
        }
        self.publish_locked(frozen.boundary, frozen.rows.map(Ok), physical)
    }

    /// Reserve an unavailable index before its DDL task holds a snapshot.
    pub fn register_pending_backfill(&self, tablet: TabletId) -> Result<(), Error> {
        self.register_roots(&[tablet], Some(Backfill::Reserved))
    }

    /// Apply one durable backfill effect. Pending versions stay hidden behind
    /// the reserved root. A newer attempt replaces an interrupted attempt.
    pub fn apply_backfill_record(&self, payload: &[u8], commit_version: u64) -> Result<(), Error> {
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

        let attempt_key = prefix(6, tablet);
        let current = old.attempt;
        if let Some(current) = current {
            if current.base_version != attempt.base_version {
                return Err(Error::StaleRoot);
            }
            if current.attempt > attempt.attempt || (current == attempt && rows.is_empty()) {
                return Ok(());
            }
        }
        let expected = old.table_references();
        if rows.is_empty() {
            // Replacing the attempt and retiring its provisional tables must
            // take effect together. WAL can replay either selected generation.
            let root = TabletRoot { coverage: None, backfill: Some(Backfill::Pending(attempt.source)) };
            self.tables.publish(tablet, &expected, &[], |write| {
                write.put(&prefix(0, tablet), &root.encode())?;
                write.put(&attempt_key, &attempt.encode())
            })?;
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
                })?;
            }
            if let Some(table) = writer.finish()? {
                let mut tables = old.tables;
                tables.push(Arc::new(table));
                self.tables.publish(tablet, &expected, &tables, |_| Ok(()))?;
            }
        }
        Ok(())
    }

    /// Publish the staged tablets at one WAL cutoff and in one KV commit.
    pub fn apply_backfill_finish(
        &self,
        payload: &[u8],
        commit_version: u64,
        commit_lsn: u64,
        mut source_rows: impl FnMut(TabletId, u64, u64) -> transaction::Result<transaction::CommittedRows>,
    ) -> Result<(), Error> {
        let group = backfill_log::decode_finish(payload, commit_version, commit_lsn)?;
        let _guards = self.lock_publishers(group.iter().map(|(attempt, _)| attempt.tablet))?;
        let mut updates = Vec::with_capacity(group.len());
        for (attempt, coverage) in group {
            if let Some(staged) = self.stage_backfill_root(attempt, coverage, &mut source_rows)? {
                updates.push((attempt, coverage, staged));
            }
        }
        if updates.is_empty() {
            return Ok(());
        }
        self.tables.publish_group(
            updates.iter().map(|(_, coverage, staged)| {
                (coverage.tablet, staged.expected.as_slice(), staged.tables.as_slice())
            }),
            |write| {
                for (attempt, coverage, staged) in &updates {
                    let tablet = coverage.tablet;
                    write.put(&prefix(3, tablet), &staged.floor.to_be_bytes())?;
                    if staged.clear_attempt && !write.delete(&prefix(6, tablet))? {
                        return Err(kv::Error::Corrupt("missing finishing backfill attempt"));
                    }
                    let complete = Backfill::Published { source: attempt.source, version: attempt.base_version };
                    let root = TabletRoot { coverage: Some(*coverage), backfill: Some(complete) };
                    write.put(&prefix(0, tablet), &root.encode())?;
                }
                Ok(())
            },
        )?;
        Ok(())
    }

    fn stage_backfill_root(
        &self,
        attempt: BackfillAttempt,
        coverage: TabletPublication,
        source_rows: impl FnOnce(TabletId, u64, u64) -> transaction::Result<transaction::CommittedRows>,
    ) -> Result<Option<StagedBackfill>, Error> {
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
        let lower = old.published_through().max(attempt.base_version.get());
        let changes = source_rows(attempt.tablet, lower, coverage.through)
            .map_err(Error::Transaction)?;
        let mut writer = self.row_writer(attempt.tablet)?;
        for row in changes {
            writer.append(&prepare_row(&old, row.map_err(Error::Transaction)?, lower, coverage.through)?)?;
        }
        let expected = old.table_references();
        let mut tables = old.tables;
        if let Some(table) = writer.finish()? {
            tables.push(Arc::new(table));
        }
        Ok(Some(StagedBackfill {
            expected,
            tables,
            floor: old.history_floor.max(attempt.base_version.get()),
            clear_attempt: old.attempt.is_some(),
        }))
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
        major_sums: &[crate::MajorColumnSum],
        rows: impl IntoIterator<Item = Result<PhysicalRow, Error>>,
    ) -> Result<(), Error> {
        let TabletRestorePoint { tablet, coverage, history_floor, backfill, attempt } = point;
        let through = coverage.map_or(0, |root| root.through);
        if sequence == 0 || history_floor > through
            || major_baseline.is_some_and(|version| version == 0 || version > through)
            || coverage.is_some_and(|root| {
            root.tablet != tablet || root.from_exclusive != 0 || root.through == 0 || root.replay_lsn == 0
        }) || backfill.is_some_and(|state| !state.matches_root(coverage, history_floor))
            || attempt.is_some_and(|attempt| {
                attempt.tablet != tablet
                    || backfill != Some(Backfill::Pending(attempt.source))
            })
        {
            return Err(Error::InvalidExport);
        }

        let _guard = self.lock_publisher(tablet)?;
        let root_key = prefix(0, tablet);
        let snapshot = self.store.snapshot()?;
        if snapshot.get(&root_key)?.is_some() || snapshot.get(&prefix(5, tablet))?.is_some() {
            return Err(Error::StaleRoot);
        }
        drop(snapshot);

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
            writer.append(&row)?;
            previous = Some((row.key, row.version));
        }
        let tables = writer.finish()?.map(Arc::new).into_iter().collect::<Vec<_>>();
        let root = TabletRoot { coverage, backfill }.encode();
        self.tables.publish(tablet, &[], &tables, |write| {
            if let Some(attempt) = attempt {
                write.put(&prefix(6, tablet), &attempt.encode())?;
            }
            if history_floor > 0 {
                write.put(&prefix(3, tablet), &history_floor.to_be_bytes())?;
            }
            if sequence > 1 {
                write.put(&prefix(crate::sequence::SEQUENCE_KEY, tablet), &sequence.to_be_bytes())?;
            }
            if let Some(version) = major_baseline {
                write.put(&prefix(MAJOR_BASELINE_KEY, tablet), &version.to_be_bytes())?;
            }
            for sum in major_sums {
                write.put(&crate::major_sum::sum_key(tablet, sum.version), &sum.encode())?;
            }
            write.put(&root_key, &root)
        })?;
        Ok(())
    }

    pub(crate) fn lock_publisher(&self, tablet: TabletId) -> Result<MutexGuard<'_, ()>, Error> {
        // A second flush must observe the published root before capturing rows.
        self.publisher(tablet)?.lock().map_err(|_| kv::Error::Poisoned.into())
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
            .map(|(publisher, _)| publisher.lock().map_err(|_| kv::Error::Poisoned.into()))
            .collect()
    }

    fn publisher_index(&self, tablet: TabletId) -> Result<usize, Error> {
        if tablet.0 == 0 {
            return Err(Error::InvalidTablet);
        }
        Ok(tablet.0 as usize % self.publishers.len())
    }

    fn publish_locked(
        &self,
        boundary: TabletFreezeBoundary,
        rows: impl Iterator<Item = transaction::Result<FrozenTabletRow>>,
        old: PhysicalTablet,
    ) -> Result<InstalledFlush, Error> {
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
        if !table_set::extends_publication(old.coverage, coverage, lower, position.prev_scn) {
            return Err(Error::StaleRoot);
        }

        let mut writer = self.row_writer(tablet)?;
        for row in rows {
            writer.append(&prepare_row(&old, row.map_err(Error::Transaction)?, lower, coverage.through)?)?;
        }
        let expected = old.table_references();
        let root = TabletRoot { coverage: Some(coverage), backfill: old.backfill }.encode();
        let mut tables = old.tables;
        if let Some(table) = writer.finish()? {
            tables.push(Arc::new(table));
        }
        self.tables.publish(tablet, &expected, &tables, |write| {
            write.put(&prefix(0, tablet), &root)
        })?;
        Ok(InstalledFlush { coverage, boundary })
    }

}

fn check_deadline(deadline: Instant) -> Result<(), Error> {
    if Instant::now() >= deadline {
        return Err(Error::DeadlineExpired);
    }
    Ok(())
}

fn reclaim_until(
    deadline: Instant,
    mut reclaim: impl FnMut() -> Result<(usize, bool), Error>,
) -> Result<(), Error> {
    loop {
        check_deadline(deadline)?;
        if !reclaim()?.1 {
            return Ok(());
        }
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
                .read_version_at(&row.key, lower)?
                .and_then(PhysicalRow::into_visible)
                .ok_or(Error::Transaction(
                    transaction::Error::PhysicalMergeRequired,
                ))?;
            let value =
                transaction::apply_column_delta(&base.value, &delta).map_err(Error::Transaction)?;
            FrozenTabletData::Value(Arc::from(value))
        }
        FrozenTabletData::Sparse(_) => return Err(Error::UnsupportedRow),
    };
    Ok(PhysicalRow { key: row.key.to_vec(), version, data })
}
