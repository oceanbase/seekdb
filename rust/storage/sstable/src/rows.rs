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

use std::ops::{Bound, RangeBounds};
use std::sync::Arc;

use micro_block::{Cell, FlatDatum, FlatFinishOptions, FlatWriter};
use transaction::{FrozenRowVersion, FrozenTabletData};

use super::{Result, Sstable, Writer, append_index, index_writer};
use crate::{PhysicalRow, decode_key, row_namespace, row_prefix};

const COLUMNS: usize = 3;
const MAX_INLINE_PAYLOAD: usize = 256 * 1024;

pub struct RowWriter<'a> {
    table: Writer<'a>,
    microblock: FlatWriter,
    microblock_limit: usize,
    last_key: Option<Vec<u8>>,
    has_overflow: bool,
    has_pending: bool,
}

impl<'a> RowWriter<'a> {
    pub fn new(table: Writer<'a>, microblock_limit: usize) -> Result<Self> {
        if microblock_limit > table.limit / 2 {
            return Err(micro_block::Error::InvalidArgument.into());
        }
        Ok(Self {
            table,
            microblock: index_writer(COLUMNS, microblock_limit)?,
            microblock_limit,
            last_key: None,
            has_overflow: false,
            has_pending: false,
        })
    }

    /// Rows arrive in ascending key order and descending commit version order.
    pub fn append(&mut self, row: &PhysicalRow) -> Result<()> {
        self.append_version(&row.key, FrozenRowVersion::Committed { version: row.version }, &row.data)
    }

    pub fn append_version(&mut self, key: &[u8], version: FrozenRowVersion, data: &FrozenTabletData) -> Result<()> {
        if self.table.failed {
            return Err(micro_block::Error::InvalidData.into());
        }
        let result = self.append_row(key, version, data);
        self.table.failed = result.is_err();
        result
    }

    fn append_row(&mut self, key: &[u8], version: FrozenRowVersion, data: &FrozenTabletData) -> Result<()> {
        let mut key = row_prefix(self.table.tablet, key);
        match version {
            FrozenRowVersion::Committed { version } if version != 0 && version != u64::MAX => {
                key.extend_from_slice(&(!version).to_be_bytes());
            }
            FrozenRowVersion::Pending { transaction, sequence } if transaction.0 != 0 && sequence != 0 => {
                let last = self.table.transactions.entry(transaction).or_default();
                *last = (*last).max(sequence);
                crate::append_pending_identity(&mut key, transaction, sequence);
            }
            _ => return Err(micro_block::Error::InvalidArgument.into()),
        }
        if self.last_key.as_ref().is_some_and(|last| last >= &key) {
            return Err(micro_block::Error::InvalidArgument.into());
        }
        let (tag, payload) = match data {
            FrozenTabletData::Value(payload) => (0, payload),
            FrozenTabletData::Delete(payload) => (1, payload),
            _ => return Err(micro_block::Error::InvalidArgument.into()),
        };
        if payload.len() > self.table.value_limit {
            return Err(micro_block::Error::SizeOverflow.into());
        }
        let upper_bound = self.table.limit / 2;
        let threshold = MAX_INLINE_PAYLOAD.min((self.table.normal_limit / 2).saturating_sub(key.len() + 256));
        let ordinal;
        let spill = payload.len() > threshold;
        let payload = if spill {
            ordinal = self.table.write_overflow(payload)?.to_le_bytes();
            FlatDatum::Outrow(&ordinal)
        } else {
            FlatDatum::RawBytes(payload)
        };
        let tag = [tag];
        let cells = [
            FlatDatum::RawBytes(&key),
            FlatDatum::RawBytes(&tag),
            payload,
        ];
        // One wide key can occupy a larger microblock. Leave room to repeat
        // its end key in the macroblock index.
        if !append_index(&mut self.microblock, &cells, upper_bound)? {
            self.seal_microblock()?;
            if !append_index(&mut self.microblock, &cells, upper_bound)? {
                return Err(micro_block::Error::OutputTooSmall.into());
            }
        }
        self.last_key = Some(key);
        self.has_overflow |= spill;
        self.has_pending |= matches!(version, FrozenRowVersion::Pending { .. });
        Ok(())
    }

    fn seal_microblock(&mut self) -> Result<()> {
        if self.microblock.row_count() != 0 {
            let bytes = self.microblock.finish(
                FlatFinishOptions {
                    single_version_rows: false,
                    contain_uncommitted_rows: self.has_pending,
                    is_last_row_last_flag: false,
                    has_string_out_row: false,
                    all_lob_in_row: !self.has_overflow,
                    has_min_merged_trans_version: false,
                    min_merged_trans_version: 0,
                    max_merged_trans_version: 0,
                },
                &[],
            )?;
            self.table.append_microblock(&bytes)?;
            self.microblock = index_writer(COLUMNS, self.microblock_limit)?;
            self.has_overflow = false;
            self.has_pending = false;
        }
        Ok(())
    }

    pub fn finish(mut self) -> Result<Option<Sstable>> {
        if self.table.failed {
            return Err(micro_block::Error::InvalidData.into());
        }
        self.seal_microblock()?;
        self.table.finish()
    }
}

struct StoredRow {
    key: Vec<u8>,
    version: FrozenRowVersion,
    deleted: bool,
    payload: StoredValue,
}

/// A pinned value which defers overflow I/O until the caller needs its bytes.
pub struct StoredValue(ValueLocation);

enum ValueLocation {
    Inline(Arc<[u8]>),
    Overflow(storage_io::BlockObject),
}

impl StoredValue {
    pub fn read(self) -> Result<Arc<[u8]>> {
        match self.0 {
            ValueLocation::Inline(bytes) => Ok(bytes),
            ValueLocation::Overflow(object) => Ok(Arc::from(super::read_object(&object)?)),
        }
    }
}

impl StoredRow {
    fn decode(self) -> Result<PhysicalRow<FrozenRowVersion>> {
        let payload = self.payload.read()?;
        let data = if self.deleted {
            FrozenTabletData::Delete(payload)
        } else {
            FrozenTabletData::Value(payload)
        };
        Ok(PhysicalRow {
            key: self.key,
            version: self.version,
            data,
        })
    }
}

/// Visits each macroblock once, retaining only that block's inline rows and LOB references.
pub struct VersionRows<'a> {
    table: &'a Sstable,
    cursor: RowCursor,
}

struct RowCursor {
    bounds: (Bound<Vec<u8>>, Bound<Vec<u8>>),
    blocks: std::ops::Range<usize>,
    rows: std::vec::IntoIter<StoredRow>,
    reverse: bool,
    failed: bool,
}

impl Sstable {
    /// Scan physical versions over encoded composite keys (key ascending, version descending).
    pub fn rows(&self, bounds: impl Into<(Bound<Vec<u8>>, Bound<Vec<u8>>)>, reverse: bool) -> Rows<'_> {
        Rows(self.version_rows(bounds, reverse))
    }

    pub fn version_rows(&self, bounds: impl Into<(Bound<Vec<u8>>, Bound<Vec<u8>>)>, reverse: bool) -> VersionRows<'_> {
        VersionRows { table: self, cursor: RowCursor::new(self, bounds.into(), reverse) }
    }

    /// Keep the physical table pinned for an independently owned scan.
    pub fn owned_rows(self: &Arc<Self>, bounds: impl Into<(Bound<Vec<u8>>, Bound<Vec<u8>>)>) -> OwnedRows {
        OwnedRows { table: self.clone(), cursor: RowCursor::new(self, bounds.into(), false) }
    }

    fn block_range(&self, start: &Bound<Vec<u8>>, end: &Bound<Vec<u8>>) -> std::ops::Range<usize> {
        let first = match start {
            Bound::Included(key) | Bound::Excluded(key) => {
                self.lower_bound(key).unwrap_or(self.macros.len())
            }
            Bound::Unbounded => 0,
        };
        let end = match end {
            Bound::Included(key) | Bound::Excluded(key) => self
                .lower_bound(key)
                .map_or(self.macros.len(), |index| index + 1),
            Bound::Unbounded => self.macros.len(),
        };
        first..end
    }

    pub fn visit_blocks(
        &self,
        start: &Bound<Vec<u8>>,
        end: &Bound<Vec<u8>>,
        mut visit: impl FnMut(crate::macro_block::Block<'_>, u64) -> Result<()>,
    ) -> Result<()> {
        for index in self.block_range(start, end) {
            let len = self.macros[index].object.reference().length.get();
            visit(self.read_macroblock(index)?.open()?, len)?;
        }
        Ok(())
    }
}

impl RowCursor {
    fn new(table: &Sstable, bounds: (Bound<Vec<u8>>, Bound<Vec<u8>>), reverse: bool) -> Self {
        let blocks = table.block_range(&bounds.0, &bounds.1);
        Self { bounds, blocks, rows: Vec::new().into_iter(), reverse, failed: false }
    }

    fn load(&self, table: &Sstable, index: usize) -> Result<Vec<StoredRow>> {
        let block = table.read_macroblock(index)?;
        let block = block.open()?;
        let owner = row_namespace(table.tablet);
        let bounds = (
            self.bounds.0.as_ref().map(Vec::as_slice),
            self.bounds.1.as_ref().map(Vec::as_slice),
        );
        let mut rows = Vec::new();
        for position in 0..block.microblock_count() {
            let micro = block.microblock(position)?;
            if micro.column_count() != COLUMNS {
                return Err(micro_block::Error::InvalidData.into());
            }
            for position in 0..micro.row_count() {
                let key = micro.cell(position, 0)?.bytes()?;
                if !RangeBounds::<[u8]>::contains(&bounds, key) {
                    continue;
                }
                if !key.starts_with(&owner) {
                    return Err(micro_block::Error::InvalidData.into());
                }
                let (key, version) =
                    decode_key(key).map_err(|_| micro_block::Error::InvalidData)?;
                let deleted = match micro.cell(position, 1)?.bytes()? {
                    [0] => false,
                    [1] => true,
                    _ => return Err(micro_block::Error::InvalidData.into()),
                };
                let payload = match micro.cell(position, 2)? {
                    Cell::Bytes(bytes) => ValueLocation::Inline(Arc::from(bytes)),
                    Cell::Outrow(bytes) => {
                        let raw = bytes
                            .try_into()
                            .map_err(|_| micro_block::Error::InvalidData)?;
                        let ordinal = usize::try_from(u64::from_le_bytes(raw)).map_err(|_| micro_block::Error::InvalidData)?;
                        ValueLocation::Overflow(table.overflow.get(ordinal).ok_or(micro_block::Error::InvalidData)?.clone())
                    }
                    _ => return Err(micro_block::Error::InvalidData.into()),
                };
                rows.push(StoredRow {
                    key,
                    version,
                    deleted,
                    payload: StoredValue(payload),
                });
            }
        }
        Ok(rows)
    }

    fn advance(&mut self, table: &Sstable) -> Result<Option<StoredRow>> {
        loop {
            let row = if self.reverse {
                self.rows.next_back()
            } else {
                self.rows.next()
            };
            if let Some(row) = row {
                return Ok(Some(row));
            }
            let block = if self.reverse {
                self.blocks.next_back()
            } else {
                self.blocks.next()
            };
            let Some(block) = block else {
                return Ok(None);
            };
            self.rows = self.load(table, block)?.into_iter();
        }
    }
}

impl Iterator for VersionRows<'_> {
    type Item = Result<PhysicalRow<FrozenRowVersion>>;

    fn next(&mut self) -> Option<Self::Item> {
        if self.cursor.failed {
            return None;
        }
        let next = self.cursor.advance(self.table).and_then(|row| row.map(StoredRow::decode).transpose());
        self.cursor.failed = next.is_err();
        next.transpose()
    }
}

pub struct Rows<'a>(VersionRows<'a>);

impl Iterator for Rows<'_> {
    type Item = Result<PhysicalRow>;

    fn next(&mut self) -> Option<Self::Item> {
        self.0.next().map(|row| {
            let PhysicalRow { key, version, data } = row?;
            match version {
                FrozenRowVersion::Committed { version } => Ok(PhysicalRow { key, version, data }),
                FrozenRowVersion::Pending { .. } => Err(micro_block::Error::InvalidData.into()),
            }
        })
    }
}


/// A committed row with a separately readable value, including a tombstone's
/// physical payload. Callers comparing keys can drop this without reading a LOB.
pub struct CommittedEntry {
    pub key: Vec<u8>,
    pub version: u64,
    pub deleted: bool,
    pub payload: StoredValue,
}

pub struct OwnedRows {
    table: Arc<Sstable>,
    cursor: RowCursor,
}

impl Iterator for OwnedRows {
    type Item = Result<CommittedEntry>;

    fn next(&mut self) -> Option<Self::Item> {
        if self.cursor.failed { return None; }
        let next = self.cursor.advance(&self.table).and_then(|row| {
            row.map(|row| match row.version {
                FrozenRowVersion::Committed { version } => Ok(CommittedEntry {
                    key: row.key, version, deleted: row.deleted, payload: row.payload,
                }),
                FrozenRowVersion::Pending { .. } => Err(micro_block::Error::InvalidData.into()),
            }).transpose()
        });
        self.cursor.failed = next.is_err();
        next.transpose()
    }
}
