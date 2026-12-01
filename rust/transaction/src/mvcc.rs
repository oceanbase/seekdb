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
    collections::BTreeMap,
    num::NonZeroUsize,
    ops::{
        Bound,
        Bound::{Excluded, Included, Unbounded},
        Deref,
    },
    sync::Arc,
};

use crate::txn::{Error, Outcome, ReadView, Result, TxEntry, TxId};

/// Complete row contents or a deletion with optional lossless storage rowkey bytes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RowData<T> {
    Value(T),
    Delete(Option<T>),
}

impl<T> RowData<T> {
    pub(crate) fn map<U>(self, f: impl FnOnce(T) -> U) -> RowData<U> {
        match self {
            Self::Value(value) => RowData::Value(f(value)),
            Self::Delete(row_key) => RowData::Delete(row_key.map(f)),
        }
    }

    pub(crate) fn value(self) -> Option<T> {
        match self {
            Self::Value(value) => Some(value),
            Self::Delete(_) => None,
        }
    }

    pub(crate) fn payload(self) -> Option<T> {
        match self {
            Self::Value(value) => Some(value),
            Self::Delete(row_key) => row_key,
        }
    }
}

impl<T: Deref> RowData<T> {
    pub(crate) fn as_deref(&self) -> RowData<&T::Target> {
        match self {
            Self::Value(value) => RowData::Value(value),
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
    Delete { before: T },
}

impl<T> Dml<T> {
    pub(crate) fn map<U>(self, f: impl FnOnce(T) -> U) -> Dml<U> {
        match self {
            Self::Insert => Dml::Insert,
            Self::Update { before } => Dml::Update { before: f(before) },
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

    /// Retain the original storage rowkey when the ordered key is not reversible.
    pub fn delete_with_row_key(key: &'a [u8], row_key: &'a [u8]) -> Self {
        Self {
            key,
            data: RowData::Delete(Some(row_key)),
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

#[derive(Debug, PartialEq, Eq)]
pub struct ScanRow {
    pub key: Vec<u8>,
    pub value: Vec<u8>,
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
pub struct PointChange {
    /// A missing value is a visible deletion of this key.
    pub value: Option<Vec<u8>>,
    pub version: VisibleVersion,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum VisibleVersion {
    OwnWrite,
    Committed { version: u64 },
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

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct VersionRef {
    pub transaction: TxId,
    pub sequence: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Visibility {
    Invisible,
    Pending,
    OwnWrite,
    Committed { version: u64 },
}

pub(crate) fn resolve_version(view: ReadView, entry: &TxEntry, row: VersionRef) -> Visibility {
    if entry.rolled_back(row.sequence) {
        return Visibility::Invisible;
    }
    if let Some(own) = view.transaction {
        if own.tx == row.transaction {
            return if row.sequence <= own.sequence {
                Visibility::OwnWrite
            } else {
                Visibility::Invisible
            };
        }
    }
    match entry.outcome {
        Outcome::Committed { version } if version <= view.version => {
            Visibility::Committed { version }
        }
        Outcome::Active | Outcome::IntentDurable => Visibility::Pending,
        _ => Visibility::Invisible,
    }
}

struct Version {
    tx: TxId,
    sequence: u64,
    was_present: Option<bool>,
    data: RowData<Arc<[u8]>>,
}

fn version_bytes(data: &RowData<Arc<[u8]>>) -> usize {
    size_of::<Version>() + data.as_deref().payload().map_or(0, <[u8]>::len)
}

fn committed_at(row: &Version, entry: &TxEntry) -> Option<u64> {
    match entry.outcome {
        Outcome::Committed { version } if !entry.rolled_back(row.sequence) => Some(version),
        _ => None,
    }
}

#[derive(Default)]
pub(crate) struct Rows {
    tablets: BTreeMap<TabletId, TabletRows>,
    retained_bytes: usize,
    reclaim_pass: Option<ReclaimPass>,
    committed_reclaim_after: BTreeMap<TabletId, Arc<[u8]>>,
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
    /// The lossless storage rowkey of the deleted value.
    Delete(Arc<[u8]>),
}

impl FrozenTabletData {
    pub fn payload(&self) -> &[u8] {
        match self {
            Self::Value(value) | Self::Delete(value) => value,
        }
    }
}

/// A committed tablet row with shared ownership of its immutable bytes.
#[derive(Debug, PartialEq, Eq)]
pub struct FrozenTabletRow {
    pub key: Arc<[u8]>,
    pub data: FrozenTabletData,
    pub version: u64,
    /// Net change across this freeze interval, attached only to the newest version.
    pub logical_row_delta: Option<i8>,
}

type TabletRows = BTreeMap<Arc<[u8]>, Vec<Version>>;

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

pub(crate) struct CommittedVersion<T> {
    pub version: u64,
    pub sequence: u64,
    pub row: T,
}

// Sort oldest-first, retaining the final mutation of each commit.
// The export walks the result backwards.
pub(crate) fn order_committed_versions<T>(versions: &mut Vec<CommittedVersion<T>>) {
    versions.sort_unstable_by_key(|row| (row.version, Reverse(row.sequence)));
    versions.dedup_by_key(|row| row.version);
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
        transactions: &BTreeMap<TxId, TxEntry>,
    ) -> Option<(TxId, Outcome)> {
        latest_writer(self.tablets.get(&tablet)?.get(key)?, transactions)
    }

    pub(crate) fn writers_in_range<'a>(
        &'a self,
        tablet: TabletId,
        range: &ScanRange<'a>,
        transactions: &'a BTreeMap<TxId, TxEntry>,
    ) -> impl Iterator<Item = (TxId, Outcome)> + 'a {
        let bounds = (range.lower, range.upper);
        self.tablets
            .get(&tablet)
            .into_iter()
            .flat_map(move |rows| rows.range::<[u8], _>(bounds))
            .filter_map(|(_, versions)| latest_writer(versions, transactions))
    }

    pub(crate) fn install(
        &mut self,
        tablet: TabletId,
        tx: TxId,
        sequence: u64,
        mutations: &[Mutation<'_>],
    ) {
        for (index, mutation) in mutations.iter().enumerate() {
            let was_present = mutation.dml.map(|dml| !matches!(dml, Dml::Insert));
            self.install_version(tablet, tx, sequence + index as u64, mutation.key, mutation.data, was_present);
        }
    }

    pub(crate) fn install_version(
        &mut self,
        tablet: TabletId,
        tx: TxId,
        sequence: u64,
        key: &[u8],
        data: RowData<&[u8]>,
        was_present: Option<bool>,
    ) {
        let version = Version { tx, sequence, was_present, data: data.map(Arc::from) };
        self.retained_bytes += version_bytes(&version.data);
        let rows = self.tablets.entry(tablet).or_default();
        if let Some(versions) = rows.get_mut(key) {
            versions.push(version);
        } else {
            self.retained_bytes += key.len();
            rows.insert(Arc::from(key), vec![version]);
        }
    }

    pub(crate) fn retained_bytes(&self) -> usize {
        self.retained_bytes
    }

    pub(crate) fn remove_staged(
        &mut self,
        tablet: TabletId,
        tx: TxId,
        first: u64,
        mutations: &[Mutation<'_>],
    ) {
        let rows = self.tablets.get_mut(&tablet).unwrap();
        for mutation in mutations {
            if let Some(versions) = rows.get_mut(mutation.key) {
                while versions
                    .last()
                    .is_some_and(|row| row.tx == tx && row.sequence >= first)
                {
                    self.retained_bytes -= version_bytes(&versions.pop().unwrap().data);
                }
                if versions.is_empty() {
                    self.retained_bytes -= mutation.key.len();
                    rows.remove(mutation.key);
                }
            }
        }
        if rows.is_empty() {
            self.tablets.remove(&tablet);
        }
    }

    /// Reclaim permanently invisible versions. The work limit is rounded up to
    /// the end of the final key so that its version chain is compacted once.
    pub(crate) fn reclaim_invisible(
        &mut self,
        transactions: &mut BTreeMap<TxId, TxEntry>,
        retired: &BTreeMap<TabletId, u64>,
        read_floor: u64,
        version_budget: usize,
    ) -> Vec<RowData<Arc<[u8]>>> {
        let (after, through) = match self.reclaim_pass.take() {
            Some(pass) => (Some(pass.after), pass.through),
            None => {
                let Some((&tablet, rows)) = self.tablets.last_key_value() else {
                    return Vec::new();
                };
                let (key, _) = rows.last_key_value().unwrap();
                (None, (tablet, Arc::clone(key)))
            }
        };
        let tablet_start = after
            .as_ref()
            .map_or(Unbounded, |(tablet, _)| Included(*tablet));
        let mut keys = Vec::new();
        let mut examined = 0;
        'tablets: for (&tablet, rows) in self.tablets.range((tablet_start, Included(through.0))) {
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
            for (key, chain) in rows.range::<[u8], _>((key_start, key_end)) {
                let position = (tablet, Arc::clone(key));
                keys.push(position);
                examined += chain.len();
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
            let rows = self.tablets.get_mut(&tablet).unwrap();
            let chain = rows.get_mut(&key).unwrap();
            let retired = retired.get(&tablet).is_some_and(|&version| version <= read_floor);
            reclaimed.extend(
                chain
                    .extract_if(.., |row| {
                        let entry = transactions.get_mut(&row.tx).unwrap();
                        let remove = retired || entry.rolled_back(row.sequence);
                        if remove {
                            entry.row_count -= 1;
                        }
                        remove
                    })
                    .map(|row| row.data),
            );
            if chain.is_empty() {
                self.retained_bytes -= key.len();
                rows.remove(&key);
                if rows.is_empty() {
                    self.tablets.remove(&tablet);
                }
            }
        }
        self.retained_bytes -= reclaimed.iter().map(version_bytes).sum::<usize>();
        reclaimed
    }

    pub(crate) fn has_pending_committed_reclaim(&self, tablet: TabletId) -> bool {
        self.committed_reclaim_after.contains_key(&tablet)
    }

    pub(crate) fn reclaim_committed(
        &mut self,
        tablet: TabletId,
        through: u64,
        physical_after: Option<u64>,
        version_budget: NonZeroUsize,
        transactions: &mut BTreeMap<TxId, TxEntry>,
        discarded_through: &mut u64,
    ) -> Vec<RowData<Arc<[u8]>>> {
        let after = self.committed_reclaim_after.remove(&tablet);
        let Some(rows) = self.tablets.get_mut(&tablet) else {
            return Vec::new();
        };
        let start = after.as_deref().map_or(Unbounded, Excluded);
        let mut keys = rows.range_mut::<[u8], _>((start, Unbounded)).peekable();
        let mut reclaimed = Vec::new();
        let mut empty_keys = Vec::new();
        let mut remaining = version_budget.get();
        while let Some((key, chain)) = keys.next() {
            remaining = remaining.saturating_sub(chain.len());
            let interval = match physical_after {
                Some(after) => Some((after, through)),
                None if chain.len() > 1 => chain
                    .iter()
                    .filter_map(|row| committed_at(row, &transactions[&row.tx]))
                    .filter(|&version| version <= through)
                    .max()
                    .map(|anchor| (0, anchor - 1)),
                None => None,
            };
            if let Some((after, through)) = interval {
                reclaimed.extend(
                    chain
                        .extract_if(.., |row| {
                            let entry = transactions.get_mut(&row.tx).unwrap();
                            if let Some(version) =
                                committed_at(row, entry).filter(|&version| after < version && version <= through)
                            {
                                *discarded_through = (*discarded_through).max(version);
                                entry.row_count -= 1;
                                true
                            } else {
                                false
                            }
                        })
                        .map(|row| row.data),
                );
            }
            if chain.is_empty() {
                empty_keys.push(Arc::clone(key));
            }
            if remaining == 0 {
                if keys.peek().is_some() {
                    self.committed_reclaim_after.insert(tablet, Arc::clone(key));
                }
                break;
            }
        }
        for key in empty_keys {
            rows.remove(&key);
            self.retained_bytes -= key.len();
        }
        if rows.is_empty() {
            self.tablets.remove(&tablet);
        }
        self.retained_bytes -= reclaimed.iter().map(version_bytes).sum::<usize>();
        reclaimed
    }

    pub(crate) fn unpublished_committed_bytes(
        &self,
        tablet: TabletId,
        published_through: u64,
        limit: usize,
        transactions: &BTreeMap<TxId, TxEntry>,
    ) -> usize {
        let mut bytes = 0usize;
        if let Some(rows) = self.tablets.get(&tablet) {
            for (key, chain) in rows {
                let mut key_bytes = key.len();
                for row in chain {
                    if committed_at(row, &transactions[&row.tx])
                        .is_some_and(|version| version > published_through)
                    {
                        bytes = bytes.saturating_add(key_bytes).saturating_add(version_bytes(&row.data));
                        if bytes >= limit {
                            return limit;
                        }
                        key_bytes = 0;
                    }
                }
            }
        }
        bytes
    }

    pub(crate) fn committed_tablet_rows(
        &self,
        tablet: TabletId,
        lower_exclusive: u64,
        through: u64,
        transactions: &BTreeMap<TxId, TxEntry>,
    ) -> Result<TabletRowsExport> {
        let mut export = TabletRowsExport { rows: Vec::new(), logical_row_delta: Some(0) };
        let Some(rows) = self.tablets.get(&tablet) else {
            return Ok(export);
        };
        let mut versions = Vec::new();
        for (key, chain) in rows {
            versions.extend(chain.iter().filter_map(|row| {
                let entry = &transactions[&row.tx];
                let Outcome::Committed { version } = entry.outcome else {
                    return None;
                };
                (version > lower_exclusive
                    && version <= through
                    && row.sequence <= entry.sequence
                    && !entry.is_undone(row.sequence))
                .then_some(CommittedVersion {
                    version,
                    sequence: row.sequence,
                    row,
                })
            }));
            let was_present = versions.iter().min_by_key(|row| (row.version, row.sequence))
                .and_then(|first| first.row.was_present);
            order_committed_versions(&mut versions);
            let mut delta = versions.last().and_then(|last| {
                was_present.map(|before| i8::from(last.row.data.as_deref().value().is_some()) - i8::from(before))
            });
            if !versions.is_empty() {
                export.logical_row_delta = export.logical_row_delta.zip(delta)
                    .map(|(sum, delta)| sum + i64::from(delta));
            }
            for version in versions.drain(..).rev() {
                let data = match &version.row.data {
                    RowData::Value(value) => FrozenTabletData::Value(Arc::clone(value)),
                    RowData::Delete(Some(key)) => FrozenTabletData::Delete(Arc::clone(key)),
                    RowData::Delete(None) => return Err(Error::PhysicalMergeRequired),
                };
                export.rows.push(FrozenTabletRow {
                    key: Arc::clone(key),
                    data,
                    version: version.version,
                    logical_row_delta: delta.take(),
                });
            }
        }
        Ok(export)
    }

    pub(crate) fn checkpoint_rows<'a>(
        &'a self,
        transactions: &'a BTreeMap<TxId, TxEntry>,
        retired: &'a BTreeMap<TabletId, u64>,
        held_floor: u64,
    ) -> impl Iterator<Item = FrozenRow> + 'a {
        self.tablets
            .iter()
            .filter(move |(tablet, _)| retired.get(tablet).is_none_or(|&version| held_floor < version))
            .flat_map(move |(&tablet, rows)| {
                rows.iter().flat_map(move |(key, versions)| {
                    versions.iter().filter_map(move |row| {
                        let entry = &transactions[&row.tx];
                        // A write can reserve its key before it reaches the WAL queue.
                        (row.sequence <= entry.checkpoint_sequence() && !entry.rolled_back(row.sequence)).then(
                            || FrozenRow {
                                tablet,
                                tx: row.tx,
                                sequence: row.sequence,
                                key: Arc::clone(key),
                                data: row.data.clone(),
                                was_present: row.was_present,
                            },
                        )
                    })
                })
            })
    }

    pub(crate) fn get(
        &self,
        tablet: TabletId,
        view: ReadView,
        key: &[u8],
        transactions: &BTreeMap<TxId, TxEntry>,
    ) -> Option<Vec<u8>> {
        self.visible_value(tablet, view, key, transactions)
            .map(<[u8]>::to_vec)
    }

    pub(crate) fn visible_value<'a>(
        &'a self,
        tablet: TabletId,
        view: ReadView,
        key: &[u8],
        transactions: &BTreeMap<TxId, TxEntry>,
    ) -> Option<&'a [u8]> {
        self.visible_version(tablet, view, key, transactions)?.0
    }

    pub(crate) fn visible_version<'a>(
        &'a self,
        tablet: TabletId,
        view: ReadView,
        key: &[u8],
        transactions: &BTreeMap<TxId, TxEntry>,
    ) -> Option<(Option<&'a [u8]>, VisibleVersion)> {
        visible(self.tablets.get(&tablet)?.get(key)?, view, transactions)
    }

    pub(crate) fn count_visible_rows(
        &self,
        tablet: TabletId,
        view: ReadView,
        range: ScanRange<'_>,
        transactions: &BTreeMap<TxId, TxEntry>,
        mut version_budget: usize,
        include: impl Fn(VisibleVersion) -> bool,
    ) -> (usize, bool) {
        let Some(rows) = self.tablets.get(&tablet) else {
            return (0, true);
        };
        if matches!((range.lower, range.upper), (Bound::Unbounded, Bound::Unbounded))
            && rows.len() > version_budget
        {
            return (0, false);
        }
        let mut count = 0;
        for (_, versions) in rows.range::<[u8], _>((range.lower, range.upper)) {
            let Some(remaining) = version_budget.checked_sub(versions.len()) else {
                return (count, false);
            };
            version_budget = remaining;
            count += usize::from(visible(versions, view, transactions)
                .is_some_and(|(value, version)| value.is_some() && include(version)));
        }
        (count, true)
    }

    pub(crate) fn estimate_live_rows(
        &self,
        tablet: TabletId,
        view: ReadView,
        transactions: &BTreeMap<TxId, TxEntry>,
        version_budget: usize,
        include: impl Fn(VisibleVersion) -> bool,
    ) -> Option<usize> {
        let rows = self.tablets.get(&tablet)?;
        if version_budget < 2 {
            return None;
        }
        // Sampling both ends avoids treating every physical key as a live row
        // while bounding reads independently of the size of the tablet.
        let mut sampled = 0;
        let mut live = 0;
        let sample_limit = version_budget / 2;
        let mut runs = rows.values();
        for reverse in [false, true] {
            let mut remaining = sample_limit;
            while let Some(versions) = if reverse { runs.next_back() } else { runs.next() } {
                let Some(budget) = remaining.checked_sub(versions.len()) else {
                    break;
                };
                remaining = budget;
                sampled += 1;
                live += usize::from(visible(versions, view, transactions)
                    .is_some_and(|(value, version)| value.is_some() && include(version)));
            }
        }
        (sampled > 0).then(|| ((live as u128 * rows.len() as u128) / sampled as u128) as usize)
    }

    pub(crate) fn scan<T>(
        &self,
        tablet: TabletId,
        view: ReadView,
        range: ScanRange<'_>,
        transactions: &BTreeMap<TxId, TxEntry>,
        mut project: impl FnMut(&[u8], Option<&[u8]>, VisibleVersion) -> Option<T>,
    ) -> Vec<T> {
        let Some(rows) = self.tablets.get(&tablet) else {
            return Vec::new();
        };
        let mut entries = rows.range::<[u8], _>((range.lower, range.upper));
        std::iter::from_fn(|| {
            if range.reverse {
                entries.next_back()
            } else {
                entries.next()
            }
        })
        .filter_map(|(key, versions)| {
            let (value, version) = visible(versions, view, transactions)?;
            project(key, value, version)
        })
        .take(range.limit)
        .collect()
    }
}

fn latest_writer(
    versions: &[Version],
    transactions: &BTreeMap<TxId, TxEntry>,
) -> Option<(TxId, Outcome)> {
    versions.iter().rev().find_map(|row| {
        let entry = &transactions[&row.tx];
        (!entry.rolled_back(row.sequence)).then_some((row.tx, entry.outcome))
    })
}

fn visible<'a>(
    versions: &'a [Version],
    view: ReadView,
    transactions: &BTreeMap<TxId, TxEntry>,
) -> Option<(Option<&'a [u8]>, VisibleVersion)> {
    versions.iter().rev().find_map(|row| {
        let reference = VersionRef {
            transaction: row.tx,
            sequence: row.sequence,
        };
        let version = match resolve_version(view, &transactions[&row.tx], reference) {
            Visibility::OwnWrite => VisibleVersion::OwnWrite,
            Visibility::Committed { version } => VisibleVersion::Committed { version },
            Visibility::Invisible | Visibility::Pending => return None,
        };
        Some((row.data.as_deref().value(), version))
    })
}
