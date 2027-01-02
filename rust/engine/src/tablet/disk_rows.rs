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

use std::{collections::BTreeMap, ops::{Bound, RangeBounds}};

use std::sync::Arc;
use storage::sstable::{RowScratch, RowStream};
use transaction::{FrozenRowVersion, Outcome, TxId, VisibleVersion};

use super::{PinnedTable, Error, PhysicalRow, ReadPin, ScanVersion, TabletView};

// A scan already owns the whole generation. Share that read's pin across
// its streams instead of updating each SSTable's global reference count.
enum StreamTable {
    Snapshot(Arc<ReadPin>, usize),
    Independent(PinnedTable),
}

impl AsRef<storage::sstable::Sstable> for StreamTable {
    fn as_ref(&self) -> &storage::sstable::Sstable {
        match self {
            Self::Snapshot(pin, index) => &pin.physical.tables[*index],
            Self::Independent(table) => table,
        }
    }
}

pub(crate) struct CommittedRows {
    streams: Vec<RowStream<StreamTable>>,
    scratch: RowScratch,
    reverse: bool,
    snapshot: bool,
}

#[derive(Clone, Copy)]
pub(super) enum VersionSelection {
    All,
    Before(u64, u64),
    Snapshot(super::ScanWindow),
}

fn projection(include_values: bool, columns: Option<Arc<[u32]>>) -> storage::sstable::Projection {
    use storage::sstable::Projection;
    if include_values { columns.map_or(Projection::All, Projection::Columns) } else { Projection::Keys }
}

impl ReadPin {
    pub(super) fn project_disk_rows(
        self: &Arc<Self>,
        range: crate::kv::Range,
        reverse: bool,
        versions: VersionSelection,
        include_values: bool,
        columns: Option<Arc<[u32]>>,
    ) -> Rows {
        self.physical.project_disk_rows(range, reverse, Some(self), versions, include_values, columns)
    }
}

impl TabletView {
    pub(super) fn point_row(
        &self, key: &[u8], upper: u64, include_values: bool, columns: Option<Arc<[u32]>>,
    ) -> Result<Option<PhysicalRow>, Error> {
        if self.tables.iter().any(|table| table.has_pending()) {
            let range = super::point_range(self.tablet, key, upper);
            return self.project_disk_rows(range, false, None, VersionSelection::All, include_values, columns)
                .next().transpose();
        }
        // New flushes are appended. Probe them first, but use only the
        // table's version bound to skip reads. A tombstone also shadows
        // older values. On equal ranks keep the first table in manifest order.
        let projection = projection(include_values, columns);
        let (lo, end) = storage::sstable::row_point_bounds(self.tablet, key, upper);
        let mut best = None;
        let mut order = (0, 0);
        for table in self.tables.iter().rev() {
            if table.all_versions_before(order.0) {
                continue;
            }
            let Some(row) = table.first_version_from(&lo, Bound::Excluded(&end), &projection)
                .map_err(Error::sstable)? else { continue };
            let candidate = row.version.committed_order().ok_or(Error::Corrupt)?;
            if candidate >= order {
                order = candidate;
                best = Some(row);
            }
        }
        best.map(PhysicalRow::committed).transpose().map_err(Error::sstable)
    }

    pub(crate) fn disk_rows(&self, range: crate::kv::Range, reverse: bool) -> Rows {
        self.project_disk_rows(range, reverse, None, VersionSelection::All, true, None)
    }

    fn project_disk_rows(
        &self,
        range: crate::kv::Range,
        reverse: bool,
        lease: Option<&Arc<ReadPin>>,
        versions: VersionSelection,
        include_values: bool,
        columns: Option<Arc<[u32]>>,
    ) -> Rows {
        let projection = projection(include_values, columns);
        let snapshot = matches!(versions, VersionSelection::Snapshot(_));
        // Snapshot reads need just the highest (commit, statement) for a key.
        // History and delta reads may also need the preceding statement.
        let needs_merge = self.tables.iter().any(|table| {
            if snapshot { table.has_pending() } else { table.needs_sequence_merge() }
        });
        if needs_merge {
            let mut raw = range.clone();
            if let Bound::Included(start) | Bound::Excluded(start) = &range.start {
                if let Ok((key, _)) = super::decode_key(start) {
                    raw.start = Bound::Included(super::row_prefix(self.tablet, &key));
                }
            }
            if let Bound::Included(end) | Bound::Excluded(end) = &range.end {
                if let Ok((key, _)) = super::decode_key(end) {
                    raw.end = Bound::Excluded(super::row_end(self.tablet, &key));
                }
            }
            let before = match versions {
                VersionSelection::Before(version, sequence) => Some((version, sequence)),
                _ => None,
            };
            // Compare physical fences only after expanding both bounds to include
            // all pending and resolved versions of the boundary rows.
            let streams = self.tables.iter()
                .filter(|table| table.may_overlap(&raw.start, &raw.end))
                .map(|table| {
                    let rows = RowStream::new(table.clone(), raw.clone(), reverse, projection.clone());
                    (table.clone(), VersionStream { rows, head: None })
                })
                .collect();
            return Rows::Mixed(MixedRows {
                streams,
                scratch: RowScratch::default(),
                range,
                reverse,
                lease: lease.cloned(),
                before,
                key: Vec::new(),
                buffered: BTreeMap::new().into_values(),
            });
        }
        Rows::Committed(CommittedRows {
            streams: self
                .tables
                .iter()
                .enumerate()
                .filter(|(_, table)| table.may_overlap(&range.start, &range.end))
                .map(|(index, table)| {
                    let table = match lease {
                        Some(pin) => StreamTable::Snapshot(pin.clone(), index),
                        None => StreamTable::Independent(table.clone()),
                    };
                    match versions {
                        VersionSelection::Snapshot(window) => RowStream::for_snapshot(
                            table, range.clone(), reverse, projection.clone(), window.after, window.through,
                        ),
                        _ => RowStream::new(table, range.clone(), reverse, projection.clone()),
                    }
                })
                .collect(),
            reverse,
            scratch: RowScratch::default(),
            snapshot,
        })
    }
}

impl Iterator for CommittedRows {
    type Item = Result<PhysicalRow, Error>;

    fn next(&mut self) -> Option<Self::Item> {
        match self.next_batch().transpose()? {
            Ok((mut batch, _)) => batch.next().map(|r| r.map_err(Error::sstable)),
            Err(e) => Some(Err(e)),
        }
    }
}

impl CommittedRows {
    pub(super) fn visit<E: From<Error>>(
        &mut self,
        mut limit: usize,
        visit: &mut impl FnMut(&[u8], ScanVersion, &[u8]) -> Result<(), E>,
    ) -> Result<(), E> {
        let single = self.streams.len() == 1;
        while limit != 0 {
            let Some((mut batch, _)) = self.next_batch()? else { break };
            while let Some(item) = batch.next_with(|key, version, value| {
                if let Some(value) = value {
                    limit -= 1;
                    visit(key, ScanVersion::Committed { version }, value)?;
                }
                Ok::<_, E>(())
            }) {
                item.map_err(Error::sstable)??;
                if !single || limit == 0 { break; }
            }
        }
        Ok(())
    }

    #[inline]
    pub(super) fn next_batch(&mut self) -> Result<Option<(storage::sstable::RowBatch<'_>, u64)>, Error> {
        let mut selected: Option<(storage::sstable::RowBatch<'_>, (u64, u64))> = None;
        for stream in &mut self.streams {
            let mut batch = stream.batch(&mut self.scratch).map_err(Error::sstable)?;
            let Some((key, stamp)) = batch.head() else { continue };
            let rank = stamp.committed_order().ok_or(Error::Corrupt)?;
            if let Some((prior, previous)) = &mut selected {
                let other = prior.head().unwrap().0;
                let order = key.cmp(other);
                if self.snapshot && order.is_eq() {
                    // Both versions passed the same snapshot window. Drop the
                    // older head before either stream fetches its overflow data.
                    if rank <= *previous {
                        batch.discard();
                        continue;
                    }
                    prior.discard();
                } else {
                    let order = order.then_with(|| previous.0.cmp(&rank.0));
                    let order = if self.reverse { order.reverse() } else { order };
                    if !order.is_lt() {
                        continue;
                    }
                }
            }
            selected = Some((batch, rank));
        }
        Ok(selected.map(|(batch, (version, _))| (batch, version)))
    }
}

pub(crate) enum Rows {
    Committed(CommittedRows),
    Mixed(MixedRows),
}

impl Iterator for Rows {
    type Item = Result<PhysicalRow, Error>;

    fn next(&mut self) -> Option<Self::Item> {
        match self {
            Self::Committed(rows) => rows.next(),
            Self::Mixed(rows) => rows.next(),
        }
    }
}

type VersionRow = Result<PhysicalRow<FrozenRowVersion>, storage::sstable::Error>;

struct VersionStream {
    rows: RowStream<PinnedTable>,
    // Like Peekable, remember EOF and defer errors until the head is consumed.
    // Only pulling a new head needs the shared scratch.
    head: Option<Option<VersionRow>>,
}

impl VersionStream {
    fn peek(&mut self, scratch: &mut RowScratch) -> Option<&VersionRow> {
        self.head.get_or_insert_with(|| self.rows.next_version(scratch)).as_ref()
    }

    fn take_head(&mut self) -> VersionRow {
        self.head.take().flatten().expect("peeked a version")
    }
}

pub(crate) struct MixedRows {
    streams: Vec<(PinnedTable, VersionStream)>,
    scratch: RowScratch,
    reverse: bool,
    range: crate::kv::Range,
    lease: Option<Arc<ReadPin>>,
    before: Option<(u64, u64)>,
    key: Vec<u8>,
    buffered: std::collections::btree_map::IntoValues<u64, (u64, PhysicalRow)>,
}

impl Iterator for MixedRows {
    type Item = Result<PhysicalRow, Error>;

    fn next(&mut self) -> Option<Self::Item> {
        self.advance(None).transpose().map(|row| row.map(|(_, row)| row))
    }
}

impl Rows {
    /// Compaction must retain the winning statement number until all siblings
    /// at this commit have been considered. Ordinary reads only need the image.
    pub(crate) fn sequenced(
        mut self, decisions: &BTreeMap<TxId, Outcome>,
    ) -> impl Iterator<Item = Result<(u64, PhysicalRow), Error>> + '_ {
        std::iter::from_fn(move || match &mut self {
            Self::Committed(rows) => rows.next().map(|row| row.map(|r| (u64::MAX, r))),
            Self::Mixed(rows) => rows.advance(Some(decisions)).transpose(),
        })
    }
}

impl MixedRows {
    fn advance(&mut self, decisions: Option<&BTreeMap<TxId, Outcome>>) -> Result<Option<(u64, PhysicalRow)>, Error> {
        loop {
            // Physical order is newest first. Consume the ordered winners directly.
            let next = if self.reverse { self.buffered.next() } else { self.buffered.next_back() };
            if let Some(row) = next {
                return Ok(Some(row));
            }
            let mut key: Option<&Vec<u8>> = None;
            for (_, stream) in &mut self.streams {
                if let Some(row) = stream.peek(&mut self.scratch) {
                    let Ok(row) = row else { return Err(Error::sstable(stream.take_head().unwrap_err())) };
                    if key.is_none_or(|old| if self.reverse { row.key > *old } else { row.key < *old }) {
                        key = Some(&row.key);
                    }
                }
            }
            let Some(key) = key else { return Ok(None) };
            self.key.clone_from(key);
            let mut single = None;
            let mut versions = BTreeMap::new();
            let tablet = self.streams[0].0.tablet();
            for (table, stream) in &mut self.streams {
                while stream.peek(&mut self.scratch).is_some_and(|row| row.as_ref().is_ok_and(|row| row.key == self.key)) {
                    let row = stream.take_head().map_err(Error::sstable)?;
                    let (version, sequence) = match row.version {
                        FrozenRowVersion::Pending { transaction, sequence } => {
                            let version = if let Some(lease) = &self.lease {
                                match table.pending_visibility(&lease.overlay, transaction, sequence).map_err(Error::transaction)? {
                                    None => continue,
                                    Some(VisibleVersion::OwnWrite) => u64::MAX,
                                    Some(VisibleVersion::Committed { version }) => version,
                                }
                            } else if let Some(decisions) = decisions {
                                // Both streams use the same frozen decision. A later commit
                                // must appear only in the pending output of this rewrite.
                                let Outcome::Committed { version } = decisions[&transaction] else { continue };
                                if table.is_undone(transaction, sequence).map_err(Error::transaction)? { continue; }
                                version
                            } else {
                                match table.pending_outcome(transaction, sequence).map_err(Error::transaction)? {
                                    Outcome::Committed { version } => version,
                                    _ => continue,
                                }
                            };
                            (version, sequence)
                        }
                        stamp => stamp.committed_order().ok_or(Error::Corrupt)?,
                    };
                    if self.before.is_some_and(|(base_version, base_sequence)|
                        version > base_version || (version == base_version && sequence >= base_sequence)) {
                        continue;
                    }
                    let mut encoded = super::row_prefix(tablet, &self.key);
                    encoded.extend_from_slice(&(!version).to_be_bytes());
                    let bounds = (self.range.start.as_ref().map(Vec::as_slice), self.range.end.as_ref().map(Vec::as_slice));
                    if !RangeBounds::<[u8]>::contains(&bounds, encoded.as_slice()) {
                        continue;
                    }
                    // Delay allocating an ordered map until a second candidate
                    // survives visibility and range checks for the same key.
                    let candidate = (sequence, PhysicalRow { key: row.key, version, data: row.data });
                    if let Some((first, winner)) = single.take() {
                        versions.insert(first, winner);
                    } else if versions.is_empty() {
                        single = Some((version, candidate));
                        continue;
                    }
                    if versions.get(&version).is_none_or(|(previous, _)| sequence > *previous) {
                        versions.insert(version, candidate);
                    }
                }
            }
            if let Some((_, winner)) = single {
                return Ok(Some(winner));
            }
            self.buffered = versions.into_values();
        }
    }
}

impl super::TabletStore {
    pub(crate) fn row_writer(
        &self,
        tablet: transaction::TabletId,
    ) -> Result<storage::sstable::RowWriter<'_>, Error> {
        let writer = storage::sstable::Writer::new_spanning(
            self.tables.data_file()?,
            tablet,
            storage::io::GrowthPolicy { max_bytes: i64::MAX as u64, next_bytes: self.layout.growth_bytes },
            storage::io::SpaceBudget::default(),
        ).map_err(Error::sstable)?;
        Ok(storage::sstable::RowWriter::new(writer, 4096).map_err(Error::sstable)?.with_policy(self.layout.policy))
    }
}

impl TabletView {
    pub(super) fn sample_block_starts(
        &self,
        range: &crate::kv::Range,
        keep: impl Fn(&[u8]) -> bool,
    ) -> Result<Vec<Vec<u8>>, Error> {
        let mut split_keys = Vec::new();
        let mut scratch = Vec::new();
        for table in &self.tables {
            table.visit_blocks(&range.start, &range.end, |block, _| {
                for position in 0..block.microblock_count() {
                    let child = block.projected(position, &mut scratch, Some(&[0]))?;
                    let key = child.cell(0, 0)?.bytes()?;
                    if keep(key) {
                        split_keys.push(key.to_vec());
                    }
                }
                Ok(())
            }).map_err(Error::sstable)?;
        }
        split_keys.sort_unstable();
        split_keys.dedup();
        Ok(split_keys)
    }
}
