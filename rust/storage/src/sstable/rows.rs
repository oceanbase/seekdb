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

use std::ops::{Bound, Range, RangeBounds};
use std::sync::Arc;

use crate::sstable::micro_block::{self, Cell, FlatDatum, FlatFinishOptions, FlatWriter};
use storage_row::{Encoder, Fields, Layout};
use micro_block::Error::InvalidData;
use storage_row::{FrozenRowVersion, FrozenTabletData};

use super::{Result, Sstable, Writer, append_index, index_writer};
use crate::sstable::{PhysicalRow, decode_key, row_namespace, row_prefix};

const COLUMNS: usize = 3;

fn width(layout: Option<&Layout>) -> usize {
    layout.map_or(COLUMNS, |l| (l.columns().len() + 1).max(COLUMNS))
}
const MAX_INLINE_PAYLOAD: usize = 256 * 1024;

pub struct RowWriter<'a> {
    table: Writer<'a>,
    microblock: FlatWriter,
    microblock_limit: usize,
    last_key: Option<Vec<u8>>,
    policy: crate::sstable::BlockPolicy,
    has_overflow: bool,
    has_pending: bool,
    micro_through: u64,
}

impl<'a> RowWriter<'a> {
    pub fn new(mut table: Writer<'a>, microblock_limit: usize) -> Result<Self> {
        if table.macros.is_empty() && table.pending.end_key().is_empty() {
            table.single_through = 0;
        }
        if microblock_limit > table.limit / 2 {
            return Err(micro_block::Error::InvalidArgument.into());
        }
        Ok(Self {
            table,
            microblock: index_writer(COLUMNS, microblock_limit)?,
            microblock_limit,
            last_key: None,
            policy: Default::default(),
            has_overflow: false,
            has_pending: false,
            micro_through: 0,
        })
    }

    pub fn with_policy(mut self, policy: crate::sstable::BlockPolicy) -> Self {
        self.policy = policy;
        self
    }

    pub fn with_layout(mut self, layout: Option<Arc<Layout>>) -> Result<Self> {
        if self.last_key.is_some() { return Err(InvalidData.into()); }
        if let Some(schema) = &layout {
            self.microblock = index_writer(width(Some(schema)), self.microblock_limit)?;
        }
        self.table.layout = layout;
        Ok(self)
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
        let prefix_len = key.len();
        match version {
            FrozenRowVersion::Resolved { version, sequence }
                if version != 0 && version != u64::MAX && sequence != 0 => {
                self.table.has_resolved = true;
                key.extend_from_slice(&(!version).to_be_bytes());
                key.extend_from_slice(&(!sequence).to_be_bytes());
            }
            FrozenRowVersion::Committed { version } if version != 0 && version != u64::MAX => {
                key.extend_from_slice(&(!version).to_be_bytes());
            }
            FrozenRowVersion::Pending { transaction, sequence } if transaction.0 != 0 && sequence != 0 => {
                let last = self.table.transactions.entry(transaction).or_default();
                *last = (*last).max(sequence);
                crate::sstable::append_pending_identity(&mut key, transaction, sequence);
            }
            _ => return Err(micro_block::Error::InvalidArgument.into()),
        }
        if self.last_key.as_ref().is_some_and(|last| last >= &key) {
            return Err(micro_block::Error::InvalidArgument.into());
        }
        let continues = self.last_key.as_ref().is_some_and(|last| last.starts_with(&key[..prefix_len]));
        let single_through = match version {
            FrozenRowVersion::Committed { version } | FrozenRowVersion::Resolved { version, .. }
                if !continues => version,
            _ => u64::MAX,
        };
        let (tag, payload) = match data {
            FrozenTabletData::Value(payload) => (0, payload),
            FrozenTabletData::Delete(payload) => (1, payload),
            _ => return Err(micro_block::Error::InvalidArgument.into()),
        };
        if payload.len() > self.table.value_limit {
            return Err(micro_block::Error::SizeOverflow.into());
        }
        let upper_bound = self.table.limit / 2;
        let layout = self.table.layout.clone();
        let count = width(layout.as_deref());
        // Keep the version's writer beside the schema generation so it
        // survives column projection without changing column ordinals.
        let mut header = [tag; 9];
        let mut header_len = 1;
        let mut values = Vec::with_capacity(count - 2);
        if let (0, Some(layout)) = (tag, layout.as_ref()) {
            let generation = u32::from_le_bytes(*payload.last_chunk().ok_or(InvalidData)?);
            if generation > layout.generation() { return Err(InvalidData.into()); }
            header[1..5].copy_from_slice(&generation.to_le_bytes());
            header_len = 5;
            let mut fields = Fields::new(payload).ok_or(InvalidData)?;
            for col in &layout.columns()[1..] {
                values.push(if col.present(generation) {
                    let (id, value) = fields.next_value().flatten().ok_or(InvalidData)?;
                    if id != col.id { return Err(InvalidData.into()); }
                    value.map_or(FlatDatum::Null, FlatDatum::RawBytes)
                } else { FlatDatum::Nop });
            }
            let mut trailer = fields.next_value().flatten().ok_or(InvalidData)?;
            if let (Layout::WRITER_XID, Some(bytes)) = trailer {
                if bytes.len() != 4 { return Err(InvalidData.into()); }
                header[5..].copy_from_slice(bytes);
                header_len = 9;
                trailer = fields.next_value().flatten().ok_or(InvalidData)?;
            }
            if trailer != (Layout::GENERATION, Some(&header[1..5]))
                || fields.next_value() != Some(None) { return Err(InvalidData.into()); }
        } else {
            values.push(FlatDatum::RawBytes(payload));
        }
        values.resize(count - 2, FlatDatum::Nop);
        let mut inline = (self.table.normal_limit / 2).saturating_sub(key.len() + 256 + count * 12);
        let mut ordinals = Vec::with_capacity(values.len());
        for value in &values {
            ordinals.push(match value {
                FlatDatum::RawBytes(bytes) if !bytes.is_empty() && bytes.len() > inline.min(MAX_INLINE_PAYLOAD) => {
                    Some(self.table.write_overflow(bytes)?.to_le_bytes())
                }
                FlatDatum::RawBytes(bytes) => { inline -= bytes.len(); None }
                _ => None,
            });
        }
        let spill = ordinals.iter().any(Option::is_some);
        let mut cells = Vec::with_capacity(count);
        cells.push(FlatDatum::RawBytes(&key));
        cells.push(FlatDatum::RawBytes(&header[..header_len]));
        cells.extend(values.into_iter().zip(&ordinals).map(|(value, ordinal)| match ordinal {
            Some(bytes) => FlatDatum::Outrow(bytes),
            None => value,
        }));
        // One wide key can occupy a larger microblock. Leave room to repeat
        // its end key in the macroblock index.
        if !append_index(&mut self.microblock, &cells, upper_bound)? {
            // A key can straddle a macro boundary. Disqualify both sides
            // before sealing the first one so reuse never splits its chain.
            if continues { self.micro_through = u64::MAX; }
            self.seal_microblock()?;
            if !append_index(&mut self.microblock, &cells, upper_bound)? {
                return Err(micro_block::Error::OutputTooSmall.into());
            }
        }
        self.table.single_through = self.table.single_through.max(single_through);
        self.micro_through = self.micro_through.max(single_through);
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
            let stored = self.policy.seal(&bytes, self.table.layout.as_deref())?;
            self.table.append(&bytes, &stored, self.micro_through)?;
            self.micro_through = 0;
            self.microblock = index_writer(width(self.table.layout.as_deref()), self.microblock_limit)?;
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
enum StoredValue {
    Inline(Arc<[u8]>),
    Overflow(crate::io::BlockObject),
    Columns(u32, Option<[u8; 4]>, Vec<(u32, Option<StoredValue>)>),
}

impl StoredValue {
    fn cell(table: &Sstable, cell: Cell<'_>) -> Result<Self> {
        Ok(match cell {
            Cell::Bytes(bytes) => Self::Inline(Arc::from(bytes)),
            Cell::UInt(value) => Self::Inline(Arc::from(value.to_le_bytes())),
            Cell::Outrow(bytes) => {
                let raw = bytes.try_into().map_err(|_| InvalidData)?;
                let ordinal = usize::try_from(u64::from_le_bytes(raw)).map_err(|_| InvalidData)?;
                Self::Overflow(table.overflow.get(ordinal).ok_or(InvalidData)?.clone())
            }
            _ => return Err(InvalidData.into()),
        })
    }

    fn read(self) -> Result<Arc<[u8]>> {
        match self {
            StoredValue::Columns(generation, writer, fields) => {
                let mut row = Encoder::with_capacity(20 + fields.len() * 16);
                let mut size = storage_row::IMAGE_HEADER_BYTES
                    + writer.as_ref().map_or(0, |id| storage_row::field_size(Some(id)));
                for (id, value) in fields {
                    let bytes = value.map(Self::read).transpose()?;
                    size += storage_row::field_size(bytes.as_deref());
                    if size > crate::sstable::MAX_STORED_VALUE_BYTES { return Err(InvalidData.into()); }
                    row.push(id, bytes.as_deref()).ok_or(InvalidData)?;
                }
                if let Some(xid) = writer {
                    row.push(Layout::WRITER_XID, Some(&xid)).ok_or(InvalidData)?;
                }
                Ok(Arc::from(row.finish_image(generation).ok_or(InvalidData)?))
            }
            StoredValue::Inline(bytes) => Ok(bytes),
            StoredValue::Overflow(object) => Ok(Arc::from(super::read_object(&object)?)),
        }
    }
}

impl StoredRow {
    fn decode(self, opaque_projection: Option<&[u32]>) -> Result<PhysicalRow<FrozenRowVersion>> {
        let payload = self.payload.read()?;
        let data = if self.deleted {
            FrozenTabletData::Delete(payload)
        } else if let Some(ids) = opaque_projection {
            // A restored image may carry a complete framed row in one cell.
            let selected = storage_row::project(&payload, std::iter::empty(), ids, payload.len()).ok_or(InvalidData)?;
            FrozenTabletData::Value(selected.into())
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
pub struct VersionRows<T> {
    table: T,
    cursor: RowCursor,
}

/// A scan cannot change projection once it has buffered rows.
#[derive(Clone)]
pub enum Projection {
    All,
    Keys,
    Columns(Arc<[u32]>),
}

/// Resolve physical IDs once for each SSTable, including older generations.
enum ReadSelection {
    All,
    Keys,
    Ordinals(Vec<u32>),
    Framed(Arc<[u32]>),
}

/// Distances are in macroblocks, measured from the last demand read. Grow
/// by one per block consumed, so short scans never fill a large window.
#[derive(Default)]
struct PrefetchWindow {
    capacity: usize,
    target: usize,
    ahead: usize,
}

impl PrefetchWindow {
    fn advance(
        &mut self,
        remaining: Range<usize>,
        reverse: bool,
        mut hint: impl FnMut(usize) -> bool,
    ) {
        self.ahead = self.ahead.saturating_sub(1);
        while self.ahead < self.target.min(remaining.len()) {
            let next = if reverse {
                remaining.end - 1 - self.ahead
            } else {
                remaining.start + self.ahead
            };
            if !hint(next) {
                break;
            }
            self.ahead += 1;
        }
        self.target = (self.target + 1).min(self.capacity);
    }
}

struct RowCursor {
    bounds: (Bound<Vec<u8>>, Bound<Vec<u8>>),
    blocks: Option<std::ops::Range<usize>>,
    window: Option<crate::sstable::index::Window>,
    prefetch: PrefetchWindow,
    rows: std::vec::IntoIter<StoredRow>,
    reverse: bool,
    selection: ReadSelection,
    pending_only: bool,
    failed: bool,
}

impl Sstable {
    /// Scan physical versions over encoded composite keys (key ascending, version descending).
    pub fn rows(&self, bounds: impl Into<(Bound<Vec<u8>>, Bound<Vec<u8>>)>, reverse: bool) -> Rows<&Self> {
        Rows::new(self, bounds, reverse, Projection::All)
    }

    pub fn version_rows(&self, bounds: impl Into<(Bound<Vec<u8>>, Bound<Vec<u8>>)>, reverse: bool) -> VersionRows<&Self> {
        VersionRows::new(self, bounds, reverse, Projection::All)
    }

    pub fn pending_rows(&self) -> VersionRows<&Self> {
        let mut rows = self.version_rows((Bound::Unbounded, Bound::Unbounded), false);
        rows.cursor.pending_only = true;
        rows
    }

    fn block_range(
        &self,
        start: &Bound<Vec<u8>>,
        end: &Bound<Vec<u8>>,
        pin: &mut Option<crate::sstable::index::Window>,
    ) -> Result<std::ops::Range<usize>> {
        let first = match start {
            Bound::Included(key) | Bound::Excluded(key) => {
                self.macros.seek(key, pin)?.unwrap_or(self.macros.len())
            }
            Bound::Unbounded => 0,
        };
        let end = match end {
            Bound::Included(key) | Bound::Excluded(key) => self
                .macros
                .seek(key, pin)?
                .map_or(self.macros.len(), |index| index + 1),
            Bound::Unbounded => self.macros.len(),
        };
        Ok(first..end)
    }

    pub fn visit_blocks(
        &self,
        start: &Bound<Vec<u8>>,
        end: &Bound<Vec<u8>>,
        mut visit: impl FnMut(crate::sstable::macro_block::Block<'_>, u64) -> Result<()>,
    ) -> Result<()> {
        let mut pin = None;
        for i in self.block_range(start, end, &mut pin)? {
            let (_, entry) = self.macros.entry(i, &mut pin)?;
            visit(
                self.read_entry(&entry)?.open()?,
                entry.object.reference().length.get(),
            )?;
        }
        Ok(())
    }
}

impl RowCursor {
    fn new(bounds: (Bound<Vec<u8>>, Bound<Vec<u8>>), reverse: bool, selection: ReadSelection) -> Self {
        Self {
            bounds,
            blocks: None,
            window: None,
            prefetch: PrefetchWindow::default(),
            rows: Vec::new().into_iter(),
            reverse,
            selection,
            pending_only: false,
            failed: false,
        }
    }

    fn load(
        &self,
        table: &Sstable,
        macro_end: &[u8],
        item: &crate::sstable::index::Entry<'_>,
    ) -> Result<Vec<StoredRow>> {
        let owner = row_namespace(table.tablet);
        let bounds = (
            self.bounds.0.as_ref().map(Vec::as_slice),
            self.bounds.1.as_ref().map(Vec::as_slice),
        );
        let mut rows = Vec::new();
        let columns = match &self.selection {
            ReadSelection::Keys => Some(&[0, 1][..]),
            ReadSelection::Ordinals(positions) => Some(positions.as_slice()),
            _ => None,
        };
        let mut scratch = Vec::new();
        let narrow = match bounds {
            (Bound::Included(lo) | Bound::Excluded(lo), Bound::Included(hi) | Bound::Excluded(hi))
                if lo <= hi && hi < macro_end && table.inline.is_none() =>
            {
                Some((lo, hi))
            }
            _ => None,
        };
        if let Some((lo, hi)) = narrow {
            if let Some(data) = crate::sstable::directory::read(item, lo, hi)? {
                let micro = crate::sstable::Micro::open(&data, &mut scratch, columns, bounds)?;
                self.collect_rows(table, &micro, columns, &bounds, &owner, &mut rows)?;
                return Ok(rows);
            }
        }
        let data = table.read_entry(item)?;
        let block = data.open()?;
        let count = block.microblock_count();
        let first = match bounds.0 {
            Bound::Unbounded => 0,
            Bound::Included(key) | Bound::Excluded(key) => block.lower_bound(key)?.unwrap_or(count),
        };
        let end = match bounds.1 {
            Bound::Unbounded => count,
            Bound::Included(key) | Bound::Excluded(key) => block.lower_bound(key)?.map_or(count, |i| i + 1),
        };
        for position in first..end {
            let micro = block.projected_range(position, &mut scratch, columns, bounds)?;
            self.collect_rows(table, &micro, columns, &bounds, &owner, &mut rows)?;
        }
        Ok(rows)
    }

    fn collect_rows(
        &self,
        table: &Sstable,
        micro: &crate::sstable::Micro<'_>,
        columns: Option<&[u32]>,
        bounds: &(Bound<&[u8]>, Bound<&[u8]>),
        owner: &[u8],
        rows: &mut Vec<StoredRow>,
    ) -> Result<()> {
        if micro.column_count() != width(table.layout.as_deref()) {
            return Err(micro_block::Error::InvalidData.into());
        }
        for position in 0..micro.row_count() {
            let key = micro.cell(position, 0)?.bytes()?;
            if !RangeBounds::<[u8]>::contains(bounds, key) {
                continue;
            }
            if !key.starts_with(owner) {
                return Err(micro_block::Error::InvalidData.into());
            }
            let (key, version) = decode_key(key).map_err(|_| micro_block::Error::InvalidData)?;
            if self.pending_only && !matches!(version, FrozenRowVersion::Pending { .. }) {
                continue;
            }
            let tag = micro.cell(position, 1)?.bytes()?;
            let deleted = match (tag, table.layout.as_deref()) {
                ([0], None) => false,
                ([0, ..], Some(_)) if matches!(tag.len(), 5 | 9) => false,
                ([1], _) => true,
                _ => return Err(InvalidData.into()),
            };
            let payload = if matches!(self.selection, ReadSelection::Keys) {
                StoredValue::Inline(Arc::default())
            } else if let (false, Some(layout)) = (deleted, &table.layout) {
                let generation = u32::from_le_bytes(tag[1..5].try_into().unwrap());
                let writer = tag.get(5..9).map(|bytes| bytes.try_into().unwrap());
                if generation > layout.generation() {
                    return Err(InvalidData.into());
                }
                let count = columns.map_or(layout.columns().len() - 1, |ids| ids.len() - 2);
                let mut fields = Vec::with_capacity(count);
                for index in 2..count + 2 {
                    let ordinal = columns.map_or(index, |ids| ids[index] as usize);
                    let col = &layout.columns()[ordinal - 1];
                    if !col.present(generation) {
                        continue;
                    }
                    let value = match micro.cell(position, ordinal)? {
                        Cell::Null if col.nullable => None,
                        cell => Some(StoredValue::cell(table, cell)?),
                    };
                    fields.push((col.id, value));
                }
                StoredValue::Columns(generation, writer, fields)
            } else {
                StoredValue::cell(table, micro.cell(position, 2)?)?
            };
            rows.push(StoredRow {
                key,
                version,
                deleted,
                payload,
            });
        }
        Ok(())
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
            if self.blocks.is_none() {
                self.blocks = Some(table.block_range(&self.bounds.0, &self.bounds.1, &mut self.window)?);
            }
            let blocks = self.blocks.as_mut().unwrap();
            let block = if self.reverse {
                blocks.next_back()
            } else {
                blocks.next()
            };
            let Some(block) = block else {
                return Ok(None);
            };
            let mut pin = self.window.take();
            let (end, entry) = table.macros.entry(block, &mut pin)?;
            if !self.pending_only || entry.single_through == u64::MAX {
                self.rows = self.load(table, end, &entry)?.into_iter();
            }
            if self.prefetch.capacity != 0 {
                let remaining = self.blocks.as_ref().unwrap().clone();
                self.prefetch.advance(remaining, self.reverse, |next| {
                    // Never fault in another index page for a speculative read.
                    // Only the demand path reports errors and decodes rows.
                    if pin.as_ref().is_some_and(|page| !page.covers(next)) {
                        return false;
                    }
                    table.macros.entry(next, &mut pin).is_ok_and(|(_, entry)| entry.object.prefetch())
                });
            }
            self.window = pin;
        }
    }
}

impl<T: AsRef<Sstable>> VersionRows<T> {
    pub fn new(
        table: T, bounds: impl Into<(Bound<Vec<u8>>, Bound<Vec<u8>>)>,
        reverse: bool, projection: Projection,
    ) -> Self {
        let selection = match (projection, &table.as_ref().layout) {
            (Projection::All, _) => ReadSelection::All,
            (Projection::Keys, _) => ReadSelection::Keys,
            (Projection::Columns(ids), None) => ReadSelection::Framed(ids),
            (Projection::Columns(ids), Some(layout)) => {
                let mut positions = vec![0, 1];
                for (index, column) in layout.columns()[1..].iter().enumerate() {
                    if ids.contains(&column.id) { positions.push(index as u32 + 2); }
                }
                ReadSelection::Ordinals(positions)
            }
        };
        let cursor = RowCursor::new(bounds.into(), reverse, selection);
        Self { table, cursor }
    }

    pub fn with_prefetch(mut self, capacity: usize) -> Self {
        self.cursor.prefetch.capacity = capacity;
        self
    }
}

impl<T: AsRef<Sstable>> Iterator for VersionRows<T> {
    type Item = Result<PhysicalRow<FrozenRowVersion>>;

    fn next(&mut self) -> Option<Self::Item> {
        if self.cursor.failed {
            return None;
        }
        let next = self.cursor.advance(self.table.as_ref()).and_then(|row| {
            let ids = match &self.cursor.selection {
                ReadSelection::Framed(ids) => Some(ids.as_ref()),
                _ => None,
            };
            row.map(|row| row.decode(ids)).transpose()
        });
        self.cursor.failed = next.is_err();
        next.transpose()
    }
}

pub struct Rows<T>(VersionRows<T>);

impl<T: AsRef<Sstable>> Rows<T> {
    pub fn new(
        table: T, bounds: impl Into<(Bound<Vec<u8>>, Bound<Vec<u8>>)>,
        reverse: bool, projection: Projection,
    ) -> Self {
        Self(VersionRows::new(table, bounds, reverse, projection))
    }

    pub fn with_prefetch(self, capacity: usize) -> Self {
        Self(self.0.with_prefetch(capacity))
    }
}

impl<T: AsRef<Sstable>> Iterator for Rows<T> {
    type Item = Result<PhysicalRow>;

    fn next(&mut self) -> Option<Self::Item> {
        self.0.next().map(|row| {
            let PhysicalRow { key, version, data } = row?;
            match version {
                FrozenRowVersion::Committed { version } | FrozenRowVersion::Resolved { version, .. } => Ok(PhysicalRow { key, version, data }),
                FrozenRowVersion::Pending { .. } => Err(micro_block::Error::InvalidData.into()),
            }
        })
    }
}

mod reuse;

#[cfg(test)]
mod tests {
    use super::PrefetchWindow;

    #[test]
    fn prefetch_follows_the_scan_once_in_either_direction() {
        for capacity in [0, 1, 16, 50, 1000] {
            for reverse in [false, true] {
                let mut window = PrefetchWindow { capacity, ..Default::default() };
                let mut remaining = 17..145;
                let mut hinted = Vec::new();
                let mut farthest = 0;
                while let Some(current) = if reverse { remaining.next_back() } else { remaining.next() } {
                    window.advance(remaining.clone(), reverse, |next| {
                        assert!(remaining.contains(&next));
                        farthest = farthest.max(next.abs_diff(current));
                        hinted.push(next);
                        true
                    });
                }
                // The first two reads establish direction and demand. With
                // 128 blocks, the growing window meets the tail at depth 63.
                let mut expected: Vec<_> = (17..145).collect();
                if reverse {
                    expected.reverse();
                }
                assert_eq!(hinted, if capacity == 0 { &[][..] } else { &expected[2..] });
                assert_eq!(farthest, capacity.min(63));
            }
        }
    }

    #[test]
    fn prefetch_stops_at_an_unavailable_page_and_resumes_on_demand() {
        let mut window = PrefetchWindow { capacity: 50, ..Default::default() };
        let mut hinted = Vec::new();
        for current in 0..9 {
            window.advance(current + 1..9, false, |next| {
                if next >= 5 && current < 5 {
                    return false;
                }
                hinted.push(next);
                true
            });
        }
        assert_eq!(hinted, [2, 3, 4, 6, 7, 8]);
    }
}
