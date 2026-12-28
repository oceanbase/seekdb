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

use error::transaction::Failure as TxFailure;
use std::{
    cmp::Reverse,
    collections::{BTreeMap, BTreeSet, HashMap},
    hash::{BuildHasher, BuildHasherDefault, DefaultHasher},
    num::NonZeroUsize,
    ops::{
        Bound::{Excluded, Included, Unbounded},
        Deref, DerefMut,
    },
    sync::{
        Arc, Mutex, MutexGuard, TryLockError,
        atomic::{AtomicUsize, Ordering},
    },
};

use smallvec::SmallVec;
use memtable::{Tablet, WritePin};
mod image;
mod point_index;
pub(crate) use point_index::PointReads;
pub(crate) use image::ResidentImage;

use crate::txn::{Error, Outcome, ReadView, Result, TransactionDirectory, TxId, TxVisibility};

pub use storage_row::{Dml, FrozenRowVersion, FrozenTabletData, Mutation, RowData, ScanRange, TabletId};

/// A visible version to merge with a separately stored, committed base row.
#[derive(Debug, PartialEq, Eq)]
pub struct ScanChange {
    pub key: Vec<u8>,
    /// A missing value is a visible deletion of this key.
    pub value: Option<Vec<u8>>,
    pub version: VisibleVersion,
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) struct ScanPage {
    pub(crate) bytes: Vec<u8>,
    pub(crate) rows: Vec<ScanPageRow>,
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) struct ScanPageRow {
    pub(crate) key: std::ops::Range<usize>,
    pub(crate) value: Option<std::ops::Range<usize>>,
    pub(crate) version: VisibleVersion,
}

pub(crate) struct OwnedScanRow {
    pub(crate) key: Arc<[u8]>,
    pub(crate) value: Option<Arc<[u8]>>,
    pub(crate) version: VisibleVersion,
}

impl ScanPage {
    pub(crate) fn into_changes(self) -> Vec<ScanChange> {
        let Self { bytes, rows } = self;
        rows.into_iter()
            .map(|row| ScanChange {
                key: bytes[row.key].to_vec(),
                value: row.value.map(|range| bytes[range].to_vec()),
                version: row.version,
            })
            .collect()
    }
}

impl ScanPageRow {
    pub(crate) fn append(
        bytes: &mut Vec<u8>, key: &[u8], value: Option<&[u8]>, version: VisibleVersion,
    ) -> Self {
        let key_start = bytes.len();
        bytes.extend_from_slice(key);
        let key = key_start..bytes.len();
        let value = value.map(|value| {
            let start = bytes.len();
            bytes.extend_from_slice(value);
            start..bytes.len()
        });
        Self { key, value, version }
    }
}

#[derive(Debug, PartialEq, Eq)]
pub struct PointChange {
    /// A missing value is a visible deletion of this key.
    pub value: Option<Vec<u8>>,
    /// True when the value contains only assigned columns.
    pub is_delta: bool,
    /// Earliest contributing committed delta, or zero for own remaining writes.
    /// When partial, the physical predecessor must be older than this boundary.
    pub base_version: u64,
    /// Earliest contributing statement in `base_version` (or in this transaction).
    pub base_sequence: u64,
    pub version: VisibleVersion,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum VisibleVersion {
    OwnWrite,
    Committed { version: u64 },
}

#[derive(Clone, Copy)]
struct DeltaBase {
    version: u64,
    sequence: u64,
}

impl DeltaBase {
    fn new(version: VisibleVersion, sequence: u64) -> Self {
        let version = match version {
            VisibleVersion::OwnWrite => 0,
            VisibleVersion::Committed { version } => version,
        };
        Self { version, sequence }
    }
}

/// Version evidence for a key in the physical storage view of the same snapshot.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PhysicalRowVersion {
    /// The newest visible committed value or tombstone has this version.
    Exact(u64),
    /// Upper bound on the version represented by the physical state, including compacted deletions.
    /// Zero indicates no committed physical history.
    AtMost(u64),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RowSource {
    Transaction,
    Physical,
}

impl VisibleVersion {
    /// Select the source of the key's visible value or tombstone.
    ///
    /// An overlapping bound leaves the physical version unknown. Equal exact versions
    /// also require separate evidence that both sources represent the same mutation.
    pub fn select_row_source(self, physical: PhysicalRowVersion) -> Result<RowSource> {
        let Self::Committed { version } = self else {
            return Ok(RowSource::Transaction);
        };
        match physical {
            PhysicalRowVersion::Exact(physical) | PhysicalRowVersion::AtMost(physical)
                if version > physical =>
            {
                Ok(RowSource::Transaction)
            }
            PhysicalRowVersion::Exact(physical) if version < physical => Ok(RowSource::Physical),
            _ => Err(Error::PhysicalMergeRequired),
        }
    }
}

pub(crate) struct Version {
    sequence: u64,
    visibility: Arc<TxVisibility>,
    was_present: Option<bool>,
    data: ResidentImage,
    // A published version keeps its MVCC identity and logical row presence.
    // Its row image is supplied by the pinned physical table instead.
    published_presence: Option<bool>,
}

impl Version {
    fn from_mutation(
        sequence: u64, mutation: &Mutation<'_>, visibility: Arc<TxVisibility>,
        previous: Option<&mut Version>, retained: Option<&Arc<AtomicUsize>>,
    ) -> Self {
        let data = match (mutation.dml(), mutation.data()) {
            (Some(Dml::UpdateColumns { before }), RowData::Value(delta)) => {
                ResidentImage::columns(before, delta, previous.map(|row| &mut row.data), retained.expect("column allocation tracker"))
            }
            (_, RowData::Delta(delta)) => ResidentImage::Flat(RowData::Delta(Arc::from(delta))),
            (Some(Dml::Update { .. }), data) => ResidentImage::replacement(
                data, previous.map(|row| &mut row.data), retained.expect("column allocation tracker"),
            ),
            _ => ResidentImage::Flat(mutation.data().map(Arc::from)),
        };
        Self {
            sequence, visibility, data,
            was_present: mutation.dml().map(|dml| !matches!(dml, Dml::Insert)),
            published_presence: None,
        }
    }

    fn is_present(&self) -> bool {
        self.published_presence.unwrap_or_else(|| self.data.present())
    }
}

// Most keys have one resident version. Keep it in the chain allocation and
// allocate a contiguous buffer only when the key gains a second version.
pub(crate) enum Versions {
    Inline(Option<Version>),
    Heap(Vec<Version>),
}

impl Default for Versions {
    fn default() -> Self {
        Self::Inline(None)
    }
}

impl Deref for Versions {
    type Target = [Version];

    fn deref(&self) -> &[Version] {
        match self {
            Self::Inline(row) => row.as_slice(),
            Self::Heap(rows) => rows,
        }
    }
}

impl DerefMut for Versions {
    fn deref_mut(&mut self) -> &mut [Version] {
        match self {
            Self::Inline(row) => row.as_mut_slice(),
            Self::Heap(rows) => rows,
        }
    }
}

impl Versions {
    fn push(&mut self, version: Version) {
        match self {
            Self::Inline(row) => match row.take() {
                Some(previous) => *self = Self::Heap(Vec::from([previous, version])),
                None => *row = Some(version),
            },
            Self::Heap(rows) => rows.push(version),
        }
    }

    fn pop(&mut self) -> Option<Version> {
        match self {
            Self::Inline(row) => row.take(),
            Self::Heap(rows) => rows.pop(),
        }
    }

    fn reclaim(&mut self, reclaimed: &mut Vec<ResidentImage>, mut remove: impl FnMut(&Version) -> bool) {
        match self {
            Self::Inline(row) => {
                if let Some(removed) = row.take_if(|row| remove(row)) {
                    reclaimed.push(removed.data);
                }
            }
            Self::Heap(rows) => {
                reclaimed.extend(rows.extract_if(.., |row| remove(row)).map(|row| row.data));
                if rows.len() <= 1 {
                    *self = Self::Inline(rows.pop());
                }
            }
        }
    }
}

// Charge the key and chain allocations and the entries in both indexes.
// Version bytes are charged separately, including the inline version.
fn resident_key_bytes(key: &[u8]) -> usize {
    let arc_counters = 4 * size_of::<AtomicUsize>();
    let chain_overhead = size_of::<Mutex<Versions>>() - size_of::<Version>();
    key.len() + arc_counters + TabletRows::ENTRY_BYTES + chain_overhead
}

fn version_bytes(data: &ResidentImage) -> usize {
    size_of::<Version>() + data.flat_bytes()
}

fn fold_delta<'a>(
    delta: &'a [u8],
    older: impl Iterator<Item = &'a Version>,
    visible: impl Fn(&Version) -> bool,
) -> Result<RowData<Vec<u8>>> {
    let mut changes = std::borrow::Cow::Borrowed(delta);
    for version in older.filter(|row| visible(row)) {
        if version.published_presence.is_some() {
            break;
        }
        if let Some(delta) = version.data.delta() {
            changes = std::borrow::Cow::Owned(
                crate::column_row::overlay(delta, &changes).ok_or(Error::InvalidBatch)?,
            );
        } else if let Some(base) = version.data.copy_value() {
            return crate::column_row::overlay(&base, &changes).map(RowData::Value)
                .ok_or(Error::InvalidBatch);
        } else {
            return Err(Error::InvalidBatch);
        }
    }
    Ok(RowData::Delta(changes.into_owned()))
}

fn materialize_visible_delta<'a>(delta: &'a [u8], older: impl Iterator<Item=&'a Version>, view: ReadView) -> Result<Vec<u8>> {
    let data = fold_delta(delta, older, |version| {
        version.visibility.visible_version(version.sequence, view).is_some()
    })?;
    data.value().ok_or(Error::PhysicalMergeRequired)
}

fn visible_delta<'a>(
    row: &'a Version,
    version: VisibleVersion,
    older: impl Iterator<Item=&'a Version>,
    view: ReadView,
    coverage: Option<crate::TabletPublication>,
    columns: &[u32],
) -> Result<(Vec<u8>, Option<DeltaBase>)> {
    let older = older
        .filter_map(|row| Some((row, row.visibility.visible_version(row.sequence, view)?)))
        .take_while(|(row, version)| row.published_presence.is_none()
            && !coverage.is_some_and(|proof| proof.covers_version(*version)));
    let mut base = DeltaBase::new(version, row.sequence);
    if !columns.is_empty() {
        let mut projected = crate::column_row::ProjectedRow::new(columns);
        let versions = std::iter::once((row, version)).chain(older);
        for (row, version) in versions {
            base = DeltaBase::new(version, row.sequence);
            row.data.fill_projection(&mut projected).ok_or(Error::InvalidBatch)?;
            if row.data.delta().is_none() || projected.is_complete() {
                return Ok((projected.encode(), None));
            }
        }
        return Ok((projected.encode(), Some(base)));
    }
    let delta = row.data.delta().ok_or(Error::InvalidBatch)?;
    let data = fold_delta(delta, older.map(|(row, version)| {
        base = DeltaBase::new(version, row.sequence);
        row
    }), |_| true)?;
    match data {
        RowData::Value(value) => Ok((value, None)),
        RowData::Delta(delta) => Ok((delta, Some(base))),
        RowData::Delete(_) => Err(Error::InvalidBatch),
    }
}

fn project_change<'a>(
    row: &'a Version,
    older: impl Iterator<Item = &'a Version>,
    version: VisibleVersion,
    view: ReadView,
    coverage: Option<crate::TabletPublication>,
    projection: &[u32],
    include_values: bool,
) -> Result<PointChange> {
    let (value, base) = if row.data.delta().is_some() {
        let (value, base) = visible_delta(row, version, older, view, coverage, projection)?;
        (Some(if include_values { value } else { Vec::new() }), base)
    } else if !include_values {
        (row.data.present().then(Vec::new), None)
    } else {
        let value = match row.data.flat_value() {
            Some(bytes) if !projection.is_empty() => Some(crate::project_column_row(bytes, projection)?),
            _ => row.data.copy_projected_value(projection),
        };
        (value, None)
    };
    Ok(PointChange {
        value,
        is_delta: base.is_some(),
        base_version: base.map_or(0, |base| base.version),
        base_sequence: base.map_or(0, |base| base.sequence),
        version,
    })
}

fn reserved_bytes(row: &Mutation<'_>) -> usize {
    size_of::<Version>() + match (row.dml(), row.data()) {
        // Shared allocations own their charges.
        (Some(Dml::Update { .. } | Dml::UpdateColumns { .. }), RowData::Value(_)) => 0,
        _ => row.data().payload().map_or(0, <[u8]>::len),
    }
}

fn committed_at(row: &Version) -> Option<u64> {
    match row.visibility.outcome() {
        Outcome::Committed { version } if !row.visibility.is_undone(row.sequence) => Some(version),
        _ => None,
    }
}

impl Rows {
    /// A command can reenter SQL while holding its own transaction's
    /// row lock. Check both live and frozen chains, including tombstones,
    /// but ignore versions undone by an inner subtransaction.
    pub(crate) fn changed_by_owner(
        &self, tablet: TabletId, key: &[u8], owner: TxId, after: u64, matches: impl Fn(bool) -> bool,
    ) -> bool {
        let Some(table) = self.tablets.get(&tablet) else { return false };
        let rows = table.read_key(key);
        for chain in rows.lookup(key) {
            if chain.lock().unwrap().iter().rev().any(|version| {
                version.sequence > after && version.visibility.id() == owner
                    && !version.visibility.is_undone(version.sequence) && matches(version.is_present())
            }) {
                return true;
            }
        }
        false
    }

    pub(crate) fn frozen_count(&self, tablet: TabletId) -> usize {
        self.tablets.get(&tablet).map_or(0, Tablet::frozen_count)
    }
}

#[derive(Default)]
pub(crate) struct Rows {
    // State serializes directory changes with WAL cuts and visibility.
    // Each generation still owns its index latch and in-flight write pins.
    tablets: BTreeMap<TabletId, Tablet<VersionChain>>,
    pub(crate) retained_bytes: Arc<AtomicUsize>,
    pub(crate) point_index_bytes: Arc<AtomicUsize>,
    reclaim_pass: Option<ReclaimPass>,
    committed_reclaim_remaining: BTreeMap<TabletId, ReclaimCursor>,
}

type RowKey = (TabletId, Arc<[u8]>);

/// Detached under State, accounted and destroyed after releasing all latches.
/// No version is unlinked individually on the normal committed flush path.
pub(crate) struct RetiredTables {
    tables: Vec<Arc<TabletIndex>>,
    bytes: Arc<AtomicUsize>,
}

impl RetiredTables {
    pub(crate) fn release(self) -> usize {
        let mut bytes = 0;
        let mut count = 0;
        for table in self.tables {
            for (key, chain) in table.read().unwrap().slots() {
                bytes += resident_key_bytes(key);
                for row in chain.lock().unwrap().iter() {
                    debug_assert_ne!(row.visibility.outcome(), Outcome::Active);
                    row.visibility.resident_rows.fetch_sub(1, Ordering::Relaxed);
                    bytes += version_bytes(&row.data);
                    count += 1;
                }
            }
        }
        self.bytes.fetch_sub(bytes, Ordering::Relaxed);
        count
    }
}

struct ReclaimCursor {
    root: crate::TabletPublication,
    sources: Vec<Arc<TabletIndex>>,
    end: Option<usize>,
}

struct ReclaimPass {
    after: RowKey,
    through: RowKey,
}

/// A tablet row with shared ownership of its immutable bytes.
#[derive(Debug, PartialEq, Eq)]
pub struct FrozenTabletRow {
    pub key: Arc<[u8]>,
    pub data: FrozenTabletData,
    /// Materialized image for the shadow row at the head of a sparse chain.
    pub shadow: Option<FrozenTabletData>,
    pub version: FrozenRowVersion,
    /// Exact previously published write from the same active transaction
    /// underneath an exported delta. Its identity is captured before undo
    /// ranges can change.
    pub physical_base: Option<(TxId, u64)>,
    /// Net change across this freeze interval, attached only to the newest version.
    pub logical_row_delta: Option<i8>,
}

pub(crate) type TabletIndex = memtable::MemTable<VersionChain>;
pub(crate) type TabletRows = memtable::Rows<VersionChain>;

/// A writer may commit, abort or roll back to a savepoint before any
/// page is consumed. Pin its durable sequence and undo ranges at rotation.
pub(crate) struct FrozenWriters {
    active: BTreeMap<TxId, (u64, BTreeMap<u64, u64>)>,
    // Commits visible at rotation whose decisions are beyond the applied
    // prefix. Their redo was checked separately for each tablet.
    late_commits: Option<std::ops::RangeInclusive<u64>>,
}

impl FrozenWriters {
    pub(crate) fn capture(
        transactions: &TransactionDirectory,
        applied: u64,
        latest_commit: u64,
    ) -> Self {
        let active = transactions.active_entries().filter_map(|(&id, entry)| {
            let last = entry.checkpoint_sequence();
            (last != 0).then(|| (id, (last, entry.visibility.with_undo_ranges(Clone::clone))))
        }).collect();
        Self {
            active,
            late_commits: (latest_commit > applied).then(|| applied + 1..=latest_commit),
        }
    }

    fn includes(&self, row: &Version) -> bool {
        if let Some((last, undo)) = self.active.get(&row.visibility.id()) {
            return row.sequence <= *last && !crate::txn::range_contains(undo, row.sequence);
        }
        // Published decisions and their undo ranges are immutable. The upper
        // bound excludes private buffered writes that commit during this scan.
        self.late_commits.as_ref().is_some_and(|range| {
            matches!(row.visibility.outcome(), Outcome::Committed { version } if range.contains(&version))
                && !row.visibility.is_undone(row.sequence)
        })
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.active.is_empty() && self.late_commits.is_none()
    }
}

pub(crate) type PublishedSequences = Arc<Mutex<BTreeMap<TxId, u64>>>;

struct PendingExport {
    writers: Arc<FrozenWriters>,
    installed: BTreeMap<TxId, u64>,
    exported: PublishedSequences,
}

pub(crate) struct TabletExport {
    cursor: memtable::Cursor<VersionChain>,
    pending: Option<Box<PendingExport>>,
}

impl TabletExport {
    pub(crate) fn has_pending(&self) -> bool { self.pending.is_some() }

    pub(crate) fn include_pending(
        &mut self, writers: Arc<FrozenWriters>, installed: Option<&BTreeMap<TxId, u64>>,
    ) -> PublishedSequences {
        let exported = PublishedSequences::default();
        self.pending = Some(Box::new(PendingExport {
            writers, installed: installed.cloned().unwrap_or_default(), exported: exported.clone(),
        }));
        exported
    }

    pub(crate) fn next_page(
        &mut self, lower: u64, through: u64, sparse: bool, max_keys: usize,
    ) -> Result<Option<TabletRowsExport>> {
        let Some(batch) = self.cursor.page(max_keys) else { return Ok(None) };
        let mut export = TabletRowsExport { rows: Vec::new(), logical_row_delta: Some(0) };
        Rows::freeze_row_chains(batch.iter().map(|(key, chains)| (key, chains.iter().collect())), lower, through,
            self.pending.as_ref().map(|p| p.writers.as_ref()),
            self.pending.as_ref().map(|p| &p.installed), sparse, true, &mut export)?;
        if let Some(pending) = &self.pending {
            export.record_pending(&mut pending.exported.lock().unwrap());
        }
        Ok(Some(export))
    }
}

impl TabletRowsExport {
    pub(crate) fn record_pending(&self, pending: &mut BTreeMap<TxId, u64>) {
        for row in &self.rows {
            if let FrozenRowVersion::Pending { transaction, sequence } = row.version {
                let last = pending.entry(transaction).or_default();
                *last = (*last).max(sequence);
            }
        }
    }
}

#[derive(Default)]
pub(crate) struct CommittedReclaim {
    pub(crate) empty_slots: Vec<usize>,
    pub images: Vec<ResidentImage>,
    pub(crate) detached_versions: usize,
    pub decisions: Vec<Box<crate::txn::TxEntry>>,
    pub empty_chains: Vec<(Arc<[u8]>, VersionChain)>,
    pub discarded_through: u64,
    pub protected_through: u64,
}

impl CommittedReclaim {
    pub(crate) fn removed_versions(&self) -> usize {
        self.images.len() + self.detached_versions
    }
}

pub(crate) struct TabletRowsExport {
    pub rows: Vec<FrozenTabletRow>,
    pub logical_row_delta: Option<i64>,
}

pub(crate) struct FrozenRow {
    pub tablet: TabletId,
    pub tx: TxId,
    pub sequence: u64,
    pub key: Arc<[u8]>,
    pub data: RowData<Arc<[u8]>>,
    pub was_present: Option<bool>,
}

type VersionChain = Arc<Mutex<Versions>>;

struct History<'a>(SmallVec<[MutexGuard<'a, Versions>; 1]>);

impl<'a> History<'a> {
    fn lock(chains: impl DoubleEndedIterator<Item = &'a VersionChain>) -> Self {
        // Writers already hold active latches when looking into older stores.
        let mut guards: SmallVec<[_; 1]> = chains.rev().map(|c| c.lock().unwrap()).collect();
        guards.reverse();
        Self(guards)
    }

    fn iter(&self) -> impl DoubleEndedIterator<Item = &Version> {
        self.0.iter().flat_map(|chain| chain.iter())
    }

    fn len(&self) -> usize { self.0.iter().map(|c| c.len()).sum() }

    fn needs_reclaim(&self, obsolete: impl Fn(&Version) -> bool) -> bool {
        self.0.iter().any(|chain| chain.is_empty() || chain.iter().any(&obsolete))
    }
}


pub(crate) struct Reservation<'a> {
    pub pin: WritePin<VersionChain>,
    pub active: BatchChains<'a>,
    pub frozen: Vec<Arc<TabletIndex>>,
}

pub(crate) enum BatchChains<'a> {
    One(VersionChain),
    Many(Vec<(&'a [u8], VersionChain)>),
}

pub(crate) enum LockedChains<'a> {
    One(MutexGuard<'a, Versions>),
    Many(Vec<(&'a [u8], MutexGuard<'a, Versions>)>),
}

// A retry keeps only information derived from the input and unused
// allocations. Chains from an index lookup belong to one admission attempt.
pub(crate) struct ReservationPlan<'a> {
    mutations: &'a [Mutation<'a>],
    batch: Option<BatchKeys<'a>>,
}

struct BatchKeys<'a> {
    keys: Vec<&'a [u8]>,
    prepared: Vec<(Arc<[u8]>, VersionChain)>,
}

impl<'a> ReservationPlan<'a> {
    pub(crate) fn new(mutations: &'a [Mutation<'a>]) -> Self {
        Self { mutations, batch: None }
    }

    fn reserve(
        &mut self, table: &Tablet<VersionChain>,
    ) -> memtable::Admission<VersionChain, (BatchChains<'a>, WritePin<VersionChain>, usize)> {
        if let [row] = self.mutations {
            let key = row.key();
            if !matches!(row.dml(), Some(Dml::Insert)) {
                if let Some((chain, pin)) = table.try_pin_existing(|get| get(key)) {
                    return Ok((BatchChains::One(chain), pin, 0));
                }
            }
            let (chain, inserted, pin) = table.try_reserve_one(key)?;
            return Ok((BatchChains::One(chain), pin, if inserted { resident_key_bytes(key) } else { 0 }));
        }

        // Latch distinct keys in order. Staging still follows input order.
        let BatchKeys { keys, prepared } = self.batch.get_or_insert_with(|| {
            let mut keys: Vec<_> = self.mutations.iter().map(|row| row.key()).collect();
            keys.sort_unstable();
            keys.dedup();
            BatchKeys { keys, prepared: Vec::new() }
        });
        let probe = !self.mutations.iter().any(|row| matches!(row.dml(), Some(Dml::Insert)));
        let mut slots = Vec::with_capacity(keys.len());
        if probe {
            let hit = table.try_pin_existing(|get| {
                for &key in keys.iter() {
                    slots.push((key, get(key)?));
                }
                Some(())
            });
            if let Some(((), pin)) = hit {
                return Ok((BatchChains::Many(slots), pin, 0));
            }
            slots.clear();
        }

        // Prepare storage before taking the exclusive index latch. A concurrent
        // writer may have installed any of these keys since the shared probe.
        if prepared.is_empty() {
            prepared.extend(keys.iter().map(|&key| (Arc::from(key), VersionChain::default())));
        }
        let mut key_bytes = 0;
        let (mut rows, pin) = table.try_begin_write()?;
        for (&key, (owned, candidate)) in keys.iter().zip(prepared.drain(..)) {
            let (chain, inserted) = rows.reserve_prepared(owned, candidate);
            if inserted {
                key_bytes += resident_key_bytes(key);
            }
            slots.push((key, chain));
        }
        Ok((BatchChains::Many(slots), pin, key_bytes))
    }
}

impl<'a> BatchChains<'a> {
    pub(crate) fn try_lock(&self) -> std::result::Result<LockedChains<'_>, VersionChain> {
        fn acquire(chain: &VersionChain) -> std::result::Result<MutexGuard<'_, Versions>, VersionChain> {
            match chain.try_lock() {
                Ok(guard) => Ok(guard),
                Err(TryLockError::WouldBlock) => Err(Arc::clone(chain)),
                Err(TryLockError::Poisoned(error)) => panic!("poisoned row version chain: {error}"),
            }
        }
        match self {
            Self::One(chain) => acquire(chain).map(LockedChains::One),
            Self::Many(chains) => chains.iter().map(|(key, chain)| {
                acquire(chain).map(|guard| (*key, guard))
            }).collect::<std::result::Result<_, _>>().map(LockedChains::Many),
        }
    }
}

impl LockedChains<'_> {
    pub(crate) fn stage(
        &mut self, frozen: &[Arc<TabletIndex>], first: u64, mutations: &[Mutation<'_>], view: ReadView,
        read_version: Option<u64>, base: Option<crate::InsertBase<'_>>, count_affected: bool,
        visibility: &Arc<TxVisibility>, retained: Option<&Arc<AtomicUsize>>,
    ) -> Result<usize> {
        let mut pending = BTreeMap::new();
        let mut affected = 0;
        // The active row latch serializes competitors. Frozen chains can only
        // lose history under the state latch, so pin their visibility here.
        let older: SmallVec<[_; 2]> = frozen.iter().map(|m| m.read().unwrap()).collect();
        let mut changes = SmallVec::<[_; 1]>::new();
        for row in mutations {
            let active = self.versions(row.key());
            let history = History::lock(older.iter().filter_map(|m| m.get(row.key())));
            let newest = || active.iter().rev().chain(history.iter().rev());
            if newest().find_map(writer_of).is_some_and(|(owner, outcome)| {
                owner != visibility.id() && !matches!(outcome, Outcome::Committed { version } if version <= view.version)
            }) {
                return Err(TxFailure::Conflict.into());
            }
            if let Some(read_version) = read_version.filter(|v| *v < view.version) {
                let committed = ReadView { version: view.version, transaction: None };
                if matches!(visible_row(newest(), committed),
                    Some((_, VisibleVersion::Committed { version })) if version > read_version) {
                    return Err(TxFailure::StaleWrite.into());
                }
            }
            if base.is_some() || count_affected {
                changes.push(visible_row(newest(), view).map(|(row,v)| (row.is_present(),v)));
            }
        }
        for (index, (row, change)) in mutations.iter().zip(changes).enumerate() {
            if let Some(base) = base {
                let covered = if let Some((_, VisibleVersion::Committed { version })) = change {
                    let covered = base.physical_after < version && version <= base.physical_through;
                    if !covered && version <= base.upper_version {
                        return Err(Error::PhysicalMergeRequired);
                    }
                    covered
                } else { false };
                let exists = match change {
                    Some((present, _)) if !covered => present,
                    _ => base.rows[index] == crate::BaseRow::Present,
                };
                if exists || (mutations.len() > 1 && pending.insert(row.key(), true).is_some()) {
                    return Err(TxFailure::DuplicateKey { row: index }.into());
                }
            } else if count_affected {
                let before = pending.insert(row.key(), row.data().is_present())
                    .unwrap_or(change.is_none_or(|(present, _)| present));
                affected += usize::from(before);
            }
        }
        for (index, row) in mutations.iter().enumerate() {
            let chain = self.versions(row.key());
            let version = Version::from_mutation(first + index as u64, row, Arc::clone(visibility),
                chain.last_mut(), retained);
            chain.push(version);
        }
        Ok(affected)
    }

    fn versions(&mut self, key: &[u8]) -> &mut Versions {
        match self {
            Self::One(chain) => chain,
            Self::Many(chains) => {
                let index = chains.binary_search_by_key(&key, |&(key, _)| key).unwrap();
                &mut chains[index].1
            }
        }
    }
}

impl Rows {
    pub(crate) fn drain_writers(&self, inputs: &[(TabletId, u64)]) -> Vec<memtable::Drain<VersionChain>> {
        inputs.iter().filter_map(|(id, _)| self.tablets.get(id)?.drain()).collect()
    }

    pub(crate) fn freeze(&mut self, tablet: TabletId, decided: Option<u64>) -> Result<Option<TabletExport>> {
        let Some(table) = self.tablets.get_mut(&tablet) else { return Ok(None) };
        let cursor = table.freeze(decided).map_err(|_| Error::Wal(wal::Error::ApplyPending))?;
        Ok(cursor.map(|cursor| TabletExport { cursor, pending: None }))
    }

    pub(crate) fn tablets(&self) -> impl Iterator<Item = TabletId> + '_ {
        self.tablets.keys().copied()
    }

    pub(crate) fn contains_tablet(&self, tablet: TabletId) -> bool {
        self.tablets.contains_key(&tablet)
    }

    pub(crate) fn latest_writer(
        &self,
        tablet: TabletId,
        key: &[u8],
    ) -> Option<(TxId, Outcome)> {
        let rows = self.tablets.get(&tablet)?.read_key(key);
        for chain in rows.lookup(key) {
            if let Some(writer) = latest_writer(&chain.lock().unwrap()) { return Some(writer); }
        }
        None
    }

    pub(crate) fn range_write_blocker(
        &self, tablet: TabletId, range: &ScanRange<'_>, tx: TxId, snapshot: u64,
    ) -> Result<Option<TxId>> {
        if let Some(rows) = self.tablets.get(&tablet) {
            for (_, versions) in rows.read().range((range.lower, range.upper), false) {
                for versions in versions.into_iter().rev() {
                    match latest_writer(&versions.lock().unwrap()) {
                        Some((other, Outcome::Active)) if other != tx => return Ok(Some(other)),
                        Some((other, Outcome::Committed { version })) if other != tx && version > snapshot => {
                            return Err(TxFailure::StaleWrite.into());
                        }
                        Some(_) => break,
                        None => {}
                    }
                }
            }
        }
        Ok(None)
    }

    // A suspended reclaim pass resumes by physical slot number. Check before
    // queuing for exclusive state and again after acquiring it.
    pub(crate) fn can_split(&self, tablet: TabletId) -> bool {
        !self.committed_reclaim_remaining.contains_key(&tablet)
    }

    pub(crate) fn split_active(&mut self, tablet: TabletId, request: memtable::SplitRequest<'_, VersionChain>) {
        if self.can_split(tablet) {
            if let Some(table) = self.tablets.get_mut(&tablet) {
                table.split_active(request);
            }
        }
    }

    pub(crate) fn ensure_tablet(&mut self, tablet: TabletId) {
        self.tablets.entry(tablet).or_default();
    }

    pub(crate) fn install(
        &mut self,
        tablet: TabletId,
        sequence: u64,
        mutations: &[Mutation<'_>],
        visibility: &Arc<TxVisibility>,
    ) {
        for (index, mutation) in mutations.iter().enumerate() {
            self.ensure_tablet(tablet);
            let chain = self.reserve_version(tablet, mutation.key(), reserved_bytes(mutation), false);
            let mut versions = chain.lock().unwrap();
            let version = Version::from_mutation(sequence + index as u64, mutation, Arc::clone(visibility),
                versions.last_mut(), Some(&self.retained_bytes));
            versions.push(version);
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn install_version(
        &mut self,
        tablet: TabletId,
        sequence: u64,
        key: &[u8],
        data: RowData<&[u8]>,
        was_present: Option<bool>,
        visibility: &Arc<TxVisibility>,
    ) {
        self.ensure_tablet(tablet);
        let chain = self.reserve_version(tablet, key, size_of::<Version>(), false);
        let mut versions = chain.lock().unwrap();
        let previous = versions.last_mut().filter(|_| was_present == Some(true));
        let image = ResidentImage::replacement(data, previous.map(|row| &mut row.data), &self.retained_bytes);
        versions.push(Version {
            sequence, visibility: Arc::clone(visibility), was_present, data: image,
            published_presence: None,
        });
    }

    pub(crate) fn try_reserve_batch<'a>(
        &self, tablet: TabletId, plan: &mut ReservationPlan<'a>,
    ) -> std::result::Result<Reservation<'a>, Arc<TabletIndex>> {
        let table = &self.tablets[&tablet];
        let (active, pin, key_bytes) = plan.reserve(table)?;
        let mutations = plan.mutations;
        // Deduplication applies only to slots. Every mutation adds a version.
        let bytes = key_bytes + mutations.iter().map(reserved_bytes).sum::<usize>();
        self.retained_bytes.fetch_add(bytes, Ordering::Relaxed);
        let frozen = match mutations {
            [row] => table.older_for(row.key()).cloned().collect(),
            _ => table.older().cloned().collect(),
        };
        Ok(Reservation { pin, active, frozen })
    }

    fn reserve_version(&self, tablet: TabletId, key: &[u8], bytes: usize, likely_new: bool) -> VersionChain {
        let (chain, inserted) = self.tablets[&tablet].write_active().reserve(key, likely_new);
        let charge = if inserted { bytes + resident_key_bytes(key) } else { bytes };
        self.retained_bytes.fetch_add(charge, Ordering::Relaxed);
        chain
    }

    pub(crate) fn cancel_reservation(&mut self, tablet: TabletId, row: &Mutation<'_>) {
        self.retained_bytes.fetch_sub(reserved_bytes(row), Ordering::Relaxed);
        let Some(mut rows) = self.tablets.get(&tablet).map(|r| r.write_active()) else { return };
        if rows.get(row.key()).is_some_and(|chain| chain.lock().unwrap().is_empty()) {
            rows.remove(row.key());
            self.retained_bytes.fetch_sub(resident_key_bytes(row.key()), Ordering::Relaxed);
        }
    }

    pub(crate) fn retained_bytes(&self) -> usize {
        self.retained_bytes.load(Ordering::Relaxed)
            .saturating_add(self.point_index_bytes.load(Ordering::Relaxed))
    }

    pub(crate) fn remove_staged(
        &mut self,
        tablet: TabletId,
        tx: TxId,
        first: u64,
        mutations: &[Mutation<'_>],
    ) {
        let mut rows = self.tablets[&tablet].write_active();
        for mutation in mutations {
            if let Some(chain) = rows.get(mutation.key()) {
                let mut versions = chain.lock().unwrap();
                while versions
                    .last()
                    .is_some_and(|row| row.visibility.id() == tx && row.sequence >= first)
                {
                    let version = versions.pop().unwrap();
                    self.retained_bytes.fetch_sub(version_bytes(&version.data), Ordering::Relaxed);
                }
                if versions.is_empty() {
                    drop(versions);
                    self.retained_bytes.fetch_sub(resident_key_bytes(mutation.key()), Ordering::Relaxed);
                    rows.remove(mutation.key());
                }
            }
        }
    }

    /// Retired tablets respect durable history. For an identity backed by a
    /// published image only live writers need the in-memory conflict check.
    /// Stop at a key boundary so all its chains are compacted in one turn.
    pub(crate) fn reclaim_obsolete(
        &mut self,
        retired: &BTreeMap<TabletId, u64>,
        retired_floor: u64,
        live_floor: u64,
        whole_tablet_gc: bool,
        version_budget: usize,
    ) -> Vec<ResidentImage> {
        let tablets = &mut self.tablets;
        let (after, through) = match self.reclaim_pass.take() {
            Some(pass) => (Some(pass.after), pass.through),
            None => {
                let Some((tablet, key)) = tablets.iter().rev().find_map(|(&tablet, rows)| {
                    rows.sources().filter_map(|m| m.read().unwrap().last_key().cloned()).max().map(|key| (tablet, key))
                }) else {
                    return Vec::new();
                };
                (None, (tablet, key))
            }
        };
        let tablet_start = after
            .as_ref()
            .map_or(Unbounded, |(tablet, _)| Included(*tablet));
        let obsolete = |row: &Version| {
            row.visibility.rolled_back(row.sequence)
                || (row.published_presence.is_some() && committed_at(row).is_some_and(|v| v <= live_floor))
        };
        let mut candidates = Vec::new();
        let mut examined = 0;
        'tablets: for (&tablet, rows) in tablets.range((tablet_start, Included(through.0))) {
            // Native retirement detaches all generations after checkpoint selection.
            if rows.writing() || rows.pinned()
                || (whole_tablet_gc && retired.get(&tablet).is_some_and(|&v| v <= retired_floor))
            {
                continue;
            }
            let key_start = match &after {
                Some((last_tablet, last_key)) if *last_tablet == tablet => {
                    Excluded(last_key.as_ref())
                }
                _ => Unbounded,
            };
            let key_end = if tablet == through.0 {
                Included(through.1.as_ref())
            } else {
                Unbounded
            };
            let is_retired = retired.get(&tablet).is_some_and(|&v| v <= retired_floor);
            for (key, chains) in rows.read().range((key_start, key_end), false) {
                let history = History::lock(chains.into_iter());
                examined += history.len();
                // The budget counts every version. Only keys with work to do
                // need another tree lookup and exclusive generation latches.
                if is_retired || history.needs_reclaim(obsolete) {
                    candidates.push((tablet, Arc::clone(key)));
                }
                if examined >= version_budget {
                    if tablet != through.0 || key != &through.1 {
                        self.reclaim_pass = Some(ReclaimPass {
                            after: (tablet, Arc::clone(key)),
                            through: through.clone(),
                        });
                    }
                    break 'tablets;
                }
            }
        }

        let mut reclaimed = Vec::new();
        for (tablet, key) in candidates {
            let table = tablets.get_mut(&tablet).unwrap();
            let retired = retired.get(&tablet).is_some_and(|&version| version <= retired_floor);
            for source in table.sources_for(&key) {
                let mut rows = source.reclaim();
                let Some(chain) = rows.get(&key) else { continue };
                let mut chain = chain.lock().unwrap();
                chain.reclaim(&mut reclaimed, |row| {
                    let remove = retired || obsolete(row);
                    if remove {
                        row.visibility.resident_rows.fetch_sub(1, Ordering::Relaxed);
                    }
                    remove
                });
                if chain.is_empty() {
                    drop(chain);
                    self.retained_bytes.fetch_sub(resident_key_bytes(&key), Ordering::Relaxed);
                    rows.remove(&key);
                }
            }
            if table.prune() { tablets.remove(&tablet); }
        }
        self.retained_bytes.fetch_sub(reclaimed.iter().map(version_bytes).sum::<usize>(), Ordering::Relaxed);
        reclaimed
    }

    /// Detach all generations under State. Release their versions outside the lock.
    pub(crate) fn detach_retired(&mut self, tablet: TabletId) -> Option<RetiredTables> {
        let tablets = &mut self.tablets;
        if tablets.get(&tablet).is_some_and(|table| table.pinned() || table.writing()) {
            return None;
        }
        self.committed_reclaim_remaining.remove(&tablet);
        let detached = tablets.remove(&tablet)
            .map(|table| table.sources().cloned().collect())
            .unwrap_or_default();
        Some(RetiredTables { tables: detached, bytes: self.retained_bytes.clone() })
    }

    pub(crate) fn has_pending_committed_reclaim(&self, root: crate::TabletPublication) -> bool {
        self.committed_reclaim_remaining.get(&root.tablet).is_some_and(|pass| pass.root == root)
    }

    pub(crate) fn tablet_images_are_borrowed(&self, tablet: TabletId) -> bool {
        self.tablets.get(&tablet).is_some_and(|t| t.pinned() || t.writing())
    }

    pub(crate) fn release_published_images(
        &mut self,
        tablet: TabletId,
        pending: &BTreeMap<TxId, u64>,
        resume_after: &mut Option<Arc<[u8]>>,
        budget: NonZeroUsize,
    ) -> Vec<ResidentImage> {
        let after = resume_after.take();
        let Some(table) = self.tablets.get_mut(&tablet) else { return Vec::new() };
        let mut images = Vec::new();
        let mut prefixes = Vec::new();
        {
            let rows = table.unpublished();
            let start = after.as_deref().map_or(Unbounded, Excluded);
            let mut keys = rows.range((start, Unbounded), false).peekable();
            let mut remaining = budget.get();
            while let Some((key, chains)) = keys.next() {
                let mut prefix = 0;
                for (index, chain) in chains.into_iter().enumerate() {
                    let mut chain = chain.lock().unwrap();
                    remaining = remaining.saturating_sub(chain.len());
                    for row in chain.iter_mut() {
                        if row.published_presence.is_none() && !row.visibility.rolled_back(row.sequence)
                            && pending.get(&row.visibility.id()).is_some_and(|&last| row.sequence <= last)
                        {
                            row.published_presence = Some(row.is_present());
                            let image = std::mem::replace(&mut row.data, ResidentImage::Flat(RowData::Delete(None)));
                            images.push(image);
                        }
                    }
                    if prefix == index && chain.iter().all(|row| row.published_presence.is_some()) {
                        prefix += 1;
                    }
                }
                if prefix != 0 { prefixes.push((key.clone(), prefix)); }
                if remaining == 0 {
                    if keys.peek().is_some() { *resume_after = Some(Arc::clone(key)); }
                    break;
                }
            }
        }
        // Preserve exact sequence numbers, including older writes that may
        // become visible again after a rollback to savepoint.
        for (key, count) in prefixes {
            let redundant = table.publish_prefix(&key, count, |target, source| {
                let mut target = target.lock().unwrap();
                match std::mem::take(&mut *source.lock().unwrap()) {
                    Versions::Inline(row) => { if let Some(row) = row { target.push(row); } }
                    Versions::Heap(rows) => { for row in rows { target.push(row); } }
                }
            });
            self.retained_bytes.fetch_sub(redundant * resident_key_bytes(&key), Ordering::Relaxed);
        }
        table.prune();
        self.retained_bytes.fetch_sub(
            images.iter().map(ResidentImage::flat_bytes).sum(),
            Ordering::Relaxed,
        );
        images
    }

    pub(crate) fn detach_decided(
        &mut self, root: crate::TabletPublication, through: u64,
    ) -> Option<RetiredTables> {
        if root.from_exclusive != 0 || through == 0 || self.has_pending_committed_reclaim(root) {
            return None;
        }
        let tablets = &mut self.tablets;
        let table = tablets.get_mut(&root.tablet)?;
        self.committed_reclaim_remaining.remove(&root.tablet);
        let detached = table.detach_decided(through);
        if detached.is_empty() { return None; }
        if table.prune() { tablets.remove(&root.tablet); }
        Some(RetiredTables { tables: detached, bytes: self.retained_bytes.clone() })
    }

    pub(crate) fn reclaim_index(&mut self, root: crate::TabletPublication) -> Option<Arc<TabletIndex>> {
        let tablet = root.tablet;
        if !self.has_pending_committed_reclaim(root) {
            self.committed_reclaim_remaining.remove(&tablet);
            let sources = self.tablets.get(&tablet)?.sources().rev()
                .filter(|m| !m.read().unwrap().slots().is_empty()).cloned().collect::<Vec<_>>();
            if sources.is_empty() { return None; }
            self.committed_reclaim_remaining.insert(tablet, ReclaimCursor { root, sources, end: None });
        }
        self.committed_reclaim_remaining[&tablet].sources.last().cloned()
    }

    pub(crate) fn forget_empty_tablet(&mut self, tablet: TabletId) {
        let tablets = &mut self.tablets;
        if tablets.get_mut(&tablet).is_some_and(Tablet::prune) { tablets.remove(&tablet); }
    }

    pub(crate) fn reclaim_versions(
        &mut self, rows: &mut TabletRows, installed: crate::TabletPublication, through: u64,
        version_budget: NonZeroUsize, transactions: &mut TransactionDirectory, no_pending_sstables: bool,
    ) -> CommittedReclaim {
        let tablet = installed.tablet;
        let mut result = CommittedReclaim::default();
        let pass = self.committed_reclaim_remaining.get_mut(&tablet).unwrap();
        let remaining_slots = pass.end.take();
        // Descending slots bound this pass to the keys present at its start.
        // swap_remove fills a hole from the already visited suffix. Appended
        // versions cannot belong to the installed interval.
        let mut end = remaining_slots.unwrap_or(rows.slots().len()).min(rows.slots().len());
        let mut remaining = version_budget.get();
        let mut released_bytes = 0;
        while end > 0 && remaining > 0 {
            end -= 1;
            let (key, chain) = rows.slot_mut(end);
            let CommittedReclaim { protected_through, discarded_through, decisions, images, .. } = &mut result;
            let mut remove = |row: &Version| {
                if let Some(version) =
                    committed_at(row).filter(|&version| installed.from_exclusive < version && version <= installed.through)
                {
                    if version > through {
                        *protected_through = (*protected_through).max(version);
                        return false;
                    }
                    *discarded_through = (*discarded_through).max(version);
                    let last = row.visibility.resident_rows.fetch_sub(1, Ordering::Relaxed) == 1;
                    if last && no_pending_sstables {
                        decisions.extend(transactions.take_unreferenced_decision(row.visibility.id()));
                    }
                    true
                } else {
                    false
                }
            };
            // A sole index owner excludes writers that already reserved this chain.
            // Keep a single retired version in place and destroy it with the slot
            // after releasing the tablet latch.
            if let Some(versions) = Arc::get_mut(chain) {
                if let Versions::Inline(Some(row)) = versions.get_mut().unwrap() {
                    remaining -= 1;
                    if remove(row) {
                        released_bytes += resident_key_bytes(key) + version_bytes(&row.data);
                        result.empty_slots.push(end);
                        result.detached_versions += 1;
                    }
                    continue;
                }
            }
            let mut chain = chain.lock().unwrap();
            remaining = remaining.saturating_sub(chain.len().max(1));
            chain.reclaim(images, remove);
            if chain.is_empty() {
                released_bytes += resident_key_bytes(key);
                result.empty_slots.push(end);
            }
        }
        if end > 0 {
            pass.end = Some(end);
        } else {
            pass.sources.pop();
            if pass.sources.is_empty() { self.committed_reclaim_remaining.remove(&tablet); }
        }
        released_bytes += result.images.iter().map(version_bytes).sum::<usize>();
        self.retained_bytes.fetch_sub(released_bytes, Ordering::Relaxed);
        result
    }

    pub(crate) fn unpublished_tablet_bytes(
        &self,
        tablet: TabletId,
        published_through: u64,
        limit: usize,
        sample: bool,
        transactions: &TransactionDirectory,
    ) -> (usize, bool) {
        let mut bytes = 0usize;
        let mut idle = false;
        if let Some(table) = self.tablets.get(&tablet) {
            idle = sample;
            for rows in table.sources() {
                let rows = rows.read().unwrap();
                idle &= !sample || !rows.take_activity();
                // Soft writeback only needs a nomination. Hard pressure accounts for every key.
                let stride = if sample { rows.slots().len().div_ceil(256).max(1) } else { 1 };
                for chunk in rows.slots().chunks(stride) {
                    let (key, chain) = &chunk[chunk.len() / 2];
                    let mut key_bytes = resident_key_bytes(key);
                    for row in chain.lock().unwrap().iter() {
                        if row.published_presence.is_none()
                            && (committed_at(row).is_some_and(|version| version > published_through)
                                || (row.visibility.outcome() == Outcome::Active
                                    && row.sequence <= transactions[&row.visibility.id()].checkpoint_sequence()
                                    && !row.visibility.is_undone(row.sequence)))
                        {
                            let charge = key_bytes + size_of::<Version>() + row.data.materialized_bytes();
                            bytes = bytes.saturating_add(charge.saturating_mul(chunk.len()));
                            if bytes >= limit {
                                return (limit, idle);
                            }
                            key_bytes = 0;
                        }
                    }
                }
            }
        }
        (bytes, idle)
    }

    pub(crate) fn committed_export(&self, tablet: TabletId) -> Option<TabletExport> {
        self.tablets.get(&tablet)?.pin().map(|cursor| TabletExport { cursor, pending: None })
    }

    pub(crate) fn freeze_tablet_rows(
        &self,
        tablet: TabletId,
        lower_exclusive: u64,
        through: u64,
        pending: Option<&FrozenWriters>,
        installing: Option<&BTreeMap<TxId, u64>>,
        sparse_history: bool,
        export_pending_deltas: bool,
    ) -> Result<TabletRowsExport> {
        let Some(rows) = self.tablets.get(&tablet).map(Tablet::read) else {
            return Ok(TabletRowsExport { rows: Vec::new(), logical_row_delta: Some(0) });
        };
        let mut export = TabletRowsExport { rows: Vec::new(), logical_row_delta: Some(0) };
        Self::freeze_row_chains(rows.range((Unbounded, Unbounded), false), lower_exclusive, through, pending, installing, sparse_history, export_pending_deltas, &mut export)?;
        Ok(export)
    }

    fn freeze_row_chains<'a>(
        chains: impl Iterator<Item = (&'a Arc<[u8]>, memtable::Chains<'a, VersionChain>)>,
        lower_exclusive: u64,
        through: u64,
        pending: Option<&FrozenWriters>,
        installing: Option<&BTreeMap<TxId, u64>>,
        sparse_history: bool,
        export_pending_deltas: bool,
        export: &mut TabletRowsExport,
    ) -> Result<()> {
        let mut incomplete_transactions = BTreeSet::new();
        let mut versions = Vec::new();
        for (key, chain) in chains {
            let history = History::lock(chain.into_iter());
            let chain: SmallVec<[&Version; 4]> = history.iter().collect();
            let frozen_data = |index: usize, version: Option<u64>, sparse: bool| match chain[index].data.export() {
                RowData::Value(value) => Ok(FrozenTabletData::Value(value)),
                RowData::Delete(Some(key)) => Ok(FrozenTabletData::Delete(key)),
                RowData::Delta(delta) => {
                    let row = &chain[index];
                    let completed = fold_delta(&delta, chain[..index].iter().copied().rev(), |older| {
                        if version.is_none() && older.visibility.id() == row.visibility.id() {
                            return pending.is_some_and(|cut| cut.includes(older));
                        }
                        if older.visibility.is_undone(older.sequence) {
                            return false;
                        }
                        match older.visibility.outcome() {
                            Outcome::Committed { version: old } if sparse => version == Some(old),
                            Outcome::Committed { version: old } => {
                                lower_exclusive < old && old <= version.unwrap_or(through)
                            }
                            _ => false,
                        }
                    })?;
                    match completed {
                        RowData::Value(value) => Ok(FrozenTabletData::Value(Arc::from(value))),
                        RowData::Delta(delta) if sparse => Ok(FrozenTabletData::Sparse(Arc::from(delta))),
                        RowData::Delta(delta) => Ok(FrozenTabletData::Delta(Arc::from(delta))),
                        RowData::Delete(_) => Err(Error::PhysicalMergeRequired),
                    }
                }
                RowData::Delete(None) => Err(Error::PhysicalMergeRequired),
            };
            let before_pending = export.rows.len();
            if let Some(writers) = pending {
                for (index, row) in chain.iter().enumerate().rev().filter(|(_, row)| {
                    row.published_presence.is_none() && writers.includes(row)
                        && !installing.is_some_and(|batch| batch.get(&row.visibility.id()).is_some_and(|&last| row.sequence <= last))
                }) {
                    let data = frozen_data(index, None, false)?;
                    let physical_base = if matches!(data, FrozenTabletData::Delta(_)) {
                        if !export_pending_deltas {
                            incomplete_transactions.insert(row.visibility.id());
                            continue;
                        }
                        chain[..index].iter().rev().find(|older| {
                            older.published_presence.is_some() && older.visibility.id() == row.visibility.id()
                                && writers.includes(older)
                        }).map(|base| (base.visibility.id(), base.sequence))
                    } else { None };
                    export.rows.push(FrozenTabletRow {
                        key: Arc::clone(key),
                        data,
                        shadow: None,
                        physical_base,
                        version: FrozenRowVersion::Pending {
                            transaction: row.visibility.id(),
                            sequence: row.sequence,
                        },
                        logical_row_delta: None,
                    });
                }
            }
            versions.extend(chain.iter().enumerate().filter_map(|(index, row)| {
                let Outcome::Committed { version } = row.visibility.outcome() else {
                    return None;
                };
                (row.published_presence.is_none() && version > lower_exclusive
                    && version <= through
                    && !row.visibility.is_undone(row.sequence))
                .then_some((version, index))
            }));
            let was_present = versions.iter().min_by_key(|(version, index)| (*version, chain[*index].sequence))
                .and_then(|(_, index)| chain[*index].was_present);
            // Keep the final mutation for each commit. Export newest versions first.
            versions.sort_unstable_by_key(|(version, index)| (*version, Reverse(chain[*index].sequence)));
            versions.dedup_by_key(|(version, _)| *version);
            let mut delta = versions.last().and_then(|(_, index)| {
                was_present.map(|before| i8::from(chain[*index].data.present()) - i8::from(before))
            });
            if !versions.is_empty() {
                export.logical_row_delta = export.logical_row_delta.zip(delta)
                    .map(|(sum, delta)| sum + i64::from(delta));
            }
            let committed_count = versions.len();
            let sparse_history = sparse_history && export.rows.len() == before_pending;
            for (position, (version, index)) in versions.drain(..).rev().enumerate() {
                let sparse = sparse_history && position + 1 < committed_count;
                let data = frozen_data(index, Some(version), sparse)?;
                let shadow = (position == 0 && matches!(data, FrozenTabletData::Sparse(_)))
                    .then(|| frozen_data(index, Some(version), false)).transpose()?;
                export.rows.push(FrozenTabletRow {
                    key: Arc::clone(key),
                    data,
                    shadow,
                    version: FrozenRowVersion::Committed { version },
                    physical_base: None,
                    logical_row_delta: delta.take(),
                });
            }
        }
        if !incomplete_transactions.is_empty() {
            // Reclamation records the highest published sequence per transaction.
            // Keep that transaction's unpublished writes together until commit.
            export.rows.retain(|row| !matches!(row.version,
                FrozenRowVersion::Pending { transaction, .. } if incomplete_transactions.contains(&transaction)));
        }
        Ok(())
    }

    pub(crate) fn checkpoint_rows<'a>(
        &'a self,
        transactions: &'a TransactionDirectory,
        retired: &'a BTreeMap<TabletId, u64>,
        held_floor: u64,
        include_rows: bool,
        mut covered: impl FnMut(TabletId, &TxVisibility, u64) -> bool,
    ) -> Result<Vec<FrozenRow>> {
        let mut frozen = Vec::new();
        for (&tablet, rows) in self.tablets.iter() {
            if retired.get(&tablet).is_some_and(|&version| held_floor >= version) { continue; }
            for (key, versions) in rows.read().range((Unbounded, Unbounded), false) {
                for row in History::lock(versions.into_iter()).iter() {
                    if row.published_presence.is_none() && row.sequence <= transactions[&row.visibility.id()].checkpoint_sequence()
                        && !row.visibility.rolled_back(row.sequence)
                    {
                        if !include_rows {
                            if covered(tablet, &row.visibility, row.sequence) { continue; }
                            return Err(Error::CheckpointRowsPending);
                        }
                        frozen.push(FrozenRow { tablet, tx: row.visibility.id(), sequence: row.sequence,
                            key: Arc::clone(key), data: row.data.export(), was_present: row.was_present });
                    }
                }
            }
        }
        Ok(frozen)
    }

    /// Point lookups and scans both visit the newest chain first. A complete
    /// visible image ends the search. Only deltas can need older generations.
    fn project_history<'c, T>(
        mut chains: impl Iterator<Item = &'c VersionChain>,
        view: ReadView,
        coverage: Option<crate::TabletPublication>,
        project: impl for<'a> FnOnce(&'a Version, &mut dyn Iterator<Item=&'a Version>, VisibleVersion) -> Result<Option<T>>,
    ) -> Result<Option<T>> {
        while let Some(chain) = chains.next() {
            let guard = chain.lock().unwrap();
            let mut earlier = guard.iter().rev();
            let Some((row, version)) = visible_row(&mut earlier, view) else { continue };
            if row.published_presence.is_some() || coverage.is_some_and(|proof| proof.covers_version(version)) {
                return Ok(None);
            }
            if row.data.delta().is_none() {
                return project(row, &mut earlier, version);
            }
            let older: SmallVec<[_; 2]> = chains.map(|c| c.lock().unwrap()).collect();
            let mut history = earlier.chain(older.iter().flat_map(|c| c.iter().rev()));
            return project(row, &mut history, version);
        }
        Ok(None)
    }

    fn point_batch<T>(
        &self, tablet: TabletId, view: ReadView, keys: &[&[u8]], coverage: Option<crate::TabletPublication>,
        project: impl for<'a> Fn(&'a Version, &mut dyn Iterator<Item=&'a Version>, VisibleVersion) -> Result<Option<T>>,
    ) -> Result<Vec<Option<T>>> {
        let empty = || std::iter::repeat_with(|| None).take(keys.len()).collect();
        if keys.is_empty() || view.covered_by(coverage) {
            return Ok(empty());
        }
        let Some(table) = self.tablets.get(&tablet) else {
            return Ok(empty());
        };
        if let [key] = keys {
            let rows = table.read_key(key);
            let result = Self::project_history(rows.lookup(key), view, coverage, &project)?;
            return Ok(vec![result]);
        }
        let mut results = Vec::with_capacity(keys.len());
        let mut remaining = keys;
        while let Some((rows, count)) = table.read_key_prefix(remaining) {
            let (run, rest) = remaining.split_at(count);
            if run.len() >= 8 && run.is_sorted() {
                let mut indexes = rows.ordered_lookups(run[0]);
                for key in run {
                    let chains = indexes.iter_mut().filter_map(|index| index.probe(key));
                    results.push(Self::project_history(chains, view, coverage, &project)?);
                }
            } else {
                for key in run {
                    results.push(Self::project_history(rows.lookup(key), view, coverage, &project)?);
                }
            }
            remaining = rest;
        }
        Ok(results)
    }

    pub(crate) fn get_many(
        &self, tablet: TabletId, view: ReadView, keys: &[&[u8]],
    ) -> Result<Vec<Option<Vec<u8>>>> {
        self.point_batch(tablet, view, keys, None, |row, older, _| {
            if let Some(delta) = row.data.delta() {
                return materialize_visible_delta(delta, older, view).map(Some);
            }
            Ok(row.data.copy_value())
        })
    }

    pub(crate) fn with_visible<T>(
        &self, tablet: TabletId, view: ReadView, key: &[u8],
        project: impl FnOnce(Option<&ResidentImage>, VisibleVersion, Option<bool>) -> T,
    ) -> Option<T> {
        let rows = self.tablets.get(&tablet)?.read_key(key);
        for chain in rows.lookup(key) {
            let chain = chain.lock().unwrap();
            if let Some((row, version)) = visible_row(chain.iter().rev(), view) {
                return row.published_presence.is_none()
                    .then(|| project(row.data.present().then_some(&row.data), version, row.was_present));
            }
        }
        None
    }

    pub(crate) fn point_changes(
        &self,
        tablet: TabletId,
        view: ReadView,
        keys: &[&[u8]],
        coverage: Option<crate::TabletPublication>,
        projection: &[u32],
    ) -> Result<Vec<Option<PointChange>>> {
        self.point_batch(tablet, view, keys, coverage, |row, older, version| {
            project_change(row, older, version, view, coverage, projection, true).map(Some)
        })
    }

    pub(crate) fn count_visible_rows(
        &self,
        tablet: TabletId,
        view: ReadView,
        range: ScanRange<'_>,
        mut version_budget: usize,
        include: impl Fn(VisibleVersion) -> bool,
    ) -> (usize, bool) {
        let Some(rows) = self.tablets.get(&tablet).map(Tablet::read) else {
            return (0, true);
        };
        let mut count = 0;
        let complete = rows.range((range.lower, range.upper), false).all(|(_, chains)| {
            let versions = History::lock(chains.into_iter());
            let Some(remaining) = version_budget.checked_sub(versions.len()) else { return false };
            version_budget = remaining;
            count += usize::from(visible(versions.iter().rev(), view)
                .is_some_and(|(value, version)| value.is_some() && include(version)));
            true
        });
        (count, complete)
    }

    pub(crate) fn estimate_live_rows(
        &self,
        tablet: TabletId,
        view: ReadView,
        version_budget: usize,
        include: impl Fn(VisibleVersion) -> bool,
    ) -> Option<usize> {
        let Some(table) = self.tablets.get(&tablet) else { return Some(0) };
        if table.older().next().is_some() {
            // A key may have several slots. Never sample it with higher weight.
            let rows = table.read();
            let mut remaining = version_budget;
            let mut live = 0;
            for (_, chains) in rows.range((Unbounded, Unbounded), false) {
                let history = History::lock(chains.into_iter());
                remaining = remaining.checked_sub(history.len())?;
                live += usize::from(visible(history.iter().rev(), view)
                    .is_some_and(|(value, version)| value.is_some() && include(version)));
            }
            return Some(live);
        }
        let rows = table.read_active();
        let total = rows.slot_count();
        if total <= version_budget && rows.slots()
            .try_fold(version_budget, |left, (_, chain)| left.checked_sub(chain.lock().unwrap().len())).is_some()
        {
            return Some(rows.slots().filter(|(_, chain)| {
                visible(chain.lock().unwrap().iter().rev(), view)
                    .is_some_and(|(value, version)| value.is_some() && include(version))
            }).count());
        }
        if version_budget < 2 {
            return None;
        }
        // Draw slots without replacement. A sparse Fisher-Yates shuffle takes
        // space proportional to the sample, even for a very large tablet.
        let hasher = BuildHasherDefault::<DefaultHasher>::default();
        let mut swaps = HashMap::new();
        let mut remaining = version_budget;
        let mut sampled = 0;
        let mut live = 0usize;
        while sampled < total && remaining > 0 {
            let available = total - sampled;
            let bits = hasher.hash_one((tablet.0, sampled));
            let pick = ((u128::from(bits) * available as u128) >> 64) as usize;
            let last = swaps.remove(&(available - 1)).unwrap_or(available - 1);
            let slot = if pick == available - 1 {
                last
            } else {
                swaps.insert(pick, last).unwrap_or(pick)
            };
            let chain = rows.slot(slot).1.lock().unwrap();
            let limit = remaining;
            let candidates = chain.iter().rev().take(limit).inspect(|_| remaining -= 1);
            let found = visible(candidates, view);
            if found.is_none() && chain.len() > limit {
                // The snapshot might see an older version beyond the budget.
                break;
            }
            live += usize::from(found.is_some_and(|(value, version)| value.is_some() && include(version)));
            sampled += 1;
        }
        (sampled > 0).then(|| ((live as u128 * total as u128) / sampled as u128) as usize)
    }

    pub(crate) fn count_uncovered_row_delta(
        &self,
        tablet: TabletId,
        view: ReadView,
        coverage: crate::TabletPublication,
        mut version_budget: usize,
    ) -> Result<i64> {
        let Some(table) = self.tablets.get(&tablet) else { return Ok(0) };
        let mut delta = 0;
        for (_, chains) in table.read().range((Unbounded, Unbounded), false) {
            let chain = History::lock(chains.into_iter());
            version_budget = version_budget.checked_sub(chain.len()).ok_or(Error::PhysicalMergeRequired)?;
            for row in chain.iter() {
                let Some(version) = row.visibility.visible_version(row.sequence, view) else {
                    continue;
                };
                if coverage.covers_version(version) {
                    continue;
                }
                // A row before the covered interval can overlap the physical
                // base. A released pending row also needs the physical merge.
                if matches!(version, VisibleVersion::Committed { version } if version <= coverage.through)
                    || row.published_presence.is_some()
                {
                    return Err(Error::PhysicalMergeRequired);
                }
                let before = row.was_present.ok_or(Error::PhysicalMergeRequired)?;
                delta += i64::from(row.is_present()) - i64::from(before);
            }
        }
        Ok(delta)
    }

    pub(crate) fn scan<T>(
        &self,
        tablet: TabletId,
        view: ReadView,
        range: ScanRange<'_>,
        coverage: Option<crate::TabletPublication>,
        mut project: impl FnMut(&Arc<[u8]>, Option<&Arc<[u8]>>, VisibleVersion) -> Option<T>,
    ) -> Result<Vec<T>> {
        self.scan_versions(tablet, view, range, coverage, |key, row, older, version| {
            let image = &row.data;
            if let Some(flat) = image.flat_value() {
                Ok(project(key, Some(flat), version))
            } else if let Some(delta) = image.delta() {
                let value = Arc::from(materialize_visible_delta(delta, older, view)?);
                Ok(project(key, Some(&value), version))
            } else {
                let value = image.export().value();
                Ok(project(key, value.as_ref(), version))
            }
        })
    }

    // Finish projection under the version guard. No reference into a chain
    // escapes the scan, so reclamation does not need to track open pages.
    pub(crate) fn scan_point_changes(
        &self,
        tablet: TabletId,
        view: ReadView,
        range: ScanRange<'_>,
        coverage: Option<crate::TabletPublication>,
        projection: &[u32],
        include_values: bool,
    ) -> Result<Vec<(Vec<u8>, PointChange)>> {
        self.scan_versions(tablet, view, range, coverage, |key, row, older, version| {
            let change = project_change(row, older, version, view, coverage, projection, include_values)?;
            Ok(Some((key.to_vec(), change)))
        })
    }

    fn scan_versions<T>(
        &self,
        tablet: TabletId,
        view: ReadView,
        range: ScanRange<'_>,
        coverage: Option<crate::TabletPublication>,
        mut project: impl for<'a> FnMut(&Arc<[u8]>, &'a Version, &mut dyn Iterator<Item=&'a Version>, VisibleVersion) -> Result<Option<T>>,
    ) -> Result<Vec<T>> {
        let Some(table) = self.tablets.get(&tablet) else {
            return Ok(Vec::new());
        };
        let bounds = (range.lower, range.upper);
        if table.older().next().is_none() {
            let rows = table.read_active_range(bounds);
            let mut entries = rows.range(bounds);
            return std::iter::from_fn(|| if range.reverse { entries.next_back() } else { entries.next() })
                .filter_map(|(key, chain)| {
                    Self::project_history(std::iter::once(chain), view, coverage,
                        |row, older, v| project(key, row, older, v)).transpose()
                })
                .take(range.limit)
                .collect();
        }
        table.read().range(bounds, range.reverse)
            .filter_map(|(key, chains)| {
                Self::project_history(chains.into_iter().rev(), view, coverage,
                    |row, older, v| project(key, row, older, v)).transpose()
            })
            .take(range.limit)
            .collect()
    }
}

fn latest_writer(
    versions: &[Version],
) -> Option<(TxId, Outcome)> {
    versions.iter().rev().find_map(writer_of)
}

fn writer_of(row: &Version) -> Option<(TxId, Outcome)> {
    let outcome = row.visibility.outcome();
    (outcome != Outcome::Aborted && !row.visibility.is_undone(row.sequence)).then_some((row.visibility.id(), outcome))
}

fn visible<'a>(
    newest_first: impl Iterator<Item = &'a Version>,
    view: ReadView,
) -> Option<(Option<&'a ResidentImage>, VisibleVersion)> {
    let (row, version) = visible_row(newest_first, view)?;
    if row.published_presence.is_some() {
        None
    } else {
        Some((row.data.present().then_some(&row.data), version))
    }
}

fn visible_row<'a>(
    mut newest_first: impl Iterator<Item = &'a Version>,
    view: ReadView,
) -> Option<(&'a Version, VisibleVersion)> {
    newest_first.find_map(|row| {
        let version = row.visibility.visible_version(row.sequence, view)?;
        Some((row, version))
    })
}

impl TxVisibility {
    #[inline]
    pub(crate) fn visible_version(&self, sequence: u64, view: ReadView) -> Option<VisibleVersion> {
        let outcome = self.outcome();
        let version = match view.transaction {
            Some(own) if own.tx == self.id() => {
                if sequence > own.sequence || outcome == Outcome::Aborted {
                    return None;
                }
                VisibleVersion::OwnWrite
            }
            _ => match outcome {
                Outcome::Committed { version } if version <= view.version => VisibleVersion::Committed { version },
                _ => return None,
            },
        };
        (!self.is_undone(sequence)).then_some(version)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn retried_batch_detects_a_concurrent_write_even_after_freeze() {
        let tablet = TabletId(20);
        let batch = [Mutation::put(b"b", b"1"), Mutation::put(b"a", b"2"), Mutation::put(b"b", b"3")];
        let writer = Arc::new(TxVisibility::new(TxId(1)));
        let other = Arc::new(TxVisibility::new(TxId(2)));
        let view = ReadView { version: 0, transaction: None };

        for freeze in [false, true] {
            let mut rows = Rows::default();
            rows.ensure_tablet(tablet);
            let mut plan = ReservationPlan::new(&batch);
            let busy = rows.tablets[&tablet].read_active();
            assert!(rows.try_reserve_batch(tablet, &mut plan).is_err());
            drop(busy);
            assert_eq!(rows.retained_bytes(), 0);

            rows.install(tablet, 1, &[Mutation::put(b"a", b"other")], &other);
            if freeze {
                assert!(rows.freeze(tablet, None).unwrap().is_some());
            }
            let before = rows.retained_bytes();
            for _ in 0..2 {
                let reservation = rows.try_reserve_batch(tablet, &mut plan).ok().unwrap();
                let mut guards = reservation.active.try_lock().ok().unwrap();
                let result = guards.stage(&reservation.frozen, 1, &batch, view, None, None, false, &writer, None);
                assert!(matches!(result, Err(Error::Outcome(TxFailure::Conflict))));
                drop(guards);
                for row in &batch {
                    rows.cancel_reservation(tablet, row);
                }
                drop(reservation);
                assert_eq!(rows.retained_bytes(), before);
            }
        }
    }
}
