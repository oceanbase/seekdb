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

//! Native SSTable storage. A durable Flat root index addresses immutable macroblocks.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::OnceLock;
use std::num::NonZeroU64;

use micro_block::{FlatBlock, FlatDatum, FlatWriter};
use storage_io::{
    BlockError, BlockFile, BlockId, BlockKind, BlockObject, BlockObjectRef, BlockObjectWriter,
    GrowthPolicy, SpaceBudget, UnmarkedBlockFile,
};
use transaction::{PhysicalTxPin, Reader, TabletId, TxId};

use crate::macro_block::{append_index, finish_index, index_writer};

pub mod macro_block;
mod codec;
pub use codec::{BlockPolicy, Compression, Micro, RowStoreType};
mod key;
mod directory;
mod relocation;
pub use key::{append_pending_identity, decode_key, row_namespace, row_prefix};

/// Largest logical row that leaves room for its physical record tag.
pub const MAX_ROW_BYTES: usize = 16 * 1024 * 1024 - 1;

#[derive(Debug, PartialEq, Eq)]
pub struct PhysicalRow<V = u64> {
    pub key: Vec<u8>,
    pub version: V,
    pub data: transaction::FrozenTabletData,
}

mod rows;
pub use rows::{Projection, RowWriter, Rows, VersionRows};

// A row index repeats the escaped end key inside both the microblock and its
// macroblock. An exceptional wide key can span several physical blocks.
/// An encoded row key must fit in one microblock along with its row metadata.
pub const MAX_SPANNING_KEY_BYTES: usize = 4 * 1024 * 1024 + 4096;
const MAX_SPANNING_MACRO_BYTES: usize = 2 * MAX_SPANNING_KEY_BYTES;
// Reserve framing for a maximum-size single field plus its generation.
pub const MAX_STORED_VALUE_BYTES: usize = 16 * 1024 * 1024
    + storage_row::IMAGE_HEADER_BYTES + storage_row::field_size(None);

const INLINE: [u8; 8] = *b"STLEAF02";
const MAGIC: [u8; 8] = *b"STROOT05";
// The final word bounds all commit versions when each logical key occurs
// once. MAX means the merge must inspect the version chains.
const HEADER: usize = 44;
const INDEX_COLUMNS: usize = 4;
const MAX_INDEX_BYTES: usize = u32::MAX as usize - HEADER;
const REFERENCE_BYTES: usize = 24;

#[derive(Debug)]
pub enum Error {
    Block(BlockError),
    Format(micro_block::Error),
}

impl From<BlockError> for Error {
    fn from(error: BlockError) -> Self {
        Self::Block(error)
    }
}

impl From<micro_block::Error> for Error {
    fn from(error: micro_block::Error) -> Self {
        Self::Format(error)
    }
}

type Result<T> = std::result::Result<T, Error>;

pub struct Writer<'a> {
    file: &'a BlockFile,
    tablet: TabletId,
    limit: usize,
    normal_limit: usize,
    value_limit: usize,
    growth: GrowthPolicy,
    budget: SpaceBudget,
    pending: macro_block::Writer,
    index: FlatWriter,
    macros: Vec<Macro>,
    overflow: Vec<BlockObject>,
    layout: Option<std::sync::Arc<storage_row::Layout>>,
    single_through: u64,
    transactions: BTreeMap<TxId, u64>,
    failed: bool,
}

struct Macro {
    directory: OnceLock<Option<Box<directory::Directory>>>,
    end_key: Vec<u8>,
    object: BlockObject,
}

/// Holds the root and all macroblocks for the lifetime of a pinned table.
pub struct Sstable {
    inline: Option<std::ops::Range<usize>>,
    tablet: TabletId,
    root: BlockObject,
    single_through: u64,
    transactions: BTreeMap<TxId, u64>,
    pins: OnceLock<BTreeMap<TxId, PhysicalTxPin>>,
    macros: Vec<Macro>,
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
            index: index_writer(INDEX_COLUMNS, MAX_INDEX_BYTES)?,
            macros: Vec::new(),
            overflow: Vec::new(),
            layout: None,
            single_through: u64::MAX,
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
        let normal = file.object_payload_capacity().min(MAX_SPANNING_MACRO_BYTES as u64) as usize;
        let mut writer = Self::new(file, tablet, normal, growth, budget)?;
        writer.limit = MAX_SPANNING_MACRO_BYTES;
        writer.value_limit = MAX_STORED_VALUE_BYTES;
        Ok(writer)
    }

    /// Store an out-of-row payload in data blocks owned by this SSTable.
    pub(crate) fn write_overflow(&mut self, value: &[u8]) -> Result<u64> {
        self.overflow.try_reserve(1).map_err(BlockError::Memory)?;
        let ordinal = self.overflow.len() as u64;
        let mut writer =
            BlockObjectWriter::new(self.file, self.growth, self.budget, BlockKind::Data)?;
        writer.append(value)?;
        self.overflow.push(writer.finish()?);
        Ok(ordinal)
    }

    /// Accept one sealed Flat microblock, rotating the macroblock if necessary.
    pub fn append_microblock(&mut self, data: &[u8]) -> Result<()> {
        if self.failed {
            return Err(micro_block::Error::InvalidData.into());
        }
        let result = self.append(data, data);
        self.failed = result.is_err();
        result
    }

    fn append(&mut self, flat: &[u8], data: &[u8]) -> Result<()> {
        if self.pending.append_stored(flat, data)? {
            return Ok(());
        }
        let next = macro_block::Writer::new(self.normal_limit)?;
        self.seal_macroblock(next)?;
        if self.pending.append_stored(flat, data)? {
            return Ok(());
        }
        if self.normal_limit < self.limit {
            let mut wide = macro_block::Writer::new(self.limit)?;
            if wide.append_stored(flat, data)? {
                let normal = std::mem::replace(&mut self.pending, wide);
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
        self.macros.try_reserve(1).map_err(BlockError::Memory)?;
        let mut writer =
            BlockObjectWriter::new(self.file, self.growth, self.budget, BlockKind::Data)?;
        writer.append(data)?;
        let object = writer.finish()?;
        self.link_macro(end_key, object)
    }

    fn link_macro(&mut self, end_key: Vec<u8>, object: BlockObject) -> Result<()> {
        let reference = object.reference();
        let accepted = append_index(
            &mut self.index,
            &[
                FlatDatum::RawBytes(&end_key),
                FlatDatum::Bytes(&reference.first.index().to_le_bytes()),
                FlatDatum::Bytes(&reference.first.generation().to_le_bytes()),
                FlatDatum::Bytes(&reference.length.get().to_le_bytes()),
            ],
            MAX_INDEX_BYTES,
        )?;
        if !accepted {
            return Err(micro_block::Error::SizeOverflow.into());
        }
        self.macros.push(Macro {
            directory: OnceLock::new(),
            end_key,
            object,
        });
        Ok(())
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
        let (magic, key, index) = match leaf {
            Some((key, data)) => (INLINE, Some(key), data),
            None => (MAGIC, None, finish_index(&mut self.index)?),
        };
        let root_size = (HEADER + index.len() + layout.len())
            .checked_add(self.transactions.len().saturating_mul(16)).ok_or(micro_block::Error::SizeOverflow)?
            .checked_add(self.overflow.len().saturating_mul(REFERENCE_BYTES))
            .filter(|&size| size <= u32::MAX as usize)
            .ok_or(micro_block::Error::SizeOverflow)?;
        let mut root =
            BlockObjectWriter::new(self.file, self.growth, self.budget, BlockKind::Metadata)?;
        root.append(&magic)?;
        root.append(&self.tablet.0.to_le_bytes())?;
        root.append(&(index.len() as u64).to_le_bytes())?;
        root.append(&(self.transactions.len() as u64).to_le_bytes())?;
        root.append(&(layout.len() as u32).to_le_bytes())?;
        root.append(&self.single_through.to_le_bytes())?;
        root.append(&layout)?;
        root.append(&index)?;
        for (id, sequence) in &self.transactions {
            root.append(&id.0.to_le_bytes())?;
            root.append(&sequence.to_le_bytes())?;
        }
        for value in &self.overflow {
            root.append(&value.reference().encode())?;
        }
        let root = root.finish()?;
        let start = HEADER + layout.len();
        let inline = key.as_ref().map(|_| start..start + index.len());
        if let Some(end_key) = key {
            self.macros.push(Macro {
                directory: OnceLock::new(),
                end_key,
                object: root.clone(),
            });
        }
        debug_assert_eq!(root.reference().length.get(), root_size as u64);
        Ok(Some(Sstable {
            inline,
            tablet: self.tablet,
            layout: self.layout,
            root,
            single_through: self.single_through,
            transactions: self.transactions,
            pins: OnceLock::new(),
            macros: self.macros,
            overflow: self.overflow,
        }))
    }
}

impl Sstable {
    pub fn layout(&self) -> Option<&std::sync::Arc<storage_row::Layout>> {
        self.layout.as_ref()
    }

    pub fn bind_transactions(&self, reader: &Reader) -> transaction::Result<()> {
        if !self.transactions.is_empty() && self.pins.get().is_none() {
            let pins = self.transactions.iter().map(|(&id, &sequence)| {
                Ok((id, reader.pin_pending_transaction(id, sequence)?))
            }).collect::<transaction::Result<_>>()?;
            let _ = self.pins.set(pins);
        }
        Ok(())
    }

    pub fn pending_outcome(&self, id: TxId, sequence: u64) -> transaction::Result<transaction::Outcome> {
        self.pins.get().and_then(|pins| pins.get(&id))
            .map(|pin| pin.outcome(sequence)).ok_or(transaction::Error::ReplayIncomplete)
    }

    pub fn pending_transactions(&self) -> impl Iterator<Item = TxId> + '_ {
        self.transactions.keys().copied()
    }

    pub fn transaction_outcome(&self, id: TxId) -> transaction::Result<transaction::Outcome> {
        self.pins.get().and_then(|pins| pins.get(&id))
            .map(PhysicalTxPin::transaction_outcome).ok_or(transaction::Error::ReplayIncomplete)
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
        let root = file.recover_object(reference, BlockKind::Metadata)?;
        let bytes = read_object(&root)?;
        let header = bytes.get(..HEADER).ok_or(micro_block::Error::InvalidData)?;
        let inline = header[..8] == INLINE;
        if (!inline && header[..8] != MAGIC) || header[8..16] != tablet.0.to_le_bytes() {
            return Err(micro_block::Error::InvalidData.into());
        }
        let index_size = usize::try_from(u64::from_le_bytes(header[16..24].try_into().unwrap()))
            .map_err(|_| micro_block::Error::InvalidData)?;
        let single_through = u64::from_le_bytes(header[36..44].try_into().unwrap());
        let size = u32::from_le_bytes(header[32..36].try_into().unwrap()) as usize;
        let (layout, rest) = bytes[HEADER..].split_at_checked(size).ok_or(micro_block::Error::InvalidData)?;
        let layout = if layout.is_empty() { None } else {
            Some(std::sync::Arc::new(storage_row::Layout::decode(layout).ok_or(micro_block::Error::InvalidData)?))
        };
        let (index, refs) = rest
            .split_at_checked(index_size)
            .ok_or(micro_block::Error::InvalidData)?;
        let count = usize::try_from(u64::from_le_bytes(header[24..32].try_into().unwrap()))
            .map_err(|_| micro_block::Error::InvalidData)?;
        let (ids, refs) = refs.split_at_checked(count.checked_mul(16).ok_or(micro_block::Error::InvalidData)?)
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
            let macros = vec![Macro {
                directory: OnceLock::new(),
                end_key: block.end_key()?.to_vec(),
                object: root.clone(),
            }];
            return Ok(Self {
                tablet,
                layout,
                root,
                single_through,
                transactions,
                pins: OnceLock::new(),
                inline: Some(start..start + index.len()),
                macros,
                overflow: Vec::new(),
            });
        }
        let index = FlatBlock::new(index)?;
        if !refs.len().is_multiple_of(REFERENCE_BYTES) {
            return Err(micro_block::Error::InvalidData.into());
        }
        if index.row_count() == 0 || index.column_count() != INDEX_COLUMNS {
            return Err(micro_block::Error::InvalidData.into());
        }
        let mut macros: Vec<Macro> = Vec::new();
        macros
            .try_reserve_exact(index.row_count())
            .map_err(BlockError::Memory)?;
        let mut block_indices = BTreeSet::new();
        for row in 0..index.row_count() {
            let end = index.cell(row, 0)?.bytes()?;
            let id = BlockId::new(index.cell(row, 1)?.as_u64()?, index.cell(row, 2)?.as_u64()?)?;
            let length = NonZeroU64::new(index.cell(row, 3)?.as_u64()?)
                .filter(|length| length.get() <= file.object_payload_capacity().max(MAX_SPANNING_MACRO_BYTES as u64))
                .ok_or(micro_block::Error::InvalidData)?;
            if end.is_empty() || !block_indices.insert(id.index()) {
                return Err(micro_block::Error::InvalidData.into());
            }
            let object =
                file.recover_object(BlockObjectRef { first: id, length }, BlockKind::Data)?;
            let bytes = read_object(&object)?;
            let block = macro_block::Block::open(&bytes)?;
            let mut scratch = Vec::new();
            let child = block.projected(0, &mut scratch, Some(&[0]))?;
            let first = child.cell(0, 0)?.bytes()?;
            if block.end_key()? != end
                || macros
                    .last()
                    .is_some_and(|prior| prior.end_key.as_slice() > first)
            {
                return Err(micro_block::Error::InvalidData.into());
            }
            macros.push(Macro {
                directory: OnceLock::new(),
                end_key: end.to_vec(),
                object,
            });
        }
        let mut overflow = Vec::new();
        overflow
            .try_reserve_exact(refs.len() / REFERENCE_BYTES)
            .map_err(BlockError::Memory)?;
        for reference in refs.chunks_exact(REFERENCE_BYTES) {
            let reference = BlockObjectRef::decode(reference)?;
            if !block_indices.insert(reference.first.index())
                || reference.length.get() > MAX_STORED_VALUE_BYTES as u64
            {
                return Err(micro_block::Error::InvalidData.into());
            }
            overflow.push(file.recover_object(reference, BlockKind::Data)?);
        }
        Ok(Self {
            tablet,
            layout,
            root,
            single_through,
            transactions,
            pins: OnceLock::new(),
            inline: None,
            macros,
            overflow,
        })
    }

    pub fn encoded_bytes(&self) -> u64 {
        self.root.reference().length.get()
            + self
                .macros
                .iter()
                .filter(|_| self.inline.is_none())
                .map(|m| m.object.reference().length.get())
                .sum::<u64>()
            + self
                .overflow
                .iter()
                .map(|o| o.reference().length.get())
                .sum::<u64>()
    }

    pub fn macroblock_count(&self) -> usize {
        self.macros.len()
    }

    /// The first macroblock whose end key can cover the search key.
    pub fn lower_bound(&self, key: &[u8]) -> Option<usize> {
        let position = self
            .macros
            .partition_point(|block| block.end_key.as_slice() < key);
        (position < self.macros.len()).then_some(position)
    }

    pub fn read_macroblock(&self, position: usize) -> Result<Macroblock> {
        let block = self
            .macros
            .get(position)
            .ok_or(micro_block::Error::InvalidArgument)?;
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
    let size = usize::try_from(object.reference().length.get())
        .map_err(|_| micro_block::Error::SizeOverflow)?;
    let mut bytes = Vec::new();
    bytes.try_reserve_exact(size).map_err(BlockError::Memory)?;
    bytes.resize(size, 0);
    object.read_at(0, &mut bytes)?;
    Ok(bytes)
}

#[cfg(all(test, target_os = "linux"))]
mod layout_probe;
