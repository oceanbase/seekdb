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
use sql_types::RowLayout;
use std::collections::{BTreeMap, HashMap};
use std::ops::RangeInclusive;
use std::sync::{Arc, Mutex};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::{Duration, Instant};
use values::{RowAccess, ScalarValue};

use crate::operator::{CandidateLookup, FulltextSource, MemoryLimit, ScanBounds};
use sql_function::ExecutionControl;

pub use sql_function::ExecutionInterruption as ReadInterruption;

/// Interruption signals and resource budgets for one statement execution.
/// Storage also retains the statement deadline in its snapshot handle.
#[derive(Clone, Copy, Default)]
pub struct ExecContext<'a> {
    execution: physical_expr::ExecControl<'a>,
    workers: WorkerLimit<'a>,
    pub(crate) sort_target: Option<usize>,
    pub(crate) hash_target: Option<usize>,
    pub(crate) sort_bound: Option<usize>,
    spill_limit: Option<u64>,
    pub(crate) metrics: Option<&'a PlanMetrics>,
}

#[derive(Clone, Copy, Default)]
enum WorkerLimit<'a> {
    #[default]
    Unlimited,
    Disabled,
    Shared { limit: usize, active: &'a AtomicUsize },
}

/// Keep the slots until the scoped threads have joined, including on early
/// exit and partial startup. A nested Gather must never wait for its parent.
#[must_use]
pub struct WorkerReservation<'a> {
    count: usize,
    active: Option<&'a AtomicUsize>,
}

impl WorkerReservation<'_> {
    pub fn count(&self) -> usize {
        self.count
    }
}

impl Drop for WorkerReservation<'_> {
    fn drop(&mut self) {
        if let Some(active) = self.active {
            active.fetch_sub(self.count, Ordering::Relaxed);
        }
    }
}

#[derive(Default)]
struct Samples<T> {
    total: T,
    workers: BTreeMap<usize, T>,
}

impl<T: Default> Samples<T> {
    // A leader contributes to the total only. A worker can reopen a node
    // or participate in separate build and probe thread scopes.
    fn update(&mut self, worker: Option<usize>, mut record: impl FnMut(&mut T)) {
        record(&mut self.total);
        if let Some(number) = worker {
            record(self.workers.entry(number).or_default());
        }
    }
}

type ScanReads = Mutex<HashMap<(usize, usize), Samples<ScanIo>>>;

/// Measurements are scoped to one physical plan, which stays borrowed from
/// execution through rendering. Node addresses are keys, never dereferenced.
#[derive(Default)]
pub struct PlanMetrics {
    timing: bool,
    collect_workers: bool,
    worker: Option<usize>,
    counters: Arc<Counters>,
    // Keyed by the owning node and the selected storage cursor ordinal.
    scan_io: Option<Arc<ScanReads>>,
}

#[derive(Default)]
struct Counters {
    nodes: Mutex<HashMap<usize, Samples<NodeStats>>>,
    // Ordinals follow the scan's selected storage cursors or bitmap
    // inputs. A cursor can be opened but never pulled.
    scan_inputs: Mutex<HashMap<usize, Vec<ProbeStats>>>,
    recursive: Mutex<HashMap<usize, RecursiveStats>>,
    // Only executions with implicit merge inputs allocate entries here.
    merge: Mutex<HashMap<usize, [MergeInputStats; 2]>>,
}

#[derive(Clone, Copy, Default)]
pub struct RecursiveStats {
    /// One queue drain per invocation that reaches the recursive term.
    pub work: ProbeStats,
    /// Physical reads of the fixed relation, including NULL keys skipped by the map.
    pub base: ProbeStats,
    /// Produced by the recursive term before UNION duplicate elimination.
    pub produced: u64,
    pub rejected: u64,
}

#[derive(Clone, Copy, Default)]
pub struct MergeInputStats {
    pub loops: u64,
    pub rows: u64,
    pub sorts: u64,
}

#[derive(Clone, Copy, Default)]
pub struct NodeStats {
    timed_loops: u64,
    startup: Duration,
    total: Duration,
    /// One loop per invocation that was pulled at least once. A consumer
    /// may stop at the last row without ever requesting end-of-stream.
    pub loops: u64,
    pub stopped: u64,
    pub failed: u64,
    pub rows: u64,
    pub sort: Option<SortStats>,
    pub window: Option<WindowStats>,
    pub rows_removed: Option<u64>,
    /// Subset of rows_removed first rejected by the bitmap recheck.
    pub recheck_removed: Option<u64>,
    pub build: Option<BuildStats>,
    pub probes: Option<ProbeStats>,
    pub cache: Option<CacheStats>,
    pub workers_launched: Option<usize>,
}

impl NodeStats {
    /// Omit timings if any execution bypassed the measured pull interface.
    pub fn elapsed(&self) -> Option<(Duration, Duration)> {
        (self.loops > 0 && self.timed_loops == self.loops).then_some((self.startup, self.total))
    }
}

/// A direct inner table has no physical Scan node. Its build pass is
/// observable separately from the join output and any fallback rescans.
#[derive(Clone, Copy, Default)]
pub struct BuildStats {
    pub attempts: u64,
    pub build_rows: u64,
    pub stored_rows: u64,
    pub fallbacks: u64,
}

/// Probe results retained by a lateral cache, independent of the
/// number of rows the consumer requests from each matching batch.
#[derive(Clone, Copy, Default, PartialEq)]
pub struct CacheStats {
    pub hits: u64,
    pub misses: u64,
    pub overflows: u64,
}

/// A nested loop opens a fresh cursor per non-null probe. Count rows
/// delivered by those cursors, separately from the one-time buffer fill.
#[derive(Clone, Copy, Default)]
pub struct ProbeStats {
    pub loops: u64,
    pub rows: u64,
}

/// Aggregate before taking averages so workers and rescans are weighted
/// by their actual request counts.
#[derive(Clone, Copy, Default)]
pub struct ScanIo {
    pub requests: u64,
    pub blocks: u64,
    pub read_time: Duration,
}

impl std::ops::AddAssign for ScanIo {
    fn add_assign(&mut self, sample: Self) {
        self.requests += sample.requests;
        self.blocks += sample.blocks;
        self.read_time += sample.read_time;
    }
}

#[derive(Clone, Copy, PartialEq)]
pub struct SortStats {
    pub bounded: bool,
    pub bytes: usize,
    pub spilled: bool,
}

/// One store is reused across peer groups, partitions and rescans. A
/// smaller disk-backed group still changes the reported storage medium.
#[derive(Clone, Copy, Default, PartialEq)]
pub struct WindowStats {
    pub bytes: u64,
    pub spilled: bool,
}

impl WindowStats {
    pub(super) fn observe(&mut self, bytes: u64, spilled: bool) {
        self.bytes = self.bytes.max(bytes);
        self.spilled |= spilled;
    }
}

/// Identifies an explicit scan or the implicit table input of an operator.
/// Each cursor accumulates locally until it closes, including early stops.
#[derive(Clone, Copy)]
pub struct ScanOwner<'a> {
    metrics: &'a PlanMetrics,
    key: usize,
}

/// A suspended cursor keeps the I/O counters for its leaf without
/// retaining a reference to the execution context that opened it.
pub struct ScanIoRecorder {
    scans: Option<Arc<ScanReads>>,
    worker: Option<usize>,
    key: (usize, usize),
}

impl ScanIoRecorder {
    pub fn record(&self, sample: ScanIo) {
        if let Some(scans) = &self.scans {
            scans.lock().unwrap().entry(self.key).or_default()
                .update(self.worker, |reads| *reads += sample);
        }
    }
}

impl ScanOwner<'_> {
    pub fn record(self, sample: Vec<ProbeStats>) {
        self.metrics.record_inputs(self.key, sample);
    }

    pub fn tracks_io(self) -> bool {
        self.metrics.scan_io.is_some()
    }

    pub fn io_recorder(self, ordinal: usize) -> ScanIoRecorder {
        ScanIoRecorder { scans: self.metrics.scan_io.clone(), worker: self.metrics.worker, key: (self.key, ordinal) }
    }

    pub fn record_io(self, ordinal: usize, sample: ScanIo) {
        self.io_recorder(ordinal).record(sample);
    }

    /// A bitmap scan owns a single heap cursor at slot zero. Its indexes
    /// follow in the same order as the bitmap's probe statistics.
    pub fn record_bitmap_index_io(self, ordinal: usize, sample: ScanIo) {
        self.record_io(ordinal + 1, sample);
    }
}

#[derive(Clone, Copy)]
pub(crate) enum LoopEnd {
    Exhausted,
    Stopped,
    Failed,
}

// A successful pull is provisional until the consumer requests EOF.
// Count only delivered rows and commit once, including on error unwinding.
pub(crate) struct Invocation<'a, T, I> {
    metrics: &'a PlanMetrics,
    node: &'a physical_plan::Operator<T, I>,
    rows: u64,
    end: Option<LoopEnd>,
    startup: Option<Duration>,
    total: Duration,
}

impl<'a, T, I> Invocation<'a, T, I> {
    pub fn new(metrics: &'a PlanMetrics, node: &'a physical_plan::Operator<T, I>) -> Self {
        Self { metrics, node, rows: 0, end: None, startup: None, total: Duration::ZERO }
    }

    // Only time the producer. Work performed by the consumer between
    // batches, including client backpressure, does not belong to this node.
    pub fn pull<B, E>(
        &mut self,
        next: impl FnOnce() -> Result<Option<B>, E>,
        count: impl FnOnce(&B) -> usize,
    ) -> Result<Option<B>, E> {
        let start = self.metrics.timing.then(Instant::now);
        let result = next();
        let rows = result.as_ref().ok().and_then(Option::as_ref).map(count);
        if let Some(start) = start {
            self.total += start.elapsed();
            if rows != Some(0) {
                self.startup.get_or_insert(self.total);
            }
        }
        self.end = Some(match rows {
            Some(n) => {
                self.rows += n as u64;
                LoopEnd::Stopped
            }
            None if result.is_err() => LoopEnd::Failed,
            None => LoopEnd::Exhausted,
        });
        result
    }

    pub fn row<B, E>(
        sample: &mut Option<Self>,
        next: impl FnOnce() -> Result<Option<B>, E>,
    ) -> Result<Option<B>, E> {
        match sample {
            Some(read) => read.pull(next, |_| 1),
            None => next(),
        }
    }
}

impl<T, I> Drop for Invocation<'_, T, I> {
    fn drop(&mut self) {
        if let Some(end) = self.end {
            let timing = self.startup.map(|startup| (startup, self.total));
            self.metrics.record_loop(self.node, self.rows, end, timing);
        }
    }
}

impl PlanMetrics {
    pub fn with_timing(timing: bool) -> Self {
        Self { timing, ..Self::default() }
    }

    pub fn with_workers(mut self, enabled: bool) -> Self {
        self.collect_workers = enabled;
        self
    }

    pub fn with_io(mut self, enabled: bool) -> Self {
        self.scan_io = enabled.then(Default::default);
        self
    }

    /// None if the scan never visited data, even when its cursor was opened.
    pub fn scan_io<T, I>(&self, node: &physical_plan::Operator<T, I>, ordinal: usize) -> Option<ScanIo> {
        let key = (std::ptr::from_ref(node).addr(), ordinal);
        Some(self.scan_io.as_ref()?.lock().unwrap().get(&key)?.total)
    }

    pub fn worker_scan_io<T, I>(
        &self, node: &physical_plan::Operator<T, I>, ordinal: usize, worker: usize,
    ) -> Option<ScanIo> {
        let key = (std::ptr::from_ref(node).addr(), ordinal);
        self.scan_io.as_ref()?.lock().unwrap().get(&key)?.workers.get(&worker).copied()
    }

    pub fn bitmap_index_io<T, I>(&self, node: &physical_plan::Operator<T, I>, ordinal: usize) -> Option<ScanIo> {
        self.scan_io(node, ordinal + 1)
    }

    fn update<T, I>(&self, node: &physical_plan::Operator<T, I>, f: impl FnMut(&mut NodeStats)) {
        let mut nodes = self.counters.nodes.lock().unwrap();
        nodes.entry(std::ptr::from_ref(node).addr()).or_default().update(self.worker, f);
    }

    pub(crate) fn record_build<T, I>(&self, node: &physical_plan::Operator<T, I>, rows: u64, stored: Option<usize>) {
        self.update(node, |stats| {
            let build = stats.build.get_or_insert_default();
            build.attempts += 1;
            build.build_rows += rows;
            if let Some(count) = stored {
                build.stored_rows += count as u64;
            } else {
                build.fallbacks += 1;
            }
        });
    }

    pub(crate) fn record_workers<T, I>(&self, node: &physical_plan::Operator<T, I>, launched: usize) {
        self.update(node, |stats| stats.workers_launched = Some(launched));
    }

    pub(crate) fn record_cache<T, I>(&self, node: &physical_plan::Operator<T, I>, cache: CacheStats) {
        self.update(node, |stats| {
            let total = stats.cache.get_or_insert_default();
            total.hits += cache.hits;
            total.misses += cache.misses;
            total.overflows += cache.overflows;
        });
    }

    pub(crate) fn record_probes<T, I>(&self, node: &physical_plan::Operator<T, I>, probes: ProbeStats) {
        self.update(node, |stats| {
            let total = stats.probes.get_or_insert_default();
            total.loops += probes.loops;
            total.rows += probes.rows;
        });
    }

    pub(crate) fn record_filter<T, I>(&self, node: &physical_plan::Operator<T, I>, removed: u64) {
        self.update(node, |stats| *stats.rows_removed.get_or_insert(0) += removed);
    }

    pub(crate) fn record_recheck<T, I>(&self, node: &physical_plan::Operator<T, I>, removed: u64) {
        self.update(node, |stats| *stats.recheck_removed.get_or_insert(0) += removed);
    }

    pub(crate) fn record_window<T, I>(&self, node: &physical_plan::Operator<T, I>, window: WindowStats) {
        if window.bytes != 0 {
            self.update(node, |stats| {
                stats.window.get_or_insert_default().observe(window.bytes, window.spilled);
            });
        }
    }

    pub(crate) fn record_sort<T, I>(&self, node: &physical_plan::Operator<T, I>, sort: SortStats) {
        self.update(node, |stats| {
            if stats.sort.is_none_or(|previous| previous.bytes <= sort.bytes) {
                stats.sort = Some(sort);
            }
        });
    }

    pub(crate) fn record<T, I>(&self, node: &physical_plan::Operator<T, I>, rows: u64, end: LoopEnd) {
        self.record_loop(node, rows, end, None);
    }

    fn record_loop<T, I>(
        &self,
        node: &physical_plan::Operator<T, I>,
        rows: u64,
        end: LoopEnd,
        timing: Option<(Duration, Duration)>,
    ) {
        self.update(node, |stats| {
            if let Some((startup, total)) = timing {
                stats.timed_loops += 1;
                stats.startup += startup;
                stats.total += total;
            }
            stats.loops += 1;
            stats.rows += rows;
            match end {
                LoopEnd::Exhausted => (),
                LoopEnd::Stopped => stats.stopped += 1,
                LoopEnd::Failed => stats.failed += 1,
            }
        });
    }

    pub fn get<T, I>(&self, node: &physical_plan::Operator<T, I>) -> Option<NodeStats> {
        Some(self.counters.nodes.lock().unwrap().get(&std::ptr::from_ref(node).addr())?.total)
    }

    pub fn workers<T, I>(&self, node: &physical_plan::Operator<T, I>) -> Vec<(usize, NodeStats)> {
        if !self.collect_workers { return Vec::new(); }
        let nodes = self.counters.nodes.lock().unwrap();
        let Some(samples) = nodes.get(&std::ptr::from_ref(node).addr()) else { return Vec::new() };
        samples.workers.iter().map(|(&number, &stats)| (number, stats)).collect()
    }
    pub(crate) fn scan_owner<T, I>(&self, node: &physical_plan::Operator<T, I>) -> ScanOwner<'_> {
        ScanOwner { metrics: self, key: std::ptr::from_ref(node).addr() }
    }

    fn record_inputs(&self, key: usize, sample: Vec<ProbeStats>) {
        use std::collections::hash_map::Entry;
        let mut map = self.counters.scan_inputs.lock().unwrap();
        match map.entry(key) {
            Entry::Vacant(v) => { v.insert(sample); }
            Entry::Occupied(mut v) => {
                for (sum, part) in v.get_mut().iter_mut().zip(sample) {
                    sum.rows += part.rows;
                    sum.loops += part.loops;
                }
            }
        }
    }

    pub fn scan_input<T, I>(&self, node: &physical_plan::Operator<T, I>, index: usize) -> Option<ProbeStats> {
        self.counters.scan_inputs.lock().unwrap().get(&std::ptr::from_ref(node).addr())?.get(index).copied()
    }

    pub(crate) fn record_recursive<T, I>(&self, node: &physical_plan::Operator<T, I>, sample: RecursiveStats) {
        let mut map = self.counters.recursive.lock().unwrap();
        let total = map.entry(std::ptr::from_ref(node).addr()).or_default();
        total.work.loops += sample.work.loops;
        total.work.rows += sample.work.rows;
        total.base.loops += sample.base.loops;
        total.base.rows += sample.base.rows;
        total.produced += sample.produced;
        total.rejected += sample.rejected;
    }

    pub fn recursive<T, I>(&self, node: &physical_plan::Operator<T, I>) -> Option<RecursiveStats> {
        self.counters.recursive.lock().unwrap().get(&std::ptr::from_ref(node).addr()).copied()
    }

    pub(crate) fn record_merge<T, I>(&self, node: &physical_plan::Operator<T, I>, inputs: [MergeInputStats; 2]) {
        let mut map = self.counters.merge.lock().unwrap();
        let totals = map.entry(std::ptr::from_ref(node).addr()).or_default();
        for (sum, sample) in totals.iter_mut().zip(inputs) {
            sum.loops += sample.loops;
            sum.rows += sample.rows;
            sum.sorts += sample.sorts;
        }
    }

    pub fn merge_inputs<T, I>(&self, node: &physical_plan::Operator<T, I>) -> Option<[MergeInputStats; 2]> {
        self.counters.merge.lock().unwrap().get(&std::ptr::from_ref(node).addr()).copied()
    }

}

impl<'a> ExecContext<'a> {
    /// Bind measurements to the Gather slot, independent of the OS thread.
    /// The leader and non-verbose executions keep the original context.
    pub fn worker_metrics(self, number: usize) -> Option<PlanMetrics> {
        let metrics = self.metrics.filter(|m| m.collect_workers)?;
        Some(PlanMetrics {
            worker: Some(number),
            collect_workers: true,
            timing: metrics.timing,
            counters: metrics.counters.clone(),
            scan_io: metrics.scan_io.clone(),
        })
    }

    pub fn with_worker_limit(self, limit: usize, active: &'a AtomicUsize) -> Self {
        Self { workers: WorkerLimit::Shared { limit, active }, ..self }
    }

    pub fn without_workers(self) -> Self {
        Self { workers: WorkerLimit::Disabled, ..self }
    }

    /// Reserve up to the requested number of workers against the instance's
    /// current usage. Only the count is shared, never data from a worker.
    pub fn reserve_workers(self, requested: usize) -> WorkerReservation<'a> {
        let count = match self.workers {
            WorkerLimit::Unlimited => requested,
            WorkerLimit::Disabled => 0,
            WorkerLimit::Shared { limit, active } => {
                if let Ok(used) = active.try_update(Ordering::Relaxed, Ordering::Relaxed, |used| {
                    (used < limit && requested != 0).then(|| used.saturating_add(requested).min(limit))
                }) {
                    return WorkerReservation { count: requested.min(limit - used), active: Some(active) };
                }
                0
            }
        };
        WorkerReservation { count, active: None }
    }

    pub(crate) fn with_sort_bound(self, sort_bound: Option<usize>) -> Self {
        Self { sort_bound, ..self }
    }

    pub fn with_metrics(self, metrics: &'a PlanMetrics) -> Self {
        Self { metrics: Some(metrics), ..self }
    }

    pub(crate) fn io_owner<T, I>(self, node: &physical_plan::Operator<T, I>) -> Option<ScanOwner<'a>> {
        self.metrics.map(|metrics| metrics.scan_owner(node)).filter(|owner| owner.tracks_io())
    }

    pub fn new(deadline: Instant, cancelled: Option<&'a AtomicBool>) -> Self {
        Self { execution: physical_expr::ExecControl::new(deadline, false, cancelled), ..Self::default() }
    }

    pub fn transaction_deadline(deadline: Instant, cancelled: Option<&'a AtomicBool>) -> Self {
        Self { execution: physical_expr::ExecControl::new(deadline, true, cancelled), ..Self::default() }
    }

    pub fn with_disconnect(self, disconnected: Option<&'a AtomicBool>) -> Self {
        Self { execution: self.execution.with_disconnect(disconnected), ..self }
    }

    pub fn with_cancellation_probe(self, probe: &'a (dyn Fn(Instant) -> bool + Sync)) -> Self {
        Self { execution: self.execution.with_cancellation_probe(probe), ..self }
    }

    pub(crate) fn execution(self) -> physical_expr::ExecControl<'a> {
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

    /// Per-operator target for hash structures. A participant retains its
    /// own target but cannot exceed its share of the statement limit.
    pub fn with_hash_target(self, bytes: usize) -> Self {
        Self { hash_target: Some(bytes), ..self }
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

    pub fn memory_budget_bytes(self) -> usize {
        self.execution.memory_budget_bytes()
    }

    pub fn account_bytes(self, used: &mut usize, bytes: usize) -> Result<(), MemoryLimit> {
        *used = used.checked_add(bytes).filter(|n| *n <= self.memory_budget_bytes()).ok_or(MemoryLimit)?;
        Ok(())
    }

    /// Charge materialized rows that outlive an individual execution plan.
    pub fn account_rows(self, used: &mut usize, rows: &[Vec<ScalarValue>]) -> Result<(), MemoryLimit> {
        for row in rows {
            self.account_bytes(used, size_of::<Vec<ScalarValue>>().saturating_add(crate::operator::memory::row_bytes(row)))?;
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
    fn memory_budget(&self) -> Option<&crate::operator::MemoryBudget> { None }

    type Table;
    type Error: From<physical_expr::Error> + From<ReadInterruption> + From<MemoryLimit>;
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
        Err(physical_expr::Error::MissingInput.into())
    }
    /// Lock exactly the requested FOR UPDATE rows, or acquire none and
    /// return false to use the ordinary per-row wait path.
    fn try_lock_group(
        &self, _table: &Self::Table, _rows: &[Vec<ScalarValue>], _slots: std::ops::Range<usize>,
    ) -> Result<bool, Self::Error> {
        Ok(false)
    }
    /// False means a conflicting row was skipped and must not count toward LIMIT.
    fn lock_row(&self, _table: &Self::Table, _key: &[ScalarValue], _policy: physical_plan::LockPolicy) -> Result<bool, Self::Error> {
        Err(physical_expr::Error::MissingInput.into())
    }
    fn prepare(&self, table: &Self::Table) -> Result<Self::Storage, Self::Error>;
    /// Check access even when a zero demand prevents opening a cursor.
    fn validate(&self, table: &Self::Table) -> Result<(), Self::Error> {
        self.prepare(table).map(drop)
    }
    /// Live inputs must be read anew when the inner side is rescanned.
    fn cacheable(&self, _table: &Self::Table) -> bool { true }
    fn prepare_selected(&self, table: &Self::Table, _slots: &[usize]) -> Result<Self::Storage, Self::Error> {
        self.prepare(table)
    }
    fn scan<'a>(
        &'a self, table: &'a Self::Storage, bounds: ScanBounds,
    ) -> Result<Self::Cursor<'a>, Self::Error>;
    /// Readers that concatenate storage cursors can expose their individual
    /// reads. Only an instrumented scan requests this cursor.
    fn measured_scan<'a>(
        &'a self, table: &'a Self::Storage, bounds: ScanBounds, _owner: ScanOwner<'a>,
    ) -> Result<Self::Cursor<'a>, Self::Error> {
        self.scan(table, bounds)
    }
}

/// Charge only the work of opening an index or pulling its next row.
/// Consumers may run other scans between two calls.
pub trait IndexIo {
    fn read<T>(&mut self, read: impl FnOnce() -> T) -> T;
}

impl IndexIo for () {
    fn read<T>(&mut self, read: impl FnOnce() -> T) -> T {
        read()
    }
}

/// Lookup returns candidate primary keys. SQL fetches base rows from the
/// same snapshot and rechecks the index predicate or join conditions.
pub trait IndexReader: ScanReader {
    type Index;
    type Probe;
    type Locator: AsRef<[u8]>;
    fn invalid_row() -> Self::Error;
    fn index_io(_owner: Option<ScanOwner<'_>>) -> impl IndexIo + '_ {}

    /// Bind once for the scan or the entire inner side of an index join.
    fn prepare_index(&self, base: &Self::Storage, index: &Self::Index) -> Result<Self::Probe, Self::Error>;

    /// Clustered indexes already yield base rows. Open that cursor once
    /// instead of scanning locators and fetching each row again.
    fn clustered_scan<'a>(
        &'a self, _base: &'a Self::Storage, _probe: &Self::Probe, _key: &physical_plan::IndexSearch,
    ) -> Result<Option<Self::Cursor<'a>>, Self::Error> {
        Ok(None)
    }

    fn index_endpoint(&self, _base: &Self::Storage, _probe: &Self::Probe, _bounds: &physical_plan::IndexEndpoint)
        -> Result<Option<i64>, Self::Error> {
        Err(Self::invalid_row())
    }

    fn tuple_rows<'a>(
        &'a self, _base: &'a Self::Storage, _searches: &[(&'a Self::Probe, &physical_plan::TupleSearch)],
        _bitmap_rows: Option<&mut Option<u64>>,
        _inputs: Option<&mut [ProbeStats]>,
        _bitmap_io: Option<ScanOwner<'a>>,
        _check: &'a mut dyn FnMut() -> Result<(), Self::Error>,
    ) -> Result<Box<dyn Iterator<Item = Result<Vec<ScalarValue>, Self::Error>> + 'a>, Self::Error> {
        Err(Self::invalid_row())
    }

    fn lookup<'a>(
        &self, base: &'a Self::Storage, probe: &Self::Probe, key: &physical_plan::IndexSearch,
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
    fn open<'a>(
        &'a self, keys: RangeInclusive<i64>, owner: Option<ScanOwner<'a>>,
    ) -> Result<impl Cursor<Error = Self::Error> + 'a, Self::Error>;
}

/// The reader owns the thread-local counters. Keep the collector on the
/// leader and hold one guard for the lifetime of each worker.
pub trait WorkerIo: Sync {
    fn enter(&self) -> impl Sized + '_;
}

impl WorkerIo for () {
    fn enter(&self) -> impl Sized + '_ {}
}

pub trait PartitionedReader: IndexReader {
    fn worker_unavailable() -> Self::Error;
    fn worker_io() -> impl WorkerIo {}

    /// Construct a worker-local reader on the calling statement's snapshot.
    fn worker_reader(&self) -> Option<impl FnOnce() -> Self + Send> where Self: Sized {
        None::<fn() -> Self>
    }
    fn snapshot<'a>(
        &'a self, table: &'a Self::Storage,
        index: Option<(&'a Self::Probe, &'a physical_plan::IndexSearch)>,
    ) -> Result<impl PartitionReader<Error = Self::Error> + 'a, Self::Error>;
}

/// The SQL dispatcher can instantiate any access path supported by a plan.
pub trait StatementReader: crate::operator::ResumableReader<Error: Send + 'static, Table: Sync, Index: Sync> + AnnReader + FulltextReader + PartitionedReader {}

impl<R> StatementReader for R
where
    R: crate::operator::ResumableReader<Error: Send + 'static, Table: Sync, Index: Sync> + AnnReader + FulltextReader + PartitionedReader,
{}
