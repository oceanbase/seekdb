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

use std::{collections::BTreeMap, iter::Peekable, ops::{Bound, RangeBounds}};

use std::sync::Arc;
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
    streams: Vec<storage::sstable::Rows<StreamTable>>,
    reverse: bool,
    snapshot: bool,
    leading_batch: Option<usize>,
}

pub(super) enum VersionSelection {
    All,
    Before(u64, u64),
    Snapshot {
        window: super::ScanWindow,
        prefix: Option<storage::sstable::run::Prefix>,
        candidates: Option<storage_row::KeyFilter>,
    },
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
        if self.tables.iter().any(|table| table.needs_sequence_merge()) {
            let range = super::point_range(self.tablet, key, upper);
            return self.project_disk_rows(range, false, None, VersionSelection::All, include_values, columns)
                .next().transpose();
        }
        // New flushes are appended. Probe them first, but use only the
        // table's version bound to skip reads. A tombstone also shadows
        // older values. On ties keep the first table in manifest order.
        let projection = projection(include_values, columns);
        let (lo, end) = storage::sstable::row_point_bounds(self.tablet, key, upper);
        let mut best: Option<PhysicalRow> = None;
        for table in self.tables.iter().rev() {
            if best.as_ref().is_some_and(|row| table.all_versions_before(row.version)) {
                continue;
            }
            let row = table.first_from(&lo, Bound::Excluded(&end), &projection).map_err(Error::sstable)?;
            if let Some(row) = row.filter(|row| best.as_ref().is_none_or(|prior| row.version >= prior.version)) {
                best = Some(row);
            }
        }
        Ok(best)
    }

    pub(crate) fn disk_rows(&self, range: crate::kv::Range, reverse: bool) -> Rows {
        self.project_disk_rows(range, reverse, None, VersionSelection::All, true, None)
    }

    fn whole_key_range(&self, range: &crate::kv::Range) -> crate::kv::Range {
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
        raw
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
        let (prefix, candidates) = match &versions {
            VersionSelection::Snapshot { prefix, candidates, .. } => (*prefix, candidates.as_ref()),
            _ => (None, None),
        };
        let eligible = |table: &PinnedTable| prefix.is_none_or(|p| p.may_match(table));
        if self.tables.iter().any(|table| table.needs_sequence_merge()) {
            // Snapshot bounds already span whole logical keys. Never widen
            // them when resolving versions directly in the snapshot window.
            let raw = if matches!(versions, VersionSelection::Snapshot { .. }) {
                range.clone()
            } else {
                self.whole_key_range(&range)
            };
            return Rows::Mixed(MixedRows { streams: self.tables.iter().filter(|table| eligible(table)).map(|table| {
                let rows = storage::sstable::VersionRows::new(table.clone(), raw.clone(), reverse, projection.clone())
                    .with_candidates(candidates.cloned());
                (table.clone(), rows.peekable())
            }).collect(),
                range, reverse, lease: lease.cloned(), selection: versions, buffered: Vec::new().into_iter() });
        }
        Rows::Committed(CommittedRows {
            streams: self
                .tables
                .iter()
                .enumerate()
                .filter(|(_, table)| eligible(table))
                .map(|(index, table)| {
                    use storage::sstable::Rows;
                    let table = match lease {
                        Some(pin) => StreamTable::Snapshot(pin.clone(), index),
                        None => StreamTable::Independent(table.clone()),
                    };
                    match versions {
                        VersionSelection::Snapshot { window, .. } => Rows::for_snapshot(
                            table, range.clone(), reverse, projection.clone(), window.after, window.through,
                        ).with_candidates(candidates.cloned()),
                        _ => Rows::new(table, range.clone(), reverse, projection.clone()),
                    }
                })
                .collect(),
            reverse,
            snapshot: matches!(versions, VersionSelection::Snapshot { .. }),
            leading_batch: None,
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
        let committed = |version| match version {
            FrozenRowVersion::Committed { version } | FrozenRowVersion::Resolved { version, .. } => Ok(version),
            _ => Err(Error::Corrupt),
        };
        // Other streams have not moved since we compared their heads.
        // Refill invalidates the comparison, even on the same stream.
        if let Some(index) = self.leading_batch {
            if self.streams[index].has_buffered_rows() {
                let batch = self.streams[index].batch().map_err(Error::sstable)?;
                let version = committed(batch.head().ok_or(Error::Corrupt)?.1)?;
                return Ok(Some((batch, version)));
            }
            self.leading_batch = None;
        }
        let precedes = |batch: &storage::sstable::RowBatch<'_>, key: &[u8]| {
            let end = batch.end_key().unwrap();
            if self.reverse { end > key } else { end < key }
        };
        let mut leading_batch = None;
        let mut selected: Option<(storage::sstable::RowBatch<'_>, u64)> = None;
        for (index, stream) in self.streams.iter_mut().enumerate() {
            let mut batch = stream.batch().map_err(Error::sstable)?;
            let Some((key, version)) = batch.head() else { continue };
            let version = committed(version)?;
            if let Some((prior, previous)) = &mut selected {
                let other = prior.head().unwrap().0;
                let order = key.cmp(other);
                if self.snapshot && order.is_eq() {
                    // Both versions passed the same snapshot window. Drop the
                    // older head before either stream fetches its overflow data.
                    leading_batch = None;
                    if version <= *previous {
                        batch.discard();
                        continue;
                    }
                    prior.discard();
                } else {
                    let order = order.then_with(|| (*previous).cmp(&version));
                    let order = if self.reverse { order.reverse() } else { order };
                    if !order.is_lt() {
                        if leading_batch.is_some() && !precedes(prior, key) {
                            leading_batch = None;
                        }
                        continue;
                    }
                    // The previous winner is the closest of all earlier
                    // heads. Equality must still resolve versions normally.
                    leading_batch = precedes(&batch, other).then_some(index);
                }
            } else {
                leading_batch = Some(index);
            }
            selected = Some((batch, version));
        }
        self.leading_batch = leading_batch;
        Ok(selected)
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

pub(crate) struct MixedRows {
    streams: Vec<(PinnedTable, Peekable<storage::sstable::VersionRows<PinnedTable>>)>,
    reverse: bool,
    range: crate::kv::Range,
    lease: Option<Arc<ReadPin>>,
    selection: VersionSelection,
    buffered: std::vec::IntoIter<(u64, PhysicalRow)>,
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
            if let Some(row) = self.buffered.next() {
                return Ok(Some(row));
            }
            let mut key: Option<&Vec<u8>> = None;
            for (_, stream) in &mut self.streams {
                if let Some(row) = stream.peek() {
                    let Ok(row) = row else { return Err(Error::sstable(stream.next().unwrap().unwrap_err())) };
                    if key.is_none_or(|old| if self.reverse { row.key > *old } else { row.key < *old }) {
                        key = Some(&row.key);
                    }
                }
            }
            let Some(key) = key.cloned() else { return Ok(None) };
            let mut versions = BTreeMap::new();
            let mut winner: Option<(u64, PhysicalRow)> = None;
            let tablet = self.streams[0].0.tablet();
            for (table, stream) in &mut self.streams {
                while stream.peek().is_some_and(|row| row.as_ref().is_ok_and(|row| row.key == key)) {
                    let row = stream.next().unwrap().map_err(Error::sstable)?;
                    let (version, sequence) = match row.version {
                        FrozenRowVersion::Committed { version } => (version, u64::MAX),
                        FrozenRowVersion::Resolved { version, sequence } => (version, sequence),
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
                    };
                    match self.selection {
                        // All statements for the same key are adjacent in each
                        // input. Keep tombstones until the memory overlay is merged.
                        VersionSelection::Snapshot { window, .. } => {
                            if window.contains(version) && winner.as_ref().is_none_or(|(seq, old)|
                                (version, sequence) > (old.version, *seq))
                            {
                                winner = Some((sequence, PhysicalRow { key: row.key, version, data: row.data }));
                            }
                            continue;
                        }
                        VersionSelection::Before(v, s) if (version, sequence) >= (v, s) => continue,
                        _ => {}
                    }
                    let mut encoded = super::row_prefix(tablet, &key);
                    encoded.extend_from_slice(&(!version).to_be_bytes());
                    let bounds = (self.range.start.as_ref().map(Vec::as_slice), self.range.end.as_ref().map(Vec::as_slice));
                    if !RangeBounds::<[u8]>::contains(&bounds, encoded.as_slice()) {
                        continue;
                    }
                    if versions.get(&version).is_none_or(|(previous, _)| sequence > *previous) {
                        versions.insert(version, (sequence, PhysicalRow { key: row.key, version, data: row.data }));
                    }
                }
            }
            if matches!(self.selection, VersionSelection::Snapshot { .. }) {
                if winner.is_some() { return Ok(winner); }
                continue;
            }
            let mut rows: Vec<_> = versions.into_values().collect();
            if !self.reverse { rows.reverse(); }
            self.buffered = rows.into_iter();
        }
    }
}

impl super::TabletStore {
    pub(crate) fn row_writer(
        &self,
        tablet: transaction::TabletId,
    ) -> Result<storage::sstable::RowWriter<'_>, Error> {
        self.writer_with_limit(tablet, 4096)
    }

    /// Larger blocks amortize decompression during scans of narrow tables.
    /// Retain smaller blocks on wide tables to limit point read amplification.
    pub(super) fn layout_writer(
        &self,
        tablet: transaction::TabletId,
        layout: Option<std::sync::Arc<storage_row::Layout>>,
    ) -> Result<storage::sstable::RowWriter<'_>, Error> {
        let Some(layout) = layout else { return self.row_writer(tablet) };
        let writer = if layout.columns().len() <= 8 {
            self.writer_with_limit(tablet, 16 * 1024)?
        } else {
            self.row_writer(tablet)?
        };
        writer.with_layout(Some(layout)).map_err(Error::sstable)
    }

    /// Pending rows keep their complete image across uncommitted schema
    /// changes. Group wide images so a scan can amortize decompression.
    pub(super) fn pending_writer(
        &self,
        tablet: transaction::TabletId,
    ) -> Result<storage::sstable::RowWriter<'_>, Error> {
        self.writer_with_limit(tablet, 32 * 1024)
    }

    fn writer_with_limit(
        &self,
        tablet: transaction::TabletId,
        limit: usize,
    ) -> Result<storage::sstable::RowWriter<'_>, Error> {
        let writer = storage::sstable::Writer::new_spanning(
            self.tables.data_file()?,
            tablet,
            storage::io::GrowthPolicy { max_bytes: i64::MAX as u64, next_bytes: self.layout.growth_bytes },
            storage::io::SpaceBudget::default(),
        ).map_err(Error::sstable)?;
        Ok(storage::sstable::RowWriter::new(writer, limit).map_err(Error::sstable)?.with_policy(self.layout.policy))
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
