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

use std::iter::Peekable;

use crate::{Error, PhysicalRow, PhysicalTablet, sstable};

pub(crate) struct Rows<'a> {
    streams: Vec<Peekable<sstable::Rows<'a>>>,
    reverse: bool,
}

impl PhysicalTablet {
    pub(crate) fn table_references(&self) -> Vec<storage_io::BlockObjectRef> {
        self.tables.iter().map(|table| table.reference()).collect()
    }

    pub(crate) fn disk_rows(&self, range: kv::Range, reverse: bool) -> Rows<'_> {
        Rows {
            streams: self
                .tables
                .iter()
                .map(|table| table.rows(range.clone(), reverse).peekable())
                .collect(),
            reverse,
        }
    }
}

impl Iterator for Rows<'_> {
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

impl crate::TabletStore {
    pub(crate) fn row_writer(
        &self,
        tablet: transaction::TabletId,
    ) -> Result<sstable::RowWriter<'_>, Error> {
        let writer = self.tables.writer(
            tablet,
            crate::TABLE_BLOCK_BYTES as usize - storage_io::HEADER_PAGE_SIZE,
            storage_io::GrowthPolicy {
                max_bytes: i64::MAX as u64,
                next_bytes: 32 * 1024 * 1024,
            },
            storage_io::SpaceBudget::default(),
        )?;
        Ok(sstable::RowWriter::new(writer, 4096)?)
    }
}

pub(crate) struct RangeEstimate {
    pub(crate) bytes: u64,
    pub(crate) split_keys: Vec<Vec<u8>>,
}

impl PhysicalTablet {
    pub(crate) fn native_estimate(
        &self,
        range: &kv::Range,
        keep: impl Fn(&[u8]) -> bool,
    ) -> Result<RangeEstimate, Error> {
        let mut bytes: u64 = 0;
        let mut split_keys = Vec::new();
        for table in &self.tables {
            table.visit_blocks(range, |block, len| {
                bytes = bytes.saturating_add(len);
                for position in 0..block.microblock_count() {
                    let key = block.microblock(position)?.cell(0, 0)?.bytes()?;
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
        range: &kv::Range,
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
