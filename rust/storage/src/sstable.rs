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

//! Native SSTable storage. Large root indexes address immutable leaf pages.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::OnceLock;
use std::num::NonZeroU64;

use micro_block::{FlatBlock, FlatDatum};
use crate::io::{
    BlockError, BlockFile, BlockId, BlockKind, BlockObject, BlockObjectRef, BlockObjectWriter, GrowthPolicy,
    SpaceBudget, UnmarkedBlockFile,
};
use storage_row::{TabletId, TxId};

use crate::sstable::macro_block::{append_index, finish_index, index_writer};

mod codec;
pub mod micro_block;
pub mod macro_block;
pub use codec::{BlockPolicy, Compression, Micro, RowStoreType};
mod bloom;
mod directory;
mod key;
mod relocation;
pub use key::{append_pending_identity, decode_key, row_end, row_namespace, row_point_bounds, row_prefix};

/// Largest logical row that leaves room for its physical record tag.
pub use storage_row::MAX_ROW_BYTES;

#[derive(Debug, PartialEq, Eq)]
pub struct PhysicalRow<V = u64> {
    pub key: Vec<u8>,
    pub version: V,
    pub data: storage_row::FrozenTabletData,
}

mod rows;
pub use rows::{Projection, RowBatch, RowWriter, Rows, VersionRows};

// A row index repeats the escaped end key inside both the microblock and its
// macroblock. An exceptional wide key can span several physical blocks.
/// An encoded row key must fit in one microblock along with its row metadata.
pub const MAX_SPANNING_KEY_BYTES: usize = 4 * 1024 * 1024 + 4096;
const MAX_SPANNING_MACRO_BYTES: usize = 2 * MAX_SPANNING_KEY_BYTES;
// Reserve framing for a maximum-size single field plus its generation.
pub const MAX_STORED_VALUE_BYTES: usize =
    16 * 1024 * 1024 + storage_row::IMAGE_HEADER_BYTES + storage_row::field_size(None);

const INLINE: [u8; 8] = *b"STLEAF04";
const MAGIC: [u8; 8] = *b"STROOT09";
const PAGED: [u8; 8] = *b"STTREE04";
// The single_through field bounds all commit versions when each logical key occurs
// once. MAX means the merge must inspect the version chains.
const HEADER: usize = 61;
const INDEX_COLUMNS: usize = 6;
const MAX_INDEX_BYTES: usize = u32::MAX as usize - HEADER;
const REFERENCE_BYTES: usize = 32;

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("SSTable block failure: {0}")]
    Block(#[from] BlockError),
    #[error("SSTable format failure: {0}")]
    Format(#[from] micro_block::Error),
}

type Result<T> = std::result::Result<T, Error>;

// Scheduling hint only. Reused blocks contain single versions, so neither
// their rows nor their commit timestamps contribute to this estimate.
#[derive(Clone, Copy, Default)]
struct HistoryEstimate {
    newest: u64,
    bytes: u64,
}

pub struct Writer<'a> {
    file: &'a BlockFile,
    tablet: TabletId,
    limit: usize,
    normal_limit: usize,
    value_limit: usize,
    growth: GrowthPolicy,
    budget: SpaceBudget,
    pending: macro_block::Writer,
    pending_through: u64,
    leaves: Vec<Leaf>,
    macros: PageBuilder,
    overflow: Vec<BlockObject>,
    layout: Option<std::sync::Arc<storage_row::Layout>>,
    single_through: u64,
    has_resolved: bool,
    history: HistoryEstimate,
    transactions: BTreeMap<TxId, u64>,
    failed: bool,
}

mod index;
use index::{Index, Leaf, Page, PageBuilder};

/// Holds the root and all macroblocks for the lifetime of a pinned table.
pub struct Sstable {
    // Volatile logical fences. Reopened or linked runs use the physical index.
    spans: Vec<(Vec<u8>, Vec<u8>)>,
    inline: Option<std::ops::Range<usize>>,
    tablet: TabletId,
    root: BlockObject,
    single_through: u64,
    has_resolved: bool,
    history: HistoryEstimate,
    transactions: BTreeMap<TxId, u64>,
    high: u64,
    retirement: OnceLock<std::sync::Arc<()>>,
    macros: Index,
    overflow: Vec<BlockObject>,
    layout: Option<std::sync::Arc<storage_row::Layout>>,
}

impl<'a> Writer<'a> {
    pub fn new(
        file: &'a BlockFile,
        tablet: TabletId,
        macroblock_limit: usize,
        growth: GrowthPolicy,
        budget: SpaceBudget,
    ) -> Result<Self> {
        if tablet.0 == 0 || macroblock_limit as u64 > file.object_payload_capacity() {
            return Err(micro_block::Error::InvalidArgument.into());
        }
        Ok(Self {
            file,
            tablet,
            limit: macroblock_limit,
            normal_limit: macroblock_limit,
            value_limit: MAX_ROW_BYTES,
            growth,
            budget,
            pending: macro_block::Writer::new(macroblock_limit)?,
            pending_through: 0,
            leaves: Vec::new(),
            macros: PageBuilder::default(),
            overflow: Vec::new(),
            layout: None,
            single_through: u64::MAX,
            has_resolved: false,
            history: HistoryEstimate::default(),
            transactions: BTreeMap::new(),
            failed: false,
        })
    }

    /// Keep ordinary macroblocks in a single physical block, allowing a wide
    /// row to use a chained block object. Useful for opaque ordered byte keys.
    pub fn new_spanning(
        file: &'a BlockFile,
        tablet: TabletId,
        growth: GrowthPolicy,
        budget: SpaceBudget,
    ) -> Result<Self> {
        let normal = file
            .object_payload_capacity()
            .min(MAX_SPANNING_MACRO_BYTES as u64) as usize;
        let mut writer = Self::new(file, tablet, normal, growth, budget)?;
        writer.limit = MAX_SPANNING_MACRO_BYTES;
        writer.value_limit = MAX_STORED_VALUE_BYTES;
        Ok(writer)
    }

    /// Store an out-of-row payload in data blocks owned by this SSTable.
    pub(crate) fn write_overflow(&mut self, value: &[u8]) -> Result<u64> {
        self.overflow.try_reserve(1).map_err(BlockError::Memory)?;
        let ordinal = self.overflow.len() as u64;
        let mut writer = BlockObjectWriter::new(self.file, self.growth, self.budget, BlockKind::Data)?;
        writer.append(value)?;
        self.overflow.push(writer.finish()?);
        Ok(ordinal)
    }

    /// Accept one sealed Flat microblock, rotating the macroblock if necessary.
    pub fn append_microblock(&mut self, data: &[u8]) -> Result<()> {
        if self.failed {
            return Err(micro_block::Error::InvalidData.into());
        }
        let result = self.append(data, data, u64::MAX);
        self.failed = result.is_err();
        result
    }

    fn append(&mut self, flat: &[u8], data: &[u8], single_through: u64) -> Result<()> {
        if self.pending.append_stored(flat, data)? {
            self.pending_through = self.pending_through.max(single_through);
            return Ok(());
        }
        let next = macro_block::Writer::new(self.normal_limit)?;
        self.seal_macroblock(next)?;
        if self.pending.append_stored(flat, data)? {
            self.pending_through = self.pending_through.max(single_through);
            return Ok(());
        }
        if self.normal_limit < self.limit {
            let mut wide = macro_block::Writer::new(self.limit)?;
            if wide.append_stored(flat, data)? {
                let normal = std::mem::replace(&mut self.pending, wide);
                self.pending_through = single_through;
                return self.seal_macroblock(normal);
            }
        }
        Err(micro_block::Error::OutputTooSmall.into())
    }

    fn seal_macroblock(&mut self, next: macro_block::Writer) -> Result<()> {
        let previous = std::mem::replace(&mut self.pending, next);
        let end_key = previous.end_key().to_vec();
        let Some(data) = previous.finish()? else {
            return Ok(());
        };
        self.store_macro(end_key, &data)
    }

    fn store_macro(&mut self, end_key: Vec<u8>, data: &[u8]) -> Result<()> {
        let mut writer = BlockObjectWriter::new(self.file, self.growth, self.budget, BlockKind::Data)?;
        writer.append(data)?;
        let object = writer.finish_with_suffix(macro_block::suffix_len(data)?)?;
        let single_through = std::mem::take(&mut self.pending_through);
        self.link_macro(end_key, object, single_through)
    }

    fn link_macro(&mut self, end_key: Vec<u8>, object: BlockObject, single_through: u64) -> Result<()> {
        if self.macros.split_before(&end_key) {
            self.flush_leaf()?;
        }
        self.macros.push(&end_key, object, single_through)
    }

    /// Return a root reference only after its macroblocks and index are durable.
    pub fn finish(mut self) -> Result<Option<Sstable>> {
        if self.failed {
            return Err(micro_block::Error::InvalidData.into());
        }
        let layout = self.layout.as_ref().map(|l| l.encode()).unwrap_or_default();
        let parked = macro_block::Writer::new(self.normal_limit)?;
        let pending = std::mem::replace(&mut self.pending, parked);
        let end_key = pending.end_key().to_vec();
        // A single leaf already carries a child index. Embed it in the root
        // when the complete object fits one allocation page.
        let mut leaf = None;
        if let Some(data) = pending.finish()? {
            if self.macros.is_empty()
                && self.overflow.is_empty()
                && HEADER + layout.len() + data.len() + self.transactions.len() * 16
                    <= self.file.page_payload_capacity()
            {
                leaf = Some((end_key, data));
            } else {
                self.store_macro(end_key, &data)?;
            }
        }
        if leaf.is_none() && self.macros.is_empty() {
            return Ok(None);
        }
        let (magic, key, index, macros) = match leaf {
            Some((key, data)) => (INLINE, Some(key), data, None),
            None if self.leaves.is_empty() => {
                let page = self.macros.finish();
                (MAGIC, None, page.encode()?, Some(Index::small(page)))
            }
            None => {
                self.flush_leaf()?;
                (
                    PAGED,
                    None,
                    Leaf::encode(&self.leaves)?,
                    Some(Index::paged(self.leaves)),
                )
            }
        };
        let root_size = (HEADER + index.len() + layout.len())
            .checked_add(self.transactions.len().saturating_mul(16))
            .ok_or(micro_block::Error::SizeOverflow)?
            .checked_add(self.overflow.len().saturating_mul(REFERENCE_BYTES))
            .filter(|&size| size <= u32::MAX as usize)
            .ok_or(micro_block::Error::SizeOverflow)?;
        let mut root = BlockObjectWriter::new(self.file, self.growth, self.budget, BlockKind::Metadata)?;
        root.append(&magic)?;
        root.append(&self.tablet.0.to_le_bytes())?;
        root.append(&(index.len() as u64).to_le_bytes())?;
        root.append(&(self.transactions.len() as u64).to_le_bytes())?;
        root.append(&(layout.len() as u32).to_le_bytes())?;
        root.append(&self.single_through.to_le_bytes())?;
        root.append(&[u8::from(self.has_resolved)])?;
        root.append(&self.history.newest.to_le_bytes())?;
        root.append(&self.history.bytes.to_le_bytes())?;
        root.append(&layout)?;
        root.append(&index)?;
        for (id, sequence) in &self.transactions {
            root.append(&id.0.to_le_bytes())?;
            root.append(&sequence.to_le_bytes())?;
        }
        for value in &self.overflow {
            root.append(&value.reference().encode())?;
            root.append(&value.physical_end().to_le_bytes())?;
        }
        let root = root.finish()?;
        let start = HEADER + layout.len();
        let inline = key.as_ref().map(|_| start..start + index.len());
        let macros = match macros {
            Some(macros) => macros,
            None => Index::small(Page::single(&key.unwrap(), root.clone())?),
        };
        debug_assert_eq!(root.reference().length.get(), root_size as u64);
        Ok(Some(Sstable {
            high: physical_end(&root, &macros, &self.overflow),
            inline,
            tablet: self.tablet,
            layout: self.layout,
            root,
            single_through: self.single_through,
            has_resolved: self.has_resolved,
            history: self.history,
            transactions: self.transactions,
            retirement: OnceLock::new(),
            spans: Vec::new(),
            macros,
            overflow: self.overflow,
        }))
    }
}

fn physical_end(root: &BlockObject, macros: &Index, overflow: &[BlockObject]) -> u64 {
    overflow
        .iter()
        .map(BlockObject::physical_end)
        .fold(root.physical_end().max(macros.high()), u64::max)
}

impl AsRef<Sstable> for Sstable {
    fn as_ref(&self) -> &Self {
        self
    }
}

impl Sstable {
    pub fn layout(&self) -> Option<&std::sync::Arc<storage_row::Layout>> {
        self.layout.as_ref()
    }

    pub fn last_pending_sequence(&self, id: TxId) -> Option<u64> {
        self.transactions.get(&id).copied()
    }

    pub fn pending_writes(&self) -> impl Iterator<Item = (TxId, u64)> + '_ {
        self.transactions.iter().map(|(&id, &sequence)| (id, sequence))
    }

    pub fn pending_transactions(&self) -> impl Iterator<Item = TxId> + '_ {
        self.transactions.keys().copied()
    }

    /// These tables can tie on (logical key, commit) across physical runs.
    pub fn needs_sequence_merge(&self) -> bool {
        self.has_resolved || self.has_pending()
    }

    /// True only if the table's commit bound rules out a version at or
    /// above the cutoff. An unknown bound (including pending rows) is MAX.
    pub fn all_versions_before(&self, cutoff: u64) -> bool {
        self.single_through < cutoff
    }

    /// Estimated encoded bytes of older versions within this table.
    /// Wait until even the newest row in those chains is visible at the floor.
    pub fn estimated_history_bytes(&self, floor: u64) -> u64 {
        if self.history.newest <= floor && !self.has_pending() { self.history.bytes } else { 0 }
    }

    pub fn has_pending(&self) -> bool {
        !self.transactions.is_empty()
    }

    pub fn tablet(&self) -> TabletId {
        self.tablet
    }

    pub fn belongs_to(&self, file: &BlockFile) -> bool {
        self.root.belongs_to(file)
    }

    pub fn reference(&self) -> BlockObjectRef {
        self.root.reference()
    }

    pub fn recover(
        file: &mut UnmarkedBlockFile,
        tablet: TabletId,
        reference: BlockObjectRef,
    ) -> Result<Self> {
        let result = Self::recover_index(file, tablet, reference);
        if result.is_err() {
            file.abort_marking();
        }
        result
    }

    fn recover_index(
        file: &mut UnmarkedBlockFile,
        tablet: TabletId,
        reference: BlockObjectRef,
    ) -> Result<Self> {
        if tablet.0 == 0 || reference.length.get() > (HEADER + MAX_INDEX_BYTES) as u64 {
            return Err(micro_block::Error::InvalidData.into());
        }
        // read_object below already verifies the full root. Only a
        // spanning root needs a chain walk to locate the later fragments.
        let root = if file.uses_bitmap() && reference.length.get() <= file.object_payload_capacity() {
            let first = reference.first;
            let end = first.offset() + first.allocated_bytes(file.block_size());
            file.descriptor(reference, BlockKind::Metadata, end)?
        } else {
            file.recover_object(reference, BlockKind::Metadata)?
        };
        let bytes = read_object(&root)?;
        let header = bytes.get(..HEADER).ok_or(micro_block::Error::InvalidData)?;
        let inline = header[..8] == INLINE;
        let paged = header[..8] == PAGED;
        if (!inline && !paged && header[..8] != MAGIC) || header[8..16] != tablet.0.to_le_bytes() {
            return Err(micro_block::Error::InvalidData.into());
        }
        let index_size = usize::try_from(u64::from_le_bytes(header[16..24].try_into().unwrap()))
            .map_err(|_| micro_block::Error::InvalidData)?;
        let single_through = u64::from_le_bytes(header[36..44].try_into().unwrap());
        let has_resolved = match header[44] {
            0 => false,
            1 => true,
            _ => return Err(micro_block::Error::InvalidData.into()),
        };
        let history = HistoryEstimate {
            newest: u64::from_le_bytes(header[45..53].try_into().unwrap()),
            bytes: u64::from_le_bytes(header[53..61].try_into().unwrap()),
        };
        let size = u32::from_le_bytes(header[32..36].try_into().unwrap()) as usize;
        let (layout, rest) = bytes[HEADER..]
            .split_at_checked(size)
            .ok_or(micro_block::Error::InvalidData)?;
        let layout = if layout.is_empty() {
            None
        } else {
            Some(std::sync::Arc::new(
                storage_row::Layout::decode(layout).ok_or(micro_block::Error::InvalidData)?,
            ))
        };
        let (index, refs) = rest
            .split_at_checked(index_size)
            .ok_or(micro_block::Error::InvalidData)?;
        let count = usize::try_from(u64::from_le_bytes(header[24..32].try_into().unwrap()))
            .map_err(|_| micro_block::Error::InvalidData)?;
        let (ids, refs) = refs
            .split_at_checked(count.checked_mul(16).ok_or(micro_block::Error::InvalidData)?)
            .ok_or(micro_block::Error::InvalidData)?;
        let mut transactions = BTreeMap::new();
        for pair in ids.chunks_exact(16) {
            let id = TxId(u64::from_le_bytes(pair[..8].try_into().unwrap()));
            let sequence = u64::from_le_bytes(pair[8..].try_into().unwrap());
            if id.0 == 0 || sequence == 0 || transactions.insert(id, sequence).is_some() {
                return Err(micro_block::Error::InvalidData.into());
            }
        }
        if inline {
            if !refs.is_empty() || reference.length.get() > file.page_payload_capacity() as u64 {
                return Err(micro_block::Error::InvalidData.into());
            }
            let block = macro_block::Block::open(index)?;
            let mut scratch = Vec::new();
            block.projected(0, &mut scratch, Some(&[0]))?;
            let start = HEADER + size;
            let macros = Index::small(Page::single(block.end_key()?, root.clone())?);
            return Ok(Self {
                high: root.physical_end(),
                tablet,
                layout,
                root,
                single_through,
                has_resolved,
                history,
                transactions,
                retirement: OnceLock::new(),
                spans: Vec::new(),
                inline: Some(start..start + index.len()),
                macros,
                overflow: Vec::new(),
            });
        }
        if !refs.len().is_multiple_of(REFERENCE_BYTES) {
            return Err(micro_block::Error::InvalidData.into());
        }
        let mut block_indices = BTreeSet::from([reference.first.index()]);
        let macros = Index::recover(file, index, paged, &mut block_indices)?;
        let mut overflow = Vec::new();
        overflow
            .try_reserve_exact(refs.len() / REFERENCE_BYTES)
            .map_err(BlockError::Memory)?;
        for reference in refs.chunks_exact(REFERENCE_BYTES) {
            let high = u64::from_le_bytes(reference[24..].try_into().unwrap());
            let reference = BlockObjectRef::decode(&reference[..24])?;
            if !block_indices.insert(reference.first.index())
                || reference.length.get() > MAX_STORED_VALUE_BYTES as u64
            {
                return Err(micro_block::Error::InvalidData.into());
            }
            overflow.push(file.descriptor(reference, BlockKind::Data, high)?);
        }
        Ok(Self {
            high: physical_end(&root, &macros, &overflow),
            tablet,
            layout,
            root,
            single_through,
            has_resolved,
            history,
            transactions,
            retirement: OnceLock::new(),
            spans: Vec::new(),
            inline: None,
            macros,
            overflow,
        })
    }

    pub fn encoded_bytes(&self) -> u64 {
        self.root.reference().length.get()
            + if self.inline.is_some() {
                0
            } else {
                self.macros.bytes()
            }
            + self
                .overflow
                .iter()
                .map(|o| o.reference().length.get())
                .sum::<u64>()
    }

    pub fn macroblock_count(&self) -> usize {
        self.macros.len()
    }

    pub fn last_row_key(&self) -> Option<Vec<u8>> {
        let last = self.macros.last();
        if last.len() > 256 || !last.starts_with(&row_namespace(self.tablet)) {
            return None;
        }
        decode_key(last).ok().map(|(key, _)| key)
    }

    pub fn span_bytes(&self) -> usize {
        self.spans.capacity() * size_of::<(Vec<u8>, Vec<u8>)>()
            + self.spans.iter().map(|(lo, hi)| lo.capacity() + hi.capacity()).sum::<usize>()
    }

    /// A negative result proves absence across all versions in this run.
    pub fn may_contain_row(&self, key: &[u8]) -> bool {
        if self.spans.is_empty() {
            return !self.ends_before(&row_prefix(self.tablet, key));
        }
        self.spans.iter().rev().any(|(lo, hi)| key <= hi.as_slice() && key >= lo.as_slice())
    }

    /// Compare against the encoded upper fence without loading index leaves.
    pub fn ends_before(&self, key: &[u8]) -> bool {
        self.macros.last() < key
    }

    /// The first macroblock whose end key can cover the search key.
    pub fn lower_bound(&self, key: &[u8]) -> Result<Option<usize>> {
        self.macros.seek(key, &mut None)
    }

    pub fn read_macroblock(&self, position: usize) -> Result<Macroblock> {
        self.read_entry(&self.macros.entry(position, &mut None)?.1)
    }

    fn read_entry(&self, block: &index::Entry<'_>) -> Result<Macroblock> {
        if let Some(span) = &self.inline {
            let mut bytes = vec![0; span.len()];
            block.object.read_at(span.start as u64, &mut bytes)?;
            Ok(Macroblock(bytes))
        } else {
            Ok(Macroblock(read_object(&block.object)?))
        }
    }
}

pub struct Macroblock(Vec<u8>);

impl Macroblock {
    pub fn open(&self) -> Result<macro_block::Block<'_>> {
        Ok(macro_block::Block::open(&self.0)?)
    }
}

fn read_object(object: &BlockObject) -> Result<Vec<u8>> {
    let size =
        usize::try_from(object.reference().length.get()).map_err(|_| micro_block::Error::SizeOverflow)?;
    let mut bytes = Vec::new();
    bytes.try_reserve_exact(size).map_err(BlockError::Memory)?;
    bytes.resize(size, 0);
    object.read_at(0, &mut bytes)?;
    Ok(bytes)
}
