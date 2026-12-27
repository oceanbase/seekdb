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

//! Durable committed tablet versions and their publication boundary.

mod backfill_log;
pub(crate) mod effects;
mod committed_scan;
mod flush;
mod fork;
use backfill_log::BackfillAttempt;
mod history;
pub(crate) use history::HistoryPlan;
mod space;
mod metadata;
#[cfg(feature = "test-support")]
mod image;
mod major_sum;
pub(crate) use major_sum::{MajorColumnSum, MajorSumBuild};
mod pinned_table;
use pinned_table::PinnedTable;
mod publication;
mod verification;
pub use verification::IndexColumn;
mod counter;
mod disk_rows;
use storage::sstable::PhysicalRow;
pub const MAX_ROW_BYTES: usize = storage::sstable::MAX_ROW_BYTES;
use storage::sstable::{append_pending_identity, decode_key, row_end, row_namespace, row_prefix};
mod sstable_manifest;
mod checkpoint_records;
pub(crate) use publication::{Backfill, TabletRestorePoint};

use std::{
    cmp::Ordering,
    collections::BTreeSet,
    hash::{DefaultHasher, Hash, Hasher},
    num::NonZeroUsize,
    ops::Bound,
    path::Path,
    sync::{Arc, Mutex, atomic::{AtomicU64, Ordering as AtomicOrdering}},
};

use metadata::Key;
use transaction::{
    FrozenTabletData, PointChange, ScanRange,
    TabletFreezeBoundary, TabletId, TabletPublication, VisibleVersion,
};

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("tablet metadata failure: {0}")]
    Store(#[from] crate::kv::Error),
    #[error("tablet SSTable failure: {0}")]
    Sstable(#[source] SstableError),
    #[error("tablet manifest failure: {0}")]
    Manifest(#[source] ManifestError),
    #[error("tablet transaction failure: {0}")]
    Transaction(#[source] crate::TransactionError),
    #[error("tablet commit outcome unknown: {0}")]
    CommitUnknown(#[source] Box<Error>),
    #[error("failed to persist allocation: {0}")]
    Reservation(#[source] Box<crate::Error>),
    #[error("invalid tablet")]
    InvalidTablet,
    #[error("unregistered tablet {0:?}")]
    UnregisteredTablet(TabletId),
    #[error("stale tablet root")]
    StaleRoot,
    #[error("tablet cutoff pending")]
    CutoffPending,
    #[error("hidden row identifier space exhausted")]
    RowIdExhausted,
    #[error("invalid tablet export")]
    InvalidExport,
    #[error("tablet deadline expired")]
    DeadlineExpired,
    #[error("tablet transfer failure: {0}")]
    Transfer(#[source] std::io::Error),
    #[error("unsupported tablet row")]
    UnsupportedRow,
    #[error("corrupt tablet")]
    Corrupt,
}

#[derive(Debug, thiserror::Error)]
#[error("{0}")]
pub struct ManifestError(#[source] sstable_manifest::Error);

#[derive(Debug, thiserror::Error)]
#[error("{0}")]
pub struct SstableError(#[source] storage::sstable::Error);

impl Error {
    pub(crate) fn transaction(error: transaction::Error) -> Self {
        Self::Transaction(crate::TransactionError::classify(error))
    }

    fn sstable(error: storage::sstable::Error) -> Self {
        Self::Sstable(SstableError(error))
    }

    /// The transaction definitely lost a publication race. Preserve the
    /// error's origin and never retry an uncertain commit.
    pub(crate) fn is_publication_conflict(&self) -> bool {
        matches!(self, Self::StaleRoot
            | Self::Store(crate::kv::Error::Conflict)
            | Self::Manifest(ManifestError(sstable_manifest::Error::Metadata(crate::kv::Error::Conflict))))
    }
}

impl From<sstable_manifest::Error> for Error {
    fn from(error: sstable_manifest::Error) -> Self {
        match error {
            sstable_manifest::Error::Stale => Self::StaleRoot,
            sstable_manifest::Error::CommitUnknown(error) => {
                Self::CommitUnknown(Box::new(Self::Manifest(ManifestError(*error))))
            }
            error => Self::Manifest(ManifestError(error)),
        }
    }
}

const MAX_ENCODED_KEY_BYTES: usize = 2 * 1024 * 1024;

// Wide keys use chained objects. Common point reads verify just a small block.
const TABLE_BLOCK_BYTES: u64 = 64 * 1024;

/// Physical file geometry for one instance. It applies equally to flush and merge.
#[derive(Clone, Copy)]
pub struct TableLayout {
    policy: BlockPolicy,
    block_bytes: u64,
    growth_bytes: u64,
    root: Option<(TabletId, Option<&'static storage_row::Layout>)>,
}

use storage::sstable::BlockPolicy;

impl TableLayout {
    pub fn with_root(mut self, id: TabletId, layout: Option<&'static storage_row::Layout>) -> Self {
        self.root = Some((id, layout));
        self
    }

    pub fn compact() -> Self {
        Self { policy: BlockPolicy::default(), block_bytes: TABLE_BLOCK_BYTES, growth_bytes: 0, root: None }
    }
}

impl Default for TableLayout {
    fn default() -> Self {
        Self { policy: BlockPolicy::default(), block_bytes: TABLE_BLOCK_BYTES, growth_bytes: 4 * 1024 * 1024, root: None }
    }
}

pub(crate) fn layout_key(tablet: TabletId) -> [u8; 5] {
    // The metadata tablet already identifies the database.
    let mut key = [catalog_storage::LAYOUT_PREFIX; 5];
    key[1..].copy_from_slice(&(tablet.0 as u32).to_be_bytes());
    key
}

impl TabletStore {
    pub(super) fn cache_usage(&self) -> storage::io::CacheUsage {
        self.tables.cache_usage()
    }

    pub(crate) fn read_layout(&self, root: TabletId, tablet: TabletId, snapshot: &transaction::Snapshot)
        -> Result<Option<storage_row::Layout>, Error>
    {
        self.pin_read(root, snapshot)?.get_many(&[&layout_key(tablet)])?
            .pop().flatten().map(|row| storage_row::Layout::decode(&row.value).ok_or(Error::Corrupt)).transpose()
    }
}

pub(crate) struct TabletStore {
    store: crate::kv::Store,
    recovery_publisher: Mutex<()>,
    retirement_epoch: AtomicU64,
    tables: sstable_manifest::Store,
    layout: TableLayout,
    publishers: [Mutex<()>; 64],
    id_reservations: [Mutex<()>; 64],
    backfill_writers: Mutex<BTreeSet<TabletId>>,
    major_sum_build: Mutex<Option<MajorSumBuild>>,
}

/// A durable installation paired with the export that authorized it.
pub(crate) struct InstalledFlush {
    coverage: TabletPublication,
    boundary: TabletFreezeBoundary,
    committed_floor: Option<u64>,
}

impl InstalledFlush {
    pub fn coverage(&self) -> TabletPublication {
        self.coverage
    }

    pub fn evict(
        &self,
        engine: &transaction::Engine,
        budget: NonZeroUsize,
    ) -> Result<(usize, bool), Error> {
        match self.committed_floor {
            Some(floor) => engine.evict_published_history(&self.boundary, self.coverage, budget, floor),
            None => engine.evict_published_tablet_rows(&self.boundary, self.coverage, budget),
        }.map_err(Error::transaction)
    }
}

/// Pins a consistent view of the physical rows and their coverage.
pub(crate) struct PhysicalTablet {
    snapshot: Arc<crate::kv::Snapshot>,
    view: Arc<TabletView>,
}

impl std::ops::Deref for PhysicalTablet {
    type Target = TabletView;

    fn deref(&self) -> &TabletView {
        &self.view
    }
}

/// One published tablet generation, shared by its active readers.
pub(crate) struct TabletView {
    tables: Vec<PinnedTable>,
    tablet: TabletId,
    coverage: Option<TabletPublication>,
    history_floor: u64,
    backfill: Option<Backfill>,
    attempt: Option<BackfillAttempt>,
    major_baseline: Option<u64>,
}

/// A read pins the physical generation and the matching transaction lease together.
#[derive(Clone)]
pub struct TabletRead {
    columns: Option<Arc<[u32]>>,
    pin: Arc<ReadPin>,
    version: u64,
}

struct ReadPin {
    physical: Arc<TabletView>,
    overlay: transaction::PhysicalReadLease,
}

#[derive(Debug, Eq, PartialEq)]
pub struct BlockSampleRange {
    pub lower: Bound<Vec<u8>>,
    pub upper: Bound<Vec<u8>>,
}

#[derive(Clone, Copy)]
pub enum ScanScope {
    All,
    Base,
    Incremental,
}

#[derive(Clone, Copy)]
struct ScanWindow {
    after: u64,
    through: u64,
    base_only: bool,
}

impl ScanWindow {
    fn contains(self, version: u64) -> bool {
        (version == u64::MAX && !self.base_only) || (self.after < version && version <= self.through)
    }
}

pub struct BlockSampleScan {
    read: Arc<TabletRead>,
    window: ScanWindow,
    ranges: Vec<BlockSampleRange>,
    current: Option<TabletScan>,
    reverse: bool,
}

impl BlockSampleScan {
    pub fn new(
        read: Arc<TabletRead>,
        lower: Bound<&[u8]>,
        upper: Bound<&[u8]>,
        percent: f64,
        seed: u64,
        reverse: bool,
        scope: ScanScope,
    ) -> Result<Self, Error> {
        let window = read.scan_window(scope)?;
        let mut ranges: Vec<BlockSampleRange> = Vec::new();
        for range in read.block_sample_ranges_in_window(lower, upper, percent, seed, window)? {
            let range = range?;
            let adjacent = ranges.last_mut().filter(|last| {
                matches!((&last.upper, &range.lower), (Bound::Excluded(end), Bound::Included(start)) if end == start)
            });
            if let Some(last) = adjacent {
                last.upper = range.upper;
            } else {
                ranges.push(range);
            }
        }
        if !reverse {
            ranges.reverse();
        }
        Ok(Self { read, window, ranges, current: None, reverse })
    }

    pub fn read_page(
        &mut self,
        mut limit: usize,
        mut row: impl FnMut(&[u8], VisibleRow),
    ) -> Result<(), Error> {
        while limit != 0 {
            if self.current.is_none() {
                let Some(range) = self.ranges.pop() else { break };
                self.current = Some(self.read.scan_in_window(ScanRange {
                    lower: range.lower.as_ref().map(Vec::as_slice),
                    upper: range.upper.as_ref().map(Vec::as_slice),
                    reverse: self.reverse,
                    limit: usize::MAX,
                }, self.window)?);
            }
            let scan = self.current.as_mut().unwrap();
            for entry in scan.take(limit) {
                let (key, value) = entry?;
                row(&key, value);
                limit -= 1;
            }
            if limit != 0 {
                self.current = None;
            }
        }
        Ok(())
    }
}

impl TabletRead {
    /// Pin the same physical generation and create independent scan state.
    pub fn worker_factory(&self) -> impl Fn() -> Result<Self, Error> + Sync + use<> {
        let physical = self.pin.physical.clone();
        let columns = self.columns.clone();
        let version = self.version;
        let overlay = self.pin.overlay.worker_factory();
        move || Ok(Self {
            columns: columns.clone(), version,
            pin: Arc::new(ReadPin {
                physical: physical.clone(),
                overlay: overlay().map_err(Error::transaction)?,
            }),
        })
    }

    /// Encoded bytes in this pinned generation, including SSTable indexes
    /// and overflow blocks. Excludes the in-memory overlay and free space.
    pub fn sstable_bytes(&self) -> u64 {
        self.pin.physical.tables.iter().map(|table| table.encoded_bytes()).sum()
    }

    pub fn columns(&self) -> Option<&[u32]> { self.columns.as_deref() }

    /// Resolve point reads in request order against the pinned transaction and root.
    pub fn get_many(&self, keys: &[&[u8]]) -> Result<Vec<Option<VisibleRow>>, Error> {
        let Some(changes) = self
            .pin.overlay
            .read_live_changes(keys)
            .map_err(Error::transaction)?
        else {
            return Ok((0..keys.len()).map(|_| None).collect());
        };
        keys.iter()
            .zip(changes)
            .map(|(key, change)| self.resolve(key, change))
            .collect()
    }

    fn resolve(
        &self,
        key: &[u8],
        change: Option<PointChange>,
    ) -> Result<Option<VisibleRow>, Error> {
        let Some(change) = change else {
            return Ok(self
                .physical_row(key, self.version)?
                .and_then(visible_row));
        };
        if let Some(row) = self.newer_physical_row(key, change.version)? {
            return Ok(visible_row(row));
        }
        self.materialize_change(key, change)
    }

    #[inline(always)]
    fn materialize_change(&self, key: &[u8], change: PointChange) -> Result<Option<VisibleRow>, Error> {
        let version = change.version;
        Ok(self.change_bytes(key, change)?.map(|value| VisibleRow {
            version,
            value: Arc::from(value),
        }))
    }

    #[inline(always)]
    fn change_bytes(&self, key: &[u8], change: PointChange) -> Result<Option<Vec<u8>>, Error> {
        if change.is_delta {
            return self.resolve_delta(key, &change).map(Some);
        }
        Ok(change.value)
    }

    fn resolve_delta(&self, key: &[u8], change: &PointChange) -> Result<Vec<u8>, Error> {
        let base = self.physical_delta_base(key, change, true)?
            .and_then(visible_row)
            .ok_or(Error::transaction(transaction::Error::PhysicalMergeRequired))?;
        transaction::apply_column_delta(
            &base.value,
            change.value.as_deref().ok_or(Error::InvalidExport)?,
        )
        .map_err(Error::transaction)
    }

    /// Merge the pinned tablet's committed keys and paged MVCC changes.
    /// The limit counts visible rows, excluding tombstones.
    pub fn scan(&self, range: ScanRange<'_>) -> Result<TabletScan, Error> {
        self.scan_in_scope(range, ScanScope::All)
    }

    pub fn scan_in_scope(&self, range: ScanRange<'_>, scope: ScanScope) -> Result<TabletScan, Error> {
        self.scan_in_window(range, self.scan_window(scope)?)
    }

    fn scan_window(&self, scope: ScanScope) -> Result<ScanWindow, Error> {
        let mut window = ScanWindow {
            after: 0,
            through: if self.pin.physical.coverage.is_some() { self.version } else { 0 },
            base_only: false,
        };
        match scope {
            ScanScope::All => (),
            ScanScope::Base => {
                window.base_only = true;
                window.through = window.through.min(self.pin.physical.major_baseline()?.unwrap_or(0));
            }
            ScanScope::Incremental => window.after = self.pin.physical.major_baseline()?.unwrap_or(0),
        }
        Ok(window)
    }

    fn scan_in_window(&self, range: ScanRange<'_>, window: ScanWindow) -> Result<TabletScan, Error> {
        let live = self.pin.overlay.begin_scan(&range).map_err(Error::transaction)?;
        Ok(TabletScan {
            read: self.clone(),
            include_values: true,
            window,
            disk: if window.through <= window.after || self.pin.physical.tables.is_empty() {
                ScanDisk::Done
            } else {
                ScanDisk::Unopened
            },
            lower: range.lower.map(<[u8]>::to_vec),
            upper: range.upper.map(<[u8]>::to_vec),
            reverse: range.reverse,
            limit: range.limit,
            // The committed merge drops duplicate heads before yielding a
            // winner. There can be no later sibling if each input is unique.
            single_version: self.pin.physical.tables.iter().all(|table| {
                table.is_single_version() && !table.needs_sequence_merge()
            }),
            overlay_done: window.base_only,
            done: !live,
            overlay: Vec::new().into_iter().peekable(),
            resume: None,
            returned: 0,
        })
    }

    /// Return visible keys without materializing SSTable overflow values.
    pub fn scan_keys(&self, range: ScanRange<'_>) -> Result<KeyScan, Error> {
        let mut scan = self.scan(range)?;
        scan.include_values = false;
        Ok(KeyScan(scan))
    }

    pub fn count_rows(&self, row_budget: usize) -> Result<Option<usize>, Error> {
        let (rows, complete) = self.count_range_rows(Bound::Unbounded, Bound::Unbounded, row_budget)?;
        Ok(complete.then_some(rows))
    }

    /// Return a lower bound when the visible-row budget is exhausted.
    pub fn count_range_rows(
        &self,
        lower: Bound<&[u8]>,
        upper: Bound<&[u8]>,
        row_budget: usize,
    ) -> Result<(usize, bool), Error> {
        let scan = self.scan_keys(ScanRange {
            lower, upper, reverse: false, limit: usize::MAX,
        })?;
        let mut rows = 0;
        for key in scan {
            key?;
            if rows == row_budget {
                return Ok((rows, false));
            }
            rows += 1;
        }
        Ok((rows, true))
    }

    fn newer_physical_row(&self, key: &[u8], overlay: VisibleVersion) -> Result<Option<PhysicalRow>, Error> {
        let VisibleVersion::Committed { version } = overlay else { return Ok(None) };
        if self.pin.physical.tables.iter().all(|table| !table.has_pending()) {
            return Ok(None);
        }
        Ok(self.physical_row(key, self.version)?.filter(|row| row.version > version))
    }

    fn physical_delta_base(&self, key: &[u8], change: &PointChange, include_values: bool) -> Result<Option<PhysicalRow>, Error> {
        if self.pin.physical.tables.iter().all(|table| !table.needs_sequence_merge()) {
            return self.physical_row_projection(key, change.base_version.checked_sub(1).unwrap_or(self.version), include_values);
        }
        let before = disk_rows::VersionSelection::Before(
            if change.base_version == 0 { u64::MAX } else { change.base_version },
            change.base_sequence,
        );
        let bounds = self.pin.physical.key_range(Bound::Included(key), Bound::Included(key));
        self.pin.project_disk_rows(bounds, false, before, include_values, self.columns.clone())
            .find(|row| row.as_ref().map_or(true, |row| row.version == u64::MAX || row.version <= self.version))
            .transpose()
    }

    fn resolve_presence(&self, key: &[u8], change: &PointChange) -> Result<bool, Error> {
        if change.is_delta {
            if !self.physical_delta_base(key, change, false)?.is_some_and(|row| matches!(row.data, FrozenTabletData::Value(_))) {
                return Err(Error::transaction(transaction::Error::PhysicalMergeRequired));
            }
            if change.value.is_none() {
                return Err(Error::InvalidExport);
            }
        }
        Ok(change.value.is_some())
    }

    /// Sample disjoint logical intervals from the pinned tree's leaf boundaries.
    /// A logical key and all its versions stay in one interval. Scan the returned
    /// bounds with this same read handle to apply MVCC, including own writes.
    pub fn block_sample_ranges(
        &self,
        lower: Bound<&[u8]>,
        upper: Bound<&[u8]>,
        percent: f64,
        seed: u64,
    ) -> Result<impl Iterator<Item = Result<BlockSampleRange, Error>> + '_, Error> {
        self.block_sample_ranges_in_window(lower, upper, percent, seed, self.scan_window(ScanScope::All)?)
    }

    fn block_sample_ranges_in_window(
        &self,
        lower: Bound<&[u8]>,
        upper: Bound<&[u8]>,
        percent: f64,
        seed: u64,
        window: ScanWindow,
    ) -> Result<impl Iterator<Item = Result<BlockSampleRange, Error>> + '_, Error> {
        if !(0.0 < percent && percent <= 100.0) {
            return Err(Error::InvalidExport);
        }
        let mut starts = Vec::new();
        if window.through > window.after {
            let bounds = self.pin.physical.key_range(lower, upper);
            let keep = |key: &[u8]| match decode_key(key) {
                Ok((_, transaction::FrozenRowVersion::Committed { version }
                    | transaction::FrozenRowVersion::Resolved { version, .. })) => window.contains(version),
                _ => true,
            };
            starts = self.pin.physical.native_estimate(&bounds, keep)?.split_keys;
            let lower = bounds.start.as_ref().map(Vec::as_slice);
            let upper = bounds.end.as_ref().map(Vec::as_slice);
            starts.retain(|key| {
                std::ops::RangeBounds::<[u8]>::contains(&(lower, upper), key.as_slice())
            });
        }
        let mut leaves = starts.into_iter();
        let mut range_lower = Some(lower.map(<[u8]>::to_vec));
        let range_upper = upper.map(<[u8]>::to_vec);
        let mut previous = None;
        let mut ordinal = 0_u64;
        Ok(std::iter::from_fn(move || {
            loop {
                let start = range_lower.take()?;
                let end = loop {
                    let Some(encoded) = leaves.next() else {
                        break range_upper.clone();
                    };
                    let key = match decode_key(&encoded).map_err(|_| Error::Corrupt) {
                        Ok((key, _)) => key,
                        Err(error) => return Some(Err(error)),
                    };
                    if previous.as_ref().is_some_and(|previous| previous < &key) {
                        previous = Some(key.clone());
                        range_lower = Some(Bound::Included(key.clone()));
                        break Bound::Excluded(key);
                    }
                    previous = Some(key);
                };
                // Without a published leaf, the unfrozen range is read whole.
                let whole = previous.is_none();
                let mut hash = DefaultHasher::new();
                (seed, ordinal).hash(&mut hash);
                ordinal += 1;
                if whole || hash.finish() as f64 <= u64::MAX as f64 * (percent / 100.0) {
                    return Some(Ok(BlockSampleRange { lower: start, upper: end }));
                }
            }
        }))
    }

    /// Read the disk predecessor at or before this statement's snapshot.
    /// Delta callers may additionally restrict the version to the predecessor
    /// boundary returned by the transaction overlay.
    pub(crate) fn physical_row(
        &self,
        key: &[u8],
        upper_version: u64,
    ) -> Result<Option<PhysicalRow>, Error> {
        self.physical_row_projection(key, upper_version, true)
    }

    fn physical_row_projection(&self, key: &[u8], upper_version: u64, include_values: bool) -> Result<Option<PhysicalRow>, Error> {
        let upper = upper_version.min(self.version);
        self.pin.physical.check_history(upper)?;
        if self.pin.physical.coverage.is_none() {
            return Ok(None);
        }
        if !self.pin.physical.tables.iter().any(|table| table.has_pending()) {
            if upper == 0 { return Ok(None); }
            return self.pin.physical.point_row(key, upper, include_values, self.columns.clone());
        }
        let range = self.pin.physical.key_range(Bound::Included(key), Bound::Included(key));
        self.pin.project_disk_rows(
            range, false, disk_rows::VersionSelection::All, include_values, self.columns.clone(),
        ).find(|row| {
            row.as_ref().map_or(true, |row| row.version <= upper || (upper == self.version && row.version == u64::MAX))
        }).transpose()
    }
}

pub struct KeyScan(TabletScan);

impl Iterator for KeyScan {
    type Item = Result<Vec<u8>, Error>;
    fn next(&mut self) -> Option<Self::Item> { self.0.next_key() }
}

/// Visibility of a row returned to a scan callback.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ScanVersion {
    /// Written by the transaction that owns the snapshot.
    OwnWrite,
    /// Visible at the indicated commit version.
    Committed { version: u64 },
}

impl ScanVersion {
    fn from_visible(version: VisibleVersion) -> Self {
        match version {
            VisibleVersion::OwnWrite => Self::OwnWrite,
            VisibleVersion::Committed { version } => Self::Committed { version },
        }
    }
}

pub struct TabletScan {
    include_values: bool,
    read: TabletRead,
    window: ScanWindow,
    disk: ScanDisk,
    lower: Bound<Vec<u8>>,
    upper: Bound<Vec<u8>>,
    reverse: bool,
    limit: usize,
    single_version: bool,
    overlay_done: bool,
    done: bool,
    overlay: OverlayPage,
    resume: Option<Vec<u8>>,
    returned: usize,
}

type OverlayPage = std::iter::Peekable<std::vec::IntoIter<(Vec<u8>, PointChange)>>;

enum ScanDisk {
    Unopened,
    // The merged head stays in its microblock until it wins against memory.
    Batches(disk_rows::CommittedRows),
    // Resolving several versions of a key can advance past its original block.
    Versions(Box<VersionCursor>),
    Done,
}

struct VersionCursor {
    rows: std::iter::Peekable<disk_rows::Rows>,
    head: Option<PhysicalRow>,
}

enum ScanCandidate<'a> {
    Batch(storage::sstable::RowBatch<'a>),
    Resolved(PhysicalRow),
    Memory(Vec<u8>, PointChange),
}

impl ScanCandidate<'_> {
    #[inline(always)]
    fn into_row(self, read: &TabletRead) -> Result<Option<(Vec<u8>, VisibleRow)>, Error> {
        match self {
            Self::Batch(mut batch) => Ok(visible_entry(batch.next().unwrap().map_err(Error::sstable)?)),
            Self::Resolved(row) => Ok(visible_entry(row)),
            Self::Memory(key, change) => Ok(read.materialize_change(&key, change)?.map(|row| (key, row))),
        }
    }
}

impl ScanDisk {
    // Keep the winning batch or memory change in the consumer's frame.
    #[inline(always)]
    fn next_candidate(
        &mut self,
        overlay: &mut OverlayPage,
        reverse: bool,
        window: ScanWindow,
    ) -> Result<Option<ScanCandidate<'_>>, Error> {
        // Equal keys consume both inputs. Memory wins ties and own writes.
        let mut merge_order = |key: &[u8], version: u64| {
            let Some((memory, change)) = overlay.peek() else { return Ordering::Less };
            let order = key.cmp(memory);
            if order.is_eq() && matches!(change.version, VisibleVersion::Committed { version: v } if version > v) {
                overlay.next();
                return Ordering::Less;
            }
            if reverse { order.reverse() } else { order }
        };
        match self {
            Self::Batches(rows) => {
                if let Some((mut batch, version)) = rows.next_batch()? {
                    match merge_order(batch.head().unwrap().0, version) {
                        Ordering::Less => return Ok(Some(ScanCandidate::Batch(batch))),
                        Ordering::Equal => batch.discard(),
                        Ordering::Greater => {}
                    }
                }
            }
            Self::Versions(cursor) => {
                let VersionCursor { rows, head } = cursor.as_mut();
                if head.is_none() {
                    *head = latest_visible(rows, window)?;
                }
                if let Some(row) = head {
                    match merge_order(&row.key, row.version) {
                        Ordering::Less => return Ok(head.take().map(ScanCandidate::Resolved)),
                        Ordering::Equal => *head = None,
                        Ordering::Greater => {}
                    }
                }
            }
            Self::Done => {}
            Self::Unopened => unreachable!(),
        }
        Ok(overlay.next().map(|(key, change)| ScanCandidate::Memory(key, change)))
    }
}

impl TabletScan {
    fn disk_rows(&self) -> disk_rows::Rows {
        let bounds = self.read.pin.physical.key_range(
            self.lower.as_ref().map(Vec::as_slice),
            self.upper.as_ref().map(Vec::as_slice),
        );
        self.read.pin.project_disk_rows(
            bounds, self.reverse, disk_rows::VersionSelection::Snapshot(self.window),
            self.include_values, self.read.columns.clone(),
        )
    }

    /// Visit the remaining visible rows. The slices live through one call
    /// only. The first error stops the scan and releases the pinned inputs.
    pub fn try_for_each_row<E: From<Error>>(
        mut self,
        mut visit: impl FnMut(&[u8], ScanVersion, &[u8]) -> Result<(), E>,
    ) -> Result<(), E> {
        if self.done || self.returned == self.limit { return Ok(()); }
        // An uninterrupted batch can be drained without merging each row again.
        self.open_disk();
        if matches!(self.disk, ScanDisk::Batches(_)) {
            self.load_overlay()?;
            if self.overlay.peek().is_none() {
                if let ScanDisk::Batches(rows) = &mut self.disk {
                    return rows.visit(self.limit - self.returned, &mut visit);
                }
            }
        }
        while let Some(result) = self.next_with(&mut visit)? {
            result?;
        }
        Ok(())
    }

    /// Consume at most one visible row. The callback cannot retain the slices.
    /// Calls may alternate with Iterator::next on the same snapshot and limit.
    #[inline]
    pub fn next_with<T>(
        &mut self,
        mut visit: impl FnMut(&[u8], ScanVersion, &[u8]) -> T,
    ) -> Result<Option<T>, Error> {
        self.pull(|candidate, read| match candidate {
            ScanCandidate::Batch(mut batch) => batch.next_with(|key, version, value| {
                value.map(|bytes| visit(key, ScanVersion::Committed { version }, bytes))
            }).unwrap().map_err(Error::sstable),
            ScanCandidate::Resolved(row) => Ok(visible_entry(row)
                .map(|(key, row)| visit(&key, ScanVersion::from_visible(row.version), &row.value))),
            ScanCandidate::Memory(key, change) => {
                let version = ScanVersion::from_visible(change.version);
                Ok(read.change_bytes(&key, change)?.map(|bytes| visit(&key, version, &bytes)))
            }
        })
    }

    fn open_disk(&mut self) {
        if !matches!(self.disk, ScanDisk::Unopened) { return; }
        self.disk = match self.disk_rows() {
            disk_rows::Rows::Committed(rows) if self.single_version => ScanDisk::Batches(rows),
            rows => ScanDisk::Versions(Box::new(VersionCursor { rows: rows.peekable(), head: None })),
        };
    }

    fn load_overlay(&mut self) -> Result<(), Error> {
        const PAGE_ROWS: usize = 128;
        if self.overlay_done || self.overlay.peek().is_some() {
            return Ok(());
        }
        let mut range = ScanRange {
            limit: PAGE_ROWS,
            lower: self.lower.as_ref().map(Vec::as_slice),
            upper: self.upper.as_ref().map(Vec::as_slice),
            reverse: self.reverse,
        };
        if let Some(key) = self.resume.as_deref() {
            if range.reverse {
                range.upper = Bound::Excluded(key);
            } else {
                range.lower = Bound::Excluded(key);
            }
        }
        let page = self
            .read
            .pin.overlay
            .project_point_changes(range, self.include_values)
            .map_err(Error::transaction)?;
        self.overlay_done = page.len() < PAGE_ROWS;
        self.resume = page.last().map(|(key, _)| key.clone());
        self.overlay = page.into_iter().peekable();
        Ok(())
    }

    #[inline(always)]
    fn pull<T>(
        &mut self,
        mut consume: impl FnMut(ScanCandidate<'_>, &TabletRead) -> Result<Option<T>, Error>,
    ) -> Result<Option<T>, Error> {
        if self.done || self.returned == self.limit { return Ok(None); }
        // Any early error terminates this cursor. Only a delivered row reopens it.
        self.done = true;
        self.open_disk();
        loop {
            self.load_overlay()?;
            let Some(candidate) = self.disk.next_candidate(&mut self.overlay, self.reverse, self.window)? else {
                return Ok(None);
            };
            if let ScanCandidate::Memory(_, change) = &candidate {
                if matches!(change.version, VisibleVersion::Committed { version } if version <= self.window.after) {
                    continue;
                }
            }
            if let Some(value) = consume(candidate, &self.read)? {
                self.returned += 1;
                self.done = false;
                return Ok(Some(value));
            }
        }
    }

    fn next_key(&mut self) -> Option<Result<Vec<u8>, Error>> {
        self.pull(|candidate, read| match candidate {
            ScanCandidate::Memory(key, change) => Ok(read.resolve_presence(&key, &change)?.then_some(key)),
            disk => Ok(disk.into_row(read)?.map(|(key, _)| key)),
        }).transpose()
    }
}

fn latest_visible(
    rows: &mut std::iter::Peekable<disk_rows::Rows>,
    window: ScanWindow,
) -> Result<Option<PhysicalRow>, Error> {
    while let Some(row) = rows.next().transpose()? {
        if !window.contains(row.version) { continue; }
        let mut latest = row;
        while rows.peek().is_some_and(|next| next.as_ref().is_ok_and(|next| next.key == latest.key)) {
            let row = rows.next().unwrap()?;
            if row.version > latest.version && window.contains(row.version) {
                latest = row;
            }
        }
        return Ok(Some(latest));
    }
    Ok(None)
}

impl Iterator for TabletScan {
    type Item = Result<(Vec<u8>, VisibleRow), Error>;

    fn next(&mut self) -> Option<Self::Item> {
        self.pull(|candidate, read| candidate.into_row(read)).transpose()
    }
}

fn visible_row(row: PhysicalRow) -> Option<VisibleRow> {
    visible_entry(row).map(|(_, row)| row)
}

fn visible_entry(row: PhysicalRow) -> Option<(Vec<u8>, VisibleRow)> {
    let FrozenTabletData::Value(value) = row.data else { return None };
    let version = if row.version == u64::MAX {
        VisibleVersion::OwnWrite
    } else {
        VisibleVersion::Committed { version: row.version }
    };
    Some((row.key, VisibleRow { version, value }))
}

#[derive(Debug, PartialEq, Eq)]
pub struct VisibleRow {
    pub(crate) version: VisibleVersion,
    pub value: Arc<[u8]>,
}

impl TabletStore {
    #[cfg(feature = "test-support")]
    /// Open the tablet files using the instance's already-open metadata store.
    pub fn open_with_store(directory: &Path, store: crate::kv::Store) -> Result<Self, Error> {
        Self::open_with_layout(directory, store, TableLayout::default(), file_io::DirectoryDurability::Required, &mut Default::default())
    }

    pub(crate) fn open_with_layout(
        directory: &Path,
        store: crate::kv::Store,
        layout: TableLayout,
        durability: file_io::DirectoryDurability,
        summary: &mut file_io::DirectorySyncSummary,
    ) -> Result<Self, Error> {
        // Row storage shares this backend with other users of the instance.
        let store = store.restrict_families(Key::Decision as u8);
        let tables = sstable_manifest::Store::open(
            store.clone(),
            &directory.join("sstables"),
            storage::io::BlockConfig {
                block_size: layout.block_bytes,
                initial_size: storage::io::FileSize::Bytes(2 * layout.block_bytes),
                direct_io: false,
                punch_holes: true,
            },
            storage::io::SpaceBudget::default(),
            durability, summary,
        )?;
        Ok(Self {
            store,
            recovery_publisher: Mutex::new(()),
            retirement_epoch: AtomicU64::new(0),
            layout,
            tables,
            publishers: std::array::from_fn(|_| Mutex::new(())),
            id_reservations: std::array::from_fn(|_| Mutex::default()),
            backfill_writers: Mutex::new(BTreeSet::new()),
            major_sum_build: Mutex::new(None),
        })
    }

    pub fn is_empty(&self) -> Result<bool, Error> {
        Ok(self.store.snapshot()?.scan_keys(Key::storage_range())?.next().transpose()?.is_none())
    }

    /// Select this store as the physical owner before admitting operations.
    /// Replaying the same creation preserves any published coverage.
    pub(crate) fn register(&self, tablet: TabletId) -> Result<(), Error> {
        self.register_roots(&[tablet], None)
    }

    pub(crate) fn register_logical(&self, tablets: &[TabletId]) -> Result<(), Error> {
        let _guards = self.lock_publishers(tablets.iter().copied())?;
        self.tables.register_logical(tablets, None)
    }

    pub(crate) fn restore_topology(&self, recovery: &transaction::Recovery) -> Result<(), Error> {
        let ids = recovery.checkpoint_tablets().map_err(Error::transaction)?;
        self.tables.register_logical(&ids, Some(recovery))
    }

    fn register_roots(
        &self,
        tablets: &[TabletId],
        backfill: Option<Backfill>,
    ) -> Result<(), Error> {
        let _guards = self.lock_publishers(tablets.iter().copied())?;
        let updates = tablets.iter().map(|&id| sstable_manifest::Change::Register(id, backfill));
        self.tables.publish_group(updates)?;
        Ok(())
    }

    // A checkpoint already knows its tablet IDs. Walk consecutive roots
    // with a cursor and keep point access for isolated requests. A single
    // backend snapshot suffices, without holding the publication mutex.
    fn visit_coverage<T>(
        &self,
        items: &[T],
        id: impl Fn(&T) -> TabletId,
        mut visit: impl FnMut(&T, Option<TabletPublication>) -> Result<(), Error>,
    ) -> Result<(), Error> {
        use std::ops::Bound::Included;
        let snapshot = self.store.snapshot()?;
        for group in items.chunk_by(|a,b| id(a).0.checked_add(1) == Some(id(b).0)) {
            if let [item] = group {
                visit(item, Self::root_coverage(&snapshot, id(item))?)?;
                continue;
            }
            let bound = |item| Included(Key::Root.for_tablet(id(item)).to_vec());
            let range = crate::kv::Range {
                start: bound(&group[0]),
                end: bound(group.last().unwrap()),
            };
            let mut roots = snapshot.scan(range)?;
            let mut next = roots.next().transpose()?;
            for item in group {
                let tablet = id(item);
                let root = if next.as_ref().is_some_and(|(key,_)| key == &Key::Root.for_tablet(tablet)) {
                    let (_,value) = next.take().unwrap();
                    next = roots.next().transpose()?;
                    TabletRoot::decode(tablet,&value)?.coverage
                } else { None };
                visit(item,root)?;
            }
            if next.is_some() { return Err(Error::Corrupt); }
        }
        Ok(())
    }

    /// Startup has exclusive ownership. Validate roots without pinning
    /// metadata snapshots or constructing views for empty tablets.
    pub(crate) fn recovery_coverage(&self, after: u64) -> Result<Vec<TabletPublication>, Error> {
        Ok(self.tables.recovery_coverage(after)?)
    }

    pub(crate) fn validate_live_tablets(&self, recovery: &transaction::Recovery) -> Result<(), Error> {
        self.tables.validate_live_tablets(recovery)
    }

    /// Read the last installed roots of the requested dirty tablets.
    pub(crate) fn checkpoint_coverage(&self, ids: &[TabletId])
        -> Result<std::collections::BTreeMap<TabletId, TabletPublication>, Error> {
        let mut installed = std::collections::BTreeMap::new();
        self.visit_coverage(ids, |&id| id, |&id,root| {
            if let Some(root) = root { installed.insert(id,root); }
            Ok(())
        })?;
        Ok(installed)
    }

    /// Validate the checkpoint's dependencies against one committed view.
    /// The caller serializes this with checkpoint selection and tablet deletion.
    pub(crate) fn check_checkpoint_coverage(&self, required: &[TabletPublication]) -> Result<(), Error> {
        self.visit_coverage(required, |root| root.tablet, |&coverage,installed| {
            if !installed.is_some_and(|proof| proof.covers(coverage)) {
                return Err(Error::transaction(transaction::Error::PhysicalMergeRequired));
            }
            Ok(())
        })
    }

    fn root_coverage(
        snapshot: &crate::kv::Snapshot,
        tablet: TabletId,
    ) -> Result<Option<TabletPublication>, Error> {
        Ok(snapshot
            .get(&Key::Root.for_tablet(tablet))?
            .map(|root| TabletRoot::decode(tablet, &root))
            .transpose()?
            .and_then(|root| root.coverage))
    }

    /// Check the bootstrap root before WAL replay can resolve pending writes.
    pub(crate) fn check_root(&self, tablet: TabletId) -> Result<(), Error> {
        let root = self.store.snapshot()?.get(&Key::Root.for_tablet(tablet))?
            .ok_or(Error::UnregisteredTablet(tablet))?;
        TabletRoot::decode(tablet, &root)?;
        Ok(())
    }

    pub fn pin(&self, tablet: TabletId) -> Result<PhysicalTablet, Error> {
        self.tables.pin_with_metadata(tablet)
    }

    #[cfg(feature = "test-support")]
    pub fn pin_all(&self) -> Result<Vec<PhysicalTablet>, Error> {
        self.tables.pin_all()
    }

    /// Committed tables can be probed without registering a reader. Admission
    /// rechecks their coverage before reserving the active generation.
    pub fn insert_batch(
        &self,
        engine: &transaction::Engine,
        tx: &transaction::Transaction,
        statement: &transaction::Statement,
        target: transaction::WriteTarget,
        mutations: &[transaction::Mutation<'_>],
    ) -> Result<(), Error> {
        let snapshot = engine.statement_snapshot_ref(statement).map_err(Error::transaction)?;
        let version = snapshot.version();
        let insert = |publication: Option<TabletPublication>, rows: &[_]| {
            engine.insert_statement_batch(tx, statement, target, mutations, transaction::InsertBase {
                publication,
                upper_version: 0,
                physical_after: 0,
                physical_through: publication.map_or(0, |root| root.through).min(version),
                rows,
            })
        };

        // An immutable view suffices for committed images. Pending images
        // need the transaction overlay, as does a retry after publication.
        if let Some(view) = self.tables.cached_view(target.tablet)? {
            if !view.tables.iter().any(|table| table.has_pending()) {
                view.check_history(version)?;
                let rows = Self::probe_insert_rows(mutations, |key| {
                    if view.coverage.is_none() { return Ok(None); }
                    view.read_version_at(key, version)
                })?;
                match insert(view.coverage, &rows) {
                    Err(transaction::Error::PhysicalMergeRequired) => {}
                    result => return result.map_err(Error::transaction),
                }
            }
        }
        let read = self.pin_read(target.tablet, snapshot)?;
        let rows = Self::probe_insert_rows(mutations, |key| read.physical_row(key, version))?;
        insert(read.pin.physical.coverage, &rows).map_err(Error::transaction)
    }

    fn probe_insert_rows(
        mutations: &[transaction::Mutation<'_>],
        get: impl Fn(&[u8]) -> Result<Option<PhysicalRow>, Error>,
    ) -> Result<Vec<transaction::BaseRow>, Error> {
        mutations.iter().map(|row| {
            let present = get(row.key())?.and_then(visible_row).is_some();
            Ok(if present { transaction::BaseRow::Present } else { transaction::BaseRow::Absent })
        }).collect()
    }

    /// Reacquire a root when a publication made it stale during lease acquisition.
    pub fn pin_read(
        &self,
        tablet: TabletId,
        snapshot: &transaction::Snapshot,
    ) -> Result<TabletRead, Error> {
        self.pin_read_with(snapshot, || {
            let physical = self.tables.pin_with_private(tablet, || {
                if !snapshot.owns_unpublished_tablet(tablet).map_err(Error::transaction)? {
                    return Ok(None);
                }
                // The only rows so far are in the creating transaction's overlay.
                Ok(Some(Arc::new(TabletView {
                    tablet, tables: Vec::new(), coverage: None, history_floor: 0,
                    backfill: None, attempt: None, major_baseline: None,
                })))
            })?;
            Ok((physical, ()))
        }).map(|(read, ())| read)
    }

    /// Keep IDs fixed for the lifetime of both input streams. The generation
    /// travels with the selected values so readers can resolve missing fields.
    pub fn pin_columns(&self, tablet: TabletId, snapshot: &transaction::Snapshot, ids: &[u32]) -> Result<TabletRead, Error> {
        let mut read = self.pin_read(tablet, snapshot)?;
        let mut columns = ids.to_vec();
        columns.push(storage_row::Layout::GENERATION);
        columns.sort_unstable();
        columns.dedup();
        Arc::get_mut(&mut read.pin).ok_or(Error::InvalidExport)?.overlay.set_projection(&columns);
        read.columns = Some(columns.into());
        Ok(read)
    }

    #[cfg(feature = "test-support")]
    pub(crate) fn pin_read_during(
        &self, id: TabletId, snapshot: &transaction::Snapshot, action: impl FnOnce(),
    ) -> Result<TabletRead, Error> {
        let mut action = Some(action);
        self.pin_read_with(snapshot, || {
            let root = self.tables.pin(id)?;
            if let Some(action) = action.take() {
                action();
            }
            Ok((root, ()))
        }).map(|(read, ())| read)
    }

    fn pin_read_with<T>(
        &self,
        snapshot: &transaction::Snapshot,
        mut pin: impl FnMut() -> Result<(Arc<TabletView>, T), Error>,
    ) -> Result<(TabletRead, T), Error> {
        // A root can disappear between the physical lookup and lease registration.
        // Once registered, the lease prevents the transaction owner from forgetting
        // the retirement. Retry only if removal raced with this lookup.
        let mut epoch = self.retirement_epoch.load(AtomicOrdering::Acquire);
        let (mut physical, mut metadata) = pin()?;
        loop {
            match physical.pin_overlay(snapshot) {
                Ok(overlay) => {
                    let current = self.retirement_epoch.load(AtomicOrdering::Acquire);
                    if current != epoch {
                        drop(overlay);
                        epoch = current;
                        (physical, metadata) = pin()?;
                        continue;
                    }
                    return Ok((TabletRead {
                        columns: None,
                        pin: Arc::new(ReadPin { physical, overlay }),
                        version: snapshot.version(),
                    }, metadata));
                }
                Err(Error::Transaction(error))
                    if error.internal() == Some(transaction::Error::PhysicalMergeRequired) =>
                {
                    let (current, current_metadata) = pin()?;
                    if current.coverage == physical.coverage {
                        return Err(Error::Transaction(error));
                    }
                    physical = current;
                    metadata = current_metadata;
                }
                Err(error) => return Err(error),
            }
        }
    }
}

impl TabletView {
    fn initial(tablet: TabletId, backfill: Option<Backfill>) -> Self {
        Self { tablet, tables: Vec::new(), coverage: None, history_floor: 0,
               backfill, attempt: None, major_baseline: None }
    }

    fn load(
        tablet: TabletId,
        tables: Vec<PinnedTable>,
        mut get: impl FnMut(Key) -> crate::kv::Result<Option<Vec<u8>>>,
    ) -> Result<Option<Self>, Error> {
        let Some(root) = get(Key::Root)? else {
            return if tables.is_empty() { Ok(None) } else { Err(Error::Corrupt) };
        };
        let TabletRoot { coverage, backfill } = TabletRoot::decode(tablet, &root)?;
        let history_floor = history::decode_floor(get(Key::HistoryFloor)?)?;
        let attempt = if let Some(Backfill::Pending(_)) = backfill {
            get(Key::BackfillAttempt)?.map(|bytes| {
                let (attempt, rest) = BackfillAttempt::decode(&bytes)?;
                if !rest.is_empty() {
                    return Err(Error::Corrupt);
                }
                Ok(attempt)
            }).transpose()?
        } else {
            None
        };
        let major_baseline = get(Key::MajorBaseline)?.map(|value| -> Result<_, Error> {
            let bytes = value.as_slice().try_into().map_err(|_| Error::Corrupt)?;
            Ok(u64::from_be_bytes(bytes))
        }).transpose()?;
        let view = Self { tables, tablet, coverage, history_floor, backfill, attempt, major_baseline };
        view.validate()?;
        Ok(Some(view))
    }

    fn validate(&self) -> Result<(), Error> {
        let through = self.flushed_through();
        if self.tablet.0 == 0
            || self.coverage.is_some_and(|root| {
                root.tablet != self.tablet || root.from_exclusive != 0 || root.through == 0 || root.replay_lsn == 0
            })
            || self.history_floor > through
            || self.major_baseline.is_some_and(|version| version == 0 || version > through)
            || self.backfill.is_some_and(|state| !state.matches_root(self.coverage, self.history_floor))
            || self.attempt.is_some_and(|attempt| {
                attempt.tablet != self.tablet || self.backfill != Some(Backfill::Pending(attempt.source))
            })
        {
            return Err(Error::Corrupt);
        }
        Ok(())
    }

    fn with_tables(&self, tables: Vec<PinnedTable>) -> Self {
        Self {
            tables,
            tablet: self.tablet,
            coverage: self.coverage,
            history_floor: self.history_floor,
            backfill: self.backfill,
            attempt: self.attempt,
            major_baseline: self.major_baseline,
        }
    }

    pub fn id(&self) -> TabletId {
        self.tablet
    }

    pub fn coverage(&self) -> Option<TabletPublication> {
        self.coverage
    }

    /// Plan a range from the physical root. Split rows are only boundary
    /// hints. Query workers still read all rows at their statement snapshot.
    pub fn estimate_scan(
        &self,
        lower: Bound<&[u8]>,
        upper: Bound<&[u8]>,
        parts: usize,
        key_columns: &[u32],
    ) -> Result<(u64, Vec<Vec<u8>>), Error> {
        let bounds = self.key_range(lower, upper);
        let estimate = self.estimate_disk(&bounds, parts.min(128))?;
        let mut key_columns = key_columns.to_vec();
        key_columns.sort_unstable();
        key_columns.dedup();
        let mut split_rows = Vec::new();
        let mut previous = None;
        for encoded in estimate.split_keys {
            let (key, _) = decode_key(&encoded).map_err(|_| Error::Corrupt)?;
            if previous.as_ref() == Some(&key)
                || matches!(lower, Bound::Included(bound) | Bound::Excluded(bound) if key.as_slice() <= bound)
                || matches!(upper, Bound::Included(bound) | Bound::Excluded(bound) if key.as_slice() >= bound)
            {
                continue;
            }
            if let Some(PhysicalRow { data: FrozenTabletData::Value(value), .. }) =
                self.read_version_at(&key, self.flushed_through())?
            {
                split_rows.push(transaction::project_column_row(&value, &key_columns)
                    .map_err(Error::transaction)?);
            }
            previous = Some(key);
        }
        Ok((estimate.bytes, split_rows))
    }

    /// Keep the original range order and any overlapping ranges in one task.
    /// Task ends are exclusive indices into the caller's range list.
    pub fn estimate_scan_ranges(
        &self,
        ranges: &[(Bound<&[u8]>, Bound<&[u8]>)],
        parts: usize,
    ) -> Result<(u64, Vec<usize>), Error> {
        if ranges.is_empty() || ranges.len() > 256 {
            return Ok((0, Vec::new()));
        }
        let ranges = ranges.iter().map(|&(lower, upper)| self.key_range(lower, upper)).collect::<Vec<_>>();
        let mut weights = Vec::with_capacity(ranges.len());
        for range in &ranges {
            weights.push(self.estimate_disk(range, 1)?.bytes);
        }
        let bytes = weights.iter().copied().fold(0, u64::saturating_add);
        let ends = if parts > 1 {
            scan_task_ends(&ranges, &weights, parts.min(128))
        } else {
            Vec::new()
        };
        Ok((bytes, ends))
    }

    /// Binds the overlay to the exact pinned root. A stale root must be
    /// acquired again using the same statement snapshot.
    pub fn pin_overlay(
        &self,
        snapshot: &transaction::Snapshot,
    ) -> Result<transaction::PhysicalReadLease, Error> {
        self.check_history(snapshot.version())?;
        snapshot
            .pin_physical(self.tablet, self.coverage)
            .map_err(Error::transaction)
    }

    /// Durable redo coverage. A resolved row can commit later than its flush.
    fn flushed_through(&self) -> u64 {
        self.coverage.map_or(0, |root| root.through)
    }

    fn read_version_at(&self, key: &[u8], upper: u64) -> Result<Option<PhysicalRow>, Error> {
        if upper == 0 {
            return Ok(None);
        }
        self.point_row(key, upper, true, None)
    }

    fn check_history(&self, version: u64) -> Result<(), Error> {
        if version < self.history_floor {
            Err(Error::transaction(transaction::Error::SnapshotExpired))
        } else {
            Ok(())
        }
    }

    #[cfg(feature = "test-support")]
    fn versions_at(
        &self,
        lower: Bound<&[u8]>,
        upper: Bound<&[u8]>,
        through: u64,
    ) -> Result<impl Iterator<Item = Result<PhysicalRow, Error>> + '_, Error> {
        Ok(self.disk_rows(self.key_range(lower, upper), false).filter(move |row| {
            row.as_ref().map_or(true, |row| row.version <= through)
        }))
    }

    fn key_range(&self, lower: Bound<&[u8]>, upper: Bound<&[u8]>) -> crate::kv::Range {
        let mut range = crate::kv::Range::prefix(&row_namespace(self.tablet));
        range.start = match lower {
            Bound::Unbounded => range.start,
            Bound::Included(key) => Bound::Included(row_prefix(self.tablet, key)),
            Bound::Excluded(key) => Bound::Included(row_end(self.tablet, key)),
        };
        range.end = match upper {
            Bound::Unbounded => range.end,
            Bound::Excluded(key) => Bound::Excluded(row_prefix(self.tablet, key)),
            Bound::Included(key) => Bound::Excluded(row_end(self.tablet, key)),
        };
        range
    }
}

fn scan_task_ends(ranges: &[crate::kv::Range], weights: &[u64], parts: usize) -> Vec<usize> {
    // Tablet key ranges are half-open and have finite bounds after encoding.
    let mut intervals = ranges.iter().enumerate().filter_map(|(index, range)| {
        match (&range.start, &range.end) {
            (Bound::Included(start), Bound::Excluded(end)) if start < end => {
                Some((start, end, index))
            }
            _ => None,
        }
    }).collect::<Vec<_>>();
    intervals.sort_unstable();

    let mut blocked_through = vec![0; ranges.len()];
    let mut component = 0;
    while let Some(&(_, mut upper, mut first)) = intervals.get(component) {
        let mut last = first;
        component += 1;
        while let Some(&(lower, end, index)) = intervals.get(component) {
            if lower >= upper {
                break;
            }
            upper = upper.max(end);
            first = first.min(index);
            last = last.max(index);
            component += 1;
        }
        blocked_through[first] = blocked_through[first].max(last);
    }

    let mut groups = Vec::new();
    let mut blocked = 0;
    let mut total = 0_u128;
    for (index, (&weight, through)) in weights.iter().zip(blocked_through).enumerate() {
        total += u128::from(weight.max(1));
        blocked = blocked.max(through);
        if index >= blocked {
            groups.push((index + 1, total));
        }
    }
    let parts = parts.min(groups.len());
    let mut ends = Vec::with_capacity(parts);
    let mut start = 0;
    let mut consumed = 0;
    for remaining in (2..=parts).rev() {
        let limit = groups.len() - remaining;
        let target = consumed + (total - consumed).div_ceil(remaining as u128);
        let selected = start + groups[start..limit].partition_point(|&(_, weight)| weight < target);
        let (end, weight) = groups[selected];
        ends.push(end);
        start = selected + 1;
        consumed = weight;
    }
    ends.push(ranges.len());
    ends
}

fn point_range(tablet: TabletId, key: &[u8], version: u64) -> crate::kv::Range {
    let (start, end) = storage::sstable::row_point_bounds(tablet, key, version);
    crate::kv::Range {
        start: Bound::Included(start),
        end: Bound::Excluded(end),
    }
}

#[derive(Default, PartialEq)]
struct TabletRoot {
    coverage: Option<TabletPublication>,
    backfill: Option<Backfill>,
}

impl TabletRoot {
    fn encode(&self) -> [u8; 32] {
        let mut bytes = [0; 32];
        if let Some(root) = self.coverage {
            bytes[..8].copy_from_slice(&root.through.to_be_bytes());
            bytes[8..16].copy_from_slice(&root.replay_lsn.to_be_bytes());
        }
        if let Some(backfill) = self.backfill {
            bytes[16..].copy_from_slice(&backfill.encode());
        }
        bytes
    }

    fn decode(tablet: TabletId, value: &[u8]) -> Result<Self, Error> {
        let bytes: &[u8; 32] = value.try_into().map_err(|_| Error::Corrupt)?;
        let through = u64::from_be_bytes(bytes[..8].try_into().unwrap());
        let replay_lsn = u64::from_be_bytes(bytes[8..16].try_into().unwrap());
        let coverage = match (through, replay_lsn) {
            (0, 0) => None,
            (0, _) | (_, 0) => return Err(Error::Corrupt),
            _ => Some(TabletPublication { tablet, from_exclusive: 0, through, replay_lsn }),
        };
        let backfill = Backfill::decode(bytes[16..].try_into().unwrap())?;
        Ok(Self { coverage, backfill })
    }
}
