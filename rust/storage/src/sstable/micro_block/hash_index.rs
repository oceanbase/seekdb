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

use super::{Error, Result};

const MAX_ENTRIES: usize = 253;
const MIN_ROWS: usize = 17;
const RESERVED: u8 = 0;
const VACANT: u8 = 255;
const COLLISION: u8 = 254;
const HEADER_SIZE: usize = 3;
const MAX_BUCKETS: usize = bucket_count(MAX_ENTRIES);

const fn bucket_count(entries: usize) -> usize {
    (entries * 4 / 3) | 1
}

#[derive(Clone, Copy)]
struct Entry {
    hash: u32,
    row: u8,
}

pub(crate) struct Builder {
    entries: [Entry; MAX_ENTRIES],
    len: usize,
}

impl Builder {
    pub(crate) fn new() -> Self {
        Self {
            entries: [Entry { hash: 0, row: 0 }; MAX_ENTRIES],
            len: 0,
        }
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.len == 0
    }

    pub(crate) fn append(&mut self, hash: u64, row: usize) -> Result<()> {
        if row >= MAX_ENTRIES {
            return Err(Error::Unsupported);
        }
        if self.len > 0 && row <= usize::from(self.entries[self.len - 1].row) {
            return Err(Error::InvalidArgument);
        }
        self.entries[self.len] = Entry {
            hash: hash as u32,
            row: row as u8,
        };
        self.len += 1;
        Ok(())
    }

    pub(crate) fn estimated_size(&self, next_row: bool) -> usize {
        let len = self.len + usize::from(next_row);
        if len < MIN_ROWS {
            0
        } else {
            HEADER_SIZE + bucket_count(len)
        }
    }

    pub(crate) fn build(&self) -> Option<Trailer> {
        if self.len < MIN_ROWS {
            return None;
        }
        let count = bucket_count(self.len);
        let len = HEADER_SIZE + count;
        let mut bytes = [VACANT; HEADER_SIZE + MAX_BUCKETS];
        bytes[0] = RESERVED;
        bytes[1..HEADER_SIZE].copy_from_slice(&(count as u16).to_le_bytes());
        let mut collisions = 0;
        for entry in &self.entries[..self.len] {
            let bucket = &mut bytes[HEADER_SIZE + entry.hash as usize % count];
            match *bucket {
                VACANT => *bucket = entry.row,
                COLLISION => collisions += 1,
                _ => {
                    *bucket = COLLISION;
                    collisions += 2;
                }
            }
        }
        (collisions * 3 <= self.len * 2).then_some(Trailer { bytes, len })
    }
}

pub(crate) struct Trailer {
    bytes: [u8; HEADER_SIZE + MAX_BUCKETS],
    len: usize,
}

impl Trailer {
    pub(crate) fn as_bytes(&self) -> &[u8] {
        &self.bytes[..self.len]
    }
}

/// Every bucket must be empty, a collision, or a row in this block.
pub(super) fn validate(bytes: &[u8], row_count: usize) -> Result<()> {
    let [RESERVED, low, high, buckets @ ..] = bytes else {
        return Err(Error::InvalidData);
    };
    let count = usize::from(u16::from_le_bytes([*low, *high]));
    if count != buckets.len() || count == 0 || count > MAX_BUCKETS {
        return Err(Error::InvalidData);
    }
    for &bucket in buckets {
        if !matches!(bucket, VACANT | COLLISION) && usize::from(bucket) >= row_count.min(MAX_ENTRIES) {
            return Err(Error::InvalidData);
        }
    }
    Ok(())
}
