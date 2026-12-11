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

use std::{
    cmp::Reverse,
    collections::{BTreeMap, BTreeSet, HashMap},
    hash::{BuildHasher, BuildHasherDefault, DefaultHasher},
    num::NonZeroUsize,
    ops::{
        Bound,
        Bound::{Excluded, Included, Unbounded},
        Deref, DerefMut,
    },
    ptr::NonNull,
    sync::{
        Arc, Mutex, MutexGuard, RwLock, TryLockError,
        atomic::{AtomicUsize, Ordering},
    },
};

mod image;
pub(crate) use image::ResidentImage;

use crate::txn::{Error, Outcome, ReadView, Result, ScanPageBorrow, TransactionDirectory, TxId, TxVisibility};

/// The payload of a row version.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RowData<T> {
    /// A complete row.
    Value(T),
    /// Assigned columns. Omitted columns inherit from earlier visible versions.
    Delta(T),
    /// A deletion with optional lossless storage rowkey bytes.
    Delete(Option<T>),
}

impl<T> RowData<T> {
    pub(crate) fn map<U>(self, f: impl FnOnce(T) -> U) -> RowData<U> {
        match self {
            Self::Value(value) => RowData::Value(f(value)),
            Self::Delta(value) => RowData::Delta(f(value)),
            Self::Delete(row_key) => RowData::Delete(row_key.map(f)),
        }
    }

    pub(crate) fn value(self) -> Option<T> {
        match self {
            Self::Value(value) => Some(value),
            Self::Delta(_) | Self::Delete(_) => None,
        }
    }

    pub(crate) fn is_present(&self) -> bool {
        !matches!(self, Self::Delete(_))
    }

    pub(crate) fn payload(self) -> Option<T> {
        match self {
            Self::Value(value) | Self::Delta(value) => Some(value),
            Self::Delete(row_key) => row_key,
        }
    }
}

impl<T: Deref> RowData<T> {
    pub(crate) fn as_deref(&self) -> RowData<&T::Target> {
        match self {
            Self::Value(value) => RowData::Value(value),
            Self::Delta(value) => RowData::Delta(value),
            Self::Delete(row_key) => RowData::Delete(row_key.as_deref()),
        }
    }
}

/// Typed DML asserts whether the key existed before the mutation. A
/// before-image uses the caller's row encoding.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Dml<T> {
    Insert,
    Update { before: T },
    /// A column-ID delta paired with a complete column-ID row before the update.
    UpdateColumns { before: T },
    Delete { before: T },
}

impl<T> Dml<T> {
    pub(crate) fn map<U>(self, f: impl FnOnce(T) -> U) -> Dml<U> {
        match self {
            Self::Insert => Dml::Insert,
            Self::Update { before } => Dml::Update { before: f(before) },
            Self::UpdateColumns { before } => Dml::UpdateColumns { before: f(before) },
            Self::Delete { before } => Dml::Delete { before: f(before) },
        }
    }
}

#[derive(Clone, Copy, Debug)]
pub struct Mutation<'a> {
    /// The ordered key used for comparison and conflict detection.
    pub(crate) key: &'a [u8],
    pub(crate) data: RowData<&'a [u8]>,
    pub(crate) dml: Option<Dml<&'a [u8]>>,
}

impl<'a> Mutation<'a> {
    pub fn key(&self) -> &'a [u8] {
        self.key
    }

    pub fn full_value(&self) -> Option<&'a [u8]> {
        self.data.value()
    }

    pub fn insert(key: &'a [u8], value: &'a [u8]) -> Self {
        Self {
            dml: Some(Dml::Insert),
            ..Self::put(key, value)
        }
    }

    pub fn update(key: &'a [u8], value: &'a [u8], before: &'a [u8]) -> Self {
        Self {
            dml: Some(Dml::Update { before }),
            ..Self::put(key, value)
        }
    }

    /// Update only the encoded columns in `delta`. The complete `before` image
    /// makes the update independently replayable after its base is flushed.
    pub fn update_columns(key: &'a [u8], delta: &'a [u8], before: &'a [u8]) -> Self {
        Self {
            dml: Some(Dml::UpdateColumns { before }),
            ..Self::put(key, delta)
        }
    }

    /// Update the assigned columns. The storage reader supplies inherited
    /// columns from earlier visible versions. The before image is for CDC.
    pub fn patch_columns(key: &'a [u8], delta: &'a [u8], before: &'a [u8]) -> Self {
        Self {
            key,
            data: RowData::Delta(delta),
            dml: Some(Dml::Update { before }),
        }
    }

    pub fn delete_row(key: &'a [u8], row_key: Option<&'a [u8]>, before: &'a [u8]) -> Self {
        Self {
            key,
            data: RowData::Delete(row_key),
            dml: Some(Dml::Delete { before }),
        }
    }

    pub fn put(key: &'a [u8], value: &'a [u8]) -> Self {
        Self {
            key,
            data: RowData::Value(value),
            dml: None,
        }
    }

    pub fn delete(key: &'a [u8]) -> Self {
        Self {
            key,
            data: RowData::Delete(None),
            dml: None,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct TabletId(pub u64);

pub struct ScanRange<'a> {
    pub lower: Bound<&'a [u8]>,
    pub upper: Bound<&'a [u8]>,
    pub reverse: bool,
    pub limit: usize,
}

impl ScanRange<'_> {
    pub(crate) fn is_empty(&self) -> Result<bool> {
        match (self.lower, self.upper) {
            (Bound::Included(lower) | Bound::Excluded(lower),
             Bound::Included(upper) | Bound::Excluded(upper)) if lower > upper => {
                Err(Error::InvalidBatch)
            }
            (Bound::Included(lower), Bound::Excluded(upper))
            | (Bound::Excluded(lower), Bound::Included(upper) | Bound::Excluded(upper)) => {
                Ok(lower == upper)
            }
            _ => Ok(false),
        }
    }
}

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

pub(crate) struct BorrowedScanPage {
    pub(crate) rows: Vec<BorrowedScanRow>,
    pub(crate) _borrow: ScanPageBorrow,
}

/// The page borrow prevents reclamation of every allocation referenced here.
pub(crate) struct BorrowedScanRow {
    key: NonNull<[u8]>,
    value: Option<BorrowedValue>,
    pub(crate) version: VisibleVersion,
    pub(crate) delta_base: Option<DeltaBase>,
}

enum BorrowedValue {
    Flat(NonNull<[u8]>),
    Materialized(Vec<u8>),
}

impl BorrowedScanRow {
    pub(crate) fn new(key: &[u8], image: Option<&ResidentImage>, version: VisibleVersion, projection: &[u32]) -> Self {
        let value = image.and_then(|image| {
            if let Some(flat) = image.flat_value() {
                Some(BorrowedValue::Flat(NonNull::from(flat.as_ref())))
            } else {
                image.patched_value(projection).map(BorrowedValue::Materialized)
            }
        });
        Self { key: NonNull::from(key), value, version, delta_base: None }
    }

    fn from_projected(key: &[u8], value: Vec<u8>, version: VisibleVersion, delta_base: Option<DeltaBase>) -> Self {
        Self {
            key: NonNull::from(key),
            value: Some(BorrowedValue::Materialized(value)),
            version,
            delta_base,
        }
    }

    pub(crate) fn key(&self) -> &[u8] {
        unsafe { self.key.as_ref() }
    }

    pub(crate) fn value(&self) -> Option<&[u8]> {
        match self.value.as_ref()? {
            BorrowedValue::Flat(value) => Some(unsafe { value.as_ref() }),
            BorrowedValue::Materialized(value) => Some(value),
        }
    }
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
pub struct PointChange<V = Vec<u8>> {
    /// A missing value is a visible deletion of this key.
    pub value: Option<V>,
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
pub(crate) struct DeltaBase {
    pub(crate) version: u64,
    pub(crate) sequence: u64,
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
        let data = match (mutation.dml, mutation.data) {
            (Some(Dml::UpdateColumns { before }), RowData::Value(delta)) => {
                ResidentImage::columns(before, delta, previous.map(|row| &mut row.data), retained.expect("column allocation tracker"))
            }
            (_, RowData::Delta(delta)) => ResidentImage::Flat(RowData::Delta(Arc::from(delta))),
            (Some(Dml::Update { .. }), data) => ResidentImage::replacement(
                data, previous.map(|row| &mut row.data), retained.expect("column allocation tracker"),
            ),
            _ => ResidentImage::Flat(mutation.data.map(Arc::from)),
        };
        Self {
            sequence, visibility, data,
            was_present: mutation.dml.map(|dml| !matches!(dml, Dml::Insert)),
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
    let ordered_entry = size_of::<(Arc<[u8]>, usize)>();
    let dense_entry = size_of::<(Arc<[u8]>, VersionChain)>();
    let chain_overhead = size_of::<Mutex<Versions>>() - size_of::<Version>();
    key.len() + arc_counters + ordered_entry + dense_entry + chain_overhead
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

fn materialize_visible_delta(delta: &[u8], older: &[Version], view: ReadView) -> Result<Vec<u8>> {
    let data = fold_delta(delta, older.iter().rev(), |version| {
        version.visibility.visible_version(version.sequence, view).is_some()
    })?;
    data.value().ok_or(Error::PhysicalMergeRequired)
}

fn visible_delta(
    row: &Version,
    version: VisibleVersion,
    older: std::slice::Iter<'_, Version>,
    view: ReadView,
    coverage: Option<crate::TabletPublication>,
    columns: &[u32],
) -> Result<(Vec<u8>, Option<DeltaBase>)> {
    let older = uncovered_versions(older, view, coverage);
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

fn uncovered_versions(
    older: std::slice::Iter<'_, Version>,
    view: ReadView,
    coverage: Option<crate::TabletPublication>,
) -> impl Iterator<Item = (&Version, VisibleVersion)> {
    older.rev()
        .filter_map(move |row| Some((row, row.visibility.visible_version(row.sequence, view)?)))
        .take_while(move |(row, version)| row.published_presence.is_none()
            && !coverage.is_some_and(|proof| proof.covers_version(*version)))
}

/// Identify a sparse change's physical predecessor boundary from the version chain.
fn presence_delta_base(
    row: &Version,
    version: VisibleVersion,
    older: &[Version],
    view: ReadView,
    coverage: Option<crate::TabletPublication>,
) -> Result<Option<DeltaBase>> {
    if row.data.delta().is_none() {
        return Ok(None);
    }
    let mut base = DeltaBase::new(version, row.sequence);
    for (row, version) in uncovered_versions(older.iter(), view, coverage) {
        if row.data.delta().is_none() {
            return if row.data.present() { Ok(None) } else { Err(Error::InvalidBatch) };
        }
        base = DeltaBase::new(version, row.sequence);
    }
    Ok(Some(base))
}

fn reserved_bytes(row: &Mutation<'_>) -> usize {
    size_of::<Version>() + match (row.dml, row.data) {
        // Shared allocations own their charges.
        (Some(Dml::Update { .. } | Dml::UpdateColumns { .. }), RowData::Value(_)) => 0,
        _ => row.data.payload().map_or(0, <[u8]>::len),
    }
}

fn committed_at(row: &Version) -> Option<u64> {
    match row.visibility.outcome() {
        Outcome::Committed { version } if !row.visibility.is_undone(row.sequence) => Some(version),
        _ => None,
    }
}

#[derive(Default)]
pub(crate) struct Rows {
    tablets: BTreeMap<TabletId, Arc<TabletIndex>>,
    pub(crate) retained_bytes: Arc<AtomicUsize>,
    reclaim_pass: Option<ReclaimPass>,
    committed_reclaim_remaining: BTreeMap<TabletId, (crate::TabletPublication, usize)>,
    scan_borrows: Arc<ScanBorrowTracker>,
}

#[derive(Default)]
pub(crate) struct ScanBorrowTracker {
    active: AtomicUsize,
    retired: Mutex<RetiredScanRows>,
}

#[derive(Default)]
struct RetiredScanRows {
    keys: Vec<Arc<[u8]>>,
    versions: Vec<Version>,
}

impl ScanBorrowTracker {
    pub(crate) fn acquire(&self) {
        self.active.fetch_add(1, Ordering::AcqRel);
    }

    pub(crate) fn release(&self) {
        if self.active.fetch_sub(1, Ordering::AcqRel) == 1 {
            let retired = {
                let mut retained = self.retired.lock().unwrap();
                if self.active.load(Ordering::Acquire) == 0 {
                    std::mem::take(&mut *retained)
                } else {
                    RetiredScanRows::default()
                }
            };
            drop(retired);
        }
    }

    fn is_borrowed(&self) -> bool {
        self.active.load(Ordering::Acquire) != 0
    }

    fn retire_key(&self, key: Arc<[u8]>) {
        if self.is_borrowed() {
            self.retired.lock().unwrap().keys.push(key);
        }
    }

    fn retire_versions(&self, versions: Vec<Version>) {
        if self.is_borrowed() {
            self.retired.lock().unwrap().versions.extend(versions);
        }
    }
}

type RowKey = (TabletId, Arc<[u8]>);

struct ReclaimPass {
    after: RowKey,
    through: RowKey,
}

/// A committed tablet row payload suitable for physical materialization.
#[derive(Debug, PartialEq, Eq)]
pub enum FrozenTabletData {
    Value(Arc<[u8]>),
    /// Assigned columns and the typed rowkey. The pinned storage root supplies the predecessor.
    Delta(Arc<[u8]>),
    /// Assigned columns and the typed rowkey. An older version in this export supplies missing fields.
    Sparse(Arc<[u8]>),
    /// The lossless storage rowkey of the deleted value.
    Delete(Arc<[u8]>),
}

impl FrozenTabletData {
    pub fn payload(&self) -> &[u8] {
        match self {
            Self::Value(value) | Self::Delta(value) | Self::Sparse(value) | Self::Delete(value) => value,
        }
    }
}

/// The MVCC identity stored alongside a frozen row's data.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FrozenRowVersion {
    Committed { version: u64 },
    Pending { transaction: TxId, sequence: u64 },
}

/// A tablet row with shared ownership of its immutable bytes.
#[derive(Debug, PartialEq, Eq)]
pub struct FrozenTabletRow {
    pub key: Arc<[u8]>,
    pub data: FrozenTabletData,
    /// Materialized image for the shadow row at the head of a sparse chain.
    pub shadow: Option<FrozenTabletData>,
    pub version: FrozenRowVersion,
    /// Net change across this freeze interval, attached only to the newest version.
    pub logical_row_delta: Option<i8>,
}

// Key ranges follow the ordered index. Whole-table estimates address the same
// version chains by slot, independent of key encoding and insertion order.
#[derive(Default)]
pub(crate) struct TabletIndex {
    rows: RwLock<TabletRows>,
    exports: AtomicUsize,
}

impl Deref for TabletIndex {
    type Target = RwLock<TabletRows>;
    fn deref(&self) -> &Self::Target { &self.rows }
}

#[derive(Default)]
pub(crate) struct TabletRows {
    writes_since_sample: std::sync::atomic::AtomicBool,
    by_key: BTreeMap<Arc<[u8]>, usize>,
    slots: Vec<(Arc<[u8]>, VersionChain)>,
}

impl TabletRows {
    fn get(&self, key: &[u8]) -> Option<&VersionChain> {
        Some(&self.slots[*self.by_key.get(key)?].1)
    }

    fn remove(&mut self, key: &[u8]) -> (Arc<[u8]>, VersionChain) {
        let slot = self.by_key.remove(key).unwrap();
        self.remove_slot(slot)
    }

    fn remove_slot(&mut self, slot: usize) -> (Arc<[u8]>, VersionChain) {
        let removed = self.slots.swap_remove(slot);
        if let Some((moved_key, _)) = self.slots.get(slot) {
            *self.by_key.get_mut(moved_key).unwrap() = slot;
        }
        if self.slots.len() >= 16 && self.slots.len() == self.slots.capacity() / 4 {
            self.slots.shrink_to_fit();
        }
        removed
    }

    pub(crate) fn unlink_reclaimed(&mut self, result: &mut CommittedReclaim) -> bool {
        result.empty_chains.reserve(result.empty_slots.len());
        for slot in result.empty_slots.drain(..) {
            let removed = self.remove_slot(slot);
            self.by_key.remove(&removed.0);
            result.empty_chains.push(removed);
        }
        self.slots.is_empty()
    }

    fn range<R: std::ops::RangeBounds<[u8]>>(
        &self, bounds: R,
    ) -> impl DoubleEndedIterator<Item = (&Arc<[u8]>, &VersionChain)> {
        self.by_key.range::<[u8], _>(bounds).map(|(key, &slot)| (key, &self.slots[slot].1))
    }
}

pub(crate) struct CommittedTabletExport {
    index: Arc<TabletIndex>,
    last: Arc<[u8]>,
    next: Option<Arc<[u8]>>,
}

impl Drop for CommittedTabletExport {
    fn drop(&mut self) {
        self.index.exports.fetch_sub(1, Ordering::Release);
    }
}

impl CommittedTabletExport {
    pub(crate) fn next_page(
        &mut self, lower: u64, through: u64, sparse: bool, max_keys: usize,
    ) -> Result<Option<TabletRowsExport>> {
        let Some(start) = self.next.take() else {
            return Ok(None);
        };
        let mut batch = Vec::with_capacity(max_keys);
        self.next = {
            let rows = self.index.read().unwrap();
            let mut keys = rows.range((Included(start.as_ref()), Included(self.last.as_ref())));
            batch.extend(keys.by_ref().take(max_keys).map(|(key, chain)| (Arc::clone(key), Arc::clone(chain))));
            keys.next().map(|(key, _)| Arc::clone(key))
        };
        let mut export = TabletRowsExport { rows: Vec::new(), logical_row_delta: Some(0) };
        Rows::freeze_row_chains(batch.iter().map(|(key, chain)| (key, chain)),
            lower, through, None, None, sparse, &mut export)?;
        Ok(Some(export))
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

pub(crate) enum BatchChains<'a> {
    One(VersionChain),
    Many(BTreeMap<&'a [u8], VersionChain>),
}

pub(crate) enum LockedChains<'a> {
    One(MutexGuard<'a, Versions>),
    Many(BTreeMap<&'a [u8], MutexGuard<'a, Versions>>),
}

impl BatchChains<'_> {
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
            Self::Many(chains) => chains.iter().map(|(&key, chain)| {
                acquire(chain).map(|guard| (key, guard))
            }).collect::<std::result::Result<_, _>>().map(LockedChains::Many),
        }
    }
}

impl LockedChains<'_> {
    pub(crate) fn stage(
        &mut self, first: u64, mutations: &[Mutation<'_>], view: ReadView,
        read_version: Option<u64>, base: Option<crate::InsertBase<'_>>, count_affected: bool,
        visibility: &Arc<TxVisibility>, retained: Option<&Arc<AtomicUsize>>,
    ) -> Result<usize> {
        let mut pending = BTreeMap::new();
        let mut affected = 0;
        for row in mutations {
            let chain = self.versions(row.key);
            if latest_writer(chain).is_some_and(|(owner, outcome)| {
                owner != visibility.id() && !matches!(outcome, Outcome::Committed { version } if version <= view.version)
            }) {
                return Err(Error::Conflict);
            }
            if let Some(read_version) = read_version.filter(|v| *v < view.version) {
                let committed = ReadView { version: view.version, transaction: None };
                if matches!(visible_row(chain.iter().rev(), committed),
                    Some((_, VisibleVersion::Committed { version })) if version > read_version) {
                    return Err(Error::StaleWrite);
                }
            }
        }
        for (index, row) in mutations.iter().enumerate() {
            let chain = self.versions(row.key);
            let change = visible_row(chain.iter().rev(), view);
            if let Some(base) = base {
                let covered = if let Some((_, VisibleVersion::Committed { version })) = change {
                    let covered = base.physical_after < version && version <= base.physical_through;
                    if !covered && version <= base.upper_version {
                        return Err(Error::PhysicalMergeRequired);
                    }
                    covered
                } else { false };
                let exists = match change {
                    Some((version, _)) if !covered => version.is_present(),
                    _ => base.rows[index] == crate::BaseRow::Present,
                };
                if exists || (mutations.len() > 1 && pending.insert(row.key, true).is_some()) {
                    return Err(Error::DuplicateKey { row: index });
                }
            } else if count_affected {
                let before = pending.insert(row.key, row.data.is_present())
                    .unwrap_or(change.is_none_or(|(version, _)| version.is_present()));
                affected += usize::from(before);
            }
        }
        for (index, row) in mutations.iter().enumerate() {
            let chain = self.versions(row.key);
            let version = Version::from_mutation(first + index as u64, row, Arc::clone(visibility),
                chain.last_mut(), retained);
            chain.push(version);
        }
        Ok(affected)
    }

    fn versions(&mut self, key: &[u8]) -> &mut Versions {
        match self {
            Self::One(chain) => chain,
            Self::Many(chains) => chains.get_mut(key).unwrap(),
        }
    }
}

impl Rows {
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
        latest_writer(&self.tablets.get(&tablet)?.read().unwrap().get(key)?.lock().unwrap())
    }

    pub(crate) fn range_write_blocker(
        &self, tablet: TabletId, range: &ScanRange<'_>, tx: TxId, snapshot: u64,
    ) -> Result<Option<TxId>> {
        if let Some(rows) = self.tablets.get(&tablet) {
            for (_, versions) in rows.read().unwrap().range((range.lower, range.upper)) {
                match latest_writer(&versions.lock().unwrap()) {
                    Some((other, Outcome::Active)) if other != tx => return Ok(Some(other)),
                    Some((other, Outcome::Committed { version })) if other != tx && version > snapshot => {
                        return Err(Error::StaleWrite);
                    }
                    _ => {}
                }
            }
        }
        Ok(None)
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
            let chain = self.reserve_version(tablet, mutation.key, reserved_bytes(mutation), false);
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
        &self, tablet: TabletId, mutations: &[Mutation<'a>],
    ) -> std::result::Result<BatchChains<'a>, Arc<TabletIndex>> {
        let index = &self.tablets[&tablet];
        let mut rows = match index.try_write() {
            Ok(rows) => rows,
            Err(TryLockError::WouldBlock) => return Err(Arc::clone(index)),
            Err(TryLockError::Poisoned(error)) => panic!("poisoned tablet index: {error}"),
        };
        let mut reserve = |row: &Mutation<'_>| {
            self.reserve_in(&mut rows, row.key, reserved_bytes(row), matches!(row.dml, Some(Dml::Insert)))
        };
        if let [row] = mutations {
            return Ok(BatchChains::One(reserve(row)));
        }
        let mut chains = BTreeMap::new();
        for row in mutations {
            chains.entry(row.key).or_insert(reserve(row));
        }
        Ok(BatchChains::Many(chains))
    }

    fn reserve_version(&self, tablet: TabletId, key: &[u8], bytes: usize, likely_new: bool) -> VersionChain {
        self.reserve_in(&mut self.tablets[&tablet].write().unwrap(), key, bytes, likely_new)
    }

    fn reserve_in(&self, rows: &mut TabletRows, key: &[u8], bytes: usize, likely_new: bool) -> VersionChain {
        let TabletRows { writes_since_sample, by_key, slots } = &mut *rows;
        *writes_since_sample.get_mut() = true;
        if !likely_new {
            if let Some(&slot) = by_key.get(key) {
                self.retained_bytes.fetch_add(bytes, Ordering::Relaxed);
                return Arc::clone(&slots[slot].1);
            }
        }
        match by_key.entry(Arc::from(key)) {
            std::collections::btree_map::Entry::Occupied(slot) => {
                self.retained_bytes.fetch_add(bytes, Ordering::Relaxed);
                Arc::clone(&slots[*slot.get()].1)
            }
            std::collections::btree_map::Entry::Vacant(entry) => {
                self.retained_bytes.fetch_add(bytes + resident_key_bytes(key), Ordering::Relaxed);
                let chain = Arc::new(Mutex::new(Versions::default()));
                slots.push((Arc::clone(entry.key()), Arc::clone(&chain)));
                entry.insert(slots.len() - 1);
                chain
            }
        }
    }

    pub(crate) fn cancel_reservation(&mut self, tablet: TabletId, row: &Mutation<'_>) {
        self.retained_bytes.fetch_sub(reserved_bytes(row), Ordering::Relaxed);
        let Some(mut rows) = self.tablets.get(&tablet).map(|r| r.write().unwrap()) else { return };
        if rows.get(row.key).is_some_and(|chain| chain.lock().unwrap().is_empty()) {
            rows.remove(row.key);
            self.retained_bytes.fetch_sub(resident_key_bytes(row.key), Ordering::Relaxed);
            if rows.slots.is_empty() {
                drop(rows);
                self.tablets.remove(&tablet);
            }
        }
    }

    pub(crate) fn retained_bytes(&self) -> usize {
        self.retained_bytes.load(Ordering::Relaxed)
    }

    pub(crate) fn scan_borrow_tracker(&self) -> Arc<ScanBorrowTracker> {
        Arc::clone(&self.scan_borrows)
    }

    pub(crate) fn remove_staged(
        &mut self,
        tablet: TabletId,
        tx: TxId,
        first: u64,
        mutations: &[Mutation<'_>],
    ) {
        let mut rows = self.tablets[&tablet].write().unwrap();
        for mutation in mutations {
            if let Some(&slot) = rows.by_key.get(mutation.key) {
                let mut versions = rows.slots[slot].1.lock().unwrap();
                let mut removed = Vec::new();
                while versions
                    .last()
                    .is_some_and(|row| row.visibility.id() == tx && row.sequence >= first)
                {
                    let version = versions.pop().unwrap();
                    self.retained_bytes.fetch_sub(version_bytes(&version.data), Ordering::Relaxed);
                    removed.push(version);
                }
                self.scan_borrows.retire_versions(removed);
                if versions.is_empty() {
                    drop(versions);
                    self.retained_bytes.fetch_sub(resident_key_bytes(mutation.key), Ordering::Relaxed);
                    let (key, _) = rows.remove(mutation.key);
                    self.scan_borrows.retire_key(key);
                }
            }
        }
        if rows.slots.is_empty() {
            drop(rows);
            self.tablets.remove(&tablet);
        }
    }

    /// Reclaim permanently invisible versions. The work limit is rounded up to
    /// the end of the final key so that its version chain is compacted once.
    pub(crate) fn reclaim_invisible(
        &mut self,
        transactions: &mut TransactionDirectory,
        retired: &BTreeMap<TabletId, u64>,
        read_floor: u64,
        version_budget: usize,
    ) -> Vec<ResidentImage> {
        if self.scan_borrows.is_borrowed() {
            return Vec::new();
        }
        let (after, through) = match self.reclaim_pass.take() {
            Some(pass) => (Some(pass.after), pass.through),
            None => {
                let Some((tablet, key)) = self.tablets.iter().rev().find_map(|(&tablet, rows)| {
                    rows.read().unwrap().by_key.last_key_value().map(|(key, _)| (tablet, key.clone()))
                }) else {
                    return Vec::new();
                };
                (None, (tablet, key))
            }
        };
        let tablet_start = after
            .as_ref()
            .map_or(Unbounded, |(tablet, _)| Included(*tablet));
        let mut keys = Vec::new();
        let mut examined = 0;
        'tablets: for (&tablet, rows) in self.tablets.range((tablet_start, Included(through.0))) {
            if Arc::strong_count(rows) > 1 {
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
            for (key, chain) in rows.read().unwrap().range((key_start, key_end)) {
                let position = (tablet, Arc::clone(key));
                keys.push(position);
                examined += chain.lock().unwrap().len();
                if examined >= version_budget {
                    break 'tablets;
                }
            }
        }
        if examined >= version_budget {
            let after = keys.last().unwrap();
            if *after != through {
                self.reclaim_pass = Some(ReclaimPass {
                    after: after.clone(),
                    through,
                });
            }
        }

        let mut reclaimed = Vec::new();
        for (tablet, key) in keys {
            let mut rows = self.tablets[&tablet].write().unwrap();
            let mut chain = rows.slots[rows.by_key[&key]].1.lock().unwrap();
            let retired = retired.get(&tablet).is_some_and(|&version| version <= read_floor);
            chain.reclaim(&mut reclaimed, |row| {
                let remove = retired || row.visibility.rolled_back(row.sequence);
                if remove {
                    transactions[&row.visibility.id()].visibility.resident_rows.fetch_sub(1, Ordering::Relaxed);
                }
                remove
            });
            if chain.is_empty() {
                drop(chain);
                self.retained_bytes.fetch_sub(resident_key_bytes(&key), Ordering::Relaxed);
                rows.remove(&key);
                if rows.slots.is_empty() {
                    drop(rows);
                    self.tablets.remove(&tablet);
                }
            }
        }
        self.retained_bytes.fetch_sub(reclaimed.iter().map(version_bytes).sum::<usize>(), Ordering::Relaxed);
        reclaimed
    }

    pub(crate) fn has_pending_committed_reclaim(&self, root: crate::TabletPublication) -> bool {
        self.committed_reclaim_remaining.get(&root.tablet).is_some_and(|(old, _)| *old == root)
    }

    pub(crate) fn tablet_images_are_borrowed(&self, tablet: TabletId) -> bool {
        self.scan_borrows.is_borrowed()
            || self.tablets.get(&tablet).is_some_and(|index| index.exports.load(Ordering::Acquire) != 0)
    }

    pub(crate) fn release_published_images(
        &mut self,
        tablet: TabletId,
        pending: &BTreeMap<TxId, u64>,
        resume_after: &mut Option<Arc<[u8]>>,
        budget: NonZeroUsize,
    ) -> Vec<ResidentImage> {
        let after = resume_after.take();
        let Some(rows) = self.tablets.get(&tablet).map(|rows| rows.write().unwrap()) else {
            return Vec::new();
        };
        let mut images = Vec::new();
        let start = after.as_deref().map_or(Unbounded, Excluded);
        let mut keys = rows.range((start, Unbounded)).peekable();
        let mut remaining = budget.get();
        while let Some((key, chain)) = keys.next() {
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
            if remaining == 0 {
                if keys.peek().is_some() {
                    *resume_after = Some(Arc::clone(key));
                }
                break;
            }
        }
        self.retained_bytes.fetch_sub(
            images.iter().map(ResidentImage::flat_bytes).sum(),
            Ordering::Relaxed,
        );
        images
    }

    pub(crate) fn reclaim_index(&mut self, tablet: TabletId) -> Option<Arc<TabletIndex>> {
        let index = self.tablets.get(&tablet).cloned();
        if index.is_none() {
            self.committed_reclaim_remaining.remove(&tablet);
        }
        index
    }

    pub(crate) fn forget_empty_tablet(&mut self, tablet: TabletId) {
        if self.tablets.get(&tablet).is_some_and(|rows| rows.read().unwrap().slots.is_empty()) {
            self.tablets.remove(&tablet);
        }
    }

    #[cfg(test)]
    pub(crate) fn reclaim_committed(
        &mut self,
        installed: crate::TabletPublication,
        through: u64,
        version_budget: NonZeroUsize,
        transactions: &mut TransactionDirectory,
        no_pending_sstables: bool,
    ) -> CommittedReclaim {
        if self.tablet_images_are_borrowed(installed.tablet) {
            return CommittedReclaim::default();
        }
        let Some(index) = self.reclaim_index(installed.tablet) else { return CommittedReclaim::default() };
        let mut rows = index.write().unwrap();
        let mut result = self.reclaim_versions(&mut rows, installed, through, version_budget, transactions, no_pending_sstables);
        if rows.unlink_reclaimed(&mut result) {
            drop(rows);
            self.forget_empty_tablet(installed.tablet);
        }
        result
    }

    pub(crate) fn reclaim_versions(
        &mut self, rows: &mut TabletRows, installed: crate::TabletPublication, through: u64,
        version_budget: NonZeroUsize, transactions: &mut TransactionDirectory, no_pending_sstables: bool,
    ) -> CommittedReclaim {
        let tablet = installed.tablet;
        let mut result = CommittedReclaim::default();
        let remaining_slots = self.committed_reclaim_remaining.remove(&tablet)
            .and_then(|(root, remaining)| (root == installed).then_some(remaining));
        // Descending slots bound this pass to the keys present at its start.
        // swap_remove fills a hole from the already visited suffix. Appended
        // versions cannot belong to the installed interval.
        let mut end = remaining_slots.unwrap_or(rows.slots.len()).min(rows.slots.len());
        let mut remaining = version_budget.get();
        let mut released_bytes = 0;
        while end > 0 && remaining > 0 {
            end -= 1;
            let (key, chain) = &mut rows.slots[end];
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
            self.committed_reclaim_remaining.insert(tablet, (installed, end));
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
        if let Some(rows) = self.tablets.get(&tablet) {
            let rows = rows.read().unwrap();
            idle = sample && !rows.writes_since_sample.swap(false, Ordering::Relaxed);
            // Soft writeback only needs a nomination. Hard pressure accounts for every key.
            let stride = if sample { rows.slots.len().div_ceil(256).max(1) } else { 1 };
            for chunk in rows.slots.chunks(stride) {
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
        (bytes, idle)
    }

    pub(crate) fn committed_export(&self, tablet: TabletId) -> Option<CommittedTabletExport> {
        let index = self.tablets.get(&tablet)?;
        let rows = index.read().unwrap();
        let first = Arc::clone(rows.by_key.first_key_value()?.0);
        let last = Arc::clone(rows.by_key.last_key_value()?.0);
        index.exports.fetch_add(1, Ordering::Relaxed);
        Some(CommittedTabletExport { index: Arc::clone(index), last, next: Some(first) })
    }

    pub(crate) fn freeze_tablet_rows(
        &self,
        tablet: TabletId,
        lower_exclusive: u64,
        through: u64,
        pending: Option<&TransactionDirectory>,
        installing: Option<&BTreeMap<TxId, u64>>,
        sparse_history: bool,
    ) -> Result<TabletRowsExport> {
        let Some(rows) = self.tablets.get(&tablet).map(|r| r.read().unwrap()) else {
            return Ok(TabletRowsExport { rows: Vec::new(), logical_row_delta: Some(0) });
        };
        let mut export = TabletRowsExport { rows: Vec::new(), logical_row_delta: Some(0) };
        Self::freeze_row_chains(rows.range(..), lower_exclusive, through, pending, installing, sparse_history, &mut export)?;
        Ok(export)
    }

    fn freeze_row_chains<'a>(
        chains: impl Iterator<Item = (&'a Arc<[u8]>, &'a VersionChain)>,
        lower_exclusive: u64,
        through: u64,
        pending: Option<&TransactionDirectory>,
        installing: Option<&BTreeMap<TxId, u64>>,
        sparse_history: bool,
        export: &mut TabletRowsExport,
    ) -> Result<()> {
        let mut incomplete_transactions = BTreeSet::new();
        let mut versions = Vec::new();
        for (key, chain) in chains {
            let chain = chain.lock().unwrap();
            let frozen_data = |index: usize, version: Option<u64>, sparse: bool| match chain[index].data.export() {
                RowData::Value(value) => Ok(FrozenTabletData::Value(value)),
                RowData::Delete(Some(key)) => Ok(FrozenTabletData::Delete(key)),
                RowData::Delta(delta) => {
                    let row = &chain[index];
                    let completed = fold_delta(&delta, chain[..index].iter().rev(), |older| {
                        if older.visibility.is_undone(older.sequence) {
                            return false;
                        }
                        match older.visibility.outcome() {
                            Outcome::Committed { version: old } if sparse => version == Some(old),
                            Outcome::Committed { version: old } => {
                                lower_exclusive < old && old <= version.unwrap_or(through)
                            }
                            Outcome::Active => version.is_none() && older.visibility.id() == row.visibility.id(),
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
            if let Some(transactions) = pending {
                // The engine holds State and has verified that all tracked WAL
                // appends are applied. The directory excludes private redo.
                for (index, row) in chain.iter().enumerate().rev().filter(|(_, row)| {
                    row.published_presence.is_none() && row.visibility.outcome() == Outcome::Active
                        && !installing.is_some_and(|batch| batch.get(&row.visibility.id()).is_some_and(|&last| row.sequence <= last))
                        && row.sequence <= transactions[&row.visibility.id()].checkpoint_sequence()
                        && !row.visibility.is_undone(row.sequence)
                }) {
                    let data = frozen_data(index, None, false)?;
                    if matches!(data, FrozenTabletData::Delta(_)) {
                        incomplete_transactions.insert(row.visibility.id());
                        continue;
                    }
                    export.rows.push(FrozenTabletRow {
                        key: Arc::clone(key),
                        data,
                        shadow: None,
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
    ) -> Vec<FrozenRow> {
        let mut frozen = Vec::new();
        for (&tablet, rows) in &self.tablets {
            if retired.get(&tablet).is_some_and(|&version| held_floor >= version) { continue; }
            for (key, versions) in rows.read().unwrap().range(..) {
                for row in versions.lock().unwrap().iter() {
                    if row.published_presence.is_none() && row.sequence <= transactions[&row.visibility.id()].checkpoint_sequence()
                        && !row.visibility.rolled_back(row.sequence)
                    {
                        frozen.push(FrozenRow { tablet, tx: row.visibility.id(), sequence: row.sequence,
                            key: Arc::clone(key), data: row.data.export(), was_present: row.was_present });
                    }
                }
            }
        }
        frozen
    }

    pub(crate) fn get(
        &self,
        tablet: TabletId,
        view: ReadView,
        key: &[u8],
    ) -> Result<Option<Vec<u8>>> {
        let Some(rows) = self.tablets.get(&tablet) else { return Ok(None) };
        let rows = rows.read().unwrap();
        let Some(chain) = rows.get(key) else { return Ok(None) };
        let chain = chain.lock().unwrap();
        let mut earlier = chain.iter().rev();
        let Some((row, _)) = visible_row(&mut earlier, view) else { return Ok(None) };
        if row.published_presence.is_some() {
            return Ok(None);
        }
        if let Some(delta) = row.data.delta() {
            return materialize_visible_delta(delta, &chain[..earlier.len()], view).map(Some);
        }
        Ok(row.data.copy_value())
    }

    pub(crate) fn with_visible<T>(
        &self, tablet: TabletId, view: ReadView, key: &[u8],
        project: impl FnOnce(Option<&ResidentImage>, VisibleVersion) -> T,
    ) -> Option<T> {
        let rows = self.tablets.get(&tablet)?.read().unwrap();
        let versions = rows.get(key)?.lock().unwrap();
        visible(versions.iter().rev(), view).map(|(value, version)| project(value, version))
    }

    pub(crate) fn point_change(
        &self,
        tablet: TabletId,
        view: ReadView,
        key: &[u8],
        coverage: Option<crate::TabletPublication>,
        projection: &[u32],
    ) -> Result<Option<PointChange>> {
        let Some(rows) = self.tablets.get(&tablet) else { return Ok(None) };
        let rows = rows.read().unwrap();
        let Some(chain) = rows.get(key) else { return Ok(None) };
        let chain = chain.lock().unwrap();
        let mut earlier = chain.iter().rev();
        let Some((row, version)) = visible_row(&mut earlier, view) else { return Ok(None) };
        if row.published_presence.is_some() || coverage.is_some_and(|proof| proof.covers_version(version)) {
            return Ok(None);
        }
        if row.data.delta().is_some() {
            let (value, base) = visible_delta(row, version, chain[..earlier.len()].iter(), view, coverage, projection)?;
            return Ok(Some(PointChange {
                value: Some(value), is_delta: base.is_some(),
                base_version: base.map_or(0, |base| base.version),
                base_sequence: base.map_or(0, |base| base.sequence), version,
            }));
        }
        Ok(Some(PointChange {
            value: row.data.copy_projected_value(projection), is_delta: false,
            base_version: 0, base_sequence: 0, version,
        }))
    }

    pub(crate) fn count_visible_rows(
        &self,
        tablet: TabletId,
        view: ReadView,
        range: ScanRange<'_>,
        mut version_budget: usize,
        include: impl Fn(VisibleVersion) -> bool,
    ) -> (usize, bool) {
        let Some(rows) = self.tablets.get(&tablet).map(|r| r.read().unwrap()) else {
            return (0, true);
        };
        let whole_tablet = matches!((range.lower, range.upper), (Bound::Unbounded, Bound::Unbounded));
        if whole_tablet && rows.slots.len() > version_budget {
            return (0, false);
        }
        let mut count = 0;
        let mut add_chain = |versions: &VersionChain| {
            let versions = versions.lock().unwrap();
            let Some(remaining) = version_budget.checked_sub(versions.len()) else {
                return false;
            };
            version_budget = remaining;
            count += usize::from(visible(versions.iter().rev(), view)
                .is_some_and(|(value, version)| value.is_some() && include(version)));
            true
        };
        let complete = if whole_tablet {
            rows.slots.iter().all(|(_, versions)| add_chain(versions))
        } else {
            rows.range((range.lower, range.upper)).all(|(_, versions)| add_chain(versions))
        };
        (count, complete)
    }

    pub(crate) fn estimate_live_rows(
        &self,
        tablet: TabletId,
        view: ReadView,
        version_budget: usize,
        include: impl Fn(VisibleVersion) -> bool,
    ) -> Option<usize> {
        let Some(rows) = self.tablets.get(&tablet).map(|r| r.read().unwrap()) else {
            return Some(0);
        };
        let total = rows.slots.len();
        if total <= version_budget && rows.slots.iter()
            .try_fold(version_budget, |left, (_, chain)| left.checked_sub(chain.lock().unwrap().len())).is_some()
        {
            return Some(rows.slots.iter().filter(|(_, chain)| {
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
            let chain = rows.slots[slot].1.lock().unwrap();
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
        let Some(rows) = self.tablets.get(&tablet).map(|rows| rows.read().unwrap()) else {
            return Ok(0);
        };
        if rows.slots.len() > version_budget {
            return Err(Error::PhysicalMergeRequired);
        }
        let mut delta = 0;
        for (_, chain) in &rows.slots {
            let chain = chain.lock().unwrap();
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

    pub(crate) fn scan_borrowed(
        &self,
        tablet: TabletId,
        view: ReadView,
        range: ScanRange<'_>,
        projection: &[u32],
        coverage: Option<crate::TabletPublication>,
    ) -> Result<Vec<BorrowedScanRow>> {
        self.scan_versions(tablet, view, range, coverage, |key, row, older, version| {
            if row.data.delta().is_some() {
                let (value, base) = visible_delta(row, version, older.iter(), view, coverage, projection)?;
                return Ok(Some(BorrowedScanRow::from_projected(key, value, version, base)));
            }
            Ok(Some(BorrowedScanRow::new(key, row.data.present().then_some(&row.data), version, projection)))
        })
    }

    pub(crate) fn scan_presence(
        &self,
        tablet: TabletId,
        view: ReadView,
        range: ScanRange<'_>,
        coverage: Option<crate::TabletPublication>,
    ) -> Result<Vec<(Vec<u8>, PointChange<()>)>> {
        self.scan_versions(tablet, view, range, coverage, |key, row, older, version| {
            let base = presence_delta_base(row, version, older, view, coverage)?;
            Ok(Some((key.to_vec(), PointChange {
                value: row.data.present().then_some(()),
                is_delta: base.is_some(),
                base_version: base.map_or(0, |base| base.version),
                base_sequence: base.map_or(0, |base| base.sequence),
                version,
            })))
        })
    }

    fn scan_versions<T>(
        &self,
        tablet: TabletId,
        view: ReadView,
        range: ScanRange<'_>,
        coverage: Option<crate::TabletPublication>,
        mut project: impl FnMut(&Arc<[u8]>, &Version, &[Version], VisibleVersion) -> Result<Option<T>>,
    ) -> Result<Vec<T>> {
        let Some(rows) = self.tablets.get(&tablet).map(|r| r.read().unwrap()) else {
            return Ok(Vec::new());
        };
        let mut entries = rows.range((range.lower, range.upper));
        std::iter::from_fn(|| {
            if range.reverse {
                entries.next_back()
            } else {
                entries.next()
            }
        })
        .filter_map(|(key, versions)| {
            let versions = versions.lock().unwrap();
            let mut earlier = versions.iter().rev();
            let (row, version) = visible_row(&mut earlier, view)?;
            if row.published_presence.is_some() || coverage.is_some_and(|proof| proof.covers_version(version)) {
                return None;
            }
            project(key, row, &versions[..earlier.len()], version).transpose()
        })
        .take(range.limit)
        .collect()
    }
}

fn latest_writer(
    versions: &[Version],
) -> Option<(TxId, Outcome)> {
    versions.iter().rev().find_map(|row| {
        let outcome = row.visibility.outcome();
        (outcome != Outcome::Aborted && !row.visibility.is_undone(row.sequence)).then_some((row.visibility.id(), outcome))
    })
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
    fn removing_slots_preserves_key_positions() {
        let rows = Rows::default();
        let mut tablet = TabletRows::default();
        let last_key = 512usize;
        for key in 0..=last_key {
            rows.reserve_in(&mut tablet, &key.to_be_bytes(), 0, true);
        }
        tablet.remove(&0usize.to_be_bytes());
        assert_eq!(tablet.slots.len(), last_key);
        for key in (1..=last_key).rev() {
            let encoded = key.to_be_bytes();
            let slot = tablet.by_key[encoded.as_slice()];
            assert_eq!(tablet.slots[slot].0.as_ref(), &encoded);
            assert_eq!(tablet.remove(&encoded).0.as_ref(), &encoded);
        }
        assert!(tablet.slots.is_empty());
        rows.reserve_in(&mut tablet, b"new", 0, true);
        assert_eq!(tablet.by_key[b"new".as_slice()], 0);
    }

    #[test]
    fn committed_export_keeps_key_order_and_cutoff_across_pages() {
        let tablet = TabletId(1);
        let mut rows = Rows::default();
        let first = Arc::new(TxVisibility::new(TxId(1)));
        first.publish(Outcome::Committed { version: 1 });
        for id in (0..1500u32).rev() {
            rows.install_version(tablet, u64::from(id) + 1, &(2 * id).to_be_bytes(),
                RowData::Value(b"first"), Some(false), &first);
        }
        let mut export = rows.committed_export(tablet).unwrap();
        let first_page = export.next_page(0, 1, false, 1024).unwrap().unwrap();
        assert_eq!(first_page.rows.len(), 1024);
        assert_eq!(first_page.logical_row_delta, Some(1024));
        let later = Arc::new(TxVisibility::new(TxId(2)));
        later.publish(Outcome::Committed { version: 2 });
        for (i, id) in [1u32, 2048, 2049, 3000].into_iter().enumerate() {
            rows.install_version(tablet, i as u64 + 1, &id.to_be_bytes(),
                RowData::Value(b"later"), Some(id == 2048), &later);
        }
        let last_page = export.next_page(0, 1, false, 1024).unwrap().unwrap();
        assert_eq!(last_page.rows.len(), 476);
        assert_eq!(last_page.logical_row_delta, Some(476));
        assert!(export.next_page(0, 1, false, 1024).unwrap().is_none());
        for (i, row) in first_page.rows.iter().chain(&last_page.rows).enumerate() {
            assert_eq!(row.key.as_ref(), (2 * i as u32).to_be_bytes());
            assert!(matches!(&row.data, FrozenTabletData::Value(value) if value.as_ref() == b"first"));
        }
    }

    #[test]
    fn committed_reclaim_finishes_its_original_slots_under_continuous_insert() {
        let tablet = TabletId(1);
        let mut rows = Rows::default();
        let mut directory = TransactionDirectory::default();
        let covered = Arc::new(TxVisibility::new(TxId(1)));
        let later = Arc::new(TxVisibility::new(TxId(2)));
        covered.publish(Outcome::Committed { version: 1 });
        later.publish(Outcome::Committed { version: 2 });
        for id in 0..4u8 {
            rows.install_version(tablet, u64::from(id) + 1, &[id],
                RowData::Value(b"covered"), Some(false), &covered);
        }
        covered.resident_rows.store(4, Ordering::Relaxed);
        let root = crate::TabletPublication { tablet, from_exclusive: 0, through: 1, replay_lsn: 1 };
        for id in 0..4u8 {
            let batch = rows.reclaim_committed(root, 1, NonZeroUsize::MIN, &mut directory, false);
            assert_eq!(batch.removed_versions(), 1);
            rows.install_version(tablet, u64::from(id) + 1, &[4 + id],
                RowData::Value(b"later"), Some(false), &later);
            assert_eq!(rows.has_pending_committed_reclaim(root), id < 3);
        }
        let export = rows.committed_export(tablet).unwrap()
            .next_page(0, 2, false, 4).unwrap().unwrap();
        assert_eq!(export.rows.iter().map(|row| row.key[0]).collect::<Vec<_>>(), [4, 5, 6, 7]);
    }

    #[test]
    fn superseding_root_restarts_the_slot_pass() {
        let tablet = TabletId(1);
        let mut rows = Rows::default();
        let mut directory = TransactionDirectory::default();
        for id in 1..=3u8 {
            let visibility = Arc::new(TxVisibility::new(TxId(u64::from(id))));
            visibility.publish(Outcome::Committed { version: u64::from(id) });
            visibility.resident_rows.store(1, Ordering::Relaxed);
            rows.install_version(tablet, 1, &[id], RowData::Value(b"x"), Some(false), &visibility);
        }
        let first = crate::TabletPublication { tablet, from_exclusive: 0, through: 2, replay_lsn: 2 };
        let next = crate::TabletPublication { through: 3, replay_lsn: 3, ..first };
        assert!(rows.reclaim_committed(first, 2, NonZeroUsize::MIN, &mut directory, false).removed_versions() == 0);
        assert!(rows.has_pending_committed_reclaim(first));
        assert_eq!(rows.reclaim_committed(next, 3, NonZeroUsize::MAX, &mut directory, false).removed_versions(), 3);
        assert!(!rows.contains_tablet(tablet));
    }

    #[test]
    fn committed_export_pins_only_its_own_tablet_until_drop() {
        let mut rows = Rows::default();
        let mut directory = TransactionDirectory::default();
        let visibility = Arc::new(TxVisibility::new(TxId(1)));
        visibility.publish(Outcome::Committed { version: 1 });
        let first = TabletId(1);
        let second = TabletId(2);
        for tablet in [first, second] {
            rows.install_version(tablet, 1, b"key", RowData::Value(b"value"), Some(false), &visibility);
        }
        visibility.resident_rows.store(2, Ordering::Relaxed);
        let budget = NonZeroUsize::new(1).unwrap();
        let mut export = rows.committed_export(first).unwrap();
        let mut reclaim = |tablet| {
            let installed = crate::TabletPublication { tablet, from_exclusive: 0, through: 1, replay_lsn: 1 };
            rows.reclaim_committed(installed, 1, budget, &mut directory, false).removed_versions()
        };
        assert_eq!(reclaim(first), 0);
        assert_eq!(reclaim(second), 1);
        assert_eq!(export.next_page(0, 1, false, 1).unwrap().unwrap().rows.len(), 1);
        drop(export);
        assert_eq!(reclaim(first), 1);
    }

    #[test]
    fn first_version_is_inline_and_reclaim_releases_short_array() {
        let visibility = Arc::new(TxVisibility::new(TxId(1)));
        let version = |sequence| Version {
            sequence,
            visibility: Arc::clone(&visibility),
            was_present: None,
            data: ResidentImage::Flat(RowData::Value(Arc::from([sequence as u8]))),
            published_presence: None,
        };
        let mut versions = Versions::default();
        versions.push(version(1));
        assert!(matches!(versions, Versions::Inline(Some(_))));
        versions.push(version(2));
        versions.push(version(3));
        assert_eq!(versions.pop().unwrap().sequence, 3);
        assert!(matches!(versions, Versions::Heap(_)));

        let mut reclaimed = Vec::new();
        versions.reclaim(&mut reclaimed, |row| row.sequence == 1);
        assert_eq!(reclaimed.len(), 1);
        assert!(matches!(versions, Versions::Inline(Some(ref row)) if row.sequence == 2));
        assert_eq!(versions.pop().unwrap().sequence, 2);
        assert!(versions.is_empty());
    }
}
