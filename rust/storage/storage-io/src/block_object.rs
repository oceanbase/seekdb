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

//! Immutable byte streams in a block file. The metadata owner publishes object references.

use std::io;
use std::num::NonZeroU64;

use file_io::AlignedBuffer;

use crate::{
    BlockError, BlockFile, BlockGroup, BlockId, BlockKind, BlockMember, BlockRegion, GrowthPolicy,
    SpaceBudget, UnmarkedBlockFile, HEADER_PAGE_SIZE,
};
use checksum::crc32c;

const MAGIC: [u8; 8] = *b"BLKOBJ02";
const HEADER: usize = 48;
const CHECKSUM: usize = 8;

impl BlockFile {
    /// Maximum payload in an object backed by a single physical block.
    pub fn page_payload_capacity(&self) -> usize {
        HEADER_PAGE_SIZE - HEADER - CHECKSUM
    }

    pub fn object_payload_capacity(&self) -> u64 {
        self.block_size() - (HEADER + CHECKSUM) as u64
    }
}

impl UnmarkedBlockFile {
    pub fn page_payload_capacity(&self) -> usize {
        HEADER_PAGE_SIZE - HEADER - CHECKSUM
    }

    pub fn object_payload_capacity(&self) -> u64 {
        self.block_size() - (HEADER + CHECKSUM) as u64
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct BlockObjectRef {
    pub first: BlockId,
    pub length: NonZeroU64,
}

impl BlockObjectRef {
    pub fn encode(self) -> [u8; 24] {
        let mut bytes = [0; 24];
        encode_id(&mut bytes[..16], Some(self.first));
        bytes[16..].copy_from_slice(&self.length.get().to_le_bytes());
        bytes
    }

    pub fn decode(bytes: &[u8]) -> Result<Self, BlockError> {
        let bytes: &[u8; 24] = bytes.try_into().map_err(|_| BlockError::InvalidHeader)?;
        let first = decode_id(&bytes[..16])?.ok_or(BlockError::InvalidHeader)?;
        let length = NonZeroU64::new(number(&bytes[16..])).ok_or(BlockError::InvalidHeader)?;
        Ok(Self { first, length })
    }
}

/// An immutable stream whose blocks remain allocated while any handle is held.
#[derive(Clone)]
pub struct BlockObject {
    deferred_end: u64,
    length: NonZeroU64,
    hold: BlockGroup,
}

/// A streaming writer with one aligned block of staging space.
pub struct BlockObjectWriter<'a> {
    file: &'a BlockFile,
    growth: GrowthPolicy,
    budget: SpaceBudget,
    kind: BlockKind,
    buffer: AlignedBuffer,
    members: Vec<BlockMember>,
    holds: Vec<BlockGroup>,
    used: usize,
    length: u64,
    failed: bool,
}

impl<'a> BlockObjectWriter<'a> {
    pub fn new(
        file: &'a BlockFile,
        growth: GrowthPolicy,
        budget: SpaceBudget,
        kind: BlockKind,
    ) -> Result<Self, BlockError> {
        let buffer = block_buffer(file.block_size())?;
        Ok(Self {
            file,
            growth,
            budget,
            kind,
            buffer,
            members: Vec::new(),
            holds: Vec::new(),
            used: 0,
            length: 0,
            failed: false,
        })
    }

    pub fn append(&mut self, bytes: &[u8]) -> Result<(), BlockError> {
        if self.failed {
            return Err(BlockError::InvalidInput("object writer has failed"));
        }
        let result = self.append_inner(bytes);
        self.failed = result.is_err();
        result
    }

    fn append_inner(&mut self, mut bytes: &[u8]) -> Result<(), BlockError> {
        let length = self
            .length
            .checked_add(bytes.len() as u64)
            .ok_or(BlockError::InvalidInput("object length overflow"))?;
        let payload_size = self.buffer.len() - HEADER - CHECKSUM;
        while !bytes.is_empty() {
            if self.used == payload_size {
                if self.members.is_empty() {
                    self.allocate(self.file.block_size())?;
                }
                let position = self.members.len() - 1;
                let next = self.allocate(self.file.block_size())?;
                self.write_fragment(position, Some(next))?;
                self.used = 0;
            }
            let count = bytes.len().min(payload_size - self.used);
            let start = HEADER + self.used;
            self.buffer.as_mut_slice()[start..start + count].copy_from_slice(&bytes[..count]);
            self.used += count;
            bytes = &bytes[count..];
        }
        self.length = length;
        Ok(())
    }

    fn allocate(&mut self, bytes: u64) -> Result<BlockId, BlockError> {
        self.members.try_reserve(1)?;
        self.holds.try_reserve(1)?;
        let (id, hold) = self
            .file
            .allocate_owned_as(self.growth, self.budget, self.kind, bytes)?;
        self.members.push(BlockMember { id, kind: self.kind });
        self.holds.push(hold);
        Ok(id)
    }

    fn write_fragment(&mut self, position: usize, next: Option<BlockId>) -> Result<(), BlockError> {
        let id = self.members[position].id;
        let bytes = &mut self.buffer.as_mut_slice()[..id.allocated_bytes(self.file.block_size()) as usize];
        bytes[..8].copy_from_slice(&MAGIC);
        encode_id(&mut bytes[8..24], Some(id));
        encode_id(&mut bytes[24..40], next);
        bytes[40..HEADER].copy_from_slice(&(position as u64).to_le_bytes());
        let checksum_at = bytes.len() - CHECKSUM;
        bytes[HEADER + self.used..checksum_at].fill(0);
        let checksum = crc32c(0, &bytes[..HEADER + self.used]);
        bytes[checksum_at..].copy_from_slice(&checksum.to_le_bytes());
        self.holds[position]
            .region(id, 0..bytes.len() as u64)?
            .write_at(bytes, 0)
            .result?;
        Ok(())
    }

    /// Synchronize the data before handing a reference to the metadata publisher.
    pub fn finish(mut self) -> Result<BlockObject, BlockError> {
        if self.failed {
            return Err(BlockError::InvalidInput("object writer has failed"));
        }
        let length = NonZeroU64::new(self.length).ok_or(BlockError::InvalidInput("empty block object"))?;
        if self.members.is_empty() {
            let bytes = (HEADER + self.used + CHECKSUM) as u64;
            self.allocate(if bytes.div_ceil(4096) >= 4096 {
                self.file.block_size()
            } else {
                bytes
            })?;
        }
        self.write_fragment(self.members.len() - 1, None)?;
        self.file.sync()?;
        let hold = if self.members.len() == 1 {
            self.holds.pop().unwrap()
        } else {
            self.file.hold_chain(self.members)?
        };
        Ok(BlockObject {
            deferred_end: 0,
            length,
            hold,
        })
    }
}

impl UnmarkedBlockFile {
    /// The root already authenticates the address. Verify the chain on use.
    pub fn descriptor(
        &mut self,
        reference: BlockObjectRef,
        kind: BlockKind,
        high: u64,
    ) -> Result<BlockObject, BlockError> {
        if !self.uses_bitmap() {
            let object = self.recover_object(reference, kind)?;
            return if object.physical_end() == high {
                Ok(object)
            } else {
                Err(BlockError::InvalidHeader)
            };
        }
        self.checked_descriptor(reference, kind, high)
    }
    fn checked_descriptor(
        &mut self,
        reference: BlockObjectRef,
        kind: BlockKind,
        high: u64,
    ) -> Result<BlockObject, BlockError> {
        let id = reference.first;
        let single = reference.length.get() <= self.object_payload_capacity();
        let bytes = id.allocated_bytes(self.block_size());
        let end = id.offset() + bytes;
        if high < end
            || !high.is_multiple_of(HEADER_PAGE_SIZE as u64)
            || (single && (high != end || reference.length.get() + (HEADER + CHECKSUM) as u64 > bytes))
        {
            return Err(BlockError::InvalidHeader);
        }
        Ok(BlockObject {
            length: reference.length,
            hold: self.recover(&[BlockMember { id, kind }])?,
            deferred_end: if single { 0 } else { high },
        })
    }
    /// Check and mark a published object's complete chain before permitting reuse.
    pub fn recover_object(
        &mut self,
        reference: BlockObjectRef,
        kind: BlockKind,
    ) -> Result<BlockObject, BlockError> {
        self.check_marking()?;
        let result = self.read_object_chain(reference, kind);
        if result.is_err() {
            self.abort_marking();
        }
        result
    }

    fn read_object_chain(
        &mut self,
        reference: BlockObjectRef,
        kind: BlockKind,
    ) -> Result<BlockObject, BlockError> {
        let mut buffer = block_buffer(self.block_size())?;
        let block_size = buffer.len();
        let payload_size = block_size - HEADER - CHECKSUM;
        let mut remaining = reference.length.get();
        let mut next = Some(reference.first);
        let mut members = Vec::new();
        while remaining != 0 {
            let id = next.ok_or(BlockError::InvalidHeader)?;
            let count = remaining.min(payload_size as u64) as usize;
            let region = self.region(id, 0..id.allocated_bytes(block_size as u64))?;
            next = read_fragment(&region, &mut buffer, id, members.len(), count)?;
            members.try_reserve(1)?;
            members.push(BlockMember { id, kind });
            remaining -= count as u64;
        }
        if next.is_some() {
            return Err(BlockError::InvalidHeader);
        }
        Ok(BlockObject {
            deferred_end: 0,
            length: reference.length,
            hold: self.recover_chain(members)?,
        })
    }
}

impl BlockObject {
    pub fn payload_capacity(&self) -> usize {
        self.hold.block_size() - HEADER - CHECKSUM
    }
    pub fn related(&self, r: BlockObjectRef, high: u64) -> Result<Self, BlockError> {
        self.hold.source().checked_descriptor(r, BlockKind::Data, high)
    }
    fn resolve(&self) -> Result<Self, BlockError> {
        let full = self
            .hold
            .source()
            .recover_object(self.reference(), self.hold.members()[0].kind)?;
        if full.physical_end() != self.deferred_end {
            return Err(BlockError::InvalidHeader);
        }
        Ok(full)
    }
    pub fn append_ids(&self, out: &mut Vec<BlockId>) -> Result<(), BlockError> {
        if self.deferred_end != 0 {
            return self.resolve()?.append_ids(out);
        }
        out.try_reserve(self.hold.members().len())?;
        out.extend(self.hold.members().iter().map(|m| m.id));
        Ok(())
    }

    pub fn belongs_to(&self, file: &BlockFile) -> bool {
        file.owns_group(&self.hold)
    }

    pub fn reference(&self) -> BlockObjectRef {
        BlockObjectRef {
            first: self.hold.members()[0].id,
            length: self.length,
        }
    }

    pub fn set_published(&self, published: bool) {
        self.hold.set_published(published);
    }

    /// Read an exact logical range, verifying each physical block it touches.
    pub fn read_at(&self, mut offset: u64, mut bytes: &mut [u8]) -> Result<(), BlockError> {
        if self.deferred_end != 0 {
            return self.resolve()?.read_at(offset, bytes);
        }
        let length = self.length.get();
        if offset
            .checked_add(bytes.len() as u64)
            .is_none_or(|end| end > length)
        {
            return Err(BlockError::InvalidInput("read exceeds block object"));
        }
        if bytes.is_empty() {
            return Ok(());
        }
        let payload_size = self.hold.block_size() - HEADER - CHECKSUM;
        let mut buffer = block_buffer(self.hold.block_size() as u64)?;
        while !bytes.is_empty() {
            let position = (offset / payload_size as u64) as usize;
            let start = (offset % payload_size as u64) as usize;
            let block_offset = offset - start as u64;
            let valid = (length - block_offset).min(payload_size as u64) as usize;
            let id = self.hold.members()[position].id;
            let region = self
                .hold
                .region(id, 0..id.allocated_bytes(self.hold.block_size() as u64))?;
            let next = read_fragment(&region, &mut buffer, id, position, valid)?;
            if next != self.hold.members().get(position + 1).map(|member| member.id) {
                return Err(BlockError::InvalidHeader);
            }
            let count = bytes.len().min(valid - start);
            let start = HEADER + start;
            bytes[..count].copy_from_slice(&buffer.as_slice()[start..start + count]);
            offset += count as u64;
            bytes = &mut bytes[count..];
        }
        Ok(())
    }
}

fn block_buffer(block_size: u64) -> Result<AlignedBuffer, BlockError> {
    let size = usize::try_from(block_size)
        .map_err(|_| BlockError::InvalidInput("block size exceeds address space"))?;
    Ok(AlignedBuffer::zeroed(size, HEADER_PAGE_SIZE)?)
}

fn read_fragment(
    region: &BlockRegion,
    buffer: &mut AlignedBuffer,
    id: BlockId,
    position: usize,
    payload_size: usize,
) -> Result<Option<BlockId>, BlockError> {
    let bytes = buffer
        .as_mut_slice()
        .get_mut(..region.len() as usize)
        .ok_or(BlockError::InvalidHeader)?;
    if bytes.len() < HEADER + payload_size + CHECKSUM {
        return Err(BlockError::InvalidHeader);
    }
    let transfer = region.read_at(bytes, 0);
    transfer.result?;
    if transfer.bytes != bytes.len() {
        return Err(io::Error::from(io::ErrorKind::UnexpectedEof).into());
    }
    if bytes[..8] != MAGIC
        || decode_id(&bytes[8..24])? != Some(id)
        || number(&bytes[40..HEADER]) != position as u64
    {
        return Err(BlockError::InvalidHeader);
    }
    if number(&bytes[bytes.len() - CHECKSUM..]) != crc32c(0, &bytes[..HEADER + payload_size]) {
        return Err(BlockError::ChecksumMismatch);
    }
    decode_id(&bytes[24..40])
}

fn encode_id(bytes: &mut [u8], id: Option<BlockId>) {
    let (index, generation) = id.map_or((0, 0), |id| (id.index(), id.generation()));
    bytes[..8].copy_from_slice(&index.to_le_bytes());
    bytes[8..].copy_from_slice(&generation.to_le_bytes());
}

fn decode_id(bytes: &[u8]) -> Result<Option<BlockId>, BlockError> {
    let index = number(&bytes[..8]);
    let generation = number(&bytes[8..]);
    match (index, generation) {
        (0, 0) => Ok(None),
        (0, _) | (_, 0) => Err(BlockError::InvalidHeader),
        _ => BlockId::new(index, generation).map(Some),
    }
}

fn number(bytes: &[u8]) -> u64 {
    u64::from_le_bytes(bytes.try_into().expect("eight bytes in block object header"))
}

/// A subrange checksum derived from an already verified immutable object.
pub struct VerifiedSpan {
    offset: usize,
    length: usize,
    checksum: u64,
}

impl BlockObject {
    pub fn charge_index(&self, bytes: usize, limit: usize) -> Option<crate::IndexCharge> {
        self.hold.charge(bytes, limit)
    }
    pub fn span(&self, offset: usize, data: &[u8]) -> Option<VerifiedSpan> {
        if self.deferred_end != 0
            || self.hold.members().len() != 1
            || offset.checked_add(data.len())? as u64 > self.reference().length.get()
        {
            return None;
        }
        Some(VerifiedSpan {
            offset,
            length: data.len(),
            checksum: crc32c(0, data),
        })
    }
    pub fn read_span(&self, span: &VerifiedSpan) -> Result<Vec<u8>, BlockError> {
        let start = HEADER + span.offset;
        let end = start + span.length;
        let aligned = start / HEADER_PAGE_SIZE * HEADER_PAGE_SIZE;
        let limit = end.next_multiple_of(HEADER_PAGE_SIZE);
        let id = self.reference().first;
        let region = self.hold.region(id, aligned as u64..limit as u64)?;
        let mut buf = block_buffer((limit - aligned) as u64)?;
        let transfer = region.read_at(buf.as_mut_slice(), 0);
        transfer.result?;
        let data = &buf.as_slice()[start - aligned..end - aligned];
        if transfer.bytes != limit - aligned || crc32c(0, data) != span.checksum {
            return Err(BlockError::ChecksumMismatch);
        }
        Ok(data.to_vec())
    }
}

impl BlockObject {
    pub fn physical_end(&self) -> u64 {
        if self.deferred_end != 0 {
            return self.deferred_end;
        }
        self.hold
            .members()
            .iter()
            .map(|m| m.id.offset() + m.id.allocated_bytes(self.hold.block_size() as u64))
            .max()
            .unwrap()
    }

    /// Copy the verified payload without changing the source. Allocation
    /// cannot grow the file during evacuation, even after a concurrent trim.
    pub fn relocate_before(&self, file: &BlockFile, limit: u64) -> Result<Self, BlockError> {
        if self.deferred_end != 0 {
            return self.resolve()?.relocate_before(file, limit);
        }
        if !self.belongs_to(file) {
            return Err(BlockError::InvalidInput("foreign object"));
        }
        let mut writer = BlockObjectWriter::new(
            file,
            GrowthPolicy {
                max_bytes: 0,
                next_bytes: 0,
            },
            SpaceBudget::default(),
            self.hold.members()[0].kind,
        )?;
        let mut bytes = vec![0; self.hold.block_size() - HEADER - CHECKSUM];
        let mut offset = 0;
        while offset < self.reference().length.get() {
            let count = (self.reference().length.get() - offset).min(bytes.len() as u64) as usize;
            self.read_at(offset, &mut bytes[..count])?;
            writer.append(&bytes[..count])?;
            offset += count as u64;
        }
        let result = writer.finish()?;
        if result.physical_end() > limit {
            return Err(BlockError::Exhausted);
        }
        Ok(result)
    }
}

/// Keep a page of immutable objects reachable with one ownership group.
/// The caller can discard the object handles and reload the lengths from
/// its verified index. An extracted object holds only its own fragments.
pub struct BlockBatch(BlockGroup);

impl BlockBatch {
    pub fn pin<'a>(mut objects: impl Iterator<Item = &'a BlockObject>) -> Result<Self, BlockError> {
        let first = objects.next().ok_or(BlockError::InvalidHeader)?;
        let mut members = Vec::new();
        for object in std::iter::once(first).chain(objects) {
            let full;
            let object = if object.deferred_end != 0 {
                full = object.resolve()?;
                &full
            } else {
                object
            };
            if !first.hold.same_file(&object.hold) {
                return Err(BlockError::InvalidInput("foreign object"));
            }
            let chain = object.hold.members();
            members.try_reserve(chain.len())?;
            members.extend_from_slice(chain);
        }
        members.shrink_to_fit();
        Ok(Self(first.hold.pin_chain(members)?))
    }

    pub fn append_ids(&self, out: &mut Vec<BlockId>) -> Result<(), BlockError> {
        out.try_reserve(self.0.members().len())?;
        out.extend(self.0.members().iter().map(|m| m.id));
        Ok(())
    }

    pub fn objects(&self) -> BatchReader<'_> {
        BatchReader {
            batch: self,
            offset: 0,
        }
    }
}

pub struct BatchReader<'a> {
    batch: &'a BlockBatch,
    offset: usize,
}

/// A checked fragment range. Loading an index page clones one shared hold
/// per descriptor. Only a selected object needs independent ownership.
pub struct BatchLocation {
    group: BlockGroup,
    offset: usize,
    length: NonZeroU64,
}

impl BatchLocation {
    pub fn open(&self) -> Result<BlockObject, BlockError> {
        let count = fragments(&self.group, self.length)?;
        let hold = self
            .group
            .pin_slice(&self.group.members()[self.offset..][..count])?;
        Ok(BlockObject {
            deferred_end: 0,
            length: self.length,
            hold,
        })
    }
}

fn fragments(group: &BlockGroup, length: NonZeroU64) -> Result<usize, BlockError> {
    let capacity = group.block_size() - HEADER - CHECKSUM;
    usize::try_from(length.get().div_ceil(capacity as u64)).map_err(|_| BlockError::InvalidHeader)
}

impl BatchReader<'_> {
    pub fn take(&mut self, reference: BlockObjectRef) -> Result<BatchLocation, BlockError> {
        let group = &self.batch.0;
        let count = fragments(group, reference.length)?;
        let chain = group.members()[self.offset..]
            .get(..count)
            .ok_or(BlockError::InvalidHeader)?;
        if chain[0].id != reference.first {
            return Err(BlockError::InvalidHeader);
        }
        let offset = self.offset;
        self.offset += count;
        Ok(BatchLocation {
            offset,
            length: reference.length,
            group: group.clone(),
        })
    }

    pub fn finish(self) -> Result<(), BlockError> {
        if self.offset != self.batch.0.members().len() {
            return Err(BlockError::InvalidHeader);
        }
        Ok(())
    }
}
