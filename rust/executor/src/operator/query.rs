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

//! Instantiation of resolved physical plans on one statement snapshot.

use physical_plan::OperatorKind;
use column_batch::{DataChunk, VectorCache};

pub(super) fn column_cache(memory: &MemoryBudget) -> VectorCache {
    VectorCache::with_account(column_batch::DEFAULT_IDLE_BYTES, std::sync::Arc::new(memory.clone()))
}

// A small selection can otherwise pin every input buffer until the
// last scroll or inner-table probe. Contiguous Arrow slices also pin it.
fn sparse_for_retention(chunk: &DataChunk) -> bool {
    if chunk.logical_len() == chunk.physical_len() {
        return false;
    }
    let (selected, total) = chunk.variable_bytes();
    if total == 0 {
        chunk.logical_len() * 4 < chunk.physical_len()
    } else {
        selected.saturating_mul(4) < total
    }
}

use std::num::NonZeroUsize;
use std::sync::atomic::{AtomicBool, Ordering};

use physical_plan::{IndexNestedLoopJoin, Operator, PhysicalPlan, PrimaryScan, ScanAccess};
use physical_expr::{ColumnEvaluation, Error, EvalContext};
use sql_types::RowLayout;
use values::{RowAccess, ScalarValue};

use crate::operator::memory::{row_bytes, MemoryBudget};
use physical_plan::IndexSearch;
use crate::operator::reader::Invocation;

impl<'a> Inputs<'a> {
    fn parameter_prefix(self, parameter: usize, bitmap: bool) -> Result<Option<IndexSearch>, Error> {
        use physical_plan::{HeapFetch, TupleSearch};
        let value = self.parameters.get(parameter).ok_or(Error::MissingInput)?;
        if value.is_null() {
            return Ok(None);
        }
        // A point lookup on a tuple index encodes the first component and
        // streams the entire prefix, including duplicate and NULL suffixes.
        if !bitmap {
            return Ok(Some(IndexSearch::Point(value.clone())));
        }
        Ok(Some(IndexSearch::Tuple(TupleSearch {
            heap: Some(HeapFetch::BitmapPoints),
            comparison: sql_types::postgres::Comparison::Eq,
            bound: vec![value.clone()],
            bitmap,
        })))
    }

    fn subquery(self) -> Self {
        Self { scan_slots: None, worker: None, range: None, counts: None, ..self }
    }

    // An assigned branch runs serially on one owner. A shared branch
    // keeps its worker id to select the matching primary-key range.
    fn append_child(self, index: usize) -> Result<Option<Self>, Error> {
        let worker = match self.worker {
            Some(worker) => match worker.owners.get(index).ok_or(Error::InvalidProgram)? {
                Some(owner) if *owner % worker.count != worker.id => return Ok(None),
                Some(_) => None,
                None => Some(PartitionWorker { owners: &[], ..worker }),
            },
            None => None,
        };
        Ok(Some(Self { worker, ..self }))
    }


}

// One state per join invocation, shared by its candidate checks. A
// rejected pair is distinct from a row discarded by a later Filter.
struct JoinState {
    rescans: apply::Constants,
    workspace: physical_expr::ExpressionWorkspace,
    rejected: Option<u64>,
}

impl JoinState {
    fn new<T, I>(condition: &physical_plan::JoinCondition<T, I>, control: ExecContext<'_>) -> Self {
        Self {
            rescans: apply::Constants::rescans(),
            workspace: condition.predicates.workspace(),
            rejected: control.metrics.filter(|_| !condition.predicates.is_empty()).map(|_| 0),
        }
    }

}

// A scan that cannot retain a filtered build must test the full
// predicate during probing.
fn reuse_inner<R: StatementReader>(
    storage: inner::Prepared<R::Storage>,
    inner: &physical_plan::Inner<R::Table, R::Index>,
    condition: &physical_plan::JoinCondition<R::Table, R::Index>,
    inputs: Inputs<'_>, reader: &R, control: ExecContext<'_>, eval: EvalContext<'_>,
    memory: &MemoryBudget, rejected: &mut Option<u64>,
) -> Result<(inner::Prepared<R::Storage>, bool), R::Error> {
    use physical_plan::InnerReuse;
    let params = inputs.parameters;
    let reusable = !matches!(inner, physical_plan::Inner::Table(table) if !reader.cacheable(table));
    let storage = match condition.reuse {
        InnerReuse::Materialize | InnerReuse::Filtered { .. } if !reusable => storage,
        InnerReuse::Filtered { outer_width } => {
            storage.reuse(reader, InnerReuse::Materialize, control, memory, |read| {
                for predicate in &condition.predicates {
                    let value = ColumnEvaluation::borrowed(
                        &|slot, declaration| {
                            let index = slot.0.checked_sub(outer_width).ok_or(Error::MissingInput)?;
                            read(physical_expr::InputSlot(index), declaration)
                        }, params, eval,
                    ).value(predicate)?;
                    if value.truth()? != values::Truth::True {
                        if let Some(count) = rejected.as_mut() { *count += 1; }
                        return Ok(false);
                    }
                }
                Ok(true)
            })?
        }
        reuse => storage.reuse(reader, reuse, control, memory, |_| Ok(true))?,
    };
    Ok((storage, reusable))
}

fn qualify<'a, R: StatementReader>(
    pair: crate::operator::nested_loop::Pair<'_>,
    condition: &physical_plan::JoinCondition<R::Table, R::Index>,
    inputs: Inputs<'_>,
    eval: EvalContext<'_>,
    reader: &R,
    control: ExecContext<'_>,
    memory: &'a MemoryBudget,
    state: &mut JoinState,
) -> Result<bool, R::Error> {
    let parameters = inputs.parameters;
    let parent = eval.outer.unwrap_or_default();
    if parent.len() < condition.parent_width {
        return Err(Error::MissingInput.into());
    }
    // ON and any lazily opened subquery share the same logical bindings.
    // An unused probe never reads either side of the pair.
    let read = |slot: usize| {
        if slot < condition.parent_width {
            parent.value(slot)
        } else {
            pair.value(slot - condition.parent_width)
        }
    };
    let bindings = physical_expr::OuterBindings::new(condition.parent_width + pair.len(), &read);
    let slots: Vec<std::cell::OnceCell<Result<ScalarValue, R::Error>>> =
        condition.on_probes.iter().map(|_| std::cell::OnceCell::new()).collect();
    let result = state.workspace.borrowed(
        &|slot, _| {
            if slot.0 < bindings.len() {
                return bindings.value(slot.0);
            }
            let index = slot.0 - bindings.len();
            let cell = slots.get(index).ok_or(Error::MissingInput)?;
            let value = cell.get_or_init(|| {
                let probe = &condition.on_probes[index];
                let context = EvalContext { outer: Some(bindings), ..eval };
                evaluate_probe(probe, inputs.rescanned(&state.rescans), None, reader, control, context, memory)
            });
            value.as_ref().cloned().map_err(|_| Error::InvalidRow)
        },
        parameters,
        eval,
    )?.matches(&condition.predicates, &mut |_| {});
    let matched = match result {
        Ok(matched) => matched,
        Err(error) => {
            // Prefer the original SQL error, e.g. a cardinality violation.
            for slot in slots {
                if let Some(Err(error)) = slot.into_inner() {
                    return Err(error);
                }
            }
            return Err(error.into());
        }
    };
    if !matched {
        if let Some(count) = &mut state.rejected {
            *count += 1;
        }
    }
    Ok(matched)
}

use crate::operator::sort::{Sort, SortContext};
use crate::operator::{
    Cursor, ExecContext, IndexReader, ReadInterruption, ScanBounds, StatementReader,
};

mod batch;
pub(super) mod columnar;
mod pagination;
mod project;
pub use batch::QueryBatches;
pub(super) use batch::{ColumnPull, ColumnRun, PullResult};

pub fn execute<R: StatementReader>(
    plan: &PhysicalPlan<R::Table, R::Index>,
    parameters: &[ScalarValue],
    reader: &R,
    control: ExecContext<'_>,
    eval: EvalContext<'_>,
    mut consume: impl FnMut(QueryBatches<'_, R::Error>) -> Result<(), R::Error>,
) -> Result<(), R::Error> {
    let memory = match reader.memory_budget() {
        Some(shared) => shared.for_execution(control),
        None => MemoryBudget::from_context(control),
    };
    let execution = control.execution();
    let eval = eval.with_control(&execution);
    let order = batch::Order::bind(&plan.root);
    let slots = crate::operator::projection::scan_slots(&plan.root);
    let constants = apply::Constants::default();
    let cache = column_cache(&memory);
    let inputs = Inputs { cache: &cache, parameters, emitting: true, worker: None, range: None, counts: None, scan_slots: slots.as_deref(), constants: &constants };
    let ctx = Context { reader, control, eval, inputs, memory: &memory };
    OperatorState::run(
        &plan.root, ctx,
        &mut |root| consume(QueryBatches::new(&plan.output, root, control, order, &cache)),
    )
}

#[derive(Clone, Copy)]
pub(super) struct PartitionWorker<'a> {
    id: usize,
    count: usize,
    owners: &'a [Option<usize>],
}

#[derive(Clone, Copy)]
struct Inputs<'a> {
    cache: &'a VectorCache,
    worker: Option<PartitionWorker<'a>>,
    range: Option<(i64, i64)>,
    counts: Option<&'a crate::operator::parallel::KeySet>,
    parameters: &'a [ScalarValue],
    scan_slots: Option<&'a [usize]>,
    // A retained motion has no receiver to see a partial result.
    emitting: bool,
    constants: &'a apply::Constants,
}

fn instantiate<R: StatementReader>(
    node: &Operator<R::Table, R::Index>,
    inputs: Inputs<'_>,
    reader: &R,
    control: ExecContext<'_>,
    eval: EvalContext<'_>,
    memory: &MemoryBudget,
    run: &mut ColumnRun<'_, R::Error>,
) -> Result<(), R::Error> {
    OperatorState::run(node, Context { inputs, reader, control, eval, memory }, run)
}

fn instantiate_scoped<R: StatementReader>(
    node: &Operator<R::Table, R::Index>,
    eval: EvalContext<'_>,
    inputs: Inputs<'_>,
    reader: &R,
    control: ExecContext<'_>,
    memory: &MemoryBudget,
    run: &mut ColumnRun<'_, R::Error>,
) -> Result<(), R::Error> {
    if let OperatorKind::Scan { access: ScanAccess::Table(PrimaryScan::ParallelRanges(ranges)), .. } = &node.kind {
        let reserved = control.reserve_workers(ranges.len());
        if reserved.count() > 0 && partition_workers::gather(node, node, reserved.count(), &[],
            inputs.scan_slots, &[], inputs.parameters, reader, control, memory, run)? {
            return Ok(());
        }
        let worker = Some(PartitionWorker { id: 0, count: 1, owners: &[] });
        return instantiate(node, Inputs { worker, ..inputs }, reader, control.without_workers(), eval, memory, run);
    }
    let execute = |run: &mut ColumnRun<'_, R::Error>| {
        let params = inputs.parameters;
        let serial = control.without_workers();
        match &node.kind {
            OperatorKind::Gather { input, mode: physical_plan::GatherMode::SingleCopy, .. } => {
                let reserved = control.reserve_workers(1);
                if reserved.count() == 0 {
                    if let Some(metrics) = control.metrics { metrics.record_workers(node, 0); }
                    instantiate(input, inputs, reader, serial, eval, memory, run)
                } else {
                    single_copy::gather(node, input, params, reader, serial, memory, run)
                }
            }
            OperatorKind::Gather { input, keys, mode: physical_plan::GatherMode::Partitions { workers, owners }, .. } => {
                let reserved = control.reserve_workers(*workers);
                if reserved.count() > 0 && partition_workers::gather(
                    node, input, reserved.count(), owners, None, keys, params, reader, control, memory, run,
                )? { return Ok(()); }
                control.check()?;
                if reserved.count() == 0 {
                    if let Some(metrics) = control.metrics { metrics.record_workers(node, 0); }
                }
                let worker = Some(PartitionWorker { id: 0, count: 1, owners });
                instantiate(input, Inputs { worker, ..inputs }, reader, serial, eval, memory, run)
            }
            OperatorKind::Gather { input, splits, leader_end, keys, mode: physical_plan::GatherMode::Ranges } =>
                if crate::operator::parallel::gather(node, input, splits, *leader_end, keys, params, reader, control, memory, run)? {
                    Ok(())
                } else {
                    control.check()?;
                    instantiate(input, inputs, reader, serial, eval, memory, run)
                },
            _ => Err(R::invalid_row()),
        }
    };
    let Some(metrics) = control.metrics else { return execute(run) };
    let mut sample = Invocation::new(metrics, node);
    let mut opening = sample.start_open();
    execute(&mut |pull| {
        sample.finish_open(opening.take());
        run(&mut |max, out| {
            let count = sample.pull(|| {
                let status = pull(max, out)?;
                Ok::<_, R::Error>((status == PullResult::Data).then_some(out.logical_len()))
            }, |count| *count)?;
            metrics.record_batch(node, max, count.map(|_| &*out));
            Ok(if count.is_some() { PullResult::Data } else { PullResult::End })
        })
    })
}

// LIMIT 0 validates tables without opening a cursor or worker.
fn validate_tables<R: StatementReader>(
    mut node: &Operator<R::Table, R::Index>,
    reader: &R,
) -> Result<(), R::Error> {
    while let Some(input) = node.unary_input() {
        if let Operator { kind: OperatorKind::LockRows { marks, .. }, .. } = node {
            for mark in marks {
                reader.prepare_row_lock(input.locking_table(mark.source).ok_or(Error::MissingInput)?)?;
            }
        }
        node = input;
    }
    let condition = match node {
        Operator { kind: OperatorKind::Join { condition, .. }, .. } => Some(condition),
        Operator { kind: OperatorKind::IndexNestedLoopJoin(join), .. } => Some(&join.condition),
        _ => None,
    };
    if let Some(condition) = condition {
        for probe in &condition.on_probes {
            validate_tables(&probe.input, reader)?;
        }
    }
    match node {
        Operator { kind: OperatorKind::MergeAppend { children, .. }, .. } => {
            for child in children.iter() {
                validate_tables(child, reader)?;
            }
        }
        Operator { kind: OperatorKind::Append { children }, .. } | Operator { kind: OperatorKind::ValueRows { children }, .. } => {
            for child in children {
                validate_tables(child, reader)?;
            }
        }
        Operator { kind: OperatorKind::FunctionScan { .. }, .. } => {}
        Operator { kind: OperatorKind::Scan { access: ScanAccess::Ann(_) | ScanAccess::Fulltext(_), .. }, .. }
        | Operator { kind: OperatorKind::OneRow, .. }
        | Operator { kind: OperatorKind::Images { .. }, .. }
        | Operator { kind: OperatorKind::Values { .. }, .. } => {}
        Operator { kind: OperatorKind::Scan { table, .. }, .. } => {
            reader.validate(table)?;
        }
        Operator { kind: OperatorKind::ScalarApply { outer, probes }, .. } => {
            validate_tables(outer, reader)?;
            for probe in probes {
                validate_tables(&probe.input, reader)?;
            }
        }
        Operator { kind: OperatorKind::Join { outer, inner, .. }, .. } | Operator { kind: OperatorKind::SubqueryFilter { outer, inner, .. }, .. } => {
            validate_tables(outer, reader)?;
            match inner {
                physical_plan::Inner::Table(table) => {
                    reader.validate(table)?;
                }
                physical_plan::Inner::Query(plan) => validate_tables(&plan.root, reader)?,
            }
        }
        Operator { kind: OperatorKind::IndexNestedLoopJoin(join), .. } => {
            validate_tables(&join.outer, reader)?;
            reader.validate(&join.inner.table)?;
        }
        _ => unreachable!("unary inputs have been traversed"),
    }
    Ok(())
}

pub(super) enum Worker<'a> {
    SingleCopy,
    Partition { worker: PartitionWorker<'a>, slots: Option<&'a [usize]> },
    Range { range: (i64, i64), shared: Option<&'a crate::operator::parallel::KeySet> },
}

pub(super) fn run_worker<R: StatementReader>(
    input: &Operator<R::Table, R::Index>,
    parameters: &[ScalarValue],
    assignment: Worker<'_>,
    budget: Option<MemoryBudget>,
    reader: R,
    control: ExecContext<'_>,
    cache: &VectorCache,
    run: &mut ColumnRun<'_, R::Error>,
) -> Result<(), R::Error> {
    let (worker, range, shared, scan_slots) = match assignment {
        Worker::SingleCopy => (None, None, None, None),
        Worker::Partition { worker, slots } => (Some(worker), None, None, slots),
        Worker::Range { range, shared } => (None, Some(range), shared, None),
    };
    let slots = scan_slots.is_none().then(|| crate::operator::projection::scan_slots(input)).flatten();
    super::streams::with_context(control, budget, |eval, memory| {
        let local = column_cache(memory);
        let inputs = Inputs {
            cache: &local,
            emitting: true,
            parameters,
            worker,
            range,
            counts: shared.filter(|table| table.semi.is_none()),
            scan_slots: scan_slots.or(slots.as_deref()),
            constants: &apply::Constants::default(),
        };
        let ctx = Context { inputs, reader: &reader, control, eval, memory };
        OperatorState::run(input, ctx, &mut |pull| {
            let mut batch = DataChunk::default();
            run(&mut |max, output| loop {
                output.clear();
                if pull(max, &mut batch)? == PullResult::End {
                    return Ok(PullResult::End);
                }
                if let Some(probe) = shared.filter(|table| table.semi.is_some()) {
                    probe.select(&mut batch, &input.output, &local)?;
                    if batch.logical_len() == 0 {
                        batch.clear();
                        continue;
                    }
                }
                // Only the compact reply belongs to the receiving account.
                let (reply, copied) = batch.copy_to(&input.output, cache).map_err(Error::from)?;
                *output = reply;
                if let Some(metrics) = control.metrics {
                    // A merge may consume and rebuild this reply before the
                    // receiving edge can observe the original copy.
                    metrics.record_copy(input, copied);
                }
                batch.clear();
                return Ok(PullResult::Data);
            })
        })
    })
}

// Dropping a receiver wakes a blocked sender, but a worker can still
// be evaluating a blocking operator before producing its first batch.
// Signal it before thread::scope waits, including on partial startup.
pub(super) struct StopWorkers<'a>(pub(super) &'a AtomicBool);

impl Drop for StopWorkers<'_> {
    fn drop(&mut self) {
        self.0.store(true, Ordering::Release);
    }
}

mod eager;
mod inner;
pub(super) use inner::Payload;
mod partition_workers;
mod partitions;
mod single_copy;
mod pair_keys;
mod subquery;
mod sample;
mod recursive;
mod memoize;
mod project_set;

fn compare_probe_row(
    test: &physical_plan::ProbeKind,
    right: &DataChunk,
    layout: &RowLayout,
    position: usize,
    parameters: &[ScalarValue],
    context: EvalContext<'_>,
    answer: &mut Option<ScalarValue>,
) -> Result<bool, Error> {
    let physical_plan::ProbeKind::RowTest { comparison, any, .. } = test else {
        return Err(Error::InvalidProgram);
    };
    let left = context.outer.ok_or(Error::MissingInput)?;
    let value = ColumnEvaluation::borrowed(&|slot, _| {
        if slot.0 < left.len() {
            left.value(slot.0)
        } else {
            Ok(right.value(layout, position, slot.0 - left.len())?)
        }
    }, parameters, context).value(comparison)?;
    // Both streamed and cached comparisons keep UNKNOWN until a
    // decisive TRUE for ANY or FALSE for ALL short-circuits the probe.
    match value.truth()? {
        values::Truth::Unknown => *answer = Some(ScalarValue::NULL),
        truth if (truth == values::Truth::True) == *any => {
            *answer = Some(ScalarValue::bigint(i64::from(*any)));
            return Ok(true);
        }
        _ => {}
    }
    Ok(false)
}

fn evaluate_probe<R: StatementReader>(
    probe: &physical_plan::ScalarProbe<R::Table, R::Index>,
    inputs: Inputs<'_>,
    local: Option<&apply::Slot>,
    reader: &R,
    control: ExecContext<'_>,
    context: EvalContext<'_>,
    memory: &MemoryBudget,
) -> Result<ScalarValue, R::Error> {
    inputs.constants.get_or_evaluate(probe, local, memory, || {
        // A cached result's own input is opened just once, even when
        // the enclosing correlated subtree is entered repeatedly.
        let single = apply::Constants::default();
        let inputs = if probe.scope == physical_plan::ProbeScope::Statement {
            Inputs { constants: &single, ..inputs }
        } else {
            inputs
        };
        execute_probe(probe, inputs, reader, control, context, memory)
    })
}

fn execute_probe<R: StatementReader>(
    probe: &physical_plan::ScalarProbe<R::Table, R::Index>,
    inputs: Inputs<'_>,
    reader: &R,
    control: ExecContext<'_>,
    context: EvalContext<'_>,
    memory: &MemoryBudget,
) -> Result<ScalarValue, R::Error> {
    use physical_plan::ProbeKind;
    let parameters = inputs.parameters;
    let mut result = None;
    let mut elements = Vec::new();
    let mut reservation = memory.reserve();
    instantiate(&probe.input, inputs.subquery(), reader, control, context, memory, &mut |inner| {
        let mut batch = DataChunk::default();
        if matches!(probe.kind, ProbeKind::Exists(_)) {
            result = Some(ScalarValue::bigint((inner(NonZeroUsize::MIN, &mut batch)? == PullResult::Data).into()));
            return Ok(());
        }
        let layout = &probe.input.output;
        while inner(NonZeroUsize::MIN, &mut batch)? == PullResult::Data {
            for position in batch.rows().iter(batch.physical_len()) {
                control.check()?;
                if matches!(probe.kind, ProbeKind::RowTest { .. }) {
                    if compare_probe_row(&probe.kind, &batch, layout, position, parameters, context, &mut result)? {
                        return Ok(());
                    }
                    continue;
                }
                // Cardinality depends on the presence of a second row.
                // Its fields never contribute to the result.
                if result.is_some() {
                    return Err(physical_expr::Error::SubqueryCardinality.into());
                }
                let value = if let ProbeKind::Row(types) = &probe.kind {
                    if types.len() != layout.len() {
                        return Err(physical_expr::Error::InvalidRow.into());
                    }
                    physical_expr::record::construct(batch.materializer(layout).and_then(|input| input.retain(position)).map_err(Error::from)?, types)?
                } else {
                    let slot = layout.len().checked_sub(1).ok_or(Error::InvalidRow)?;
                    batch.value(layout, position, slot).map_err(Error::from)?
                };
                if let ProbeKind::Array { element: ty, .. } = &probe.kind {
                    let element = if value.is_null() {
                        None
                    } else if let Some(member) = value.enum_member() {
                        Some(member.0.to_string())
                    } else {
                        let storage = ty.base_type().builtin().unwrap_or(sql_types::Oid::TEXT);
                        Some(physical_expr::array_item_text(&value, storage)?)
                    };
                    reservation.grow(std::mem::size_of::<Option<String>>() + element.as_ref().map_or(0, String::capacity))?;
                    elements.push(element);
                } else {
                    result = Some(value);
                }
            }
        }
        Ok(())
    })?;
    Ok(if let ProbeKind::RowTest{any,..}=probe.kind {
        result.unwrap_or_else(||ScalarValue::bigint(i64::from(!any)))
    } else if let ProbeKind::Array { element: ty, .. } = &probe.kind {
        let storage = if ty.array_element_oid().is_some() && !ty.oid().is_builtin() {
            sql_types::Oid::TEXT_ARRAY
        } else {
            ty.oid()
        };
        physical_expr::collect_array(elements, storage)?
    } else {
        result.unwrap_or(ScalarValue::NULL)
    })
}

fn function_rows(
    functions: &[physical_plan::RangeFunction],
    ordinality: bool,
    parameters: &[ScalarValue],
    eval: EvalContext<'_>,
    memory: &MemoryBudget,
) -> Result<physical_expr::SetRows, physical_expr::Error> {
    let outer = eval.outer.unwrap_or_default();
    open_function_rows(functions, ordinality, |_, function| {
        ColumnEvaluation::borrowed(&|slot, _| outer.value(slot.0), parameters, eval)
            .set(&function.expression, memory)
    })
}

fn open_function_rows(
    functions: &[physical_plan::RangeFunction],
    ordinality: bool,
    mut open: impl FnMut(usize, &physical_plan::RangeFunction) -> Result<physical_expr::SetRows, physical_expr::Error>,
) -> Result<physical_expr::SetRows, physical_expr::Error> {
    let rows: physical_expr::SetRows = if let [function] = functions {
        open(0, function)?
    } else {
        let mut streams = functions
            .iter()
            .enumerate()
            .map(|(i, function)| Ok((open(i, function)?.fuse(), function.width)))
            .collect::<Result<Vec<_>, physical_expr::Error>>()?;
        let width = functions.iter().map(|function| function.width).sum();
        Box::new(std::iter::from_fn(move || {
            let mut row = Vec::with_capacity(width);
            let mut emitted = false;
            for (stream, count) in &mut streams {
                match stream.next() {
                    Some(Ok(values)) if values.len() == *count => {
                        row.extend(values);
                        emitted = true;
                    }
                    Some(Ok(_)) => return Some(Err(physical_expr::Error::InvalidRow)),
                    Some(Err(error)) => return Some(Err(error)),
                    None => row.resize(row.len() + *count, ScalarValue::NULL),
                }
            }
            emitted.then_some(Ok(row))
        }))
    };
    if !ordinality {
        return Ok(rows);
    }
    Ok(Box::new((1_i64..).zip(rows).map(|(number, row)| {
        let mut row = row?;
        row.push(ScalarValue::bigint(number));
        Ok(row)
    })))
}

mod apply;
mod state;
mod source;
mod search;
pub use source::{OwnedScan, ResumableReader, ScanRows};
use state::OperatorState;

type Row = Vec<ScalarValue>;

struct Context<'a, R> {
    reader: &'a R,
    control: ExecContext<'a>,
    inputs: Inputs<'a>,
    eval: EvalContext<'a>,
    memory: &'a MemoryBudget,
}

mod portal;
pub use portal::QueryExecution;
