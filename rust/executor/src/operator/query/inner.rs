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

//! Rescan a table directly or reuse an uncorrelated inner query's result.
//! Both the child and the retained rows charge the same statement budget.

use physical_plan::OperatorKind;
use super::*;
use crate::operator::memory::Reservation;
use physical_plan::{Inner, RecordKey};

/// Locate the disjoint inner ranges that can contain a match. A NULL
/// outer value cannot satisfy these strict comparisons, even in a left join.
pub(super) fn partition_bounds(
    method: &physical_plan::JoinMethod, row: &[ScalarValue],
) -> Result<ScanBounds<'static>, Error> {
    use sql_types::postgres::Comparison::*;
    let physical_plan::JoinMethod::PartitionLoop { outer, comparison, ranges } = method
        else { return Ok(ScanBounds::Full) };
    let Some(value) = row.get(outer.0).ok_or(Error::MissingInput)?.as_i64()? else {
        return Ok(ScanBounds::Leaves { start: 0, end: 0 });
    };
    let start = match comparison {
        Eq | Ge => ranges.partition_point(|&(_, last)| last < value),
        Gt => ranges.partition_point(|&(_, last)| last <= value),
        Lt | Le => 0,
        _ => return Err(Error::InvalidProgram),
    };
    let end = match comparison {
        Eq | Le => ranges.partition_point(|&(first, _)| first <= value),
        Lt => ranges.partition_point(|&(first, _)| first < value),
        _ => ranges.len(),
    };
    Ok(ScanBounds::Leaves { start, end })
}

fn record_key(value: &ScalarValue, key: RecordKey) -> Result<Option<i64>, physical_expr::Error> {
    physical_expr::record::field(value.clone(), key.field, key.ty.sql_type())?.as_i64().map_err(Into::into)
}

pub(super) enum LookupKey<'a> {
    Column(physical_expr::InputSlot),
    Expression(&'a physical_expr::PhysicalExpr, EvalContext<'a>),
    Record { outer: RecordKey, inner: RecordKey },
}

type Entry = (i64, usize);
type Buckets = std::collections::HashMap<i64, std::ops::Range<usize>>;

// Equal keys are contiguous in scan order. When the optional hash index
// would exceed the target, probe the same ranges by binary search.
fn index_ranges(entries: &[Entry], memory: &mut Reservation) -> Option<Buckets> {
    let distinct = entries.chunk_by(|a, b| a.0 == b.0).count();
    let bytes = distinct.saturating_mul(64);
    if memory.exceeds_hash_target(bytes) || memory.grow(bytes).is_err() {
        return None;
    }
    let mut buckets = Buckets::new();
    if buckets.try_reserve(distinct).is_err() {
        memory.release(bytes);
        return None;
    }
    let mut start = 0;
    for group in entries.chunk_by(|a, b| a.0 == b.0) {
        buckets.insert(group[0].0, start..start + group.len());
        start += group.len();
    }
    Some(buckets)
}

fn lookup_range(entries: &[Entry], buckets: Option<&Buckets>, key: i64) -> Option<std::ops::Range<usize>> {
    if let Some(index) = buckets {
        return index.get(&key).cloned();
    }
    let start = entries.partition_point(|entry| entry.0 < key);
    let len = entries[start..].partition_point(|entry| entry.0 == key);
    (len > 0).then_some(start..start + len)
}

// A blocking parent may request a full batch even if its own consumer needs
// one row. Check the child independently before increasing its demand.
pub(super) fn build_request<T, I>(input: &Operator<T, I>, max: NonZeroUsize) -> NonZeroUsize {
    if crate::operator::order::needs_row_order(input) {
        NonZeroUsize::MIN
    } else {
        max
    }
}

/// A streaming input retains the child cursor only. The join owns any
/// rows it needs for sorting, hashing or replaying a group.
pub(super) enum JoinInput<E> {
    Table(OwnedScan<E>),
    Query {
        root: Box<OperatorState<E>>,
        cursor: columnar::ChunkCursor,
        request: NonZeroUsize,
    },
    OrderedProbe {
        chunks: std::vec::IntoIter<DataChunk>,
        cursor: columnar::ChunkCursor,
        request: NonZeroUsize,
        held: Reservation,
        active_bytes: usize,
    },
}

fn derived_context<'a, R>(ctx: &Context<'a, R>) -> Context<'a, R> {
    Context {
        inputs: ctx.inputs.subquery(),
        control: ctx.control.with_sort_bound(None),
        ..*ctx
    }
}

pub(super) fn join_input<'a, R: StatementReader>(
    inner: &'a Inner<R::Table, R::Index>,
    ctx: &Context<'_, R>,
    owner: &Operator<R::Table, R::Index>,
    measurements: &mut Option<state::Measurements<'a, R::Table, R::Index>>,
) -> Result<JoinInput<R::Error>, R::Error> {
    match inner {
        Inner::Table(table) => Ok(JoinInput::Table(ctx.reader.resume_scan(
            ctx.memory, table, None, None, ScanBounds::Full,
            ctx.control.metrics.map(|metrics| metrics.scan_owner(owner)),
        )?)),
        Inner::Query(plan) => {
            use physical_plan::JoinMethod;
            // A merge or a left hash build can visit the outer input
            // first or skip the probe entirely. Preserve startup effects
            // on the right, including ones below a blocking sort.
            let probe = matches!(&owner.kind, OperatorKind::Join {
                method: JoinMethod::HashPairs { build_left: true, .. }
                    | JoinMethod::Merge { .. } | JoinMethod::MergeDescending { .. }
                    | JoinMethod::MergeFromRight { .. } | JoinMethod::MergeUsing { .. }
                    | JoinMethod::RecordMerge { .. } | JoinMethod::OrderedFull { .. }
                    | JoinMethod::MergeRightAnti { .. }, ..
            });
            if probe && crate::operator::order::ordered_join_input(&plan.root) {
                let child = derived_context(ctx);
                let request = build_request(&plan.root, NonZeroUsize::new(64).unwrap());
                let mut chunks = Vec::new();
                let mut held = child.memory.reserve();
                instantiate(
                    &plan.root, child.inputs, child.reader, child.control, child.eval, child.memory,
                    &mut |pull| loop {
                        let mut chunk = DataChunk::default();
                        if pull(request, &mut chunk)? == PullResult::End {
                            return Ok(());
                        }
                        // The column buffers already own their reservations.
                        held.reserve_slot(&mut chunks)?;
                        held.grow(chunk.retained_metadata_bytes())?;
                        chunks.push(chunk);
                    },
                )?;
                return Ok(JoinInput::OrderedProbe {
                    chunks: chunks.into_iter(), cursor: columnar::ChunkCursor::default(),
                    request, held, active_bytes: 0,
                });
            }
            // A probe can stop on the very first match. Only the blocking
            // build sides drain their source independently of parent demand.
            let request = match &owner.kind {
                OperatorKind::Join {
                    method: JoinMethod::MergeRightAnti { .. }
                        | JoinMethod::HashPairs { build_left: true, .. },
                    ..
                } => NonZeroUsize::MIN,
                _ => build_request(&plan.root, NonZeroUsize::new(64).unwrap()),
            };
            let mut root = OperatorState::start(&plan.root, ctx.memory);
            root.open_outer(&plan.root, &derived_context(ctx), measurements, &mut None)?;
            Ok(JoinInput::Query { root, cursor: columnar::ChunkCursor::default(), request })
        }
    }
}

impl<E> JoinInput<E> {
    pub(super) fn next<'a, R: StatementReader<Error = E>>(
        &mut self,
        inner: &'a Inner<R::Table, R::Index>,
        ctx: &Context<'_, R>,
        measurements: &mut Option<state::Measurements<'a, R::Table, R::Index>>,
    ) -> Result<Option<Row>, E>
    where
        E: Send + From<ReadInterruption> + From<Error> + From<crate::operator::MemoryLimit> + 'static,
    {
        match (self, inner) {
            (Self::Table(rows), Inner::Table(_)) => rows.next().transpose(),
            (Self::OrderedProbe { chunks, cursor, request, held, active_bytes }, Inner::Query(plan)) => {
                cursor.next(&mut |_, chunk| {
                    held.release(std::mem::take(active_bytes));
                    let Some(next) = chunks.next() else {
                        *chunk = DataChunk::default();
                        return Ok(PullResult::End);
                    };
                    *active_bytes = next.retained_metadata_bytes();
                    *chunk = next;
                    Ok(PullResult::Data)
                }, &plan.output, *request)
            }
            (Self::Query { root, cursor, request }, Inner::Query(plan)) => {
                // A portal may now be using a new reader and cancellation token.
                let child = derived_context(ctx);
                cursor.next(
                    &mut |limit, chunk| {
                        root.next(&plan.root, &child, measurements, &mut None, limit, chunk)
                    },
                    &plan.output,
                    *request,
                )
            }
            _ => Err(R::invalid_row()),
        }
    }
}

/// A portal outlives the storage reader used for the build phase. Retain
/// only owned build rows or reopen the same table after a budget fallback.
pub(super) enum Suspended {
    Eager,
    Function(Vec<Option<SavedFunction>>),
    Rescan,
    Empty,
    Buffer(std::sync::Arc<Materialized>),
    Lookup {
        rows: std::sync::Arc<Materialized>,
        entries: std::sync::Arc<Vec<Entry>>,
        field: Option<RecordKey>,
        buckets: Option<Buckets>,
        _memory: Reservation,
    },
}

impl Suspended {
    pub(super) fn probe<R: ResumableReader<Error: 'static>>(
        &self, reader: &R, table: Option<&R::Table>, bounds: ScanBounds<'_>,
        memory: &MemoryBudget, left: &[ScalarValue], slots: &[physical_expr::InputSlot],
        owner: Option<crate::operator::ScanOwner>,
    ) -> Result<OwnedScan<R::Error>, R::Error> {
        match self {
            Self::Function(_) | Self::Eager => Err(R::invalid_row()),
            Self::Rescan => reader.resume_scan(memory, table.ok_or_else(R::invalid_row)?, None, None, bounds, owner),
            Self::Empty => Ok(Box::new(std::iter::empty())),
            Self::Buffer(rows) => {
                let rows = rows.clone();
                Ok(Box::new((0..rows.len()).map(move |i| rows.row(i).map_err(Into::into))))
            }
            Self::Lookup { rows, entries, buckets, field, .. } => {
                let mut matches = Vec::new();
                for slot in slots {
                    let value = left.get(slot.0).ok_or_else(R::invalid_row)?;
                    let key = match field {
                        Some(field) => record_key(value, *field)?,
                        None => value.as_i64().map_err(physical_expr::Error::from)?,
                    };
                    if let Some(range) = key.and_then(|key| lookup_range(entries, buckets.as_ref(), key)) {
                        if !matches.contains(&range) { matches.push(range); }
                    }
                }
                let rows = rows.clone();
                let entries = entries.clone();
                // Merge matching ranges in the original scan order.
                Ok(Box::new(std::iter::from_fn(move || {
                    let range = matches.iter_mut().filter(|range| range.start < range.end)
                        .min_by_key(|range| entries[range.start].1)?;
                    Some(rows.row(entries[range.next()?].1).map_err(Into::into))
                })))
            }
        }
    }
}

pub(super) type SavedFunction = std::cell::OnceCell<(std::sync::Arc<Vec<Row>>, Reservation)>;

pub(super) fn generated(
    functions: &[physical_plan::RangeFunction], ordinality: bool,
    memory: &MemoryBudget, saved: &[Option<SavedFunction>],
    left: &[ScalarValue], parameters: &[ScalarValue], eval: EvalContext<'_>,
) -> Result<physical_expr::SetRows, physical_expr::Error> {
    // Bound slots start with the enclosing query, then preceding
    // local FROM entries. Only correlated scans need both.
    let combined;
    let left = if let Some(parent) = eval.outer {
        combined = [parent, left].concat();
        &combined[..]
    } else {
        left
    };
    let eval = EvalContext {
        outer: Some(left),
        ..eval
    };
    super::open_function_rows(functions, ordinality, |i, function| {
        let open = || physical_expr::ColumnEvaluation::values(left, parameters, eval)
            .set(&function.expression, memory);
        let Some(cache) = &saved[i] else {
            return open();
        };
        if cache.get().is_none() {
            let mut retained = memory.reserve();
            let mut values = Vec::new();
            for row in open()? {
                let row = row?;
                retained
                    .reserve_slot(&mut values)
                    .map_err(|_| physical_expr::Error::SpillMemory)?;
                retained
                    .grow(row_bytes(&row))
                    .map_err(|_| physical_expr::Error::SpillMemory)?;
                values.push(row);
            }
            cache
                .set((std::sync::Arc::new(values), retained))
                .map_err(|_| physical_expr::Error::InvalidRow)?;
        }
        let rows = cache.get().ok_or(physical_expr::Error::InvalidRow)?.0.clone();
        Ok(Box::new((0..rows.len()).map(move |i| Ok(rows[i].clone()))))
    })
}

/// Only the directory, constants and layout need an additional reservation.
/// The Arrow buffers and any selection already hold their own reservations.
pub(super) struct Materialized {
    layout: RowLayout,
    chunks: Vec<(usize, DataChunk)>,
    memory: Reservation,
}

impl Materialized {
    fn new(layout: &RowLayout, budget: &MemoryBudget) -> Result<Self, crate::operator::MemoryLimit> {
        let mut memory = budget.reserve();
        memory.grow(layout.heap_bytes())?;
        Ok(Self { layout: layout.clone(), chunks: Vec::new(), memory })
    }

    pub(super) fn len(&self) -> usize {
        self.chunks.last().map_or(0, |(end, _)| *end)
    }

    fn push(&mut self, chunk: DataChunk) -> Result<(), crate::operator::MemoryLimit> {
        self.memory.reserve_slot(&mut self.chunks)?;
        self.memory.grow(chunk.retained_metadata_bytes())?;
        self.chunks.push((self.len() + chunk.logical_len(), chunk));
        Ok(())
    }

    // The index stores logical ordinals. Resolve a sparse selection exactly
    // once, after locating the owning chunk by its exclusive end position.
    fn position(&self, ordinal: usize) -> Result<(&DataChunk, usize), Error> {
        let index = self.chunks.partition_point(|(end, _)| *end <= ordinal);
        let (end, chunk) = self.chunks.get(index).ok_or(Error::InvalidRow)?;
        let local = ordinal - (end - chunk.logical_len());
        let position = chunk.rows().position(local, chunk.physical_len()).ok_or(Error::InvalidRow)?;
        Ok((chunk, position))
    }

    fn row(&self, ordinal: usize) -> Result<Row, Error> {
        let (chunk, position) = self.position(ordinal)?;
        let mut row = Vec::new();
        chunk.row(&self.layout, position, &mut row)?;
        Ok(row)
    }
}

pub(super) enum Prepared<S> {
    Table(S, Option<crate::operator::ScanOwner>),
    Function(Vec<Option<SavedFunction>>),
    // Only a buffered table has already applied local table predicates.
    Buffered(Materialized),
    Query(Materialized),
}

pub(super) fn prepare<R: StatementReader>(
    inner: &Inner<R::Table, R::Index>,
    inputs: Inputs<'_>,
    reader: &R,
    control: ExecContext<'_>,
    eval: EvalContext<'_>,
    memory: &MemoryBudget,
    owner: &physical_plan::Operator<R::Table, R::Index>,
) -> Result<Prepared<R::Storage>, R::Error> {
    match inner {
        Inner::Table(table) => Ok(Prepared::Table(reader.prepare(table)?, control.metrics.map(|metrics| metrics.scan_owner(owner)))),
        Inner::Query(plan) => {
            if let Some((functions, _)) = plan.root.parameterized_function() {
                return Ok(Prepared::Function(
                    functions
                        .iter()
                        .map(|f| (!f.has_inputs()).then(SavedFunction::new))
                        .collect(),
                ));
            }
            materialize(plan, inputs, reader, control, eval, memory)
        }
    }
}

// Only uncorrelated inner plans may be drained before probing starts.
fn materialize<R: StatementReader>(
    plan: &PhysicalPlan<R::Table, R::Index>,
    inputs: Inputs<'_>,
    reader: &R,
    control: ExecContext<'_>,
    eval: EvalContext<'_>,
    memory: &MemoryBudget,
) -> Result<Prepared<R::Storage>, R::Error> {
    let mut rows = Materialized::new(&plan.output, memory)?;
    let request = build_request(&plan.root, NonZeroUsize::new(64).unwrap());
    instantiate(
        &plan.root, inputs.subquery(), reader, control, eval, memory,
        &mut |input| loop {
            let mut chunk = DataChunk::default();
            if input(request, &mut chunk)? == PullResult::End { return Ok(()); }
            control.check()?;
            if sparse_for_retention(&chunk) {
                chunk = chunk.copy_to(&plan.output, inputs.cache).map_err(Error::from)?;
            }
            rows.push(chunk)?;
        },
    )?;
    Ok(Prepared::Query(rows))
}

use crate::operator::reader::{Invocation, LoopEnd};

fn open_probe<'a, 'm: 'a, R: StatementReader>(
    reader: &'a R, storage: &'a R::Storage,
    scan: &'m Operator<R::Table, R::Index>, control: ExecContext<'m>,
) -> Result<(R::Cursor<'a>, Option<Invocation<'m, R::Table, R::Index>>), R::Error> {
    if let Some(metrics) = control.metrics {
        let cursor = reader.measured_scan(storage, ScanBounds::Full, metrics.scan_owner(scan))?;
        Ok((cursor, Some(Invocation::new(metrics, scan))))
    } else {
        Ok((reader.scan(storage, ScanBounds::Full)?, None))
    }
}

/// Hash a small, restricted outer input and probe it in inner scan order.
/// Removing a bucket on its first match emits each outer tuple exactly
/// once, even for duplicate inner keys. If the estimate was optimistic,
/// replay the buffered prefix through the regular membership probe.
pub(super) fn right_semi_join<R: StatementReader>(
    child: &mut ColumnPull<'_, R::Error>, child_plan: &Operator<R::Table, R::Index>, input: &mut DataChunk,
    reader: &R, node: &Operator<R::Table, R::Index>,
    owner: &Operator<R::Table, R::Index>, outer: physical_expr::InputSlot, inner: physical_expr::InputSlot, control: ExecContext<'_>,
    reservation: &mut Reservation,
) -> Result<(std::collections::VecDeque<Vec<ScalarValue>>, bool), R::Error> {
    let Operator { kind: OperatorKind::Scan { table, .. }, .. } = node else { return Err(R::invalid_row()) };
    if !reader.cacheable(table) {
        return Ok((std::collections::VecDeque::new(), false));
    }
    const MAX_BUILD: usize = 1024;
    let mut rows = std::collections::VecDeque::new();
    let request = build_request(child_plan, NonZeroUsize::new(64).unwrap());
    let child_layout = &child_plan.output;
    while child(request, input)? == PullResult::Data {
        control.check()?;
        let positions = input.rows().clone();
        let physical = input.physical_len();
        for (ordinal, position) in positions.iter(physical).enumerate() {
            let mut row = Vec::with_capacity(child_layout.len());
            input.row(child_layout, position, &mut row).map_err(Error::from)?;
            if rows.len() == MAX_BUILD || reservation.grow(row_bytes(&row).saturating_add(160)).is_err() {
                // Keep the uncharged tail in its original, budgeted chunk.
                // The caller replays the saved prefix first, then this tail.
                let tail = positions.window(physical, ordinal..positions.len(physical)).map_err(Error::from)?;
                input.select(tail).map_err(Error::from)?;
                if let Some(metrics) = control.metrics {
                    metrics.record_build(owner, (rows.len() + input.logical_len()) as u64, None);
                }
                return Ok((rows, false));
            }
            rows.push_back(row);
        }
        input.clear();
    }
    let total = rows.len();
    let mut buckets = std::collections::HashMap::<i64, Vec<_>>::new();
    while let Some(row) = rows.pop_front() {
        let value = row.get(outer.0).ok_or_else(R::invalid_row)?.as_i64().map_err(physical_expr::Error::from)?;
        if let Some(key) = value { buckets.entry(key).or_default().push(row); }
    }
    if let Some(metrics) = control.metrics {
        let stored = buckets.values().map(Vec::len).sum();
        metrics.record_build(owner, total as u64, Some(stored));
    }
    if !buckets.is_empty() {
        let storage = reader.prepare(table)?;
        let (mut scan, mut read) = open_probe(reader, &storage, node, control)?;
        while let Some(row) = Invocation::row(&mut read, || scan.advance())? {
            control.check()?;
            let key = row.value(inner.0, &sql_types::Oid::INT8.sql_type())
                .and_then(|v| v.as_i64()).map_err(physical_expr::Error::from)?;
            if let Some(matches) = key.and_then(|k| buckets.remove(&k)) {
                rows.extend(matches.into_iter().rev());
                if buckets.is_empty() { break; }
            }
        }
    }
    if let Some(metrics) = control.metrics {
        metrics.record_probes(node, crate::operator::ProbeStats { loops: 1, rows: rows.len() as u64 });
    }
    Ok((rows, true))
}

pub(super) fn exists<'a, R: StatementReader>(
    cache: Option<&std::cell::OnceCell<Option<NumericKeys>>>,
    reader: &R,
    node: &Operator<R::Table, R::Index>,
    inputs: Inputs<'_>,
    key: Option<&ScalarValue>,
    slot: physical_expr::InputSlot,
    control: ExecContext<'_>,
    eval: EvalContext<'_>,
    memory: &'a MemoryBudget,
) -> Result<ScalarValue, R::Error> {
    let Operator { kind: OperatorKind::Scan { table, access }, .. } = node else { return Err(R::invalid_row()) };
    let key = match key.map(ScalarValue::as_i64).transpose().map_err(physical_expr::Error::from)? {
        Some(Some(n)) => n,
        Some(None) => return Ok(ScalarValue::bigint(0)),
        _ => return Err(R::invalid_row()),
    };
    let cache = cache.filter(|_| reader.cacheable(table));
    if let Some(cache) = cache.filter(|cache| cache.get().is_none()) {
        let mut read = control.metrics.map(|_| 0u64);
        let keys = if matches!(access, ScanAccess::Secondary { .. }) {
            let mut reservation = memory.reserve();
            let mut keys = std::collections::HashSet::new();
            let mut complete = false;
            instantiate(node, inputs.subquery(), reader, control, eval, memory, &mut |pull| {
                let mut cursor = columnar::ChunkCursor::default();
                while let Some(value) = cursor.next_value(pull, &node.output, NonZeroUsize::MIN, slot.0)? {
                    control.check()?;
                    if let Some(rows) = &mut read { *rows += 1; }
                    let Some(value) = value.as_i64().map_err(Error::from)? else { continue };
                    if !insert_key(&mut keys, &mut reservation, value) { return Ok(()); }
                }
                complete = true;
                Ok(())
            })?;
            complete.then_some(NumericKeys { keys, has_null: false, _memory: reservation })
        } else {
            let owner = control.metrics.map(|metrics| metrics.scan_owner(node));
            let storage = Prepared::Table(reader.prepare(table)?, owner);
            storage.integer_keys(reader, slot, control, memory, read.as_mut())?
        };
        if let (Some(metrics), Some(rows)) = (control.metrics, read) {
            // Instantiated secondary scans already own their invocation metrics.
            if !matches!(access, ScanAccess::Secondary { .. }) {
                metrics.record(node, rows, if keys.is_some() { LoopEnd::Exhausted } else { LoopEnd::Stopped });
            }
            metrics.record_build(node, rows, keys.as_ref().map(|k| k.keys.len()));
        }
        let _ = cache.set(keys);
    }
    if let Some(Some(keys)) = cache.and_then(|cache| cache.get()) {
        return Ok(ScalarValue::bigint(keys.contains(key).into()));
    }
    let table = reader.prepare(table)?;
    let (mut rows, mut read) = open_probe(reader, &table, node, control)?;
    while let Some(row) = Invocation::row(&mut read, || rows.advance())? {
        control.check()?;
        match row.value(slot.0,&sql_types::Oid::INT8.sql_type()).and_then(|v|v.as_i64()).map_err(physical_expr::Error::from)? {
            Some(n) if n == key => return Ok(ScalarValue::bigint(1)),
            Some(_) | None => {}
        }
    }
    Ok(ScalarValue::bigint(0))
}

type FirstEntry = (i64, usize, Option<i64>);
pub(super) struct FirstRows {
    entries: Vec<FirstEntry>,
    _memory: Reservation,
}

pub(super) fn integer_lookup<'a, R: StatementReader>(
    cache: &std::cell::OnceCell<Option<FirstRows>>,
    reader: &R,
    node: &Operator<R::Table, R::Index>,
    evaluate_key: impl FnOnce() -> Result<ScalarValue, physical_expr::Error>,
    inner: physical_expr::InputSlot,
    output: physical_expr::InputSlot,
    first_only: bool,
    control: ExecContext<'_>,
    memory: &'a MemoryBudget,
) -> Result<Option<ScalarValue>, R::Error> {
    let evaluate = || -> Result<_, R::Error> { Ok(evaluate_key()?.as_i64().map_err(physical_expr::Error::from)?) };
    if let Some(Some(rows)) = cache.get() {
        if rows.entries.is_empty() { return Ok(None); }
        return Ok(evaluate()?.map_or(Ok(None), |key| rows.get(key, first_only))?);
    }
    let mut entries: Vec<FirstEntry> = Vec::new();
    let mut reservation = memory.reserve();
    let Operator { kind: OperatorKind::Scan { table, .. }, .. } = node else { return Err(R::invalid_row()) };
    if !reader.cacheable(table) {
        let _ = cache.set(None);
    }
    let storage = reader.prepare(table)?;
    let (mut rows, mut read) = open_probe(reader, &storage, node, control)?;
    // An empty scan must not evaluate a possibly failing outer expression.
    let mut evaluate = Some(evaluate);
    let mut needle = None;
    // Track the requested key independently of the optional cache. If
    // memory runs out mid-scan, the first matching row is still retained.
    let mut found = None;
    while let Some(row) = Invocation::row(&mut read, || rows.advance())? {
        control.check()?;
        if let Some(once) = evaluate.take() {
            needle = once()?;
        }
        let Some(key) = needle else { return Ok(None) };
        let id = match row.value(inner.0,&sql_types::Oid::INT8.sql_type()).and_then(|v|v.as_i64()).map_err(physical_expr::Error::from)? {
            Some(n) => n,
            None => continue,
        };
        let value = match row.value(output.0,&sql_types::Oid::INT8.sql_type()).and_then(|v|v.as_i64()).map_err(physical_expr::Error::from)? {
            Some(n) => Some(n),
            None => None,
        };
        if id == key {
            if found.is_some() && !first_only { return Err(physical_expr::Error::SubqueryCardinality.into()); }
            found.get_or_insert(value);
        }
        if cache.get().is_none() && entries.len() == entries.capacity() {
            let allocated = entries.try_reserve(1).is_ok();
            let bytes = entries.capacity().saturating_mul(size_of::<FirstEntry>());
            if !allocated || bytes > control.memory_budget_bytes() / 4 || reservation.resize(bytes).is_err() {
                let _ = cache.set(None);
                entries = Vec::new();
                reservation.resize(0)?;
            }
        }
        if cache.get().is_none() {
            entries.push((id, entries.len(), value));
        } else if first_only && found.is_some() {
            break;
        }
    }
    let result = found.map(|v| v.map_or(ScalarValue::NULL, ScalarValue::bigint));
    if cache.get().is_some() { return Ok(result); }
    // Preserve original scan order among equal keys.
    entries.sort_unstable_by_key(|(key, order, _)| (*key, *order));
    let rows = FirstRows { entries, _memory: reservation };
    let _ = cache.set(Some(rows));
    Ok(result)
}

impl FirstRows {
    fn get(&self, key: i64, first_only: bool) -> Result<Option<ScalarValue>, physical_expr::Error> {
        let at = self.entries.partition_point(|(k, _, _)| *k < key);
        if !first_only && self.entries.get(at + 1).is_some_and(|(k, _, _)| *k == key) {
            return Err(physical_expr::Error::SubqueryCardinality);
        }
        Ok(self.entries.get(at).filter(|(k, _, _)| *k == key)
            .map(|(_, _, value)| value.map_or(ScalarValue::NULL, ScalarValue::bigint)))
    }
}

pub(super) struct TextKeys {
    pub(super) keys: std::collections::HashSet<Vec<u8>>,
    _memory: Reservation,
}

pub(super) fn numeric_key(value: values::ScalarValueView<'_>) -> Result<Option<i64>, Error> {
    use values::ScalarValueView;
    match value {
        ScalarValueView::Null(_) => Ok(None),
        ScalarValueView::Float32 { value, .. } => Ok(Some(values::float_key(f64::from(value)))),
        ScalarValueView::Float64 { value, .. } => Ok(Some(values::float_key(value))),
        value => Ok(value.as_i64()?),
    }
}

pub(super) fn insert_key(keys: &mut std::collections::HashSet<i64>, reservation: &mut Reservation, value: i64) -> bool {
    if keys.len() == keys.capacity() {
        if keys.contains(&value) { return true; }
        let target = keys.len().saturating_mul(2).max(16);
        let bytes = target.saturating_mul(24);
        if reservation.exceeds_hash_target(bytes.saturating_sub(reservation.bytes()))
            || reservation.resize(bytes).is_err()
            || keys.try_reserve(target - keys.len()).is_err()
        {
            return false;
        }
    }
    keys.insert(value);
    true
}

pub(super) struct NumericKeys {
    keys: std::collections::HashSet<i64>,
    has_null: bool,
    _memory: Reservation,
}

impl NumericKeys {
    pub(super) fn non_null(keys: std::collections::HashSet<i64>, memory: Reservation) -> Self {
        Self { keys, has_null: false, _memory: memory }
    }

    pub(super) fn len(&self) -> usize {
        self.keys.len()
    }

    // The index counts stored keys for EXPLAIN. Even one NULL still
    // requires evaluating a computed left operand of ANY/ALL.
    pub(super) fn is_empty(&self) -> bool {
        self.keys.is_empty() && !self.has_null
    }

    pub(super) fn contains(&self, value: i64) -> bool {
        self.keys.contains(&value)
    }

    pub(super) fn excludes(&self, key: Option<i64>) -> bool {
        // ALL over an empty set is true even when the left side is NULL.
        !self.has_null && (self.keys.is_empty() || key.is_some_and(|k| !self.contains(k)))
    }
}

impl<S> Prepared<S> {
    /// Table materialization is speculative. Keep the original scan available
    /// until the complete buffer fits, including the writers' Arrow capacity.
    fn buffer<R: StatementReader<Storage = S>>(
        &self, reader: &R, control: ExecContext<'_>, budget: &MemoryBudget,
        mut keep: impl FnMut(&[ScalarValue]) -> Result<Option<bool>, Error>,
    ) -> Result<Option<Materialized>, R::Error> {
        let Self::Table(storage, owner) = self else { return Err(R::invalid_row()) };
        let layout = R::layout(storage);
        let Ok(mut result) = Materialized::new(layout, budget) else { return Ok(None) };
        let mut rows = match owner {
            Some(owner) => reader.measured_scan(storage, ScanBounds::Full, owner.clone())?,
            None => reader.scan(storage, ScanBounds::Full)?,
        };
        let cache = column_cache(budget);
        let mut columns = columnar::Columns::new(layout, &cache, 64);
        loop {
            let row = rows.advance()?;
            let end = row.is_none();
            if let Some(row) = row {
                control.check()?;
                let row = row.into_row_values(layout).map_err(Error::from)?;
                match keep(&row)? {
                    Some(true) => {}
                    Some(false) => continue,
                    None => return Ok(None),
                }
                if columns.append(&row)? { continue; }
            } else if columns.is_empty() {
                break;
            }
            let mut chunk = DataChunk::default();
            columns.finish(&mut chunk)?;
            if result.push(chunk).is_err() { return Ok(None); }
            columns = columnar::Columns::new(layout, &cache, 64);
            if end { break; }
        }
        Ok(Some(result))
    }

    pub(super) fn reuse<R: StatementReader<Storage = S>>(
        self, reader: &R, strategy: physical_plan::InnerReuse, control: ExecContext<'_>, memory: &MemoryBudget,
        mut keep: impl FnMut(&[ScalarValue]) -> Result<bool, Error>,
    ) -> Result<Self, R::Error> {
        if strategy != physical_plan::InnerReuse::Materialize || !matches!(self, Self::Table(..)) {
            return Ok(self);
        }
        let (budget, exhausted) = memory.for_inner_build();
        match self.buffer(reader, control, &budget, |row| keep(row).map(Some)) {
            Ok(Some(rows)) => Ok(Self::Buffered(rows)),
            Ok(None) => Ok(self),
            Err(_) if exhausted.load(Ordering::Relaxed) => Ok(self),
            Err(error) => Err(error),
        }
    }

    pub(super) fn suspend(self) -> Suspended {
        match self {
            Self::Table(..) => Suspended::Rescan,
            Self::Buffered(rows) | Self::Query(rows) => Suspended::Buffer(std::sync::Arc::new(rows)),
            Self::Function(saved) => Suspended::Function(saved),
        }
    }

    /// Index positions, never copies of the row payload. A speculative
    /// expression failure falls back to checking only demanded pairs.
    pub(super) fn with_lookup<R: StatementReader<Storage = S>>(
        self, reader: &R, inner: LookupKey<'_>, control: ExecContext<'_>,
        memory: &MemoryBudget, owner: &Operator<R::Table, R::Index>,
    ) -> Result<Suspended, R::Error> {
        if !matches!(self, Self::Table(..) | Self::Query(_)) {
            return Ok(self.suspend());
        }
        let (budget, exhausted) = memory.for_inner_build();
        let mut reservation = budget.reserve();
        let mut entries = Vec::new();
        let mut scanned = 0;
        let field = match inner {
            LookupKey::Record { outer, .. } => Some(outer),
            _ => None,
        };
        let layout = self.layout::<R>()?;
        let mut index = |position, read: &dyn Fn(physical_expr::InputSlot, &sql_types::SqlType) -> Result<ScalarValue, Error>| -> Result<Option<bool>, Error> {
            scanned += 1;
            let key = match inner {
                LookupKey::Column(slot) => read(slot, &sql_types::Oid::INT8.sql_type())?.as_i64()?,
                LookupKey::Record { inner, .. } => {
                    let column = layout.column(inner.input.0).ok_or(Error::MissingInput)?;
                    record_key(&read(inner.input, &column.sql_type)?, inner)?
                }
                LookupKey::Expression(expression, eval) => {
                    let Ok(value) = ColumnEvaluation::borrowed(read, &[], eval).value(expression) else {
                        return Ok(None);
                    };
                    value.as_i64()?
                }
            };
            let Some(key) = key else { return Ok(Some(false)) };
            if reservation.reserve_slot(&mut entries).is_err() { return Ok(None); }
            entries.push((key, position));
            Ok(Some(true))
        };
        let mut retained = None;
        let complete = match &self {
            Self::Table(..) => {
                let mut next = 0;
                let result = self.buffer(reader, control, &budget, |row| {
                    let keep = index(next, &|slot, _| row.get(slot.0).cloned().ok_or(Error::MissingInput))?;
                    if keep == Some(true) { next += 1; }
                    Ok(keep)
                });
                retained = match result {
                    Ok(rows) => rows,
                    Err(_) if exhausted.load(Ordering::Relaxed) => None,
                    Err(error) => return Err(error),
                };
                retained.is_some()
            }
            Self::Query(rows) => {
                let mut next = 0;
                'chunks: for (_, chunk) in &rows.chunks {
                    for position in chunk.rows().iter(chunk.physical_len()) {
                        control.check()?;
                        if index(next, &|slot, _| chunk.value(&rows.layout, position, slot.0).map_err(Error::from))?.is_none() {
                            break 'chunks;
                        }
                        next += 1;
                    }
                }
                next == rows.len()
            }
            _ => return Ok(self.suspend()),
        };
        control.check()?;
        if let Some(metrics) = control.metrics.filter(|_| field.is_none()) {
            metrics.record_build(owner, scanned, complete.then_some(entries.len()));
        }
        if !complete { return Ok(self.suspend()); }
        let rows = match (self, retained) {
            (Self::Query(rows), _) | (_, Some(rows)) => rows,
            _ => return Err(R::invalid_row()),
        };
        entries.sort_unstable();
        let buckets = index_ranges(&entries, &mut reservation);
        Ok(Suspended::Lookup {
            rows: std::sync::Arc::new(rows), entries: std::sync::Arc::new(entries),
            field, buckets, _memory: reservation,
        })
    }

    /// Only used for equality ANY in a WHERE clause. A NULL inner
    /// value cannot make the predicate true. Discard an incomplete
    /// hash table when the statement budget runs out.
    pub(super) fn text_keys<'a, R: StatementReader<Storage = S>>(
        &self, reader: &R, slot: physical_expr::InputSlot, control: ExecContext<'_>, memory: &'a MemoryBudget, mut read: Option<&mut u64>,
    ) -> Result<Option<TextKeys>, R::Error> {
        let mut rows = self.scan(reader)?;
        let mut keys = std::collections::HashSet::new();
        let mut reservation = memory.reserve();
        let mut retained = 0usize;
        let ty = sql_types::Oid::TEXT.sql_type();
        while let Some(row) = rows.advance()? {
            control.check()?;
            if let Some(count) = read.as_deref_mut() { *count += 1; }
            let value = row.owned_value(slot.0, &ty).map_err(Error::from)?;
            let Some(value) = value.as_bytes().map_err(Error::from)?
                else { continue };
            if keys.contains(value) { continue; }
            retained = retained.saturating_add(value.len()).saturating_add(64);
            if reservation.resize(retained).is_err() || keys.try_reserve(1).is_err() {
                return Ok(None);
            }
            keys.insert(value.to_vec());
        }
        Ok(Some(TextKeys { keys, _memory: reservation }))
    }

    /// WHERE x = ANY(...) never accepts UNKNOWN. NULL keys can be discarded.
    /// Fall back to scanning on memory pressure without retaining a partial set.
    pub(super) fn integer_keys<'a, R: StatementReader<Storage = S>>(
        &self,
        reader: &R,
        slot: physical_expr::InputSlot,
        control: ExecContext<'_>,
        memory: &'a MemoryBudget, read: Option<&mut u64>,
    ) -> Result<Option<NumericKeys>, R::Error> {
        self.numeric_keys(reader, slot, &sql_types::Oid::INT8.sql_type(), control, memory, read)
    }

    pub(super) fn numeric_keys<'a, R: StatementReader<Storage = S>>(
        &self, reader: &R, slot: physical_expr::InputSlot, ty: &sql_types::SqlType,
        control: ExecContext<'_>, memory: &'a MemoryBudget, mut read: Option<&mut u64>,
    ) -> Result<Option<NumericKeys>, R::Error> {
        let mut rows = self.scan(reader)?;
        let mut keys = std::collections::HashSet::new();
        let mut has_null = false;
        let mut reservation = memory.reserve();
        while let Some(row) = rows.advance()? {
            control.check()?;
            if let Some(count) = read.as_deref_mut() { *count += 1; }
            let Some(value) = numeric_key(row.owned_value(slot.0, ty).map_err(Error::from)?.view(ty).map_err(Error::from)?)? else {
                has_null = true;
                continue;
            };
            if !insert_key(&mut keys, &mut reservation, value) { return Ok(None); }
        }
        Ok(Some(NumericKeys {
            keys,
            has_null,
            _memory: reservation,
        }))
    }

    pub(super) fn layout<R: StatementReader<Storage = S>>(&self) -> Result<&RowLayout, R::Error> {
        match self {
            Self::Table(storage, _) => Ok(R::layout(storage)),
            Self::Buffered(rows) | Self::Query(rows) => Ok(&rows.layout),
            Self::Function(_) => Err(R::invalid_row()),
        }
    }

    /// Scan an independent source during index construction or a subquery
    /// probe. The join owns correlated function and lookup probes.
    pub(super) fn scan<'a, R: StatementReader<Storage = S>>(
        &'a self,
        reader: &'a R,
    ) -> Result<Rows<'a, R::Cursor<'a>>, R::Error> {
        match self {
            Self::Table(storage, owner) => Ok(Rows::Scan(match owner {
                Some(owner) => reader.measured_scan(storage, ScanBounds::Full, owner.clone())?,
                None => reader.scan(storage, ScanBounds::Full)?,
            })),
            Self::Buffered(rows) | Self::Query(rows) => Ok(Rows::Saved(rows, 0)),
            Self::Function(_) => Err(R::invalid_row()),
        }
    }
}

pub(super) enum Rows<'a, C> {
    Scan(C),
    Saved(&'a Materialized, usize),
}

impl<C: Cursor<Error: From<Error>>> Rows<'_, C> {
    pub(super) fn advance(&mut self) -> Result<Option<Item<'_, impl RowAccess + '_>>, C::Error> {
        match self {
            Self::Scan(cursor) => Ok(cursor.advance()?.map(Item::Scan)),
            Self::Saved(rows, ordinal) => {
                if *ordinal == rows.len() { return Ok(None); }
                let (chunk, position) = rows.position(*ordinal)?;
                *ordinal += 1;
                Ok(Some(Item::Saved(&rows.layout, chunk, position)))
            }
        }
    }
}

pub(super) enum Item<'a, T> {
    Scan(T),
    Saved(&'a RowLayout, &'a DataChunk, usize),
}

impl<T: RowAccess> Item<'_, T> {
    pub(super) fn owned_value(&self, slot: usize, declaration: &sql_types::SqlType) -> Result<ScalarValue, values::Error> {
        match self {
            Self::Scan(row) => row.owned_value(slot, declaration),
            Self::Saved(layout, chunk, position) => chunk.value(layout, *position, slot),
        }
    }
}
