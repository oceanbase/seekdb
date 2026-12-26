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

mod records;
#[cfg(test)]
mod tests;
pub(crate) use crate::redo::{RedoRange, RedoStart};
pub use records::{CheckpointDirectory, CheckpointRecords, RestoredCheckpoint, PageSource};
pub(crate) use records::Pages;
pub(crate) use records::{PAGE_BITS, page_range};
pub(crate) use records::{RecordTracker, TransactionCut};
use records::RecordSection;

use std::{collections::BTreeMap, num::NonZeroU64, sync::Arc};

use checksum::crc64;
use wal::{BaseInfo, MAX_LOG_BODY_SIZE};

use crate::{
    log::{row_data_len, Decoder},
    mvcc::{TabletExport, FrozenRow, FrozenTabletRow, TabletRowsExport},
    txn::{OBJECT_LOCK_SIZE, Outcome, State, TxEntry},
    Error, HeldObjectLock, ObjectLock, Result, RowData, SnapshotId, TabletId, TxId, WriteReservationId,
};

const MAGIC: &[u8; 8] = b"TXNCKPT1";
const MAGIC_WITH_DISCARDED_VERSIONS: &[u8; 8] = b"TXNCKPT2";
const MAGIC_WITH_RETIRED_TABLETS: &[u8; 8] = b"TXNCKPT3";
const MAGIC_WITH_CATALOG_VERSION: &[u8; 8] = b"TXNCKPT4";
const MAGIC_WITH_WRITE_SCHEMA: &[u8; 8] = b"TXNCKPT5";
const MAGIC_WITH_HELD_SNAPSHOTS: &[u8; 8] = b"TXNCKPT6";
const MAGIC_WITH_WRITE_RESERVATIONS: &[u8; 8] = b"TXNCKPT7";
const MAGIC_WITH_OBJECT_LOCKS: &[u8; 8] = b"TXNCKPT8";
const MAGIC_WITH_HISTORY_FLOOR: &[u8; 8] = b"TXNCKPT9";
const MAGIC_WITH_PHYSICAL_DEPENDENCIES: &[u8; 8] = b"TXNCKP10";
const MAGIC_WITH_ROW_PRESENCE: &[u8; 8] = b"TXNCKP11";
const MAGIC_WITH_ROW_DELTAS: &[u8; 8] = b"TXNCKP12";
const MAGIC_WITH_LIVE_TABLETS: &[u8; 8] = b"TXNCKP13";
const MAGIC_WITH_CHECKPOINT_READ_FLOOR: &[u8; 8] = b"TXNCKP14";
const MAGIC_NATIVE: &[u8; 8] = b"TXNCKP17";
const CHECKPOINT_DELETE_FLAG: u64 = 1 << 63;

/// A complete transaction WAL checkpoint for an exclusive stream.
/// The storage owner publishes the bytes durably and controls WAL retention.
pub struct Checkpoint {
    pub(crate) owner: Arc<()>,
    pub(crate) generation: u64,
    pub(crate) read_floor: u64,
    pub(crate) required_publications: Arc<[TabletPublication]>,
    live_tablets: Vec<TabletId>,
    position: BaseInfo,
    redo_range: Option<RedoRange>,
    image: Vec<u8>,
}

/// An immutable view of transaction state at an applied WAL cutoff.
pub(crate) struct FrozenCheckpoint {
    owner: Arc<()>,
    generation: u64,
    read_floor: u64,
    position: BaseInfo,
    state: FrozenState,
    prior: Vec<Arc<Vec<u8>>>,
    transactions_cut: Option<TransactionCut>,
}

/// A read-only export of one tablet at an applied WAL cutoff.
///
/// Rows are ordered by key. For each key, pending writes appear first in
/// descending write sequence, followed by committed versions in descending SCN.
/// Consuming a row releases the cursor's reference to its bytes.
pub struct FrozenTablet {
    pub boundary: TabletFreezeBoundary,
    latest_version: u64,
    logical_row_delta: Option<i64>,
    pub rows: std::vec::IntoIter<FrozenTabletRow>,
}

impl FrozenTablet {
    pub(crate) fn new(
        owner: Arc<()>,
        tablet: TabletId,
        position: BaseInfo,
        lower_exclusive: u64,
        latest_version: u64,
        export: TabletRowsExport,
    ) -> Self {
        let mut pending = BTreeMap::<TxId, u64>::new();
        export.record_pending(&mut pending);
        Self {
            boundary: TabletFreezeBoundary { owner, tablet, position, lower_exclusive,
                omitted_retired_history: false, complete_prefix: true, pending: (!pending.is_empty()).then(|| Arc::new(std::sync::Mutex::new(pending))) },
            latest_version,
            logical_row_delta: export.logical_row_delta,
            rows: export.rows.into_iter(),
        }
    }

    pub fn tablet_id(&self) -> TabletId {
        self.boundary.tablet
    }

    pub fn lower_exclusive(&self) -> u64 {
        self.boundary.lower_exclusive
    }

    pub fn applied_position(&self) -> BaseInfo {
        self.boundary.position
    }

    /// Net key-presence change over the exported interval. An untyped write
    /// at the beginning of a key's history leaves the count unknown.
    pub fn logical_row_delta(&self) -> Option<i64> {
        self.logical_row_delta
    }

    pub fn latest_version(&self) -> u64 {
        self.latest_version
    }
}

/// Identifies an applied export and the engine that produced it.
pub struct TabletFreezeBoundary {
    pub(crate) owner: Arc<()>,
    pub(crate) tablet: TabletId,
    pub(crate) position: BaseInfo,
    pub(crate) lower_exclusive: u64,
    pub(crate) omitted_retired_history: bool,
    pub(crate) complete_prefix: bool,
    pub(crate) pending: Option<crate::mvcc::PublishedSequences>,
}

impl TabletFreezeBoundary {
    pub fn covers_redo_prefix(&self) -> bool { self.complete_prefix }

    pub fn includes_retired_history(&self) -> bool { !self.omitted_retired_history }

    pub fn tablet_id(&self) -> TabletId {
        self.tablet
    }

    pub fn lower_exclusive(&self) -> u64 {
        self.lower_exclusive
    }

    pub fn applied_position(&self) -> BaseInfo {
        self.position
    }
}

/// A committed export at a fixed WAL boundary. Its cursor pins the row history
/// and releases it on exhaustion or drop.
pub struct CommittedTablet {
    pub(crate) boundary: TabletFreezeBoundary,
    latest_version: u64,
    export: Option<TabletExport>,
}

impl CommittedTablet {
    pub(crate) fn new(
        owner: Arc<()>,
        tablet: TabletId,
        position: BaseInfo,
        lower_exclusive: u64,
        latest_version: u64,
        export: Option<TabletExport>,
    ) -> Self {
        Self {
            boundary: TabletFreezeBoundary {
                owner, tablet, position, lower_exclusive, omitted_retired_history: false, complete_prefix: true, pending: Default::default(),
            },
            latest_version,
            export,
        }
    }

    pub fn into_rows(self) -> (TabletFreezeBoundary, FrozenRows) {
        let Self { boundary, latest_version, export } = self;
        let rows = FrozenRows::new(export, boundary.lower_exclusive, latest_version);
        (boundary, rows)
    }

    pub(crate) fn collect(mut self, sparse: bool) -> Result<FrozenTablet> {
        let mut logical_row_delta = Some(0_i64);
        let mut rows = Vec::new();
        if let Some(export) = &mut self.export {
            while let Some(page) = export.next_page(
                self.boundary.lower_exclusive, self.latest_version, sparse, 1024,
            )? {
                logical_row_delta = logical_row_delta.zip(page.logical_row_delta)
                    .map(|(total, delta)| total + delta);
                rows.extend(page.rows);
            }
        }
        Ok(FrozenTablet {
            boundary: self.boundary,
            latest_version: self.latest_version,
            logical_row_delta,
            rows: rows.into_iter(),
        })
    }
}

/// Fixed membership over sealed tablet indexes. New writes remain
/// visible to live readers but cannot enter this publication.
pub struct FrozenMemtable {
    pub boundary: TabletFreezeBoundary,
    pub rows: FrozenRows,
}

/// A paged export that keeps its tablet history pinned until consumption ends.
pub struct FrozenRows {
    export: Option<TabletExport>,
    lower: u64,
    through: u64,
    pending: std::vec::IntoIter<FrozenTabletRow>,
}

impl FrozenRows {
    pub(crate) fn new(export: Option<TabletExport>, lower: u64, through: u64) -> Self {
        Self { export, lower, through, pending: Vec::new().into_iter() }
    }
}

impl Iterator for FrozenRows {
    type Item = Result<FrozenTabletRow>;

    fn next(&mut self) -> Option<Self::Item> {
        loop {
            if let Some(row) = self.pending.next() {
                return Some(Ok(row));
            }
            match self.export.as_mut()?.next_page(self.lower, self.through, false, 64) {
                Ok(Some(page)) => self.pending = page.rows.into_iter(),
                Ok(None) => {
                    // Pending writers need the resident pin until the storage
                    // writer has bound their transaction references.
                    if !self.export.as_ref().is_some_and(TabletExport::has_pending) {
                        self.export = None;
                    }
                    return None;
                }
                Err(error) => {
                    self.export = None;
                    return Some(Err(error));
                }
            }
        }
    }
}

/// Coverage read from the durably installed Tablet.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct TabletPublication {
    pub tablet: TabletId,
    pub from_exclusive: u64,
    pub through: u64,
    pub replay_lsn: u64,
}

impl TabletPublication {
    pub(crate) fn covers_version(self, visible: crate::VisibleVersion) -> bool {
        matches!(visible, crate::VisibleVersion::Committed { version }
            if self.from_exclusive < version && version <= self.through)
    }

    /// Whether this root contains all the durable rows required by another root.
    pub fn covers(self, required: Self) -> bool {
        self.tablet == required.tablet
            && self.from_exclusive <= required.from_exclusive
            && if self.through == required.through {
                self.replay_lsn == required.replay_lsn
            } else {
                self.through > required.through && self.replay_lsn > required.replay_lsn
            }
    }
}

struct FrozenState {
    redo_range: Option<RedoRange>,
    latest_version: u64,
    catalog_version: u64,
    reserved_until: u64,
    transactions: Vec<FrozenTransaction>,
    rows: Vec<FrozenRow>,
    discarded_versions: BTreeMap<TabletId, u64>,
    physical_dependencies: BTreeMap<TabletId, TabletPublication>,
    retired_tablets: BTreeMap<TabletId, u64>,
    live_tablets: Vec<TabletId>,
    write_schema_versions: BTreeMap<TabletId, NonZeroU64>,
    held_snapshots: BTreeMap<SnapshotId, u64>,
    held_write_reservations: BTreeMap<TabletId, WriteReservationId>,
    held_object_locks: Vec<HeldObjectLock>,
    retained_history_floor: Option<u64>,
    checkpoint_read_floor: Option<u64>,
}

struct FrozenTransaction {
    id: TxId,
    part: u64,
    sequence: u64,
    outcome: Outcome,
    end_scn: Option<NonZeroU64>,
    undo: Vec<(u64, u64)>,
}

impl State {
    /// Select tablet proofs and the WAL interval still needed alongside them.
    fn checkpoint_redo(
        &self,
        position: BaseInfo,
        installed: &BTreeMap<TabletId, TabletPublication>,
        dependencies: &mut BTreeMap<TabletId, TabletPublication>,
        cut: Option<&TransactionCut>,
    ) -> Result<Option<RedoRange>> {
        let held_floor = self.checkpoint_read_floor;
        let mut redo_range: Option<RedoRange> = None;
        // A root selected earlier may still be pinned by a reader that
        // predates eviction. Keep its proof even after clearing dirty state.
        for prior in changed_tablets(self.selected_tablets(), cut, RecordSection::PhysicalDependency).into_values() {
            let tablet = prior.tablet;
            if self.retired_tablets.get(&tablet).is_some_and(|&version| held_floor >= version) {
                continue;
            }
            if !dependencies.get(&tablet).is_some_and(|root| root.covers(prior)) {
                dependencies.insert(tablet, prior);
            }
        }
        for (tablet, outstanding) in self.redo.iter() {
            if self.retired_tablets.get(&tablet).is_some_and(|&version| held_floor >= version) {
                continue;
            }
            let root = installed.get(&tablet).copied();
            if let Some(root) = root {
                if root.tablet != tablet || root.replay_lsn == 0 || root.replay_lsn > position.curr_lsn
                    || root.through == 0 || root.through > position.prev_scn || root.from_exclusive != 0
                    || dependencies.get(&tablet).is_some_and(|prior| !root.covers(*prior))
                {
                    return Err(Error::CheckpointRowsPending);
                }
                dependencies.insert(tablet, root);
            } else if dependencies.contains_key(&tablet) {
                return Err(Error::CheckpointRowsPending);
            }
            let (through, lsn) = root.map_or((0, 0), |r| (r.through, r.replay_lsn));
            let Some(range) = outstanding.remaining(through, lsn) else { continue };
            if range.first.lsn == 0 || range.first.lsn >= position.curr_lsn || range.last_scn > position.prev_scn {
                return Err(Error::CheckpointRowsPending);
            }
            redo_range.get_or_insert(range).include(range);
        }
        Ok(redo_range)
    }
}

fn changed_tablets<V: Copy>(
    map: &BTreeMap<TabletId,V>, cut: Option<&TransactionCut>, section: RecordSection,
) -> BTreeMap<TabletId,V> {
    match cut {
        None => map.clone(),
        Some(cut) => cut.ids(section).flat_map(|page| map.range(page_range(page)))
            .map(|(&id,&value)| (id,value)).collect(),
    }
}

impl FrozenCheckpoint {
    pub(crate) fn capture(owner: Arc<()>, generation: u64, position: BaseInfo, state: &State, include_rows: bool, transactions_cut: Option<TransactionCut>, installed: &BTreeMap<TabletId, TabletPublication>) -> Result<Self> {
        let held_floor = state.checkpoint_read_floor;
        let delta = transactions_cut.as_ref().filter(|cut| cut.is_delta());
        let mut dependencies = changed_tablets(&state.physical_dependencies, delta, RecordSection::PhysicalDependency);
        let mut discarded = changed_tablets(&state.discarded_versions, delta, RecordSection::DiscardedVersion);
        let mut live = match delta {
            None => state.live_tablets.clone(),
            Some(cut) => cut.ids(RecordSection::LiveTablet)
                .flat_map(|page| state.live_tablets.range(page_range(page))).copied().collect(),
        };
        let prior = state.pages.merge(delta, &mut dependencies, &mut discarded, &mut live)?;
        live.retain(|id| !state.retired_tablets.contains_key(id));
        let retained = |id: &TabletId| state.retired_tablets.get(id).is_none_or(|&version| held_floor < version);
        dependencies.retain(|id,_| retained(id));
        discarded.retain(|id,_| retained(id));
        let mut redo_range: Option<RedoRange> = None;
        let rows = if transactions_cut.is_some() {
            redo_range = state.checkpoint_redo(position, installed, &mut dependencies, delta)?;
            Vec::new()
        } else {
            state.rows.checkpoint_rows(&state.transactions, &state.retired_tablets, held_floor, include_rows,
                |tablet, tx, sequence| {
                    let Some(&root) = installed.get(&tablet) else { return false };
                    if root.tablet != tablet || root.replay_lsn == 0 || root.replay_lsn > position.curr_lsn
                        || root.through > position.prev_scn || root.from_exclusive >= root.through
                        || dependencies.get(&tablet).is_some_and(|prior| !root.covers(*prior))
                    { return false; }
                    let committed = match tx.outcome() {
                        Outcome::Committed { version } if root.from_exclusive < version && version <= root.through => Some(version),
                        _ => None,
                    };
                    if committed.is_none() && !state.published_write(tablet, tx.id(), sequence)
                        .is_some_and(|required| root.covers(required)) { return false; }
                    dependencies.insert(tablet, root);
                    if let Some(version) = committed {
                        let limit = discarded.entry(tablet).or_default();
                        *limit = (*limit).max(version);
                    }
                    true
                })?
        };
        let state = FrozenState {
            redo_range,
            latest_version: state.latest_version,
            catalog_version: state.catalog_version,
            reserved_until: state.reserved_until,
            transactions: {
                let entries: Box<dyn Iterator<Item = (TxId, &crate::txn::TxEntry)> + '_> =
                    if let Some(cut) = delta {
                        Box::new(cut.ids(RecordSection::Transaction).map(TxId)
                            .filter_map(|id| state.transactions.get(&id).map(|entry| (id, entry))))
                    } else {
                        Box::new(state.transactions.checkpoint_entries().map(|(&id, entry)| (id, entry)))
                    };
                entries.filter(|(_, entry)| entry.part != 0 || (include_rows && entry.current_sequence() != 0))
                .map(|(id, entry)| FrozenTransaction {
                    id,
                    part: entry.part,
                    sequence: entry.checkpoint_sequence(),
                    outcome: entry.outcome(),
                    end_scn: entry.end_scn,
                    undo: entry.visibility.with_undo_ranges(|undo| {
                        undo.iter().map(|(&after, &through)| (after, through)).collect()
                    }),
                })
                .collect()
            },
            rows,
            discarded_versions: discarded,
            physical_dependencies: dependencies,
            retired_tablets: changed_tablets(&state.retired_tablets, delta, RecordSection::RetiredTablet),
            live_tablets: live.into_iter().collect(),
            write_schema_versions: changed_tablets(&state.write_schema_versions, delta, RecordSection::WriteSchema),
            held_snapshots: if delta.is_none_or(|cut| cut.includes(RecordSection::Snapshot)) {
                state.held_snapshots.clone()
            } else { BTreeMap::new() },
            held_write_reservations: changed_tablets(&state.held_write_reservations, delta, RecordSection::WriteReservation),
            held_object_locks: if delta.is_none_or(|cut| cut.includes(RecordSection::ObjectLock)) {
                state.held_object_locks.values().copied().collect()
            } else { Vec::new() },
            retained_history_floor: state.retained_history_floor,
            checkpoint_read_floor: (held_floor < state.durable_read_floor()).then_some(held_floor),
        };
        Ok(Self { owner, generation, read_floor: held_floor, position, state, transactions_cut, prior })
    }

    /// Encode the complete recovery image, including undecided transactions.
    pub(crate) fn into_checkpoint(self) -> Checkpoint {
        Checkpoint::encode(self, false, |_, _, _| {})
    }
}

impl Checkpoint {
    pub fn required_publications(&self) -> &[TabletPublication] {
        &self.required_publications
    }

    pub fn replay_lsn(&self) -> u64 {
        self.position.curr_lsn
    }

    pub fn live_tablets(&self) -> &[TabletId] {
        &self.live_tablets
    }

    pub fn replay_scn(&self) -> u64 {
        self.position.prev_scn
    }

    pub fn bytes(&self) -> &[u8] {
        &self.image
    }

    fn encode(frozen: FrozenCheckpoint, native: bool, mut record: impl FnMut(RecordSection, std::ops::Range<usize>, &[u8])) -> Self {
        let FrozenCheckpoint { owner, generation, read_floor, position, state, .. } = frozen;
        let required_publications = state.physical_dependencies.values().copied().collect();
        let mut image = Vec::new();
        let redo_range = state.redo_range;
        let (format, magic) = if native {
            (17, MAGIC_NATIVE)
        } else if state.checkpoint_read_floor.is_some() {
            (14, MAGIC_WITH_CHECKPOINT_READ_FLOOR)
        } else if !state.live_tablets.is_empty() {
            (13, MAGIC_WITH_LIVE_TABLETS)
        } else if state.rows.iter().any(|row| matches!(row.data, RowData::Delta(_))) {
            (12, MAGIC_WITH_ROW_DELTAS)
        } else if state.rows.iter().any(|row| row.was_present.is_some()) {
            (11, MAGIC_WITH_ROW_PRESENCE)
        } else if !state.physical_dependencies.is_empty() {
            (10, MAGIC_WITH_PHYSICAL_DEPENDENCIES)
        } else if state.retained_history_floor.is_some() {
            (9, MAGIC_WITH_HISTORY_FLOOR)
        } else if !state.held_object_locks.is_empty() {
            (8, MAGIC_WITH_OBJECT_LOCKS)
        } else if !state.held_write_reservations.is_empty() {
            (7, MAGIC_WITH_WRITE_RESERVATIONS)
        } else if !state.held_snapshots.is_empty() {
            (6, MAGIC_WITH_HELD_SNAPSHOTS)
        } else if !state.write_schema_versions.is_empty() {
            (5, MAGIC_WITH_WRITE_SCHEMA)
        } else if state.catalog_version != 0 {
            (4, MAGIC_WITH_CATALOG_VERSION)
        } else if !state.retired_tablets.is_empty() {
            (3, MAGIC_WITH_RETIRED_TABLETS)
        } else if !state.discarded_versions.is_empty() {
            (2, MAGIC_WITH_DISCARDED_VERSIONS)
        } else {
            (1, MAGIC)
        };
        image.extend_from_slice(magic);
        put_number(&mut image, position.curr_lsn);
        put_number(&mut image, position.prev_lsn);
        put_number(&mut image, position.prev_scn);
        image.extend(position.prev_log_id.to_le_bytes());
        put_number(&mut image, position.prev_accumulated_checksum);
        put_number(&mut image, state.latest_version);
        put_number(&mut image, state.reserved_until);

        record(RecordSection::Transaction, image.len()..image.len(), &image);
        put_number(&mut image, state.transactions.len() as u64);
        for entry in state.transactions {
            let start = image.len();
            put_number(&mut image, entry.id.0);
            put_number(&mut image, entry.part);
            put_number(&mut image, entry.sequence);
            let (tag, version) = match entry.outcome {
                Outcome::Active => (0, 0),
                Outcome::Committed { version } => (2, version),
                Outcome::Aborted => (3, entry.end_scn.map_or(0, NonZeroU64::get)),
            };
            image.push(tag);
            put_number(&mut image, version);
            put_number(&mut image, entry.undo.len() as u64);
            for (after, through) in entry.undo {
                put_number(&mut image, after);
                put_number(&mut image, through);
            }
            record(RecordSection::Transaction, start..image.len(), &image);
        }

        put_number(&mut image, state.rows.len() as u64);
        for row in state.rows {
            put_number(&mut image, row.tablet.0);
            put_number(&mut image, row.tx.0);
            put_number(&mut image, row.sequence);
            put_number(&mut image, row.key.len() as u64);
            let data = row.data.as_deref();
            put_number(&mut image, row_data_len(data, CHECKPOINT_DELETE_FLAG));
            if format >= 11 {
                image.push(match row.was_present {
                    None => 0,
                    Some(false) => 1,
                    Some(true) => 2,
                });
            }
            image.extend_from_slice(&row.key);
            if let Some(payload) = data.payload() {
                image.extend_from_slice(payload);
            }
        }
        if format >= 2 {
            record(RecordSection::DiscardedVersion, image.len()..image.len(), &image);
            put_number(&mut image, state.discarded_versions.len() as u64);
            for (tablet, through) in state.discarded_versions {
                let start = image.len();
                put_number(&mut image, tablet.0);
                put_number(&mut image, through);
                record(RecordSection::DiscardedVersion, start..image.len(), &image);
            }
        }
        if format >= 3 {
            record(RecordSection::RetiredTablet, image.len()..image.len(), &image);
            put_number(&mut image, state.retired_tablets.len() as u64);
            for (tablet, version) in state.retired_tablets {
                let start = image.len();
                put_number(&mut image, tablet.0);
                put_number(&mut image, version);
                record(RecordSection::RetiredTablet, start..image.len(), &image);
            }
        }
        if format >= 4 {
            put_number(&mut image, state.catalog_version);
        }
        if format >= 5 {
            record(RecordSection::WriteSchema, image.len()..image.len(), &image);
            put_number(&mut image, state.write_schema_versions.len() as u64);
            for (tablet, version) in state.write_schema_versions {
                let start = image.len();
                put_number(&mut image, tablet.0);
                put_number(&mut image, version.get());
                record(RecordSection::WriteSchema, start..image.len(), &image);
            }
        }
        if format >= 6 {
            record(RecordSection::Snapshot, image.len()..image.len(), &image);
            put_number(&mut image, state.held_snapshots.len() as u64);
            for (id, version) in state.held_snapshots {
                let start = image.len();
                put_number(&mut image, id.0.get());
                put_number(&mut image, version);
                record(RecordSection::Snapshot, start..image.len(), &image);
            }
        }
        if format >= 7 {
            record(RecordSection::WriteReservation, image.len()..image.len(), &image);
            put_number(&mut image, state.held_write_reservations.len() as u64);
            for (tablet, owner) in state.held_write_reservations {
                let start = image.len();
                put_number(&mut image, tablet.0);
                put_number(&mut image, owner.0.get());
                record(RecordSection::WriteReservation, start..image.len(), &image);
            }
        }
        if format >= 8 {
            record(RecordSection::ObjectLock, image.len()..image.len(), &image);
            put_number(&mut image, state.held_object_locks.len() as u64);
            for held in state.held_object_locks {
                let start = image.len();
                held.lock.encode(&mut image);
                put_number(&mut image, held.transaction.0);
                put_number(&mut image, held.version);
                put_number(&mut image, held.timestamp_us);
                record(RecordSection::ObjectLock, start..image.len(), &image);
            }
        }
        if format >= 9 {
            put_number(&mut image, state.retained_history_floor.unwrap_or(u64::MAX));
        }
        if format >= 14 {
            put_number(&mut image, state.checkpoint_read_floor.unwrap_or(u64::MAX));
        }
        if format >= 10 {
            record(RecordSection::PhysicalDependency, image.len()..image.len(), &image);
            put_number(&mut image, state.physical_dependencies.len() as u64);
            for coverage in state.physical_dependencies.into_values() {
                let start = image.len();
                put_number(&mut image, coverage.tablet.0);
                put_number(&mut image, coverage.from_exclusive);
                put_number(&mut image, coverage.through);
                put_number(&mut image, coverage.replay_lsn);
                record(RecordSection::PhysicalDependency, start..image.len(), &image);
            }
        }
        if format >= 13 {
            record(RecordSection::LiveTablet, image.len()..image.len(), &image);
            put_number(&mut image, state.live_tablets.len() as u64);
            for tablet in &state.live_tablets {
                let start = image.len();
                put_number(&mut image, tablet.0);
                record(RecordSection::LiveTablet, start..image.len(), &image);
            }
        }
        if native {
            let range = redo_range.unwrap_or(RedoRange { first: RedoStart { lsn: 0, scn: 0 }, last_scn: 0 });
            put_number(&mut image, range.first.lsn);
            put_number(&mut image, range.first.scn);
            put_number(&mut image, range.last_scn);
        }
        let checksum = crc64(&image);
        put_number(&mut image, checksum);
        Self {
            owner, generation, read_floor, required_publications, position, redo_range, image,
            live_tablets: state.live_tablets,
        }
    }

    pub(crate) fn decode(image: &[u8]) -> Result<(BaseInfo, State, Option<RedoRange>)> {
        Self::decode_inner(image).map_err(|_| Error::InvalidCheckpoint)
    }

    pub fn inspect_position(image: &[u8]) -> Result<BaseInfo> {
        Self::reader(image)
            .map(|(position, _, _)| position)
            .map_err(|_| Error::InvalidCheckpoint)
    }

    fn reader(image: &[u8]) -> Result<(BaseInfo, Decoder<'_>, u8)> {
        let (payload, checksum) = image
            .split_last_chunk::<8>()
            .ok_or(Error::InvalidCheckpoint)?;
        if crc64(payload) != u64::from_le_bytes(*checksum) {
            return Err(Error::InvalidCheckpoint);
        }
        let mut reader = Decoder(payload);
        let format = match reader.take(MAGIC.len())? {
            magic if magic == MAGIC => 1,
            magic if magic == MAGIC_WITH_DISCARDED_VERSIONS => 2,
            magic if magic == MAGIC_WITH_RETIRED_TABLETS => 3,
            magic if magic == MAGIC_WITH_CATALOG_VERSION => 4,
            magic if magic == MAGIC_WITH_WRITE_SCHEMA => 5,
            magic if magic == MAGIC_WITH_HELD_SNAPSHOTS => 6,
            magic if magic == MAGIC_WITH_WRITE_RESERVATIONS => 7,
            magic if magic == MAGIC_WITH_OBJECT_LOCKS => 8,
            magic if magic == MAGIC_WITH_HISTORY_FLOOR => 9,
            magic if magic == MAGIC_WITH_PHYSICAL_DEPENDENCIES => 10,
            magic if magic == MAGIC_WITH_ROW_PRESENCE => 11,
            magic if magic == MAGIC_WITH_ROW_DELTAS => 12,
            magic if magic == MAGIC_WITH_LIVE_TABLETS => 13,
            magic if magic == MAGIC_WITH_CHECKPOINT_READ_FLOOR => 14,
            magic if magic == MAGIC_NATIVE => 17,
            _ => return Err(Error::InvalidCheckpoint),
        };
        let position = BaseInfo {
            curr_lsn: reader.u64()?,
            prev_lsn: reader.u64()?,
            prev_scn: reader.u64()?,
            prev_log_id: i64::from_le_bytes(reader.take(8)?.try_into().unwrap()),
            prev_accumulated_checksum: reader.u64()?,
        };
        Ok((position, reader, format))
    }

    fn decode_inner(image: &[u8]) -> Result<(BaseInfo, State, Option<RedoRange>)> {
        let (position, mut reader, format) = Self::reader(image)?;
        let mut state = State::default();
        state.latest_version = reader.u64()?;
        state.reserved_until = reader.u64()?;
        if state.latest_version > position.prev_scn {
            return Err(Error::InvalidCheckpoint);
        }

        let mut last_id = 0;
        for _ in 0..count(&mut reader, 41)? {
            let id = reader.u64()?;
            if id <= last_id || id > state.reserved_until {
                return Err(Error::InvalidCheckpoint);
            }
            last_id = id;
            let entry = decode_transaction(&mut reader,id,state.latest_version,position.prev_scn)?;
            state.transactions.restore(entry);
        }

        let min_row_len = if format >= 11 { 42 } else { 41 };
        let inline_rows = count(&mut reader, min_row_len)?;
        if format >= 17 && inline_rows != 0 { return Err(Error::InvalidCheckpoint); }
        for _ in 0..inline_rows {
            let tablet = TabletId(reader.u64()?);
            let tx = TxId(reader.u64()?);
            let sequence = reader.u64()?;
            let key_len = reader.u64()?;
            let value_len = reader.u64()?;
            if key_len == 0
                || key_len > MAX_LOG_BODY_SIZE as u64
                || !state
                    .transactions
                    .get(&tx)
                    .is_some_and(|entry| sequence > 0 && sequence <= entry.sequence)
            {
                return Err(Error::InvalidCheckpoint);
            }
            let was_present = if format >= 11 {
                match reader.take(1)?[0] {
                    0 => None,
                    1 => Some(false),
                    2 => Some(true),
                    _ => return Err(Error::InvalidCheckpoint),
                }
            } else {
                None
            };
            let key = reader.take(key_len as usize)?;
            let data = reader.row_data(value_len, CHECKPOINT_DELETE_FLAG, format >= 12)?;
            if let RowData::Delta(delta) = data {
                if was_present != Some(true) || !crate::column_row::valid_delta(delta) {
                    return Err(Error::InvalidCheckpoint);
                }
            }
            state.transactions[&tx].visibility.resident_rows.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            // An inline image may already have recycled this redo. Require
            // physical coverage before converting it to native records.
            state.redo.record(tablet, 0, position.prev_scn, position.prev_scn);
            state.rows.install_version(tablet, sequence, key, data, was_present, &state.transactions[&tx].visibility);
        }
        if format >= 2 {
            let entries = count(&mut reader, 16)?;
            if format == 2 && entries == 0 {
                return Err(Error::InvalidCheckpoint);
            }
            for _ in 0..entries {
                let tablet = TabletId(reader.u64()?);
                let through = reader.u64()?;
                if through == 0
                    || through > state.latest_version
                    || (through == state.latest_version && format < 10)
                    || state.discarded_versions.last_key_value().is_some_and(|(&last, _)| tablet <= last)
                {
                    return Err(Error::InvalidCheckpoint);
                }
                state.discarded_versions.insert(tablet, through);
            }
        }
        if format >= 3 {
            let entries = count(&mut reader, 16)?;
            if format == 3 && entries == 0 {
                return Err(Error::InvalidCheckpoint);
            }
            for _ in 0..entries {
                let tablet = TabletId(reader.u64()?);
                let version = reader.u64()?;
                if tablet.0 == 0 || version == 0 || version > state.latest_version
                    || state.retired_tablets.last_key_value().is_some_and(|(&last, _)| tablet <= last)
                {
                    return Err(Error::InvalidCheckpoint);
                }
                state.retired_tablets.insert(tablet, version);
            }
        }
        if format >= 4 {
            state.catalog_version = reader.u64()?;
            if format == 4 && state.catalog_version == 0 {
                return Err(Error::InvalidCheckpoint);
            }
        }
        if format >= 5 {
            let entries = count(&mut reader, 16)?;
            if format == 5 && entries == 0 {
                return Err(Error::InvalidCheckpoint);
            }
            for _ in 0..entries {
                let tablet = TabletId(reader.u64()?);
                let version = NonZeroU64::new(reader.u64()?).ok_or(Error::InvalidCheckpoint)?;
                if tablet.0 == 0 || state.retired_tablets.contains_key(&tablet)
                    || state.write_schema_versions.last_key_value().is_some_and(|(&last, _)| tablet <= last)
                {
                    return Err(Error::InvalidCheckpoint);
                }
                state.write_schema_versions.insert(tablet, version);
            }
        }
        if format >= 6 {
            let entries = count(&mut reader, 16)?;
            if format == 6 && entries == 0 {
                return Err(Error::InvalidCheckpoint);
            }
            for _ in 0..entries {
                let id = SnapshotId(NonZeroU64::new(reader.u64()?).ok_or(Error::InvalidCheckpoint)?);
                let version = reader.u64()?;
                if version == 0 || version > state.latest_version
                    || state.held_snapshots.last_key_value().is_some_and(|(&last, _)| id <= last)
                {
                    return Err(Error::InvalidCheckpoint);
                }
                state.held_snapshots.insert(id, version);
            }
        }
        if format >= 7 {
            let entries = count(&mut reader, 16)?;
            if format == 7 && entries == 0 {
                return Err(Error::InvalidCheckpoint);
            }
            for _ in 0..entries {
                let tablet = TabletId(reader.u64()?);
                let owner = WriteReservationId(NonZeroU64::new(reader.u64()?).ok_or(Error::InvalidCheckpoint)?);
                if tablet.0 == 0 || state.retired_tablets.contains_key(&tablet)
                    || state.held_write_reservations.last_key_value().is_some_and(|(&last, _)| tablet <= last)
                {
                    return Err(Error::InvalidCheckpoint);
                }
                state.held_write_reservations.insert(tablet, owner);
            }
        }
        if format >= 8 {
            let entries = count(&mut reader, OBJECT_LOCK_SIZE + 24)?;
            if format == 8 && entries == 0 {
                return Err(Error::InvalidCheckpoint);
            }
            for _ in 0..entries {
                let lock = ObjectLock::decode(reader.take(OBJECT_LOCK_SIZE)?.try_into().unwrap())
                    .ok_or(Error::InvalidCheckpoint)?;
                let transaction = TxId(reader.u64()?);
                let version = reader.u64()?;
                let timestamp_us = reader.u64()?;
                if transaction.0 == 0 || transaction.0 > state.reserved_until || version == 0
                    || version > state.latest_version
                    || state.held_object_locks.last_key_value().is_some_and(|(&last, _)| lock <= last)
                {
                    return Err(Error::InvalidCheckpoint);
                }
                state.held_object_locks.insert(lock, HeldObjectLock { lock, transaction, version, timestamp_us });
            }
        }
        if format >= 9 {
            let floor = reader.u64()?;
            if format < 10 || floor != u64::MAX {
                if floor > position.prev_scn {
                    return Err(Error::InvalidCheckpoint);
                }
                state.retained_history_floor = Some(floor);
            }
        }
        let durable_floor = state.durable_read_floor();
        state.checkpoint_read_floor = if format >= 14 {
            let floor = reader.u64()?;
            match floor {
                u64::MAX if format >= 17 => durable_floor,
                floor if floor < durable_floor => floor,
                _ => return Err(Error::InvalidCheckpoint),
            }
        } else {
            durable_floor
        };
        if format >= 10 {
            let entries = count(&mut reader, 32)?;
            if format == 10 && entries == 0 {
                return Err(Error::InvalidCheckpoint);
            }
            for _ in 0..entries {
                let tablet = TabletId(reader.u64()?);
                let from_exclusive = reader.u64()?;
                let through = reader.u64()?;
                let replay_lsn = reader.u64()?;
                if tablet.0 == 0 || from_exclusive >= through || through > position.prev_scn
                    || replay_lsn == 0 || replay_lsn > position.curr_lsn
                    || state.physical_dependencies.last_key_value().is_some_and(|(&last, _)| tablet <= last)
                    || state.retired_tablets.get(&tablet)
                        .is_some_and(|&version| version <= state.checkpoint_read_floor)
                {
                    return Err(Error::InvalidCheckpoint);
                }
                state.physical_dependencies.insert(tablet, TabletPublication {
                    tablet, from_exclusive, through, replay_lsn,
                });
            }
            if state.discarded_versions.iter().any(|(tablet, &version)| {
                version == state.latest_version && !state.physical_dependencies.contains_key(tablet)
            }) {
                return Err(Error::InvalidCheckpoint);
            }
        }
        if format >= 13 {
            for _ in 0..count(&mut reader, 8)? {
                let tablet = TabletId(reader.u64()?);
                if tablet.0 == 0 || state.retired_tablets.contains_key(&tablet)
                    || state.live_tablets.last().is_some_and(|&last| tablet <= last)
                {
                    return Err(Error::InvalidCheckpoint);
                }
                state.live_tablets.insert(tablet);
            }
        }
        let redo_range = if format >= 17 {
            let start = RedoStart { lsn: reader.u64()?, scn: reader.u64()? };
            let last_scn = reader.u64()?;
            if start.lsn == 0 && start.scn == 0 && last_scn == 0 {
                None
            } else if start.lsn == 0 || start.lsn >= position.curr_lsn || start.scn == 0
                || start.scn > last_scn || last_scn > position.prev_scn
            {
                return Err(Error::InvalidCheckpoint);
            }
            else { Some(RedoRange { first: start, last_scn }) }
        } else {
            None
        };
        if !reader.0.is_empty() {
            return Err(Error::InvalidCheckpoint);
        }
        Ok((position, state, redo_range))
    }
}

fn count(reader: &mut Decoder<'_>, minimum_entry_len: usize) -> Result<u64> {
    let count = reader.u64()?;
    if count > (reader.0.len() / minimum_entry_len) as u64 {
        return Err(Error::InvalidCheckpoint);
    }
    Ok(count)
}

fn put_number(output: &mut Vec<u8>, number: u64) {
    output.extend(number.to_le_bytes());
}


fn decode_transaction(reader: &mut Decoder<'_>, id: u64, latest: u64, scn: u64) -> Result<TxEntry> {
    let mut entry = TxEntry::new(TxId(id));
    entry.part = reader.u64()?;
    entry.sequence = reader.u64()?;
    let tag = reader.take(1)?[0];
    let version = reader.u64()?;
    let outcome = match (tag, version) {
        (0, 0) => Outcome::Active,
        (2, version)
            if entry.part > 0 && version > 0 && version <= latest =>
        {
            Outcome::Committed { version }
        }
        (3, end_scn) if entry.part > 0 && end_scn <= scn => Outcome::Aborted,
        _ => return Err(Error::InvalidCheckpoint),
    };
    if outcome != Outcome::Active {
        entry.end_scn = NonZeroU64::new(version);
        entry.visibility.publish(outcome, entry.end_scn);
    }
    if entry.part == 0 && entry.sequence != 0 {
        return Err(Error::InvalidCheckpoint);
    }
    for _ in 0..count(reader, 16)? {
        let after = reader.u64()?;
        let through = reader.u64()?;
        if after >= through
            || through > entry.sequence
            || entry.visibility.with_undo_ranges(|undo| {
                undo.last_key_value().is_some_and(|(_, &end)| end >= after)
            })
        {
            return Err(Error::InvalidCheckpoint);
        }
        entry.visibility.undo(after, through);
    }
    Ok(entry)
}

pub(crate) fn archived_transaction(id: TxId, bytes: &[u8]) -> Result<TxEntry> {
    let (value, checksum) = bytes.split_last_chunk::<8>().ok_or(Error::InvalidCheckpoint)?;
    if crc64(value) != u64::from_le_bytes(*checksum) { return Err(Error::InvalidCheckpoint); }
    let mut reader = Decoder(value);
    if reader.u64()? != id.0 { return Err(Error::InvalidCheckpoint); }
    let entry = decode_transaction(&mut reader,id.0,u64::MAX,u64::MAX)?;
    if entry.outcome() == Outcome::Active || !reader.0.is_empty() { return Err(Error::InvalidCheckpoint); }
    Ok(entry)
}
