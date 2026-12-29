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

//! Sorted runs for external merge sort.
//!
//! Each record is `[ordinal:u64][len:u32][row bytes]`, appended with one
//! `SpillPartition::append` so a quota failure never leaves a partial
//! record. The ordinal preserves the input order for equal keys, which is
//! also the in-memory heapsort's tie-break. Runs carry whole rows through
//! the row codec: this is the fallback used when the keys alone no longer
//! fit, so there is no in-memory part of the row to restore from.

use physical_expr::Error;
use physical_plan::BoundSortKey;
use values::ScalarValue;

use super::{RowCodec, SpillPartition, SpillStats, SPILL_BLOCK_SIZE};
use crate::operator::memory::{row_bytes, Reservation};

const RUN_HEADER: usize = 12;

pub(crate) struct RunWriter {
    partition: SpillPartition,
    codec: RowCodec,
    record: Vec<u8>,
}

impl RunWriter {
    pub fn new(partition: SpillPartition, codec: RowCodec) -> Self {
        Self {
            partition,
            codec,
            record: Vec::new(),
        }
    }

    pub fn write_row(&mut self, ordinal: u64, row: &[ScalarValue]) -> Result<(), Error> {
        self.record.clear();
        self.record.extend_from_slice(&ordinal.to_le_bytes());
        self.record.extend_from_slice(&[0u8; 4]);
        self.codec.encode(row, &mut self.record)?;
        let len =
            u32::try_from(self.record.len() - RUN_HEADER).map_err(|_| Error::SpillRowTooLarge)?;
        self.record[8..RUN_HEADER].copy_from_slice(&len.to_le_bytes());
        self.partition.append(&self.record)?;
        self.partition.count_row_written();
        Ok(())
    }

    pub fn finish(mut self) -> Result<RunReader, Error> {
        self.partition.finish_writes()?;
        Ok(RunReader::from_partition(self.partition, self.codec))
    }
}

pub(crate) struct RunReader {
    partition: SpillPartition,
    codec: RowCodec,
    pos: u64,
    read_ahead: usize,
    // Read-ahead window into the run. The merge reads a row at a time;
    // without this buffer every field would be a seek + read syscall.
    buffer: Vec<u8>,
    buffer_start: u64,
}

impl RunReader {
    /// Read records from a partition that was already written and flushed.
    pub fn from_partition(partition: SpillPartition, codec: RowCodec) -> Self {
        Self {
            partition,
            codec,
            pos: 0,
            read_ahead: SPILL_BLOCK_SIZE,
            buffer: Vec::new(),
            buffer_start: 0,
        }
    }

    /// Make `[offset, offset + len)` resident, reading one block unless the
    /// range itself is larger than a block.
    fn fill(&mut self, offset: u64, len: usize) -> Result<(), Error> {
        let end = offset.checked_add(len as u64).ok_or(Error::InvalidRow)?;
        if offset >= self.buffer_start
            && end <= self.buffer_start.saturating_add(self.buffer.len() as u64)
        {
            return Ok(());
        }
        let remaining = self
            .partition
            .length()
            .checked_sub(offset)
            .ok_or(Error::InvalidRow)?;
        let want = self
            .read_ahead
            .max(len)
            .min(usize::try_from(remaining).map_err(|_| Error::InvalidRow)?);
        self.buffer
            .try_reserve_exact(want.saturating_sub(self.buffer.len()))
            .map_err(|_| Error::SpillMemory)?;
        self.buffer.resize(want, 0);
        self.partition.read_exact_at(offset, &mut self.buffer)?;
        self.buffer_start = offset;
        Ok(())
    }

    fn resident(&self, offset: u64, len: usize) -> Result<&[u8], Error> {
        let start = usize::try_from(
            offset
                .checked_sub(self.buffer_start)
                .ok_or(Error::InvalidRow)?,
        )
        .map_err(|_| Error::InvalidRow)?;
        self.buffer
            .get(start..start.checked_add(len).ok_or(Error::InvalidRow)?)
            .ok_or(Error::InvalidRow)
    }

    pub fn next_row(&mut self) -> Result<Option<(u64, Vec<ScalarValue>)>, Error> {
        if self.pos >= self.partition.length() {
            return Ok(None);
        }
        self.fill(self.pos, RUN_HEADER)?;
        let header = self.resident(self.pos, RUN_HEADER)?;
        let ordinal = u64::from_le_bytes(header[..8].try_into().map_err(|_| Error::InvalidRow)?);
        let len = u64::from(u32::from_le_bytes(
            header[8..].try_into().map_err(|_| Error::InvalidRow)?,
        ));
        let remaining = self
            .partition
            .length()
            .checked_sub(self.pos + RUN_HEADER as u64)
            .ok_or(Error::InvalidRow)?;
        if len > remaining {
            return Err(Error::InvalidRow);
        }
        let len = usize::try_from(len).map_err(|_| Error::InvalidRow)?;
        self.fill(self.pos + RUN_HEADER as u64, len)?;
        let bytes = self.resident(self.pos + RUN_HEADER as u64, len)?;
        let row = self.codec.decode(bytes)?;
        self.pos += RUN_HEADER as u64 + len as u64;
        self.partition.count_row_read();
        Ok(Some((ordinal, row)))
    }

    pub fn summary(&self) -> SpillStats {
        self.partition.summary()
    }
}

/// k-way merge over sorted runs. One row per run is resident at a time and
/// charged to the sort's reservation; the run order is kept in a binary
/// heap of run indices so each output row costs O(log k) comparisons.
///
/// Comparisons are fallible SQL comparisons. An error aborts the statement
/// and leaves the heap inconsistent, which is fine because the owner drops
/// the whole sort.
pub(crate) struct MergeHeap<'a> {
    readers: Vec<RunReader>,
    heads: Vec<Option<(u64, Vec<ScalarValue>)>>,
    heap: Vec<usize>,
    keys: Vec<BoundSortKey<'a>>,
    // Passes the owner merged before building this heap, plus this one,
    // and the runs the input produced before any intermediate merge.
    passes: Option<u32>,
    input_runs: Option<usize>,
}

impl<'a> MergeHeap<'a> {
    pub fn new(
        mut readers: Vec<RunReader>,
        keys: Vec<BoundSortKey<'a>>,
        read_ahead: usize,
        memory: &mut Reservation,
    ) -> Result<Self, Error> {
        for reader in &mut readers {
            reader.read_ahead = read_ahead.max(1);
        }
        let mut this = Self {
            readers,
            heads: Vec::new(),
            heap: Vec::new(),
            keys,
            passes: None,
            input_runs: None,
        };
        let mut charged = Vec::new();
        let mut fill = || -> Result<(), Error> {
            for index in 0..this.readers.len() {
                match this.readers[index].next_row()? {
                    Some(head) => {
                        let bytes = row_bytes(&head.1);
                        memory.grow(bytes).map_err(|_| Error::SpillMemory)?;
                        charged.push(bytes);
                        this.heads.push(Some(head));
                        this.heap.push(index);
                    }
                    None => this.heads.push(None),
                }
            }
            for root in (0..this.heap.len() / 2).rev() {
                this.sift_down(root)?;
            }
            Ok(())
        };
        if let Err(error) = fill() {
            // Give back every head charged before the failure.
            for bytes in charged {
                memory.release(bytes);
            }
            return Err(error);
        }
        Ok(this)
    }

    /// Whether the head of run `a` sorts before the head of run `b`. Keys
    /// decide first; the input ordinal breaks ties so rows with equal keys
    /// keep their input order across runs, as in the in-memory sort.
    fn before(&self, a: usize, b: usize) -> Result<bool, Error> {
        let (ordinal_a, row_a) = self.heads[a].as_ref().ok_or(Error::InvalidRow)?;
        let (ordinal_b, row_b) = self.heads[b].as_ref().ok_or(Error::InvalidRow)?;
        Ok(
            crate::operator::sort::compare_rows(row_a, row_b, &self.keys)?
                .then_with(|| ordinal_a.cmp(ordinal_b))
                .is_lt(),
        )
    }

    fn sift_down(&mut self, mut root: usize) -> Result<(), Error> {
        while root * 2 + 1 < self.heap.len() {
            let mut child = root * 2 + 1;
            if child + 1 < self.heap.len() && self.before(self.heap[child + 1], self.heap[child])? {
                child += 1;
            }
            if !self.before(self.heap[child], self.heap[root])? {
                break;
            }
            self.heap.swap(root, child);
            root = child;
        }
        Ok(())
    }

    /// Emit the next row in sort order with its input ordinal, so a merged
    /// run can be written back with the ordinal that keeps later passes
    /// stable. The memory held by the returned row is released and the next
    /// head of its run is charged instead.
    pub fn next_row(
        &mut self,
        memory: &mut Reservation,
    ) -> Result<Option<(u64, Vec<ScalarValue>)>, Error> {
        let Some(&index) = self.heap.first() else {
            return Ok(None);
        };
        let head = self.heads[index].take().ok_or(Error::InvalidRow)?;
        let row = head.1;
        memory.release(row_bytes(&row));
        match self.readers[index].next_row()? {
            Some((ordinal, next)) => {
                memory
                    .grow(row_bytes(&next))
                    .map_err(|_| Error::SpillMemory)?;
                self.heads[index] = Some((ordinal, next));
                self.sift_down(0)?;
            }
            None => {
                self.heap.swap_remove(0);
                if !self.heap.is_empty() {
                    self.sift_down(0)?;
                }
            }
        }
        Ok(Some((head.0, row)))
    }

    pub fn runs(&self) -> usize {
        self.readers.len()
    }

    /// The counters of every run this heap consumed, including the runs
    /// that turned out empty. Consuming the heap hands the I/O of runs that
    /// no later pass reads to the owner's totals.
    pub fn into_stats(self) -> SpillStats {
        let mut stats = SpillStats::default();
        for reader in &self.readers {
            stats.add(&reader.summary());
        }
        let merged = self
            .readers
            .iter()
            .filter(|reader| reader.summary().rows_written != 0)
            .count();
        stats.runs = self.input_runs.unwrap_or(merged);
        stats.merge_passes = self.passes.unwrap_or(u32::from(merged > 1));
        stats.spilled = stats.bytes_written != 0;
        stats
    }

    /// Record how many merge passes produced this heap; the Sort sets it
    /// after merging runs beyond one fan-in into new runs.
    pub fn set_passes(&mut self, passes: u32) {
        self.passes = Some(passes);
    }

    /// Number of runs sorted from the input, before intermediate merges.
    pub fn set_input_runs(&mut self, runs: usize) {
        self.input_runs = Some(runs);
    }

    /// Counters over every run read so far. Without `set_passes`,
    /// `merge_passes` is 1 whenever more than one run was merged. Runs with
    /// no rows are not counted.
    pub fn stats(&self) -> SpillStats {
        let mut stats = SpillStats::default();
        for reader in &self.readers {
            stats.add(&reader.summary());
        }
        let merged = self
            .readers
            .iter()
            .filter(|reader| reader.summary().rows_written != 0)
            .count();
        stats.runs = self.input_runs.unwrap_or(merged);
        stats.merge_passes = self.passes.unwrap_or(u32::from(merged > 1));
        stats.spilled = stats.bytes_written != 0;
        stats
    }
}

impl SpillStats {
    /// Add the I/O of `other`. Every run reports its own writes and reads
    /// once, when its reader is dropped, so the owner sums whole runs.
    pub(crate) fn add(&mut self, other: &SpillStats) {
        self.bytes_written += other.bytes_written;
        self.bytes_read += other.bytes_read;
        self.rows_written += other.rows_written;
        self.rows_read += other.rows_read;
        self.write_time_ns += other.write_time_ns;
        self.read_time_ns += other.read_time_ns;
        self.partitions += other.partitions;
        self.files_created += other.files_created;
    }
}
