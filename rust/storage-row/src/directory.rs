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

//! Wide row images end in a sparse directory. Each entry counts bytes
//! from a field boundary to the end of the field stream, excluding the
//! directory. Grouping from the right keeps the writer and generation in
//! the last group independently of the number of user columns.

use crate::{Fields, HEADER, MAX_ROW_BYTES};

const INDEXED: [u8; 4] = (-2_i32).to_be_bytes();
const STRIDE: u32 = 16;
const ENTRY: usize = size_of::<u32>();

fn directory_len(count: u32) -> usize {
    if count <= STRIDE {
        return 0;
    }
    // One relative offset per boundary plus a CRC for the directory.
    count.div_ceil(STRIDE) as usize * ENTRY
}

/// The field count includes the generation and any writer. Keep the
/// plain representation when adding the directory would exceed the cap.
pub fn image_size(plain: usize, count: usize) -> usize {
    if count > plain / HEADER || plain > MAX_ROW_BYTES {
        return plain;
    }
    let size = plain + directory_len(count as u32);
    if size > MAX_ROW_BYTES {
        plain
    } else {
        size
    }
}

pub(super) fn split<'a>(
    header: &[u8],
    bytes: &'a [u8],
    count: u32,
) -> Option<(&'a [u8], &'a [u8])> {
    let size = directory_len(count);
    if header[..4] != INDEXED || size == 0 {
        return None;
    }
    let (body, directory) = bytes.split_at_checked(bytes.len().checked_sub(size)?)?;
    let (entries, crc) = directory.split_last_chunk()?;
    (checksum(count, body.len(), entries) == *crc).then_some((body, entries))
}

// Projected reads can jump past an unused field, so check the directory
// before trusting an offset. Full reads also verify every field boundary.
fn checksum(count: u32, len: usize, entries: &[u8]) -> [u8; ENTRY] {
    let seed = checksum::crc32c(u64::from(count), &(len as u64).to_le_bytes());
    (checksum::crc32c(seed, entries) as u32).to_le_bytes()
}

pub(super) fn finish(mut row: Vec<u8>) -> Option<Vec<u8>> {
    let plain = row.len();
    let count = u32::from_be_bytes(row.get(4..8)?.try_into().ok()?);
    let size = image_size(plain, count as usize);
    if size != plain {
        row.resize(size, 0);
        write(&mut row, plain)?;
    }
    Some(row)
}

/// Rebuild from the resulting field lengths after a replacement or merge.
/// Field bytes, including all LOB tags, remain contiguous and unchanged.
pub(super) fn write(row: &mut [u8], plain: usize) -> Option<()> {
    let (body, index) = row.split_at_mut_checked(plain)?;
    let mut fields = Fields::new(body)?;
    if image_size(plain, fields.remaining as usize) != plain + index.len() {
        return None;
    }
    if index.is_empty() {
        return Some(());
    }
    let count = fields.remaining;
    let (offsets, crc) = index.split_last_chunk_mut()?;
    let mut entries = offsets.chunks_exact_mut(ENTRY);
    while fields.next_encoded_field()?.is_some() {
        if fields.remaining != 0 && fields.remaining.is_multiple_of(STRIDE) {
            entries
                .next()?
                .copy_from_slice(&(fields.bytes.len() as u32).to_le_bytes());
        }
    }
    *crc = checksum(count, plain - HEADER, offsets);
    body[..4].copy_from_slice(&INDEXED);
    Some(())
}

impl<'a> Fields<'a> {
    /// The generation is the final four bytes of the field stream.
    /// Consumers still validate the trailer ID and length.
    pub fn generation(&self) -> Option<u32> {
        Some(u32::from_le_bytes(*self.bytes.last_chunk()?))
    }

    #[inline]
    pub(super) fn check_boundary(&mut self) -> Option<()> {
        if self.remaining as usize == self.directory.len() / ENTRY * STRIDE as usize {
            let (entry, rest) = self.directory.split_first_chunk()?;
            if u32::from_le_bytes(*entry) as usize != self.bytes.len() {
                return None;
            }
            self.directory = rest;
        }
        Some(())
    }

    /// Seek forward to the last group whose first ID does not exceed
    /// the target. All offsets stay relative to the same immutable end.
    pub(super) fn seek(&mut self, target: u32) -> Option<()> {
        let (mut lo, mut hi) = (0, self.directory.len() / ENTRY);
        while lo < hi {
            let mid = lo + (hi - lo) / 2;
            let offset = u32::from_le_bytes(*self.directory[mid * ENTRY..].first_chunk()?) as usize;
            let start = self.bytes.len().checked_sub(offset)?;
            let id = u32::from_be_bytes(*self.bytes[start..].first_chunk()?);
            if id <= target {
                lo = mid + 1;
            } else {
                hi = mid;
            }
        }
        if lo != 0 {
            self.directory = &self.directory[(lo - 1) * ENTRY..];
            let offset = u32::from_le_bytes(*self.directory.first_chunk()?) as usize;
            self.bytes = self.bytes.get(self.bytes.len().checked_sub(offset)?..)?;
            self.remaining = (self.directory.len() / ENTRY) as u32 * STRIDE;
        }
        Some(())
    }

    pub(super) fn advance_to(&mut self, id: u32) -> Option<(u32, Option<&'a [u8]>)> {
        self.seek(id)?;
        loop {
            let field = self.next_value()??;
            if field.0 >= id {
                return Some(field);
            }
        }
    }
}
