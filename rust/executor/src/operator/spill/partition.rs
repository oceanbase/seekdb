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

//! Hash partitioning for spilled hash operators.
//!
//! A spec selects a partition from the low bits of a key hash. When one
//! partition still does not fit in memory, `split` moves on to the next
//! group of bits, as PostgreSQL does when it increases the number of
//! batches. The counts are powers of two so the mask is exact.

/// Fewest partitions a spilled hash operator uses; PostgreSQL also starts
/// at four batches.
pub(crate) const MIN_PARTITIONS: usize = 4;
/// Most partitions per level. Beyond this the file pool thrashes and the
/// per-partition buffers outweigh the rows they hold.
pub(crate) const MAX_PARTITIONS: usize = 256;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct PartitionSpec {
    count: usize,
    shift: u32,
}

/// Rows written to one partition; the file itself is gone once the
/// partition is consumed, the count is what the replay needs.
#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct PartitionMeta {
    pub rows: u64,
}

impl PartitionSpec {
    /// A first-level spec. `count` is rounded up to a power of two and
    /// kept within `[MIN_PARTITIONS, MAX_PARTITIONS]`.
    pub fn new(count: usize) -> Self {
        let count = count
            .clamp(MIN_PARTITIONS, MAX_PARTITIONS)
            .next_power_of_two()
            .min(MAX_PARTITIONS);
        Self { count, shift: 0 }
    }

    /// The spec for one level below this one, or `None` once every hash
    /// bit has been used and a partition cannot be split further.
    pub fn split(&self) -> Option<Self> {
        let bits = self.count.trailing_zeros();
        let shift = self.shift.checked_add(bits)?;
        (shift < u32::BITS).then_some(Self {
            count: self.count,
            shift,
        })
    }

    pub fn partition_of(&self, hash: u32) -> usize {
        ((hash >> self.shift) & (self.count as u32 - 1)) as usize
    }

    pub fn count(&self) -> usize {
        self.count
    }
}
