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

use crate::io::{
    BlockError, BlockFile, BlockGroup, BlockId, BlockKind, BlockMember, BlockRegion, GrowthPolicy,
    SpaceBudget, UnmarkedBlockFile, HEADER_PAGE_SIZE,
};
use checksum::crc32c;

const MAGIC: [u8; 8] = *b"BLKOBJ03";
const HEADER: usize = 48;
// Full CRC32C, independently readable suffix length, suffix CRC32C.
const TRAILER: usize = 12;

fn word(bytes: &[u8]) -> u32 {
    u32::from_le_bytes(bytes.try_into().unwrap())
}

// Bind the suffix to the expected address, generation and logical bounds.
// A sparse reader never needs to fetch the physical header separately.
fn suffix_crc(id: BlockId, length: usize, suffix: &[u8]) -> u32 {
    let mut identity = [0; 24];
    encode_id(&mut identity[..16], Some(id));
    identity[16..].copy_from_slice(&(length as u64).to_le_bytes());
    crc32c(crc32c(0, &identity), suffix) as u32
}

impl BlockFile {
    /// Maximum payload in an object backed by a single physical block.
    pub fn page_payload_capacity(&self) -> usize {
        HEADER_PAGE_SIZE - HEADER - TRAILER
    }

    pub fn object_payload_capacity(&self) -> u64 {
        self.block_size() - (HEADER + TRAILER) as u64
    }
}

impl UnmarkedBlockFile {
    pub fn page_payload_capacity(&self) -> usize {
        HEADER_PAGE_SIZE - HEADER - TRAILER
    }

    pub fn object_payload_capacity(&self) -> u64 {
        self.block_size() - (HEADER + TRAILER) as u64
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
        let payload_size = self.buffer.len() - HEADER - TRAILER;
        while !bytes.is_empty() {
            if self.used == payload_size {
                if self.members.is_empty() {
                    self.allocate(self.file.block_size())?;
                }
                let position = self.members.len() - 1;
                let next = self.allocate(self.file.block_size())?;
                self.write_fragment(position, Some(next), 0)?;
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

    fn write_fragment(
        &mut self,
        position: usize,
        next: Option<BlockId>,
        suffix: u32,
    ) -> Result<(), BlockError> {
        let id = self.members[position].id;
        let bytes = &mut self.buffer.as_mut_slice()[..id.allocated_bytes(self.file.block_size()) as usize];
        bytes[..8].copy_from_slice(&MAGIC);
        encode_id(&mut bytes[8..24], Some(id));
        encode_id(&mut bytes[24..40], next);
        bytes[40..HEADER].copy_from_slice(&(position as u64).to_le_bytes());
        let checksum_at = bytes.len() - TRAILER;
        bytes[HEADER + self.used..checksum_at].fill(0);
        let payload = &bytes[HEADER..HEADER + self.used];
        let tail_crc = suffix_crc(id, self.used, &payload[self.used - suffix as usize..]);
        let full_crc = crc32c(0, &bytes[..HEADER + self.used]) as u32;
        let trailer = &mut bytes[checksum_at..];
        trailer[..4].copy_from_slice(&full_crc.to_le_bytes());
        trailer[4..8].copy_from_slice(&suffix.to_le_bytes());
        trailer[8..].copy_from_slice(&tail_crc.to_le_bytes());
        self.holds[position]
            .region(id, 0..bytes.len() as u64)?
            .write_at(bytes, 0)
            .result?;
        Ok(())
    }

    /// Synchronize the data before handing a reference to the metadata publisher.
    pub fn finish(self) -> Result<BlockObject, BlockError> {
        self.finish_with_suffix(0)
    }

    /// Protect a trailing index on a single-fragment object. Chained objects
    /// use the full read path, including for the last fragment.
    pub fn finish_with_suffix(mut self, suffix: u32) -> Result<BlockObject, BlockError> {
        if u64::from(suffix) > self.length {
            return Err(BlockError::InvalidInput("suffix exceeds object"));
        }
        let suffix = if self.members.is_empty() { suffix } else { 0 };
        if self.failed {
            return Err(BlockError::InvalidInput("object writer has failed"));
        }
        let length = NonZeroU64::new(self.length).ok_or(BlockError::InvalidInput("empty block object"))?;
        if self.members.is_empty() {
            let bytes = (HEADER + self.used + TRAILER) as u64;
            self.allocate(if bytes.div_ceil(4096) >= 4096 {
                self.file.block_size()
            } else {
                bytes
            })?;
        }
        self.write_fragment(self.members.len() - 1, None, suffix)?;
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
        let deferred_end = self.descriptor_end(reference, high)?;
        Ok(BlockObject {
            length: reference.length,
            hold: self.recover(&[BlockMember { id: reference.first, kind }])?,
            deferred_end,
        })
    }
    fn descriptor_end(&self, reference: BlockObjectRef, high: u64) -> Result<u64, BlockError> {
        let id = reference.first;
        let single = reference.length.get() <= self.object_payload_capacity();
        let bytes = id.allocated_bytes(self.block_size());
        let end = id.offset() + bytes;
        if high < end
            || !high.is_multiple_of(HEADER_PAGE_SIZE as u64)
            || (single && (high != end || reference.length.get() + (HEADER + TRAILER) as u64 > bytes))
        {
            return Err(BlockError::InvalidHeader);
        }
        Ok(if single { 0 } else { high })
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
        let payload_size = block_size - HEADER - TRAILER;
        let mut remaining = reference.length.get();
        let mut next = Some(reference.first);
        let mut members = Vec::new();
        while remaining != 0 {
            let id = next.ok_or(BlockError::InvalidHeader)?;
            let count = remaining.min(payload_size as u64) as usize;
            let region = self.region(id, 0..id.allocated_bytes(block_size as u64))?;
            next = read_fragment(&region, &mut buffer, id, members.len(), count)?.0;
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
        self.hold.block_size() - HEADER - TRAILER
    }
    pub fn related(&self, r: BlockObjectRef, high: u64) -> Result<Self, BlockError> {
        let deferred_end = self.hold.source().descriptor_end(r, high)?;
        Ok(Self {
            length: r.length,
            hold: self.hold.pin_read(BlockMember { id: r.first, kind: BlockKind::Data })?,
            deferred_end,
        })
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
    pub fn read_at(&self, offset: u64, bytes: &mut [u8]) -> Result<(), BlockError> {
        self.read_with_suffix_len(offset, bytes).map(|_| ())
    }

    fn read_with_suffix_len(&self, mut offset: u64, mut bytes: &mut [u8]) -> Result<u32, BlockError> {
        if self.deferred_end != 0 {
            return self.resolve()?.read_with_suffix_len(offset, bytes);
        }
        let length = self.length.get();
        if offset
            .checked_add(bytes.len() as u64)
            .is_none_or(|end| end > length)
        {
            return Err(BlockError::InvalidInput("read exceeds block object"));
        }
        if bytes.is_empty() {
            return Ok(0);
        }
        let mut suffix = 0;
        let payload_size = self.hold.block_size() - HEADER - TRAILER;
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
            let (next, length) = read_fragment(&region, &mut buffer, id, position, valid)?;
            suffix = length;
            if next != self.hold.members().get(position + 1).map(|member| member.id) {
                return Err(BlockError::InvalidHeader);
            }
            let count = bytes.len().min(valid - start);
            let start = HEADER + start;
            bytes[..count].copy_from_slice(&buffer.as_slice()[start..start + count]);
            offset += count as u64;
            bytes = &mut bytes[count..];
        }
        Ok(suffix)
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
) -> Result<(Option<BlockId>, u32), BlockError> {
    let bytes = buffer
        .as_mut_slice()
        .get_mut(..region.len() as usize)
        .ok_or(BlockError::InvalidHeader)?;
    if bytes.len() < HEADER + payload_size + TRAILER {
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
    let trailer = &bytes[bytes.len() - TRAILER..];
    let suffix = word(&trailer[4..8]);
    let payload = &bytes[HEADER..HEADER + payload_size];
    let next = decode_id(&bytes[24..40])?;
    if suffix as usize > payload_size
        || (suffix != 0 && (position != 0 || next.is_some()))
        || word(&trailer[..4]) != crc32c(0, &bytes[..HEADER + payload_size]) as u32
        || word(&trailer[8..]) != suffix_crc(id, payload_size, &payload[payload_size - suffix as usize..])
    {
        return Err(BlockError::ChecksumMismatch);
    }
    Ok((next, suffix))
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

/// A payload extent described by an independently verified index.
#[derive(Clone, Copy, Eq, PartialEq)]
pub struct VerifiedSpan {
    pub offset: u32,
    pub length: u32,
    pub checksum: u32,
}

impl VerifiedSpan {
    pub fn checksum(data: &[u8]) -> u32 {
        crc32c(0, data) as u32
    }
}

impl BlockObject {
    pub(crate) fn charge_index(
        &self,
        bytes: usize,
        limit: usize,
        resident_limit: usize,
    ) -> Option<crate::io::IndexCharge> {
        self.hold.charge(
            bytes,
            limit,
            super::index_budget::Admission::Resident(resident_limit),
        )
    }

    pub(crate) fn cache_index(
        &self,
        bytes: usize,
        limit: usize,
        slot: super::index_budget::Victim,
    ) -> Option<crate::io::IndexCharge> {
        self.hold
            .charge(bytes, limit, super::index_budget::Admission::Replaceable(slot))
    }

    pub(crate) fn span_reader(&self) -> Result<Option<SpanReader>, BlockError> {
        if self.deferred_end != 0 || self.hold.members().len() != 1 {
            return Ok(None);
        }
        let id = self.reference().first;
        let size = id.allocated_bytes(self.hold.block_size() as u64);
        if size <= HEADER_PAGE_SIZE as u64 {
            return Ok(None);
        }
        Ok(Some(SpanReader {
            object: self.clone(),
            region: self.hold.region(id, 0..size)?,
        }))
    }
}

/// The verified suffix and all child reads share a single generation lease.
/// The directory owns this reader, so eviction also releases the lease.
pub(crate) struct SpanReader {
    pub(crate) object: BlockObject,
    region: BlockRegion,
}

/// A contiguous range read. Each subrange has passed its own checksum.
/// The offsets and their immutable allocation travel together.
pub(crate) struct SpanBatch {
    buffer: AlignedBuffer,
    ranges: smallvec::SmallVec<[CheckedRange; 1]>,
}

struct CheckedRange {
    start: usize,
    length: u32,
    checksum: u32,
}

/// A checksum paired with the exact immutable bytes it covers.
pub(crate) struct CheckedSpan<'a> {
    bytes: &'a [u8],
    checksum: u32,
}

impl<'a> CheckedSpan<'a> {
    pub(crate) fn verify(bytes: &'a [u8], checksum: u32) -> Result<Self, BlockError> {
        if VerifiedSpan::checksum(bytes) != checksum {
            return Err(BlockError::ChecksumMismatch);
        }
        Ok(Self { bytes, checksum })
    }

    pub(crate) fn parts(self) -> (&'a [u8], u32) {
        (self.bytes, self.checksum)
    }
}

impl SpanBatch {
    pub(crate) fn len(&self) -> usize {
        self.ranges.len()
    }

    pub(crate) fn get(&self, index: usize) -> &[u8] {
        self.checked(index).bytes
    }

    pub(crate) fn checked(&self, index: usize) -> CheckedSpan<'_> {
        let range = &self.ranges[index];
        CheckedSpan {
            bytes: &self.buffer.as_slice()[range.start..range.start + range.length as usize],
            checksum: range.checksum,
        }
    }
}

impl SpanReader {
    pub(crate) fn cache(&self) -> &super::span_cache::SpanCache {
        self.region.span_cache()
    }

    pub(crate) fn cache_charge(
        &self,
        bytes: usize,
        limit: usize,
        slot: super::index_budget::Victim,
    ) -> Option<crate::io::IndexCharge> {
        if !self.region.cacheable() {
            return None;
        }
        self.object.cache_index(bytes.checked_add(self.region.lease_bytes())?, limit, slot)
    }

    fn read_extent(&self, start: usize, end: usize) -> Result<AlignedBuffer, BlockError> {
        let mut buf = AlignedBuffer::zeroed(end - start, self.region.read_alignment())?;
        let transfer = self.region.read_at(buf.as_mut_slice(), start as u64);
        transfer.result?;
        if transfer.bytes != end - start {
            return Err(io::Error::from(io::ErrorKind::UnexpectedEof).into());
        }
        Ok(buf)
    }

    /// Fetch the last page first. If the suffix crosses a page boundary,
    /// fetch only its missing prefix. Never trust the length before bounding it.
    pub(crate) fn read_suffix(&self) -> Result<Option<Vec<u8>>, BlockError> {
        let id = self.object.reference().first;
        let size = self.region.len() as usize;
        let last = size - HEADER_PAGE_SIZE;
        let page = self.read_extent(last, size)?;
        let bytes = page.as_slice();
        let trailer = &bytes[HEADER_PAGE_SIZE - TRAILER..];
        let len = word(&trailer[4..8]) as usize;
        let payload = self.object.length.get() as usize;
        let end = HEADER + payload;
        if len > payload || end > size - TRAILER {
            return Err(BlockError::InvalidHeader);
        }
        let start = end - len;
        let mut suffix = Vec::new();
        suffix.try_reserve_exact(len)?;
        if start < last {
            let alignment = self.region.read_alignment();
            let aligned = start / alignment * alignment;
            let prefix = self.read_extent(aligned, last)?;
            suffix.extend_from_slice(&prefix.as_slice()[start - aligned..end.min(last) - aligned]);
        }
        if end > last {
            suffix.extend_from_slice(&bytes[start.saturating_sub(last)..end - last]);
        }
        if word(&trailer[8..]) != suffix_crc(id, payload, &suffix) {
            return Err(BlockError::ChecksumMismatch);
        }
        Ok((len != 0).then_some(suffix))
    }

    pub(crate) fn read_spans<'a>(
        &self,
        spans: impl Iterator<Item = &'a VerifiedSpan> + Clone,
    ) -> Result<SpanBatch, BlockError> {
        let first = spans.clone().next().ok_or(BlockError::InvalidHeader)?;
        let mut end = first.offset;
        for span in spans.clone() {
            if span.offset != end || span.length == 0 {
                return Err(BlockError::InvalidHeader);
            }
            end = end.checked_add(span.length).ok_or(BlockError::InvalidHeader)?;
        }
        if u64::from(end) > self.object.length.get() {
            return Err(BlockError::InvalidHeader);
        }
        let start = HEADER + first.offset as usize;
        let alignment = self.region.read_alignment();
        let aligned = start / alignment * alignment;
        let buffer = self.read_extent(aligned, (HEADER + end as usize).next_multiple_of(alignment))?;
        let mut ranges = smallvec::SmallVec::with_capacity(spans.size_hint().0);
        for span in spans {
            let offset = HEADER + span.offset as usize - aligned;
            let range = offset..offset + span.length as usize;
            CheckedSpan::verify(&buffer.as_slice()[range], span.checksum)?;
            ranges.push(CheckedRange {
                start: offset,
                length: span.length,
                checksum: span.checksum,
            });
        }
        Ok(SpanBatch { buffer, ranges })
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
        let mut bytes = vec![0; self.hold.block_size() - HEADER - TRAILER];
        let mut offset = 0;
        let mut suffix = 0;
        while offset < self.reference().length.get() {
            let count = (self.reference().length.get() - offset).min(bytes.len() as u64) as usize;
            suffix = self.read_with_suffix_len(offset, &mut bytes[..count])?;
            writer.append(&bytes[..count])?;
            offset += count as u64;
        }
        let result = writer.finish_with_suffix(suffix)?;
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
    let capacity = group.block_size() - HEADER - TRAILER;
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::io::{BlockConfig, FileSize};

    #[test]
    fn unaligned_spans_preserve_bytes_and_check_every_child() -> Result<(), BlockError> {
        let dir = std::env::temp_dir().join(format!("storage-spans-{}", std::process::id()));
        std::fs::create_dir(&dir)?;
        let file = UnmarkedBlockFile::open(
            &dir.join("blocks"),
            BlockConfig {
                block_size: 16384,
                initial_size: FileSize::Bytes(32768),
                direct_io: false,
                punch_holes: false,
            },
            SpaceBudget::default(),
            file_io::DirectoryDurability::Required,
            &mut Default::default(),
        )?
        .finish_marking()?;
        let mut writer = BlockObjectWriter::new(
            &file,
            GrowthPolicy { max_bytes: 32768, next_bytes: 0 },
            SpaceBudget::default(),
            BlockKind::Data,
        )?;
        let data: Vec<_> = (0..12000).map(|i| (i % 251) as u8).collect();
        writer.append(&data)?;
        let object = writer.finish_with_suffix(5000)?;
        let reader = object.span_reader()?.unwrap();
        assert_eq!(reader.read_suffix()?.unwrap(), data[7000..]);
        let span = |start: usize, end: usize| VerifiedSpan {
            offset: start as u32,
            length: (end - start) as u32,
            checksum: VerifiedSpan::checksum(&data[start..end]),
        };
        let mut spans = [span(4039, 4097), span(4097, 6999)];
        let single = reader.read_spans(spans[..1].iter())?;
        assert_eq!(single.get(0), &data[4039..4097]);
        let batch = reader.read_spans(spans.iter())?;
        assert_eq!(batch.get(0), single.get(0));
        assert_eq!(batch.get(1), &data[4097..6999]);
        spans[1].checksum ^= 1;
        assert!(matches!(
            reader.read_spans(spans.iter()),
            Err(BlockError::ChecksumMismatch)
        ));
        drop((reader, object, file));
        std::fs::remove_file(dir.join("blocks"))?;
        std::fs::remove_dir(dir)?;
        Ok(())
    }
}
