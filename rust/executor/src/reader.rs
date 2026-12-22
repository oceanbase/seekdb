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

use crate::plan::{AnnSearch, FulltextSearch};
use sql_types::RowLayout;
use std::ops::RangeInclusive;
use std::sync::atomic::AtomicBool;
use std::time::Instant;
use values::{RowAccess, ScalarValue};

use crate::{CandidateLookup, FulltextSource, MemoryLimit, ScanBounds};
use sql_function::ExecutionControl;

pub use scalar::ExecutionInterruption as ReadInterruption;

/// Interruption signals and resource budgets for one statement execution.
/// Storage also retains the statement deadline in its snapshot handle.
#[derive(Clone, Copy, Default)]
pub struct ExecContext<'a> {
    execution: scalar::ExecControl<'a>,
    pub(crate) sort_target: Option<usize>,
    pub(crate) sort_bound: Option<usize>,
    spill_limit: Option<u64>,
    pub(crate) metrics: Option<&'a PlanMetrics>,
}

/// Measurements are scoped to one physical plan, which stays borrowed from
/// execution through rendering. Node addresses are keys, never dereferenced.
#[derive(Default)]
pub struct PlanMetrics(std::sync::Mutex<std::collections::HashMap<usize, NodeStats>>);

#[derive(Clone, Copy, Default)]
pub struct NodeStats {
    pub loops: u64,
    pub rows: u64,
    pub sort: Option<SortStats>,
    pub rows_removed: Option<u64>,
    pub hash: Option<HashStats>,
}

/// A direct inner table has no physical Scan node. Its build pass is
/// observable separately from the join output and any fallback rescans.
#[derive(Clone, Copy, Default)]
pub struct HashStats {
    pub attempts: u64,
    pub build_rows: u64,
    pub fallbacks: u64,
}

#[derive(Clone, Copy)]
pub struct SortStats {
    pub bounded: bool,
    pub bytes: usize,
    pub spilled: bool,
}

impl PlanMetrics {
    fn update<T, I>(&self, node: &crate::plan::PhysicalNode<T, I>, f: impl FnOnce(&mut NodeStats)) {
        let mut nodes = self.0.lock().unwrap();
        f(nodes.entry(std::ptr::from_ref(node).addr()).or_default());
    }

    pub(crate) fn record_hash<T, I>(&self, node: &crate::plan::PhysicalNode<T, I>, rows: u64, fallback: bool) {
        self.update(node, |stats| {
            let hash = stats.hash.get_or_insert_default();
            hash.attempts += 1;
            hash.build_rows += rows;
            hash.fallbacks += u64::from(fallback);
        });
    }

    pub(crate) fn record_filter<T, I>(&self, node: &crate::plan::PhysicalNode<T, I>, removed: u64) {
        self.update(node, |stats| *stats.rows_removed.get_or_insert(0) += removed);
    }

    pub(crate) fn record_sort<T, I>(&self, node: &crate::plan::PhysicalNode<T, I>, sort: SortStats) {
        self.update(node, |stats| {
            if stats.sort.is_none_or(|previous| previous.bytes <= sort.bytes) {
                stats.sort = Some(sort);
            }
        });
    }

    pub(crate) fn record<T, I>(&self, node: &crate::plan::PhysicalNode<T, I>, rows: u64) {
        self.update(node, |stats| {
            stats.loops += 1;
            stats.rows += rows;
        });
    }

    pub fn get<T, I>(&self, node: &crate::plan::PhysicalNode<T, I>) -> Option<NodeStats> {
        self.0.lock().unwrap().get(&std::ptr::from_ref(node).addr()).copied()
    }
}

impl<'a> ExecContext<'a> {
    pub(crate) fn with_sort_bound(self, sort_bound: Option<usize>) -> Self {
        Self { sort_bound, ..self }
    }

    pub fn with_metrics(self, metrics: &'a PlanMetrics) -> Self {
        Self { metrics: Some(metrics), ..self }
    }

    pub fn new(deadline: Instant, cancelled: Option<&'a AtomicBool>) -> Self {
        Self { execution: scalar::ExecControl::new(deadline, false, cancelled), ..Self::default() }
    }

    pub fn transaction_deadline(deadline: Instant, cancelled: Option<&'a AtomicBool>) -> Self {
        Self { execution: scalar::ExecControl::new(deadline, true, cancelled), ..Self::default() }
    }

    pub fn with_disconnect(self, disconnected: Option<&'a AtomicBool>) -> Self {
        Self { execution: self.execution.with_disconnect(disconnected), ..self }
    }

    pub fn with_cancellation_probe(self, probe: &'a (dyn Fn(Instant) -> bool + Sync)) -> Self {
        Self { execution: self.execution.with_cancellation_probe(probe), ..self }
    }

    pub(crate) fn execution(self) -> scalar::ExecControl<'a> {
        self.execution
    }

    pub fn with_memory_budget_bytes(self, bytes: usize) -> Self {
        Self { execution: self.execution.with_memory_budget_bytes(bytes), ..self }
    }

    /// Each sort has its own soft target. The statement memory limit
    /// remains in force for in-memory keys and other operators.
    pub fn with_sort_target(self, bytes: usize) -> Self {
        Self { sort_target: Some(bytes), spill_limit: self.spill_limit.or(Some(u64::MAX)), ..self }
    }

    /// Give local operators and SQL functions the same share of statement
    /// limits. Keep the original deadlines, metrics and interruption flags.
    pub(crate) fn participant(self, participants: usize) -> Self {
        let participants = participants.max(1);
        Self {
            spill_limit: self.spill_limit.map(|n| n / participants as u64),
            ..self.with_memory_budget_bytes(self.memory_budget_bytes() / participants)
        }
    }

    pub fn with_spill_limit(self, bytes: u64) -> Self {
        Self { spill_limit: Some(bytes), ..self }
    }

    pub(crate) fn spill_limit(self) -> Option<u64> {
        self.spill_limit
    }

    pub(crate) fn memory_budget_bytes(self) -> usize {
        self.execution.memory_budget_bytes()
    }

    pub fn account_bytes(self, used: &mut usize, bytes: usize) -> Result<(), MemoryLimit> {
        *used = used.checked_add(bytes).filter(|n| *n <= self.memory_budget_bytes()).ok_or(MemoryLimit)?;
        Ok(())
    }

    /// Charge materialized rows that outlive an individual execution plan.
    pub fn account_rows(self, used: &mut usize, rows: &[Vec<ScalarValue>]) -> Result<(), MemoryLimit> {
        for row in rows {
            self.account_bytes(used, size_of::<Vec<ScalarValue>>().saturating_add(crate::memory::row_bytes(row)))?;
        }
        Ok(())
    }

    pub fn deadline(self) -> Option<Instant> {
        self.execution.deadline()
    }

    pub fn check(self) -> Result<(), ReadInterruption> {
        self.execution.check()
    }
}

/// Advancing invalidates values borrowed from the preceding row.
pub trait Cursor {
    type Error;
    fn advance(&mut self) -> Result<Option<impl RowAccess + '_>, Self::Error>;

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

    fn layout(storage: &Self::Storage) -> &RowLayout;
    fn prepare_row_lock(&self, _table: &Self::Table) -> Result<(), Self::Error> {
        Err(scalar::Error::MissingInput.into())
    }
    /// False means a conflicting row was skipped and must not count toward LIMIT.
    fn lock_row(&self, _table: &Self::Table, _key: &[ScalarValue], _policy: crate::plan::LockPolicy) -> Result<bool, Self::Error> {
        Err(scalar::Error::MissingInput.into())
    }
    fn prepare(&self, table: &Self::Table) -> Result<Self::Storage, Self::Error>;
    fn prepare_selected(&self, table: &Self::Table, _slots: &[usize]) -> Result<Self::Storage, Self::Error> {
        self.prepare(table)
    }
    fn scan<'a>(
        &'a self, table: &'a Self::Storage, bounds: ScanBounds,
    ) -> Result<Self::Cursor<'a>, Self::Error>;
}

/// Lookup returns candidate primary keys. SQL fetches base rows from the
/// same snapshot and rechecks the index predicate or join conditions.
pub trait IndexReader: ScanReader {
    type Index;
    type Probe;
    type Locator: AsRef<[u8]>;
    fn invalid_row() -> Self::Error;

    /// Bind once for the scan or the entire inner side of an index join.
    fn prepare_index(&self, base: &Self::Storage, index: &Self::Index) -> Result<Self::Probe, Self::Error>;

    /// Clustered indexes already yield base rows. Open that cursor once
    /// instead of scanning locators and fetching each row again.
    fn clustered_scan<'a>(
        &'a self, _base: &'a Self::Storage, _probe: &Self::Probe, _key: &crate::plan::IndexSearch,
    ) -> Result<Option<Self::Cursor<'a>>, Self::Error> {
        Ok(None)
    }

    fn index_endpoint(&self, _base: &Self::Storage, _probe: &Self::Probe, _bounds: &crate::plan::IndexEndpoint)
        -> Result<Option<i64>, Self::Error> {
        Err(Self::invalid_row())
    }

    fn tuple_rows<'a>(
        &'a self, _base: &'a Self::Storage, _searches: &[(&'a Self::Probe, &crate::plan::TupleSearch)],
        _check: &'a mut dyn FnMut() -> Result<(), Self::Error>,
    ) -> Result<Box<dyn Iterator<Item = Result<Vec<ScalarValue>, Self::Error>> + 'a>, Self::Error> {
        Err(Self::invalid_row())
    }

    fn lookup<'a>(
        &self, base: &'a Self::Storage, probe: &Self::Probe, key: &crate::plan::IndexSearch,
    ) -> Result<impl Iterator<Item = Result<Self::Locator, Self::Error>> + use<'a, Self>, Self::Error>;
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
    fn ordered(&self, range: RangeInclusive<i64>) -> Result<Box<dyn Iterator<Item = Result<Vec<ScalarValue>, Self::Error>> + '_>, Self::Error>;
    fn open(
        &self, keys: RangeInclusive<i64>,
    ) -> Result<impl Cursor<Error = Self::Error> + '_, Self::Error>;
}

pub trait PartitionedReader: IndexReader {
    fn worker_unavailable() -> Self::Error;
    /// Construct a worker-local reader on the calling statement's snapshot.
    fn worker_reader(&self) -> Option<impl FnOnce() -> Self + Send> where Self: Sized {
        None::<fn() -> Self>
    }
    fn snapshot<'a>(
        &'a self, table: &'a Self::Storage,
        index: Option<(&'a Self::Probe, &'a crate::plan::TupleSearch)>,
    ) -> Result<impl PartitionReader<Error = Self::Error> + 'a, Self::Error>;
}

/// The SQL dispatcher can instantiate any access path supported by a plan.
pub trait StatementReader: IndexReader<Error: Send, Table: Sync, Index: Sync> + AnnReader + FulltextReader + PartitionedReader {}

impl<R> StatementReader for R
where
    R: IndexReader<Error: Send, Table: Sync, Index: Sync> + AnnReader + FulltextReader + PartitionedReader,
{}
