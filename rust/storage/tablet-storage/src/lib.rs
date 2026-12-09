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

#[cfg(feature = "cxx-bridge")]
mod bridge;
mod backfill_log;
mod committed_scan;
mod fork;
pub use backfill_log::{BackfillAttempt, BackfillBuild, BackfillSource};
pub mod frozen_sstable;
mod history;
mod image;
pub mod macro_block;
mod major_sum;
pub use major_sum::{MajorColumnSum, MajorSumBuild};
pub mod index_read;
mod publication;
mod verification;
pub use verification::{IndexCheck, IndexColumn, IndexVerification, RowDigest};
mod sequence;
mod disk_rows;
pub mod row_merge;
pub mod sstable;
pub mod sstable_manifest;
pub mod table_set;
pub use publication::{Backfill, FlushOutcome, TabletRestorePoint};

use std::{
    cmp::Ordering,
    collections::BTreeSet,
    hash::{DefaultHasher, Hash, Hasher},
    num::NonZeroUsize,
    ops::Bound,
    path::Path,
    sync::{Arc, Mutex},
};

use transaction::{
    CommitProgress, EffectCommit, Engine, FrozenTabletData, Isolation, PointChange, ScanRange,
    StorageEffect, TabletFreezeBoundary, TabletId, TabletPublication, VisibleVersion,
};

#[derive(Debug)]
pub enum Error {
    Store(kv::Error),
    Sstable(sstable::Error),
    Manifest(sstable_manifest::Error),
    Transaction(transaction::Error),
    CommitUnknown(Box<Error>),
    InvalidTablet,
    UnregisteredTablet(TabletId),
    StaleRoot,
    CutoffPending,
    InvalidExport,
    DeadlineExpired,
    Transfer(std::io::Error),
    UnsupportedRow,
    Corrupt,
}

impl From<kv::Error> for Error {
    fn from(error: kv::Error) -> Self {
        Self::Store(error)
    }
}

impl From<sstable::Error> for Error {
    fn from(error: sstable::Error) -> Self {
        Self::Sstable(error)
    }
}

impl From<sstable_manifest::Error> for Error {
    fn from(error: sstable_manifest::Error) -> Self {
        match error {
            sstable_manifest::Error::Stale => Self::StaleRoot,
            sstable_manifest::Error::CommitUnknown(error) => {
                Self::CommitUnknown(Box::new(Self::Manifest(*error)))
            }
            error => Self::Manifest(error),
        }
    }
}

/// Largest logical row that leaves room for its physical record tag.
pub const MAX_ROW_BYTES: usize = kv::MAX_VALUE_SIZE - 1;

// A wide encoded key can appear in both the row and its macroblock index.
const TABLE_BLOCK_BYTES: u64 = (2 * kv::MAX_KEY_SIZE + 2 * storage_io::HEADER_PAGE_SIZE) as u64;

pub struct TabletStore {
    store: kv::Store,
    tables: sstable_manifest::Store,
    publishers: [Mutex<()>; 64],
    sequence_reservations: [Mutex<()>; 64],
    history_next_after: Mutex<Option<TabletId>>,
    backfill_writers: Mutex<BTreeSet<TabletId>>,
    major_sum_build: Mutex<Option<MajorSumBuild>>,
}

/// A durable installation paired with the export that authorized it.
pub struct InstalledFlush {
    coverage: TabletPublication,
    boundary: TabletFreezeBoundary,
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
        engine
            .evict_published_tablet_rows(&self.boundary, self.coverage, budget)
            .map_err(Error::Transaction)
    }
}

/// Pins a consistent view of the physical rows and their coverage.
pub struct PhysicalTablet {
    snapshot: kv::Snapshot,
    tables: Vec<Arc<sstable::Sstable>>,
    tablet: TabletId,
    coverage: Option<TabletPublication>,
    history_floor: u64,
    backfill: Option<Backfill>,
    attempt: Option<BackfillAttempt>,
}

/// A read pins the physical generation and the matching transaction lease together.
pub struct TabletRead {
    physical: PhysicalTablet,
    overlay: transaction::PhysicalReadLease,
    version: u64,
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
        self.after < version && version <= self.through
    }
}

pub struct BlockSampleScan {
    read: Arc<TabletRead>,
    window: ScanWindow,
    ranges: Vec<BlockSampleRange>,
    current: Option<BlockSampleRange>,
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
            let Some(mut range) = self.current.take().or_else(|| self.ranges.pop()) else {
                break;
            };
            let mut resume = None;
            for entry in self.read.scan_in_window(ScanRange {
                lower: range.lower.as_ref().map(Vec::as_slice),
                upper: range.upper.as_ref().map(Vec::as_slice),
                reverse: self.reverse,
                limit,
            }, self.window)? {
                let (key, value) = entry?;
                row(&key, value);
                limit -= 1;
                if limit == 0 {
                    resume = Some(key);
                }
            }
            if let Some(key) = resume {
                if self.reverse {
                    range.upper = Bound::Excluded(key);
                } else {
                    range.lower = Bound::Excluded(key);
                }
                self.current = Some(range);
            }
        }
        Ok(())
    }
}

impl TabletRead {
    pub fn overlay(&self) -> &transaction::PhysicalReadLease {
        &self.overlay
    }

    /// Resolve point reads in request order against the pinned transaction and root.
    pub fn get_many(&self, keys: &[&[u8]]) -> Result<Vec<Option<VisibleRow>>, Error> {
        let Some(changes) = self
            .overlay
            .read_live_changes(keys)
            .map_err(Error::Transaction)?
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
                .and_then(PhysicalRow::into_visible));
        };
        let value = if change.is_delta {
            // Disk versions are committed, so an own-write delta can use
            // any visible base, and a committed delta needs an older SCN.
            let upper = change.base_version.checked_sub(1).unwrap_or(self.version);
            let base = self
                .physical_row(key, upper)?
                .and_then(PhysicalRow::into_visible)
                .ok_or(Error::Transaction(
                    transaction::Error::PhysicalMergeRequired,
                ))?;
            Some(Arc::from(
                transaction::apply_column_delta(
                    &base.value,
                    change.value.as_deref().ok_or(Error::InvalidExport)?,
                )
                .map_err(Error::Transaction)?,
            ))
        } else {
            change.value.map(Arc::from)
        };
        Ok(value.map(|value| VisibleRow {
            version: change.version,
            value,
        }))
    }

    /// Merge the pinned tablet's committed keys and paged MVCC changes.
    /// The limit counts visible rows, excluding tombstones.
    pub fn scan<'a>(&'a self, range: ScanRange<'_>) -> Result<TabletScan<'a>, Error> {
        self.scan_in_scope(range, ScanScope::All)
    }

    pub fn scan_in_scope<'a>(&'a self, range: ScanRange<'_>, scope: ScanScope) -> Result<TabletScan<'a>, Error> {
        self.scan_in_window(range, self.scan_window(scope)?)
    }

    fn scan_window(&self, scope: ScanScope) -> Result<ScanWindow, Error> {
        let mut window = ScanWindow {
            after: 0,
            through: self.physical.published_through().min(self.version),
            base_only: false,
        };
        match scope {
            ScanScope::All => (),
            ScanScope::Base => {
                window.base_only = true;
                window.through = window.through.min(self.physical.major_baseline()?.unwrap_or(0));
            }
            ScanScope::Incremental => window.after = self.physical.major_baseline()?.unwrap_or(0),
        }
        Ok(window)
    }

    fn scan_in_window<'a>(&'a self, range: ScanRange<'_>, window: ScanWindow) -> Result<TabletScan<'a>, Error> {
        let live = self
            .overlay
            .read_live_changes(&[])
            .map_err(Error::Transaction)?
            .is_some();
        let bounds = self.physical.key_range(range.lower, range.upper);
        let disk = self.physical.disk_rows(bounds, range.reverse)?;
        Ok(TabletScan {
            read: self,
            window,
            disk: disk.peekable(),
            lower: range.lower.map(<[u8]>::to_vec),
            upper: range.upper.map(<[u8]>::to_vec),
            reverse: range.reverse,
            limit: range.limit,
            disk_row: None,
            disk_done: window.through <= window.after,
            overlay_done: window.base_only,
            done: !live,
            overlay: Vec::new().into_iter().peekable(),
            resume: None,
            returned: 0,
        })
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
        let mut scan = self.scan(ScanRange {
            lower,
            upper,
            reverse: false,
            limit: usize::MAX,
        })?;
        let mut rows = 0;
        while let Some(candidate) = scan.next_change()? {
            let present = match candidate.change.as_ref() {
                Some(change) => self.resolve_presence(&candidate.key, change)?,
                None => candidate.disk.is_some_and(|row| matches!(row.data, FrozenTabletData::Value(_))),
            };
            if present {
                if rows == row_budget {
                    return Ok((rows, false));
                }
                rows += 1;
            }
        }
        Ok((rows, true))
    }

    fn resolve_presence(&self, key: &[u8], change: &PointChange) -> Result<bool, Error> {
        if change.is_delta {
            let version = change.base_version.checked_sub(1).unwrap_or(self.version);
            if !self.physical.has_row_at(key, version.min(self.version))? {
                return Err(Error::Transaction(transaction::Error::PhysicalMergeRequired));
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
        let mut leaves: Box<dyn Iterator<Item = Result<Vec<u8>, Error>> + '_> =
            if window.through <= window.after {
                Box::new(std::iter::empty())
            } else {
                let bounds = self.physical.key_range(lower, upper);
                let keep = move |key: &[u8]| {
                    key_version(key).map_or(true, |version| window.contains(version))
                };
                if self.physical.tables.is_empty() {
                    Box::new(self.physical.snapshot.leaf_starts_where(bounds, keep)?.map(|key| key.map_err(Error::from)))
                } else {
                    let estimate = self.physical.native_estimate(&bounds, keep)?;
                    let start = bounds.start.as_ref().map(Vec::as_slice);
                    let end = bounds.end.as_ref().map(Vec::as_slice);
                    let keys = estimate.split_keys.into_iter().filter(|key| {
                        std::ops::RangeBounds::<[u8]>::contains(&(start, end), key.as_slice())
                    }).collect::<Vec<_>>();
                    Box::new(keys.into_iter().map(Ok))
                }
            };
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
                    let key = match encoded.and_then(|encoded| decode_key(&encoded)) {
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
    pub fn physical_row(
        &self,
        key: &[u8],
        upper_version: u64,
    ) -> Result<Option<PhysicalRow>, Error> {
        self.physical.get(key, upper_version.min(self.version))
    }
}

pub struct TabletScan<'a> {
    read: &'a TabletRead,
    window: ScanWindow,
    disk: std::iter::Peekable<disk_rows::Rows<'a>>,
    lower: Bound<Vec<u8>>,
    upper: Bound<Vec<u8>>,
    reverse: bool,
    limit: usize,
    disk_row: Option<PhysicalRow>,
    disk_done: bool,
    overlay_done: bool,
    done: bool,
    overlay: std::iter::Peekable<std::vec::IntoIter<(Vec<u8>, PointChange)>>,
    resume: Option<Vec<u8>>,
    returned: usize,
}

struct ScanCandidate {
    key: Vec<u8>,
    disk: Option<PhysicalRow>,
    change: Option<PointChange>,
}

impl TabletScan<'_> {
    fn advance_disk(&mut self) -> Result<(), Error> {
        if self.disk_done || self.disk_row.is_some() {
            return Ok(());
        }
        while let Some(row) = self.disk.next().transpose()? {
            if !self.window.contains(row.version) {
                continue;
            }
            // Select the latest eligible version of this key in either
            // traversal direction before merging it with the memtable.
            let mut latest = row;
            while self.disk.peek().is_some_and(|next| {
                next.as_ref().is_ok_and(|next| next.key == latest.key)
            }) {
                let row = self.disk.next().unwrap()?;
                if row.version > latest.version && self.window.contains(row.version) {
                    latest = row;
                }
            }
            self.disk_row = Some(latest);
            return Ok(());
        }
        self.disk_done = true;
        Ok(())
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
            .overlay
            .scan_point_changes(range)
            .map_err(Error::Transaction)?;
        self.overlay_done = page.len() < PAGE_ROWS;
        self.resume = page.last().map(|(key, _)| key.clone());
        self.overlay = page.into_iter().peekable();
        Ok(())
    }

    fn next_change(&mut self) -> Result<Option<ScanCandidate>, Error> {
        if self.done {
            return Ok(None);
        }
        loop {
            self.advance_disk()?;
            self.load_overlay()?;
            let order = match (self.disk_row.as_ref(), self.overlay.peek()) {
                (Some(disk), Some((memory, _))) => {
                    let order = disk.key.cmp(memory);
                    if self.reverse {
                        order.reverse()
                    } else {
                        order
                    }
                }
                (Some(_), None) => Ordering::Less,
                (None, Some(_)) => Ordering::Greater,
                (None, None) => {
                    self.done = true;
                    return Ok(None);
                }
            };
            let disk = if order != Ordering::Greater { self.disk_row.take() } else { None };
            let (key, change) = if order == Ordering::Less {
                (disk.as_ref().unwrap().key.clone(), None)
            } else {
                let (key, change) = self.overlay.next().unwrap();
                (key, Some(change))
            };
            if matches!(change.as_ref().map(|change| change.version),
                Some(VisibleVersion::Committed { version }) if version <= self.window.after)
            {
                continue;
            }
            return Ok(Some(ScanCandidate { key, disk, change }));
        }
    }

    fn next_row(&mut self) -> Result<Option<(Vec<u8>, VisibleRow)>, Error> {
        while self.returned < self.limit {
            let Some(ScanCandidate { key, disk, change }) = self.next_change()? else {
                return Ok(None);
            };
            let row = match change {
                Some(change) => self.read.resolve(&key, Some(change))?,
                None => disk.and_then(PhysicalRow::into_visible),
            };
            if let Some(row) = row {
                self.returned += 1;
                return Ok(Some((key, row)));
            }
        }
        Ok(None)
    }
}

impl Iterator for TabletScan<'_> {
    type Item = Result<(Vec<u8>, VisibleRow), Error>;

    fn next(&mut self) -> Option<Self::Item> {
        if self.done {
            return None;
        }
        let result = self.next_row().transpose();
        self.done = !matches!(result, Some(Ok(_)));
        result
    }
}

#[derive(Debug, PartialEq, Eq)]
pub struct PhysicalRow {
    pub key: Vec<u8>,
    pub version: u64,
    pub data: FrozenTabletData,
}

impl PhysicalRow {
    fn into_visible(self) -> Option<VisibleRow> {
        match self.data {
            FrozenTabletData::Value(value) => Some(VisibleRow {
                version: VisibleVersion::Committed {
                    version: self.version,
                },
                value,
            }),
            _ => None,
        }
    }
}

#[derive(Debug, PartialEq, Eq)]
pub struct VisibleRow {
    pub version: VisibleVersion,
    pub value: Arc<[u8]>,
}

impl TabletStore {
    fn commit_storage_effect(
        &self,
        engine: &Arc<Engine>,
        deadline: std::time::Instant,
        effect: StorageEffect<&[u8]>,
        install: impl FnOnce(&EffectCommit) -> Result<(), Error>,
    ) -> Result<(), Error> {
        let tx = engine.begin_for_client_until(Isolation::ReadCommitted, false, deadline, 0, false)
            .map_err(Error::Transaction)?;
        if let Err(error) = engine.stage_storage_effect(&tx, effect) {
            let _ = engine.abort(&tx);
            return Err(Error::Transaction(error));
        }
        let CommitProgress::Install(commit) = engine.commit_with_storage(&tx).map_err(Error::Transaction)? else {
            return Err(Error::Corrupt);
        };
        // If installation fails, dropping the receipt fences further commits.
        install(&commit).map_err(|error| Error::CommitUnknown(Box::new(error)))?;
        commit.publish().map_err(|error| Error::CommitUnknown(Box::new(Error::Transaction(error))))?;
        Ok(())
    }

    pub fn open(directory: impl AsRef<Path>) -> Result<Self, Error> {
        let directory = directory.as_ref();
        let store = kv::Store::open(directory)?;
        let tables = sstable_manifest::Store::open(
            store.clone(),
            &directory.join("sstables"),
            storage_io::BlockConfig {
                block_size: TABLE_BLOCK_BYTES,
                initial_size: storage_io::FileSize::Bytes(2 * TABLE_BLOCK_BYTES),
                direct_io: false,
                punch_holes: true,
            },
            storage_io::SpaceBudget::default(),
        )?;
        Ok(Self {
            store,
            tables,
            publishers: std::array::from_fn(|_| Mutex::new(())),
            sequence_reservations: std::array::from_fn(|_| Mutex::new(())),
            history_next_after: Mutex::new(None),
            backfill_writers: Mutex::new(BTreeSet::new()),
            major_sum_build: Mutex::new(None),
        })
    }

    pub fn is_empty(&self) -> Result<bool, Error> {
        Ok(self.store.snapshot()?.scan(kv::Range::all())?.next_key().transpose()?.is_none())
    }

    /// Select this store as the physical owner before admitting operations.
    /// Replaying the same creation preserves any published coverage.
    pub fn register(&self, tablet: TabletId) -> Result<(), Error> {
        self.register_batch(&[tablet])
    }

    /// Publish a group of empty tablet roots together and preserve roots already installed.
    pub fn register_batch(&self, tablets: &[TabletId]) -> Result<(), Error> {
        self.register_roots(tablets, None)
    }

    fn register_roots(
        &self,
        tablets: &[TabletId],
        backfill: Option<Backfill>,
    ) -> Result<(), Error> {
        let _guards = self.lock_publishers(tablets.iter().copied())?;
        let mut write = self.store.begin()?;
        for &tablet in tablets {
            let key = prefix(0, tablet);
            if write.get(&prefix(5, tablet))?.is_some() {
                return Err(Error::StaleRoot);
            }
            match write.get(&key)? {
                Some(root) => {
                    let root = TabletRoot::decode(tablet, &root)?;
                    if backfill.is_some() && root.backfill.is_none() {
                        return Err(Error::StaleRoot);
                    }
                }
                None => {
                    let root = TabletRoot { coverage: None, backfill };
                    write.put(&key, &root.encode())?;
                }
            }
        }
        write.commit()?;
        Ok(())
    }

    /// Validate all required roots from one durable view before recovery admits reads.
    pub fn validate_recovery(&self, recovery: &mut transaction::Recovery) -> Result<(), Error> {
        let snapshot = self.store.snapshot()?;
        let mut installed = Vec::new();
        for tablet in recovery.required_physical_tablets() {
            if let Some(root) = snapshot.get(&prefix(0, tablet))? {
                installed.extend(TabletRoot::decode(tablet, &root)?.coverage);
            }
        }
        recovery
            .validate_physical_coverage(&installed)
            .map_err(Error::Transaction)
    }

    /// Make the checkpoint recoverable through every selectable tablet root.
    /// The caller serializes this with checkpoint selection and tablet deletion.
    pub fn prepare_checkpoint(&self, checkpoint: &transaction::Checkpoint) -> Result<(), Error> {
        if checkpoint.required_publications().is_empty() || self.recovery_roots_cover(checkpoint)? {
            return Ok(self.tables.reclaim_superseded()?);
        }

        // A metadata commit advances the fallback to a root that already has
        // the required data. An empty KV transaction does not rotate the roots.
        const CHECKPOINT_FENCE_KEY: &[u8] = &[11];
        let mut write = self.store.begin()?;
        write.put(CHECKPOINT_FENCE_KEY, &checkpoint.replay_lsn().to_be_bytes())?;
        write.commit()?;
        if !self.recovery_roots_cover(checkpoint)? {
            return Err(Error::Transaction(transaction::Error::PhysicalMergeRequired));
        }
        Ok(self.tables.reclaim_superseded()?)
    }

    fn recovery_roots_cover(&self, checkpoint: &transaction::Checkpoint) -> Result<bool, Error> {
        let (current, fallback) = self.store.recovery_snapshots()?;
        let covers = |snapshot: &kv::Snapshot| -> Result<bool, Error> {
            for &required in checkpoint.required_publications() {
                let Some(root) = snapshot.get(&prefix(0, required.tablet))? else {
                    return Ok(false);
                };
                let installed = TabletRoot::decode(required.tablet, &root)?.coverage;
                if !installed.is_some_and(|installed| installed.covers(required)) {
                    return Ok(false);
                }
            }
            Ok(true)
        };
        if !covers(&current)? {
            return Err(Error::Transaction(transaction::Error::PhysicalMergeRequired));
        }
        fallback.as_ref().map_or(Ok(true), covers)
    }

    pub fn pin(&self, tablet: TabletId) -> Result<PhysicalTablet, Error> {
        let snapshot = self.tables.snapshot()?;
        Self::pin_root(&snapshot, tablet)
    }

    pub fn pin_all(&self) -> Result<Vec<PhysicalTablet>, Error> {
        let snapshot = self.tables.snapshot()?;
        snapshot.metadata()
            .scan(kv::Range::prefix(&[0]))?
            .map(|record| {
                let (key, _) = record?;
                let id = key[1..].try_into().map_err(|_| Error::Corrupt)?;
                Self::pin_root(&snapshot, TabletId(u64::from_be_bytes(id)))
            })
            .collect()
    }

    fn pin_root(
        manifest: &sstable_manifest::Snapshot,
        tablet: TabletId,
    ) -> Result<PhysicalTablet, Error> {
        let snapshot = manifest.metadata().pin_same_root()?;
        let root = snapshot.get(&prefix(0, tablet))?.ok_or(Error::UnregisteredTablet(tablet))?;
        let tables = manifest.tables(tablet)?;
        let TabletRoot { coverage, backfill } = TabletRoot::decode(tablet, &root)?;
        let history_floor = history::read_floor(&snapshot, tablet)?;
        if history_floor > coverage.map_or(0, |root| root.through) {
            return Err(Error::Corrupt);
        }
        if backfill.is_some_and(|state| !state.matches_root(coverage, history_floor)) {
            return Err(Error::Corrupt);
        }
        let attempt = if let Some(Backfill::Pending(source)) = backfill {
            snapshot.get(&prefix(6, tablet))?.map(|bytes| {
                let (attempt, rest) = BackfillAttempt::decode(&bytes)?;
                if !rest.is_empty() || attempt.tablet != tablet || attempt.source != source {
                    return Err(Error::Corrupt);
                }
                Ok(attempt)
            }).transpose()?
        } else {
            None
        };
        Ok(PhysicalTablet {
            snapshot,
            tables,
            tablet,
            coverage,
            history_floor,
            backfill,
            attempt,
        })
    }

    /// Probe committed storage and pass the same physical coverage to the
    /// transaction engine's insert admission. The lease stays live through admission.
    pub fn insert_batch(
        &self,
        engine: &transaction::Engine,
        tx: &transaction::Transaction,
        statement: &transaction::Statement,
        target: transaction::WriteTarget,
        mutations: &[transaction::Mutation<'_>],
    ) -> Result<(), Error> {
        let snapshot = engine.statement_snapshot(statement).map_err(Error::Transaction)?;
        self.with_insert_base(&snapshot, target.tablet, mutations, |base| {
            engine.insert_statement_batch(tx, statement, target, mutations, base)
        })?.map_err(Error::Transaction)
    }

    pub fn with_insert_base<R>(
        &self,
        snapshot: &transaction::Snapshot,
        tablet: TabletId,
        mutations: &[transaction::Mutation<'_>],
        insert: impl FnOnce(transaction::InsertBase<'_>) -> R,
    ) -> Result<R, Error> {
        let read = self.pin_read(tablet, snapshot)?;
        let rows: Vec<_> = mutations
            .iter()
            .map(|row| {
                let present = read
                    .physical_row(row.key(), snapshot.version())?
                    .and_then(PhysicalRow::into_visible)
                    .is_some();
                Ok(if present {
                    transaction::BaseRow::Present
                } else {
                    transaction::BaseRow::Absent
                })
            })
            .collect::<Result<_, Error>>()?;
        let physical_through = read
            .physical
            .coverage
            .map_or(0, |root| root.through)
            .min(snapshot.version());
        Ok(insert(transaction::InsertBase {
            upper_version: 0,
            physical_after: 0,
            physical_through,
            rows: &rows,
        }))
    }

    /// Reacquire a root when a publication made it stale during lease acquisition.
    pub fn pin_read(
        &self,
        tablet: TabletId,
        snapshot: &transaction::Snapshot,
    ) -> Result<TabletRead, Error> {
        let mut physical = self.pin(tablet)?;
        loop {
            match physical.pin_overlay(snapshot) {
                Ok(overlay) => {
                    return Ok(TabletRead {
                        physical,
                        overlay,
                        version: snapshot.version(),
                    });
                }
                Err(Error::Transaction(transaction::Error::PhysicalMergeRequired)) => {
                    let current = self.pin(tablet)?;
                    if current.coverage == physical.coverage {
                        return Err(Error::Transaction(
                            transaction::Error::PhysicalMergeRequired,
                        ));
                    }
                    physical = current;
                }
                Err(error) => return Err(error),
            }
        }
    }
}

impl PhysicalTablet {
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
            let (key, _) = decode_key(&encoded)?;
            if previous.as_ref() == Some(&key)
                || matches!(lower, Bound::Included(bound) | Bound::Excluded(bound) if key.as_slice() <= bound)
                || matches!(upper, Bound::Included(bound) | Bound::Excluded(bound) if key.as_slice() >= bound)
            {
                continue;
            }
            if let Some(PhysicalRow { data: FrozenTabletData::Value(value), .. }) =
                self.read_version_at(&key, self.published_through())?
            {
                split_rows.push(transaction::project_column_row(&value, &key_columns)
                    .map_err(Error::Transaction)?);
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
            .map_err(Error::Transaction)
    }

    fn published_through(&self) -> u64 {
        self.coverage.map_or(0, |root| root.through)
    }

    pub fn get(&self, key: &[u8], version: u64) -> Result<Option<PhysicalRow>, Error> {
        self.check_history(version)?;
        self.read_version_at(key, version.min(self.published_through()))
    }

    fn read_version_at(&self, key: &[u8], upper: u64) -> Result<Option<PhysicalRow>, Error> {
        if upper == 0 {
            return Ok(None);
        }
        self.disk_rows(point_range(self.tablet, key, upper), false)?.next().transpose()
    }

    fn has_row_at(&self, key: &[u8], version: u64) -> Result<bool, Error> {
        self.check_history(version)?;
        Ok(self.read_version_at(key, version.min(self.published_through()))?
            .is_some_and(|row| matches!(row.data, FrozenTabletData::Value(_))))
    }

    fn check_history(&self, version: u64) -> Result<(), Error> {
        if version < self.history_floor {
            Err(Error::Transaction(transaction::Error::SnapshotExpired))
        } else {
            Ok(())
        }
    }

    /// Streams physical versions in key order and descending version order.
    pub fn versions(&self) -> Result<impl Iterator<Item = Result<PhysicalRow, Error>> + '_, Error> {
        self.versions_in(Bound::Unbounded, Bound::Unbounded)
    }

    pub fn versions_in(
        &self,
        lower: Bound<&[u8]>,
        upper: Bound<&[u8]>,
    ) -> Result<impl Iterator<Item = Result<PhysicalRow, Error>> + '_, Error> {
        self.versions_at(lower, upper, self.published_through())
    }

    fn versions_at(
        &self,
        lower: Bound<&[u8]>,
        upper: Bound<&[u8]>,
        through: u64,
    ) -> Result<impl Iterator<Item = Result<PhysicalRow, Error>> + '_, Error> {
        Ok(self.disk_rows(self.key_range(lower, upper), false)?.filter(move |row| {
            row.as_ref().map_or(true, |row| row.version <= through)
        }))
    }

    fn key_range(&self, lower: Bound<&[u8]>, upper: Bound<&[u8]>) -> kv::Range {
        let mut range = kv::Range::prefix(&prefix(1, self.tablet));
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

fn scan_task_ends(ranges: &[kv::Range], weights: &[u64], parts: usize) -> Vec<usize> {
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

fn prefix(kind: u8, tablet: TabletId) -> [u8; 9] {
    let mut key = [kind; 9];
    key[1..].copy_from_slice(&tablet.0.to_be_bytes());
    key
}

fn row_prefix(tablet: TabletId, row: &[u8]) -> Vec<u8> {
    let mut key = prefix(1, tablet).to_vec();
    for &byte in row {
        key.push(byte);
        if byte == 0 {
            key.push(255);
        }
    }
    key.extend_from_slice(&[0, 0]);
    key
}

fn point_range(tablet: TabletId, key: &[u8], version: u64) -> kv::Range {
    let mut start = row_prefix(tablet, key);
    let end = Bound::Excluded(row_end(tablet, key));
    start.extend_from_slice(&(!version).to_be_bytes());
    kv::Range {
        start: Bound::Included(start),
        end,
    }
}

fn row_end(tablet: TabletId, row: &[u8]) -> Vec<u8> {
    let mut end = row_prefix(tablet, row);
    *end.last_mut().unwrap() = 1;
    end
}

#[derive(Default)]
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

fn key_version(encoded: &[u8]) -> Result<u64, Error> {
    if encoded.len() < 19 {
        return Err(Error::Corrupt);
    }
    Ok(!u64::from_be_bytes(*encoded.last_chunk().unwrap()))
}

fn decode_key(key: &[u8]) -> Result<(Vec<u8>, u64), Error> {
    let mut encoded_key = key.get(9..).ok_or(Error::Corrupt)?.iter();
    let mut key = Vec::new();
    loop {
        match encoded_key.next().copied() {
            Some(0) => match encoded_key.next().copied() {
                Some(0) => break,
                Some(255) => key.push(0),
                _ => return Err(Error::Corrupt),
            },
            Some(byte) => key.push(byte),
            None => return Err(Error::Corrupt),
        }
    }
    let version = !u64::from_be_bytes(
        encoded_key
            .as_slice()
            .try_into()
            .map_err(|_| Error::Corrupt)?,
    );
    Ok((key, version))
}

fn decode_row(record: kv::Result<kv::Record>) -> Result<PhysicalRow, Error> {
    let (encoded, value) = record?;
    let (key, version) = decode_key(&encoded)?;
    let data = match value.split_first() {
        Some((0, payload)) => FrozenTabletData::Value(Arc::from(payload)),
        Some((1, payload)) => FrozenTabletData::Delete(Arc::from(payload)),
        _ => return Err(Error::Corrupt),
    };
    Ok(PhysicalRow { key, version, data })
}

#[cfg(test)]
mod tests;
