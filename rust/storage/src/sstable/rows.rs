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

use crate::sstable::micro_block::{self, Cell, FlatDatum, FlatFinishOptions, FlatWriter, ProjectionCell};
use storage_row::{Fields, ImageWriter, Layout};
use micro_block::Error::InvalidData;
use storage_row::{FrozenRowVersion, FrozenTabletData};

use super::overflow::Overflow;
use super::codec::{Reader, Scratch, Selection};
use super::{Result, Sstable, Writer, append_index, index_writer};
use crate::sstable::{PhysicalRow, decode_key, key::append_decoded_key, row_namespace, row_prefix};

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
    older_bytes: usize,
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
            older_bytes: 0,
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
        match data {
            FrozenTabletData::Value(payload) => self.append_payload(key, version, 0, payload),
            FrozenTabletData::Delete(payload) => self.append_payload(key, version, 1, payload),
            _ => {
                self.table.failed = true;
                Err(micro_block::Error::InvalidArgument.into())
            }
        }
    }

    /// Build the filter from the same complete run that we publish. A
    /// partial list must never be used to exclude a previously written row.
    pub fn finish_run(mut self, version: u64, rows: &[(&[u8], &[u8])]) -> Result<Option<Sstable>> {
        if self.last_key.is_some() || !self.table.macros.is_empty()
            || !self.table.pending.end_key().is_empty() || !self.table.leaves.is_empty()
        {
            return Err(micro_block::Error::InvalidArgument.into());
        }
        for &(key, value) in rows {
            self.append_payload(key, FrozenRowVersion::Committed { version }, 0, value)?;
        }
        self.seal_microblock()?;
        self.table.finish_filtered(super::run::filter(rows))
    }

    fn append_payload(&mut self, key: &[u8], version: FrozenRowVersion, tag: u8, payload: &[u8]) -> Result<()> {
        if self.table.failed {
            return Err(micro_block::Error::InvalidData.into());
        }
        let result = self.append_row(key, version, tag, payload);
        self.table.failed = result.is_err();
        result
    }

    fn append_row(&mut self, key: &[u8], version: FrozenRowVersion, tag: u8, payload: &[u8]) -> Result<()> {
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
            FrozenRowVersion::Committed { version } | FrozenRowVersion::Resolved { version, .. } => {
                self.table.history.newest = self.table.history.newest.max(version);
                if continues { u64::MAX } else { version }
            }
            _ => u64::MAX,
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
        let mut values = smallvec::SmallVec::<[_; 1]>::with_capacity(count - 2);
        if let (0, Some(layout)) = (tag, layout.as_ref()) {
            let mut fields = Fields::new(payload).ok_or(InvalidData)?;
            let generation = fields.generation().ok_or(InvalidData)?;
            if generation > layout.generation() { return Err(InvalidData.into()); }
            header[1..5].copy_from_slice(&generation.to_le_bytes());
            header_len = 5;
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
        let mut ordinals = smallvec::SmallVec::<[_; 1]>::with_capacity(values.len());
        for value in &values {
            ordinals.push(match value {
                FlatDatum::RawBytes(bytes) if !bytes.is_empty() && bytes.len() > inline.min(MAX_INLINE_PAYLOAD) => {
                    let codec = if tag == 0 && layout.is_some() { self.policy.compression } else { super::Compression::Off };
                    Some(Overflow::write(&mut self.table, bytes, codec)?)
                }
                FlatDatum::RawBytes(bytes) => { inline -= bytes.len(); None }
                _ => None,
            });
        }
        let spill = ordinals.iter().any(Option::is_some);
        let mut cells = smallvec::SmallVec::<[_; COLUMNS]>::with_capacity(count);
        cells.push(FlatDatum::RawBytes(&key));
        cells.push(FlatDatum::RawBytes(&header[..header_len]));
        cells.extend(values.into_iter().zip(&ordinals).map(|(value, ordinal)| match ordinal {
            Some(bytes) => FlatDatum::Outrow(bytes),
            None => value,
        }));
        // One wide key can occupy a larger microblock. Leave room to repeat
        // its end key in the macroblock index.
        let mut start = self.microblock.row_data_size();
        if !append_index(&mut self.microblock, &cells, upper_bound)? {
            // A key can straddle a macro boundary. Disqualify both sides
            // before sealing the first one so reuse never splits its chain.
            if continues { self.micro_through = u64::MAX; }
            self.seal_microblock()?;
            start = 0;
            if !append_index(&mut self.microblock, &cells, upper_bound)? {
                return Err(micro_block::Error::OutputTooSmall.into());
            }
        }
        if continues {
            self.older_bytes += self.microblock.row_data_size() - start;
        }
        self.table.single_through = self.table.single_through.max(single_through);
        self.micro_through = self.micro_through.max(single_through);
        drop(cells);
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
            // Weight by the encoded size of this block. Out-of-row values
            // are deliberately excluded, and no per-key state survives sealing.
            if self.older_bytes != 0 {
                let total = self.microblock.row_data_size() as u64;
                self.table.history.bytes += stored.len() as u64 * self.older_bytes as u64 / total;
                self.older_bytes = 0;
            }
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

// Keep decoded keys with their microblock, including those reconstructed
// in decoder scratch. Offsets survive growth and work in either scan order.
#[derive(Default)]
struct RowBuffer<R> {
    keys: Vec<u8>,
    fields: Vec<Field>,
    rows: R,
}

struct StoredRow {
    key: Range<usize>,
    version: FrozenRowVersion,
    deleted: bool,
    payload: StoredValue,
}

type Field = (u32, Option<StoredValue>);

/// All three slices remain valid until the cursor refills the batch.
/// Keep offsets while collecting rows because the decoder and field
/// vectors may grow as later rows are reconstructed.
#[derive(Clone, Copy)]
struct RowSource<'a> {
    block: &'a [u8],
    decoded: &'a [u8],
    fields: &'a [Field],
}

enum StoredValue {
    Span(std::range::Range<usize>),
    Decoded(Range<usize>),
    Inline(Arc<[u8]>),
    Number([u8; 8]),
    Overflow(Overflow),
    Columns {
        generation: u32,
        writer: Option<[u8; 4]>,
        fields: Range<u32>,
    },
}

impl StoredValue {
    #[inline]
    fn cell(table: &Sstable, cell: ProjectionCell<'_>, source: &[u8]) -> Result<Self> {
        let cell = match cell {
            ProjectionCell::Decoded { offset, length } => return Ok(Self::Decoded(offset..offset + length)),
            ProjectionCell::Borrowed(cell) => cell,
        };
        Ok(match cell {
            Cell::Bytes(bytes) => match source.subslice_range(bytes) {
                Some(span) => Self::Span(span),
                None => Self::Inline(Arc::from(bytes)),
            },
            Cell::UInt(value) => Self::Number(value.to_le_bytes()),
            Cell::Outrow(bytes) => Self::Overflow(Overflow::parse(table, bytes)?),
            _ => return Err(InvalidData.into()),
        })
    }

    #[inline]
    fn bytes<'a>(&'a self, source: RowSource<'a>) -> Option<&'a [u8]> {
        match self {
            Self::Span(span) => source.block.get(*span),
            Self::Decoded(span) => source.decoded.get(span.clone()),
            Self::Number(number) => Some(number),
            Self::Inline(bytes) => Some(bytes),
            Self::Overflow(_) | Self::Columns { .. } => None,
        }
    }

    #[inline]
    fn borrow_columns<'a>(
        &'a self, source: RowSource<'a>, slots: &'a mut [(u32, Option<&'a [u8]>)],
    ) -> Option<storage_row::RowInput<'a>> {
        let Self::Columns { generation, writer, fields } = self else { return None };
        let fields = &source.fields[fields.start as usize..fields.end as usize];
        let slots = slots.get_mut(..fields.len())?;
        let mut size = storage_row::IMAGE_HEADER_BYTES
            + writer.as_ref().map_or(0, |id| storage_row::field_size(Some(id)));
        for (slot, (id, field)) in slots.iter_mut().zip(fields) {
            let value = match field {
                Some(field) => Some(field.bytes(source)?),
                None => None,
            };
            size = size.checked_add(storage_row::field_size(value))?;
            if size > super::MAX_STORED_VALUE_BYTES { return None; }
            *slot = (*id, value);
        }
        Some(storage_row::RowInput::Columns {
            generation: *generation,
            writer: writer.map(u32::from_le_bytes),
            fields: slots,
        })
    }

    #[inline]
    fn read(&self, table: &Sstable, source: RowSource<'_>, reuse: Option<Arc<[u8]>>) -> Result<Arc<[u8]>> {
        match self {
            Self::Columns { generation, writer, fields } => {
                let fields = &source.fields[fields.start as usize..fields.end as usize];
                let mut size = storage_row::IMAGE_HEADER_BYTES
                    + writer.as_ref().map_or(0, |id| storage_row::field_size(Some(id)));
                // An overflow reference carries the exact logical length.
                // Check the entire row before allocating or reading any object.
                for (_, value) in fields {
                    let length = match value {
                        None => 0,
                        Some(Self::Overflow(field)) => field.len(),
                        Some(value) => value.bytes(source).ok_or(InvalidData)?.len(),
                    };
                    size = size.checked_add(storage_row::field_size(None))
                        .and_then(|n| n.checked_add(length)).ok_or(InvalidData)?;
                    if size > super::MAX_STORED_VALUE_BYTES { return Err(InvalidData.into()); }
                }
                let count = fields.len() + usize::from(writer.is_some()) + 1;
                let size = storage_row::image_size(size, count);
                // ImageWriter writes all headers, fields and the directory.
                // Never overwrite a value retained by a previous consumer.
                let mut image = reuse.filter(|bytes| bytes.len() == size);
                let output = match image.as_mut().and_then(Arc::get_mut) {
                    Some(bytes) => bytes,
                    None => Arc::get_mut(image.insert(std::iter::repeat_n(0, size).collect()))
                        .ok_or(InvalidData)?,
                };
                let mut row = ImageWriter::new(output).ok_or(InvalidData)?;
                for (id, value) in fields {
                    match value {
                        Some(Self::Overflow(field)) => {
                            let dst = row.field(*id, Some(field.len())).ok_or(InvalidData)?;
                            field.read_into(table, dst)?;
                        }
                        None => row.push(*id, None).ok_or(InvalidData)?,
                        Some(value) => {
                            let bytes = value.bytes(source).ok_or(InvalidData)?;
                            row.push(*id, Some(bytes)).ok_or(InvalidData)?;
                        }
                    }
                }
                if let Some(xid) = writer {
                    row.push(Layout::WRITER_XID, Some(xid)).ok_or(InvalidData)?;
                }
                row.finish_image(*generation).ok_or(InvalidData)?;
                image.ok_or_else(|| InvalidData.into())
            }
            Self::Inline(bytes) => Ok(bytes.clone()),
            Self::Overflow(field) => Ok(Arc::from(field.read_raw(table)?)),
            _ => Ok(Arc::from(self.bytes(source).ok_or(InvalidData)?)),
        }
    }
}

impl StoredRow {
    #[inline]
    fn decode(&self, table: &Sstable, key: Vec<u8>, source: RowSource<'_>, projection: Option<&[u32]>) -> Result<PhysicalRow<FrozenRowVersion>> {
        Ok(PhysicalRow { key, version: self.version, data: self.data(table, source, projection)? })
    }

    #[inline]
    fn data(&self, table: &Sstable, source: RowSource<'_>, opaque_projection: Option<&[u32]>) -> Result<FrozenTabletData> {
        let data = if self.deleted {
            FrozenTabletData::Delete(self.payload.read(table, source, None)?)
        } else if let Some(ids) = opaque_projection {
            // Project directly from a framed cell while its block is pinned.
            // Overflow images still need an owner until projection finishes.
            let owned;
            let payload = match self.payload.bytes(source) {
                Some(bytes) => bytes,
                None => {
                    owned = self.payload.read(table, source, None)?;
                    &owned
                }
            };
            let selected = storage_row::project(payload, std::iter::empty(), ids, payload.len()).ok_or(InvalidData)?;
            FrozenTabletData::Value(selected.into())
        } else {
            FrozenTabletData::Value(self.payload.read(table, source, None)?)
        };
        Ok(data)
    }
}

/// Keep one coalesced read in flight and decode its children on demand.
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
    // Keep the empty payload local to this cursor. Arc::default() shares
    // one reference count across concurrent scans of unrelated tables.
    Keys(Arc<[u8]>),
    Ordinals(Vec<u32>),
    Framed(Arc<[u32]>),
}

struct RowCursor {
    plan: ReadPlan,
    blocks: Option<Range<usize>>,
    window: Option<crate::sstable::index::Window>,
    batch: BlockCursor,
    failed: bool,
}

struct ReadPlan {
    candidates: Option<storage_row::KeyFilter>,
    bounds: (Bound<Vec<u8>>, Bound<Vec<u8>>),
    reverse: bool,
    selection: ReadSelection,
    versions: Versions,
}

#[derive(Clone, Copy)]
enum Versions {
    All,
    Pending,
    Committed { after: u64, through: u64 },
}

/// Use the directory fences to narrow the physical search. Check each
/// candidate against the complete query bounds and version window.
struct RowFilter<'a> {
    candidates: Option<&'a storage_row::KeyFilter>,
    search: Selection<'a>,
    bounds: (Bound<&'a [u8]>, Bound<&'a [u8]>),
    versions: Versions,
}

enum Children {
    Whole(super::macro_block::OwnedBlock),
    Partial(crate::io::SpanBatch),
}

#[derive(Default)]
struct BlockCursor {
    children: Option<Children>,
    pending: Range<usize>,
    first: usize,
    end: usize,
    buffer: Vec<u8>,
    expanded: bool,
    scratch: Scratch,
    output: RowBuffer<Vec<StoredRow>>,
    remaining: Range<usize>,
    position: usize,
}

impl Children {
    fn source(&self, position: usize) -> &[u8] {
        match self {
            Self::Whole(data) => data.bytes(),
            Self::Partial(spans) => spans.get(position),
        }
    }
}

impl BlockCursor {
    fn source(&self) -> RowSource<'_> {
        // A point callback materializes the batch before releasing the
        // cache pin. Those rows have no spans into the containing read.
        RowSource {
            block: match &self.children {
                Some(_) if self.expanded => &self.buffer,
                Some(children) => children.source(self.position),
                None => &[],
            },
            decoded: self.scratch.decoded(),
            fields: &self.output.fields,
        }
    }

    fn start(&mut self, children: Children, range: Range<usize>) {
        self.first = range.start;
        self.end = range.end;
        self.pending = range;
        self.children = Some(children);
    }
}

impl Sstable {
    /// Scan physical versions over encoded composite keys (key ascending, version descending).
    pub fn rows(&self, bounds: impl Into<(Bound<Vec<u8>>, Bound<Vec<u8>>)>, reverse: bool) -> Rows<&Self> {
        Rows::new(self, bounds, reverse, Projection::All)
    }

    /// With an inclusive lower bound, the first fence at or above it must
    /// contain the first candidate. A later child cannot improve that result.
    pub fn first_row(
        &self,
        bounds: impl Into<(Bound<Vec<u8>>, Bound<Vec<u8>>)>,
        projection: Projection,
    ) -> Result<Option<PhysicalRow>> {
        let bounds = bounds.into();
        if let Bound::Included(lo) = &bounds.0 {
            self.first_from(lo, bounds.1.as_ref().map(Vec::as_slice), &projection)
        } else {
            Rows::new(self, bounds, false, projection).next().transpose()
        }
    }

    /// Borrow the same physical bounds for all candidate tables. Only open
    /// a decoder on a filter hit, while the directory still pins the child.
    pub fn first_from(
        &self,
        lo: &[u8],
        end: Bound<&[u8]>,
        projection: &Projection,
    ) -> Result<Option<PhysicalRow>> {
        use super::directory::{self, Probe, Read};
        let mut pin = None;
        let Some(index) = self.macros.seek(lo, &mut pin)? else { return Ok(None) };
        let (_, item) = self.macros.entry(index, &mut pin)?;
        let bounds = (Bound::Included(lo), end);
        let select = |micro: &Reader<'_>, scratch: &mut Scratch| -> Result<Option<PhysicalRow>> {
            let selection = ReadSelection::new(projection, self);
            let mut first = RowBuffer::<Option<StoredRow>>::default();
            let filter = RowFilter { candidates: None, search: Selection::First(lo), bounds, versions: Versions::All };
            selection.collect(self, micro, scratch, filter, &[], &mut first)?;
            let source = RowSource { block: &[], decoded: scratch.decoded(), fields: &first.fields };
            first.rows.map(|row| row.decode(self, first.keys, source, selection.framed())?.committed()).transpose()
        };
        if self.inline.is_none() {
            let point = match end {
                Bound::Excluded(hi) => super::bloom::point_prefix(lo, hi),
                // A closed singleton identifies just one physical version.
                Bound::Included(hi) if hi == lo => super::bloom::prefix(lo),
                _ => None,
            };
            let mut result = None;
            let mut visit = |micro: &Reader<'_>| {
                result = select(micro, &mut Scratch::default())?;
                Ok(())
            };
            let probe = Probe { through: None, point, visit: &mut visit };
            match directory::read(&item, lo, probe)? {
                Read::Done => return Ok(result),
                Read::Children(spans) => {
                    let mut scratch = Scratch::default();
                    let mut buffer = Vec::new();
                    let micro = Reader::open(spans.get(0), &mut buffer)?;
                    return select(&micro, &mut scratch);
                }
                Read::Whole => {}
            }
        }
        let data = self.read_entry(&item)?;
        let block = data.open()?;
        let Some(position) = block.lower_bound(lo)? else { return Ok(None) };
        let mut scratch = Scratch::default();
        let mut buffer = Vec::new();
        select(&block.reader(position, &mut buffer, &mut scratch)?, &mut scratch)
    }

    pub fn version_rows(&self, bounds: impl Into<(Bound<Vec<u8>>, Bound<Vec<u8>>)>, reverse: bool) -> VersionRows<&Self> {
        VersionRows::new(self, bounds, reverse, Projection::All)
    }

    pub fn pending_rows(&self) -> VersionRows<&Self> {
        let mut rows = self.version_rows((Bound::Unbounded, Bound::Unbounded), false);
        rows.cursor.plan.versions = Versions::Pending;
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
            plan: ReadPlan {
                candidates: None,
                bounds,
                reverse,
                selection,
                versions: Versions::All,
            },
            blocks: None,
            window: None,
            batch: BlockCursor::default(),
            failed: false,
        }
    }
}

impl ReadPlan {
    fn bounds(&self) -> (Bound<&[u8]>, Bound<&[u8]>) {
        (
            self.bounds.0.as_ref().map(Vec::as_slice),
            self.bounds.1.as_ref().map(Vec::as_slice),
        )
    }

    fn load(
        &self,
        table: &Sstable,
        boundary: bool,
        item: &crate::sstable::index::Entry<'_>,
        batch: &mut BlockCursor,
    ) -> Result<()> {
        let bounds = self.bounds();
        // Interior macroblocks need every child. Only consult the directory on
        // the two edges, even for a reverse scan spanning many macroblocks.
        let narrow = match bounds {
            (Bound::Included(lo) | Bound::Excluded(lo), Bound::Included(hi) | Bound::Excluded(hi))
                if boundary && lo <= hi && table.inline.is_none() => Some((lo, hi)),
            _ => None,
        };
        if let Some((lo, hi)) = narrow {
            use super::directory::{self, Probe};
            let point = match bounds.1 {
                Bound::Excluded(_) => super::bloom::point_prefix(lo, hi),
                _ => None,
            };
            let mut visit = |micro: &Reader<'_>| {
                let filter = RowFilter {
                    candidates: self.candidates.as_ref(), search: Selection::Range(bounds),
                    bounds, versions: self.versions,
                };
                self.selection.collect(table, micro, &mut batch.scratch, filter, &[], &mut batch.output)?;
                batch.remaining = 0..batch.output.rows.len();
                Ok(())
            };
            let probe = Probe { through: Some(hi), point, visit: &mut visit };
            match directory::read(item, lo, probe)? {
                directory::Read::Done => return Ok(()),
                directory::Read::Children(spans) => {
                    let count = spans.len();
                    batch.start(Children::Partial(spans), 0..count);
                    return Ok(());
                }
                directory::Read::Whole => {}
            }
        }
        let data = super::macro_block::OwnedBlock::new(table.read_entry(item)?)?;
        let block = data.view();
        let count = block.microblock_count();
        let first = match bounds.0 {
            Bound::Unbounded => 0,
            Bound::Included(key) | Bound::Excluded(key) => block.lower_bound(key)?.unwrap_or(count),
        };
        let end = match bounds.1 {
            Bound::Unbounded => count,
            Bound::Included(key) | Bound::Excluded(key) => block.lower_bound(key)?.map_or(count, |i| i + 1),
        };
        batch.start(Children::Whole(data), first..end);
        Ok(())
    }

    fn refill(&self, table: &Sstable, batch: &mut BlockCursor) -> Result<bool> {
        let next = if self.reverse {
            batch.pending.next_back()
        } else {
            batch.pending.next()
        };
        let Some(position) = next else {
            batch.children = None;
            return Ok(false);
        };
        let bounds = self.bounds();
        let selection = Selection::Range((
            if position == batch.first { bounds.0 } else { Bound::Unbounded },
            if position + 1 == batch.end { bounds.1 } else { Bound::Unbounded },
        ));
        let block;
        let (micro, bytes) = match batch.children.as_ref().unwrap() {
            Children::Whole(data) => {
                block = data.view();
                block.reader_with_bytes(position, &mut batch.buffer, &mut batch.scratch)?
            }
            Children::Partial(spans) => Reader::open_with_bytes(spans.get(position), &mut batch.buffer)?,
        };
        batch.position = position;
        // Both owners outlive the batch. Compressed cells refer to the
        // expanded envelope in buffer, never to the compressed disk bytes.
        // Store offsets into the correct owner until the next refill.
        let raw = batch.children.as_ref().unwrap().source(position);
        batch.expanded = raw.subslice_range(bytes).is_none();
        let source = if batch.expanded { bytes } else { raw };
        let filter = RowFilter {
            candidates: self.candidates.as_ref(), search: selection, bounds, versions: self.versions,
        };
        self.selection.collect(table, &micro, &mut batch.scratch, filter, source, &mut batch.output)?;
        batch.remaining = 0..batch.output.rows.len();
        Ok(true)
    }
}

trait RowSink {
    fn prepare(&mut self, _count: usize) {}
    /// Return false when the caller has enough rows.
    fn push(&mut self, row: StoredRow) -> bool;
}

impl RowSink for Option<StoredRow> {
    fn push(&mut self, row: StoredRow) -> bool {
        *self = Some(row);
        false
    }
}

impl RowSink for Vec<StoredRow> {
    fn prepare(&mut self, count: usize) { self.reserve(count); }
    #[inline(always)]
    fn push(&mut self, row: StoredRow) -> bool {
        Vec::push(self, row);
        true
    }
}

impl ReadSelection {
    fn new(projection: &Projection, table: &Sstable) -> Self {
        match (projection, &table.layout) {
            (Projection::All, _) => ReadSelection::All,
            (Projection::Keys, _) => ReadSelection::Keys(Arc::new([])),
            (Projection::Columns(ids), None) => ReadSelection::Framed(ids.clone()),
            (Projection::Columns(ids), Some(layout)) => {
                let mut positions = Vec::new();
                for (index, column) in layout.columns()[1..].iter().enumerate() {
                    if ids.contains(&column.id) { positions.push(index as u32 + 2); }
                }
                ReadSelection::Ordinals(positions)
            }
        }
    }

    fn framed(&self) -> Option<&[u32]> {
        match self {
            Self::Framed(ids) => Some(ids),
            _ => None,
        }
    }

    #[inline(never)]
    fn collect(
        &self,
        table: &Sstable,
        micro: &Reader<'_>,
        scratch: &mut Scratch,
        filter: RowFilter<'_>,
        source: &[u8],
        output: &mut RowBuffer<impl RowSink>,
    ) -> Result<()> {
        if micro.column_count() != width(table.layout.as_deref()) {
            return Err(InvalidData.into());
        }
        let owner = row_namespace(table.tablet);
        let columns = match self {
            ReadSelection::Ordinals(positions) => Some(positions.as_slice()),
            _ => None,
        };
        scratch.reset();
        let RowBuffer { keys, fields, rows } = output;
        fields.clear();
        keys.clear();
        let mut previous = None;
        let positions = micro.positions(filter.search)?;
        if matches!(micro, Reader::Encoded(_)) {
            rows.prepare(positions.len());
        }
        for position in positions {
            let mut row = micro.row(position, scratch)?;
            let key = row.cell(0)?.bytes()?;
            if !RangeBounds::<[u8]>::contains(&filter.bounds, key) {
                continue;
            }
            if !key.starts_with(&owner) {
                return Err(micro_block::Error::InvalidData.into());
            }
            let start = keys.len();
            let version = append_decoded_key(key, keys)?;
            let key = start..keys.len();
            // Discard all versions together, before projecting cells,
            // allocating row images or following out-of-line values.
            if filter.candidates.is_some_and(|keep| !keep(&keys[key.clone()])) {
                keys.truncate(start);
                continue;
            }
            match filter.versions {
                Versions::All => {}
                Versions::Pending => {
                    if !matches!(version, FrozenRowVersion::Pending { .. }) {
                        keys.truncate(start);
                        continue;
                    }
                }
                Versions::Committed { after, through } => {
                    let FrozenRowVersion::Committed { version } = version else {
                        return Err(InvalidData.into());
                    };
                    // Physical order is newest first, even when drained backwards.
                    // Adjacent batches may still contain versions of the same key.
                    if version <= after || version > through
                        || previous.is_some_and(|i: usize| keys[i..start] == keys[key.clone()])
                    {
                        keys.truncate(start);
                        continue;
                    }
                    previous = Some(start);
                }
            }
            let tag = row.cell(1)?.bytes()?;
            let deleted = match (tag, table.layout.as_deref()) {
                ([0], None) => false,
                ([0, ..], Some(_)) if matches!(tag.len(), 5 | 9) => false,
                ([1], _) => true,
                _ => return Err(InvalidData.into()),
            };
            let payload = if let ReadSelection::Keys(empty) = self {
                StoredValue::Inline(Arc::clone(empty))
            } else if let (false, Some(layout)) = (deleted, &table.layout) {
                let generation = u32::from_le_bytes(tag[1..5].try_into().unwrap());
                let writer = tag.get(5..9).map(|bytes| bytes.try_into().unwrap());
                if generation > layout.generation() {
                    return Err(InvalidData.into());
                }
                let count = columns.map_or(layout.columns().len() - 1, <[u32]>::len);
                let start = u32::try_from(fields.len()).map_err(|_| InvalidData)?;
                for index in 0..count {
                    let ordinal = columns.map_or(index + 2, |ids| ids[index] as usize);
                    let col = &layout.columns()[ordinal - 1];
                    if !col.present(generation) {
                        continue;
                    }
                    let value = match row.project(ordinal)? {
                        ProjectionCell::Borrowed(Cell::Null) if col.nullable => None,
                        cell => Some(StoredValue::cell(table, cell, source)?),
                    };
                    fields.push((col.id, value));
                }
                let end = u32::try_from(fields.len()).map_err(|_| InvalidData)?;
                StoredValue::Columns { generation, writer, fields: start..end }
            } else {
                StoredValue::cell(table, row.project(2)?, source)?
            };
            if !rows.push(StoredRow { key, version, deleted, payload }) {
                break;
            }
        }
        Ok(())
    }
}

impl RowCursor {
    #[inline(never)]
    fn fill(&mut self, table: &Sstable) -> Result<()> {
        self.batch.remaining = 0..0;
        self.batch.output.rows.clear();
        while self.batch.remaining.is_empty() {
            if self.plan.refill(table, &mut self.batch)? {
                continue;
            }
            let initial = self.blocks.is_none();
            if initial {
                self.blocks = Some(table.block_range(&self.plan.bounds.0, &self.plan.bounds.1, &mut self.window)?);
            }
            let blocks = self.blocks.as_mut().unwrap();
            let block = if self.plan.reverse {
                blocks.next_back()
            } else {
                blocks.next()
            };
            let Some(block) = block else {
                break;
            };
            let boundary = initial || blocks.start == blocks.end;
            let mut pin = self.window.take();
            let (_, entry) = table.macros.entry(block, &mut pin)?;
            if !matches!(self.plan.versions, Versions::Pending) || entry.single_through == u64::MAX {
                self.plan.load(table, boundary, &entry, &mut self.batch)?;
            }
            drop(entry);
            self.window = pin;
        }
        Ok(())
    }

    #[inline]
    fn batch<'a>(&'a mut self, table: &'a Sstable) -> Result<RowBatch<'a>> {
        if !self.failed && self.batch.remaining.is_empty() {
            if let Err(error) = self.fill(table) {
                self.failed = true;
                self.batch.output.rows.clear();
                return Err(error);
            }
        }
        Ok(RowBatch { table, cursor: self })
    }
}

/// Borrow the remaining rows of one microblock. Only advancing the parent
/// cursor may refill the batch or replace its scratch buffers.
pub struct RowBatch<'a> {
    table: &'a Sstable,
    cursor: &'a mut RowCursor,
}

impl RowBatch<'_> {
    #[inline]
    fn advance(&mut self) -> Option<usize> {
        let remaining = &mut self.cursor.batch.remaining;
        if self.cursor.plan.reverse { remaining.next_back() } else { remaining.next() }
    }

    #[inline]
    pub fn head(&self) -> Option<(&[u8], FrozenRowVersion)> {
        let batch = &self.cursor.batch;
        let rows = &batch.output.rows[batch.remaining.clone()];
        let row = if self.cursor.plan.reverse { rows.last()? } else { rows.first()? };
        Some((&batch.output.keys[row.key.clone()], row.version))
    }

    /// Last key in scan order before the parent cursor has to refill.
    pub fn end_key(&self) -> Option<&[u8]> {
        let batch = &self.cursor.batch;
        let rows = &batch.output.rows[batch.remaining.clone()];
        let row = if self.cursor.plan.reverse { rows.first()? } else { rows.last()? };
        Some(&batch.output.keys[row.key.clone()])
    }

    /// Consume the next committed row while its microblock is pinned.
    /// None in the callback denotes a tombstone, including a delete with an image.
    #[inline]
    pub fn next_with<T>(
        &mut self,
        visit: impl FnOnce(&[u8], u64, Option<&[u8]>) -> T,
    ) -> Option<Result<T>> {
        self.next_view(|key, version, row| visit(key, version, row.map(storage_row::RowView::bytes)))
    }

    /// Keep the immutable owner when projection or overflow assembly
    /// already built an image. Microblock spans expire on the next pull.
    #[inline]
    pub fn next_view<T>(
        &mut self,
        visit: impl FnOnce(&[u8], u64, Option<storage_row::RowView<'_>>) -> T,
    ) -> Option<Result<T>> {
        self.next_view_with_buffer(&mut None, visit)
    }

    fn next_view_with_buffer<T>(
        &mut self,
        image: &mut Option<Arc<[u8]>>,
        visit: impl FnOnce(&[u8], u64, Option<storage_row::RowView<'_>>) -> T,
    ) -> Option<Result<T>> {
        use storage_row::RowView;
        let index = self.advance()?;
        let row = &self.cursor.batch.output.rows[index];
        let result = (|| {
            let version = version_number(row.version)?;
            let key = &self.cursor.batch.output.keys[row.key.clone()];
            if row.deleted {
                return Ok(visit(key, version, None));
            }
            let source = self.cursor.batch.source();
            let framed = self.cursor.plan.selection.framed();
            if framed.is_none() {
                if let Some(bytes) = row.payload.bytes(source) {
                    return Ok(visit(key, version, Some(RowView::Borrowed(bytes))));
                }
                if matches!(row.payload, StoredValue::Columns { .. }) {
                    let bytes = row.payload.read(self.table, source, image.take())?;
                    return Ok(visit(key, version, Some(RowView::Shared(image.insert(bytes)))));
                }
            }
            let FrozenTabletData::Value(value) = row.data(self.table, source, framed)? else { unreachable!() };
            Ok(visit(key, version, Some(RowView::Shared(&value))))
        })();
        if result.is_err() { self.fail(); }
        Some(result)
    }

    /// Decode narrow projections in the pinned batch. A raw reader still
    /// gets its framed bytes. Overflow fields keep the owned image path.
    #[inline]
    pub fn next_for_decode<T>(
        &mut self,
        visit: impl FnOnce(&[u8], u64, Option<storage_row::RowInput<'_>>) -> T,
    ) -> Option<Result<T>> {
        self.decode_with_buffer(&mut None, visit)
    }

    pub fn decode_with_buffer<T>(
        &mut self, image: &mut Option<Arc<[u8]>>,
        visit: impl FnOnce(&[u8], u64, Option<storage_row::RowInput<'_>>) -> T,
    ) -> Option<Result<T>> {
        let batch = &self.cursor.batch;
        let rows = &batch.output.rows[batch.remaining.clone()];
        let row = if self.cursor.plan.reverse { rows.last()? } else { rows.first()? };
        let mut slots = [(0, None); 8];
        if let Some(input) = row.payload.borrow_columns(batch.source(), &mut slots) {
            let version = match version_number(row.version) {
                Ok(version) => version,
                Err(error) => {
                    self.fail();
                    return Some(Err(error));
                }
            };
            let value = visit(&batch.output.keys[row.key.clone()], version, Some(input));
            self.advance();
            return Some(Ok(value));
        }
        self.next_view_with_buffer(image, |key, version, view| visit(key, version, view.map(Into::into)))
    }

    /// Discard a shadowed version without following LOBs or building a row image.
    pub fn discard(&mut self) {
        self.advance();
    }

    fn fail(&mut self) {
        self.cursor.batch.remaining = 0..0;
        self.cursor.batch.output.rows.clear();
        self.cursor.failed = true;
    }

    #[inline]
    fn next_version(&mut self) -> Option<Result<PhysicalRow<FrozenRowVersion>>> {
        let index = self.advance()?;
        let row = &self.cursor.batch.output.rows[index];
        let key = self.cursor.batch.output.keys[row.key.clone()].to_vec();
        let result = row.decode(self.table, key, self.cursor.batch.source(), self.cursor.plan.selection.framed());
        if result.is_err() {
            self.fail();
        }
        Some(result)
    }
}

impl<T: AsRef<Sstable>> VersionRows<T> {
    pub fn with_candidates(mut self, candidates: Option<storage_row::KeyFilter>) -> Self {
        self.cursor.plan.candidates = candidates;
        self
    }

    pub fn new(
        table: T, bounds: impl Into<(Bound<Vec<u8>>, Bound<Vec<u8>>)>,
        reverse: bool, projection: Projection,
    ) -> Self {
        let selection = ReadSelection::new(&projection, table.as_ref());
        let cursor = RowCursor::new(bounds.into(), reverse, selection);
        Self { table, cursor }
    }
}

impl<T: AsRef<Sstable>> Iterator for VersionRows<T> {
    type Item = Result<PhysicalRow<FrozenRowVersion>>;

    #[inline]
    fn next(&mut self) -> Option<Self::Item> {
        match self.cursor.batch(self.table.as_ref()) {
            Ok(mut batch) => batch.next_version(),
            Err(error) => Some(Err(error)),
        }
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

    /// Push down a committed snapshot window only after the caller has
    /// excluded tables that need transaction or statement resolution.
    pub fn for_snapshot(
        table: T, bounds: impl Into<(Bound<Vec<u8>>, Bound<Vec<u8>>)>,
        reverse: bool, projection: Projection, after: u64, through: u64,
    ) -> Self {
        let mut rows = Self::new(table, bounds, reverse, projection);
        let table = rows.0.table.as_ref();
        if after != 0 || table.single_through > through {
            rows.0.cursor.plan.versions = Versions::Committed { after, through };
        }
        rows
    }

    pub fn with_candidates(self, candidates: Option<storage_row::KeyFilter>) -> Self {
        Self(self.0.with_candidates(candidates))
    }

    pub fn has_buffered_rows(&self) -> bool {
        !self.0.cursor.batch.remaining.is_empty()
    }

    #[inline]
    pub fn batch(&mut self) -> Result<RowBatch<'_>> {
        self.0.cursor.batch(self.0.table.as_ref())
    }
}

impl<T: AsRef<Sstable>> Iterator for Rows<T> {
    type Item = Result<PhysicalRow>;

    #[inline]
    fn next(&mut self) -> Option<Self::Item> {
        match self.batch() {
            Ok(mut batch) => batch.next(),
            Err(error) => Some(Err(error)),
        }
    }
}

impl Iterator for RowBatch<'_> {
    type Item = Result<PhysicalRow>;

    #[inline]
    fn next(&mut self) -> Option<Self::Item> {
        self.next_version().map(|row| {
            let result = row?.committed();
            if result.is_err() {
                self.fail();
            }
            result
        })
    }
}

impl PhysicalRow<FrozenRowVersion> {
    #[inline]
    fn committed(self) -> Result<PhysicalRow> {
        let version = version_number(self.version)?;
        Ok(PhysicalRow { key: self.key, version, data: self.data })
    }
}

#[inline]
fn version_number(version: FrozenRowVersion) -> Result<u64> {
    match version {
        FrozenRowVersion::Committed { version } | FrozenRowVersion::Resolved { version, .. } => Ok(version),
        FrozenRowVersion::Pending { .. } => Err(InvalidData.into()),
    }
}

mod reuse;
