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

//! Read capabilities of one SQL statement snapshot.

use physical_plan::{AnnSearch, FulltextSearch};
use row_data::{Row, RowLayout, Value};
use std::ops::RangeInclusive;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Instant;

use crate::{CandidateLookup, FulltextSource, MemoryLimit, ScanBounds, memory::DEFAULT_MEMORY_LIMIT};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ReadInterruption {
    Cancelled,
    TimedOut,
    TransactionTimedOut,
}

/// Execution-local limits shared by the SQL worker and any partition workers.
/// Storage also retains the statement deadline in its snapshot handle.
#[derive(Clone, Copy, Default)]
pub struct ReadControl<'a> {
    deadline: Option<(Instant, ReadInterruption)>,
    cancelled: Option<&'a AtomicBool>,
    memory_limit: Option<usize>,
}

impl<'a> ReadControl<'a> {
    pub fn new(deadline: Instant, cancelled: Option<&'a AtomicBool>) -> Self {
        Self { deadline: Some((deadline, ReadInterruption::TimedOut)), cancelled, memory_limit: None }
    }

    pub fn transaction_deadline(deadline: Instant, cancelled: Option<&'a AtomicBool>) -> Self {
        Self { deadline: Some((deadline, ReadInterruption::TransactionTimedOut)), cancelled, memory_limit: None }
    }

    pub fn with_memory_limit(self, bytes: usize) -> Self {
        Self { memory_limit: Some(bytes), ..self }
    }

    pub(crate) fn memory_limit(self) -> usize {
        self.memory_limit.unwrap_or(DEFAULT_MEMORY_LIMIT)
    }

    pub fn deadline(self) -> Option<Instant> {
        self.deadline.map(|(deadline, _)| deadline)
    }

    pub(crate) fn check(self) -> Result<(), ReadInterruption> {
        if self.cancelled.is_some_and(|flag| flag.load(Ordering::Acquire)) {
            Err(ReadInterruption::Cancelled)
        } else if let Some((_, error)) = self.deadline.filter(|(deadline, _)| Instant::now() >= *deadline) {
            Err(error)
        } else {
            Ok(())
        }
    }
}

/// Advancing invalidates values borrowed from the preceding row.
pub trait Cursor {
    type Error;
    fn advance(&mut self) -> Result<Option<impl Row + '_>, Self::Error>;
}

pub trait ReadTypes {
    type Table;
    type Error: From<scalar::Error> + From<ReadInterruption> + From<MemoryLimit>;
}

/// Bounds restrict candidate keys. SQL rechecks the predicates used to
/// derive them, including signed range endpoints and secondary equality.
pub trait ScanReader: ReadTypes {
    type Storage;
    type Cursor<'a>: Cursor<Error = Self::Error>
    where
        Self: 'a;

    fn prepare(&self, table: &Self::Table) -> Result<Self::Storage, Self::Error>;
    fn scan<'a>(
        &'a self, table: &'a Self::Storage, bounds: ScanBounds,
    ) -> Result<Self::Cursor<'a>, Self::Error>;
}

/// Lookup returns candidate primary keys. SQL fetches base rows from the
/// same snapshot and rechecks the index predicate or join conditions.
pub trait IndexReader: ScanReader {
    type Index;
    const INVALID_ROW: Self::Error;

    fn lookup<'a>(
        &'a self, table: &'a Self::Storage, index: &'a Self::Index, key: &Value,
    ) -> Result<Self::Cursor<'a>, Self::Error>;
}

pub trait AnnReader: ReadTypes {
    fn ann<'a>(
        &'a self, table: &'a Self::Table, search: &'a AnnSearch,
    ) -> Result<(Vec<u64>, impl CandidateLookup<Error = Self::Error> + 'a), Self::Error>;
}

pub trait FulltextReader: ReadTypes {
    /// The executor evaluates MATCH against the analyzed posting streams
    /// from this source. The optimizer removes only a fully represented
    /// natural-language MATCH predicate when choosing this access path.
    fn fulltext<'a>(
        &'a self, table: &'a Self::Table, search: &'a FulltextSearch,
    ) -> Result<impl FulltextSource<Error = Self::Error> + 'a, Self::Error>;
}

/// A worker opens, uses and drops its own cursor on the captured snapshot.
pub trait PartitionReader: Sync {
    type Error;
    fn open(
        &self, keys: RangeInclusive<i64>,
    ) -> Result<impl Cursor<Error = Self::Error> + '_, Self::Error>;
}

pub trait PartitionedReader: ScanReader {
    const WORKER_UNAVAILABLE: Self::Error;

    fn layout(storage: &Self::Storage) -> &RowLayout;
    fn snapshot<'a>(
        &'a self, table: &'a Self::Storage,
    ) -> Result<impl PartitionReader<Error = Self::Error> + 'a, Self::Error>;
}

/// The SQL dispatcher can instantiate any access path supported by a plan.
pub trait StatementReader: IndexReader<Error: Clone + Send> + AnnReader + FulltextReader + PartitionedReader {}

impl<R> StatementReader for R
where
    R: IndexReader<Error: Clone + Send> + AnnReader + FulltextReader + PartitionedReader,
{}
