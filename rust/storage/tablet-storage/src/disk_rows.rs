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
use transaction::{FrozenRowVersion, Outcome, PhysicalReadLease, VisibleVersion};


use crate::{Error, PhysicalRow, TabletView, sstable};

pub(crate) struct CommittedRows {
    streams: Vec<Peekable<sstable::Rows<Arc<sstable::Sstable>>>>,
    reverse: bool,
}

impl TabletView {
    pub(crate) fn table_references(&self) -> Vec<storage_io::BlockObjectRef> {
        self.tables.iter().map(|table| table.reference()).collect()
    }

    pub(crate) fn disk_rows(&self, range: storage_metadata::Range, reverse: bool) -> Rows {
        self.project_disk_rows(range, reverse, None, None, true, None)
    }

    pub(crate) fn project_disk_rows(
        &self,
        range: storage_metadata::Range,
        reverse: bool,
        lease: Option<&Arc<PhysicalReadLease>>,
        before: Option<(u64, u64)>,
        include_values: bool,
        columns: Option<Arc<[u32]>>,
    ) -> Rows {
        let projection = if include_values {
            columns.map_or(sstable::Projection::All, sstable::Projection::Columns)
        } else {
            sstable::Projection::Keys
        };
        if self.tables.iter().any(|table| table.has_pending()) {
            let mut raw = range.clone();
            if let Bound::Included(start) | Bound::Excluded(start) = &range.start {
                if let Ok((key, _)) = crate::decode_key(start) {
                    raw.start = Bound::Included(crate::row_prefix(self.tablet, &key));
                }
            }
            if let Bound::Included(end) | Bound::Excluded(end) = &range.end {
                if let Ok((key, _)) = crate::decode_key(end) {
                    raw.end = Bound::Excluded(crate::row_end(self.tablet, &key));
                }
            }
            return Rows::Mixed(MixedRows { streams: self.tables.iter().map(|table| {
                let rows = sstable::VersionRows::new(Arc::clone(table), raw.clone(), reverse, projection.clone());
                (Arc::clone(table), rows.peekable())
            }).collect(),
                range, reverse, lease: lease.cloned(), before, buffered: Vec::new().into_iter() });
        }
        Rows::Committed(CommittedRows {
            streams: self
                .tables
                .iter()
                .map(|table| {
                    let rows = sstable::Rows::new(Arc::clone(table), range.clone(), reverse, projection.clone());
                    rows.peekable()
                })
                .collect(),
            reverse,
        })
    }
}

impl Iterator for CommittedRows {
    type Item = Result<PhysicalRow, Error>;

    fn next(&mut self) -> Option<Self::Item> {
        let mut selected = None;
        for (index, stream) in self.streams.iter_mut().enumerate() {
            let Some(row) = stream.peek() else {
                continue;
            };
            let Ok(row) = row else {
                return stream.next().map(|row| row.map_err(Error::from));
            };
            if selected
                .as_ref()
                .is_none_or(|(_, prior): &(usize, &PhysicalRow)| {
                    let order = row
                        .key
                        .cmp(&prior.key)
                        .then_with(|| prior.version.cmp(&row.version));
                    if self.reverse {
                        order.is_gt()
                    } else {
                        order.is_lt()
                    }
                })
            {
                selected = Some((index, row));
            }
        }
        let (index, _) = selected?;
        self.streams[index]
            .next()
            .map(|row| row.map_err(Error::from))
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
    streams: Vec<(Arc<sstable::Sstable>, Peekable<sstable::VersionRows<Arc<sstable::Sstable>>>)>,
    reverse: bool,
    range: storage_metadata::Range,
    lease: Option<Arc<PhysicalReadLease>>,
    before: Option<(u64, u64)>,
    buffered: std::vec::IntoIter<PhysicalRow>,
}

impl Iterator for MixedRows {
    type Item = Result<PhysicalRow, Error>;

    fn next(&mut self) -> Option<Self::Item> {
        self.advance().transpose()
    }
}

impl MixedRows {
    fn advance(&mut self) -> Result<Option<PhysicalRow>, Error> {
        loop {
            if let Some(row) = self.buffered.next() {
                return Ok(Some(row));
            }
            let mut key: Option<&Vec<u8>> = None;
            for (_, stream) in &mut self.streams {
                if let Some(row) = stream.peek() {
                    let Ok(row) = row else { return Err(stream.next().unwrap().unwrap_err().into()) };
                    if key.is_none_or(|old| if self.reverse { row.key > *old } else { row.key < *old }) {
                        key = Some(&row.key);
                    }
                }
            }
            let Some(key) = key.cloned() else { return Ok(None) };
            let mut versions = BTreeMap::new();
            let tablet = self.streams[0].0.tablet();
            for (table, stream) in &mut self.streams {
                while stream.peek().is_some_and(|row| row.as_ref().is_ok_and(|row| row.key == key)) {
                    let row = stream.next().unwrap()?;
                    let (version, sequence) = match row.version {
                        FrozenRowVersion::Committed { version } => (version, u64::MAX),
                        FrozenRowVersion::Pending { transaction, sequence } => {
                            let version = if let Some(lease) = &self.lease {
                                match lease.resolve_pending_row(transaction, sequence).map_err(Error::Transaction)? {
                                    None => continue,
                                    Some(VisibleVersion::OwnWrite) => u64::MAX,
                                    Some(VisibleVersion::Committed { version }) => version,
                                }
                            } else {
                                match table.pending_outcome(transaction, sequence).map_err(Error::Transaction)? {
                                    Outcome::Committed { version } => version,
                                    _ => continue,
                                }
                            };
                            (version, sequence)
                        }
                    };
                    if self.before.is_some_and(|(base_version, base_sequence)|
                        version > base_version || (version == base_version && sequence >= base_sequence)) {
                        continue;
                    }
                    let mut encoded = crate::row_prefix(tablet, &key);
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
            let mut rows: Vec<_> = versions.into_values().map(|(_, row)| row).collect();
            if !self.reverse { rows.reverse(); }
            self.buffered = rows.into_iter();
        }
    }
}

impl crate::TabletStore {
    pub(crate) fn row_writer(
        &self,
        tablet: transaction::TabletId,
    ) -> Result<sstable::RowWriter<'_>, Error> {
        let writer = sstable::Writer::new_spanning(
            self.tables.data_file()?,
            tablet,
            storage_io::GrowthPolicy { max_bytes: i64::MAX as u64, next_bytes: self.layout.growth_bytes },
            storage_io::SpaceBudget::default(),
        )?;
        Ok(sstable::RowWriter::new(writer, 4096)?.with_policy(self.layout.policy))
    }
}

pub(crate) struct RangeEstimate {
    pub(crate) bytes: u64,
    pub(crate) split_keys: Vec<Vec<u8>>,
}

impl TabletView {
    pub(crate) fn native_estimate(
        &self,
        range: &storage_metadata::Range,
        keep: impl Fn(&[u8]) -> bool,
    ) -> Result<RangeEstimate, Error> {
        let mut bytes: u64 = 0;
        let mut split_keys = Vec::new();
        for table in &self.tables {
            table.visit_blocks(&range.start, &range.end, |block, len| {
                bytes = bytes.saturating_add(len);
                for position in 0..block.microblock_count() {
                    let mut scratch = Vec::new();
                    let child = block.projected(position, &mut scratch, Some(&[0]))?;
                    let key = child.cell(0, 0)?.bytes()?;
                    if keep(key) {
                        split_keys.push(key.to_vec());
                    }
                }
                Ok(())
            })?;
        }
        split_keys.sort_unstable();
        split_keys.dedup();
        Ok(RangeEstimate { bytes, split_keys })
    }

    pub(crate) fn estimate_disk(
        &self,
        range: &storage_metadata::Range,
        parts: usize,
    ) -> Result<RangeEstimate, Error> {
        let mut estimate = self.native_estimate(range, |_| true)?;
        let count = estimate.split_keys.len();
        if parts <= 1 {
            estimate.split_keys.clear();
        } else if count > parts {
            let step = count.div_ceil(parts);
            estimate.split_keys = estimate
                .split_keys
                .into_iter()
                .skip(step)
                .step_by(step)
                .collect();
        }
        Ok(estimate)
    }
}
