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

//! Operator activations and storage interfaces for one statement.

mod retrieval;
pub use retrieval::{CandidateLookup, FulltextSource};

mod access;
mod projection;
mod groups;
mod query;
mod sort;
mod memory;
mod spill;
pub use memory::{MemoryBudget, MemoryLimit, Reservation};
pub use query::{execute, QueryBatches, RowBatch, QueryExecution, ResumableReader, OwnedScan, ScanRows};
pub use access::ScanBounds;

mod reader;
pub use reader::{
    BatchStats, BuildStats, CacheStats, MergeInputStats, NodeStats, PlanMetrics, ProbeStats, RecursiveStats, ScanOwner, SortStats,
    AnnReader, Cursor, FulltextReader, IndexReader, PartitionReader, PartitionedReader,
    ExecContext, ReadInterruption, ReadTypes, ScanReader, StatementReader,
};

mod gather;
mod parallel;
mod streams;
use gather::with_partitions;

use std::num::NonZeroUsize;

pub trait BatchSource {
    type Row;
    type Error;

    fn next_batch(&mut self, max_rows: NonZeroUsize) -> Result<Option<Vec<Self::Row>>, Self::Error>;
}

impl<S: BatchSource + ?Sized> BatchSource for &mut S {
    type Row = S::Row;
    type Error = S::Error;

    fn next_batch(&mut self, max_rows: NonZeroUsize) -> Result<Option<Vec<Self::Row>>, Self::Error> {
        (**self).next_batch(max_rows)
    }
}

/// The storage callback advances until it produces one qualifying output or reaches EOF.
struct Scan<F>(F);

impl<F, E> BatchSource for Scan<F>
where
    F: FnMut() -> Result<Option<Vec<values::ScalarValue>>, E>,
{
    type Row = Vec<values::ScalarValue>;
    type Error = E;

    fn next_batch(&mut self, max_rows: NonZeroUsize) -> Result<Option<Vec<Self::Row>>, E> {
        // Stop at the source so a saved join input remains owned by the
        // join. Avoid cloning rows into a second, pending result.
        let mut rows = Vec::new();
        let mut bytes = 0usize;
        while rows.len() < max_rows.get() && bytes < query::columnar::SCAN_BYTES {
            match self.0()? {
                Some(row) => {
                    bytes = bytes.saturating_add(memory::row_bytes(&row));
                    rows.push(row);
                }
                None => break,
            }
        }
        Ok((!rows.is_empty()).then_some(rows))
    }
}

mod merge_join;
mod full_hash;
pub use full_hash::IntChains;
mod nested_loop;

mod write;
pub use write::{read_images, execute_insert, WriteState, ImageStats, StatementWriter, WriteBatch};
