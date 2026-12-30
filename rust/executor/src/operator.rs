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
pub use spill::SpillStats;
pub use groups::HashAggStats;
pub use memory::{MemoryBudget, MemoryLimit, Reservation};
pub use query::{execute, QueryBatches, RowBatch, QueryExecution, ResumableReader, OwnedScan, ScanRows};
pub use access::ScanBounds;

mod reader;
pub use reader::{
    BuildStats, CacheStats, MergeInputStats, NodeStats, PlanMetrics, ProbeStats, RecursiveStats, ScanOwner, SortStats,
    AnnReader, Cursor, FulltextReader, IndexReader, PartitionReader, PartitionedReader, DEFAULT_TEMP_FILE_LIMIT,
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

impl<F, R, E> BatchSource for Scan<F>
where
    F: FnMut() -> Result<Option<R>, E>,
{
    type Row = R;
    type Error = E;

    fn next_batch(&mut self, max_rows: NonZeroUsize) -> Result<Option<Vec<R>>, E> {
        let mut rows = Vec::new();
        while rows.len() < max_rows.get() {
            match self.0()? {
                Some(row) => rows.push(row),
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
