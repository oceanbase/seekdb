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
mod order;
mod groups;
mod query;
mod sort;
mod memory;
mod spill;
pub use memory::{MemoryBudget, MemoryLimit, Reservation};
pub use query::{execute, QueryBatches, QueryExecution, ResumableReader, OwnedScan, ScanRows};
pub use access::ScanBounds;

mod reader;
pub use reader::{
    BatchStats, BuildStats, CacheStats, MergeInputStats, NodeStats, PlanMetrics, ProbeStats, RecursiveStats, ScanOwner, SortStats, WindowStats,
    AnnReader, Cursor, FulltextReader, IndexReader, PartitionedReader,
    ExecContext, ReadInterruption, ReadTypes, ScanReader, StatementReader, WorkerReservation,
};

mod parallel;
mod streams;

mod merge_join;
mod full_hash;
pub use full_hash::IntChains;
mod nested_loop;

mod write;
pub use write::{read_images, execute_insert, WriteState, ImageStats, StatementWriter, WriteBatch, WriteInput};
