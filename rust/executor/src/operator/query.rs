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

use crate::operator::projection::ProjectionExt;
use std::num::NonZeroUsize;
use std::sync::atomic::{AtomicBool, Ordering};

use physical_plan::{IndexNestedLoopJoin, Operator, PhysicalPlan, PrimaryScan, ScanAccess};
use physical_expr::{Error, EvalContext};
use sql_types::RowLayout;
use values::{RowAccess, ScalarValue};

use crate::operator::memory::{row_bytes, MemoryBudget};
use physical_plan::IndexSearch;
use crate::operator::reader::{Invocation, LoopEnd};

#[derive(Clone, Copy)]
struct PartitionWorker<'a> {
    id: usize,
    count: usize,
    owners: &'a [Option<usize>],
}

impl<'a> Inputs<'a> {
    fn subquery(self) -> Self {
        Self { scan_slots: None, worker: None, ..self }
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

    fn primary_bounds<'key>(self, path: &PrimaryScan, values: &'key mut Vec<ScalarValue>) -> Result<Option<ScanBounds<'key>>, Error> {
        match path {
            PrimaryScan::Point(args) => crate::operator::access::point(args, self.parameters, values),
            PrimaryScan::Serial(selection) => crate::operator::access::resolve(*selection, self.parameters),
            PrimaryScan::ParallelRanges(ranges) => {
                let worker = self.worker.ok_or(Error::InvalidProgram)?;
                let range = crate::operator::parallel::worker_ranges(ranges, worker.count)
                    .nth(worker.id).ok_or(Error::InvalidProgram)?;
                Ok(Some(ScanBounds::PrimaryRange { first: *range.start(), last: *range.end() }))
            }
        }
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

    fn record<T, I>(&self, control: ExecContext<'_>, node: &Operator<T, I>) {
        if let (Some(metrics), Some(count)) = (control.metrics, self.rejected) {
            metrics.record_filter(node, count);
        }
    }
}

fn qualify<'a, R: StatementReader>(
    row: &[ScalarValue],
    condition: &physical_plan::JoinCondition<R::Table, R::Index>,
    inputs: Inputs<'_>,
    eval: EvalContext<'_>,
    reader: &R,
    control: ExecContext<'_>,
    memory: &'a MemoryBudget,
    state: &mut JoinState,
) -> Result<bool, R::Error> {
    let parameters = inputs.parameters;
    let parent = eval.outer.unwrap_or_default()
        .get(..condition.parent_width).ok_or(Error::MissingInput)?;
    let slots: Vec<std::cell::OnceCell<Result<ScalarValue, R::Error>>> =
        condition.on_probes.iter().map(|_| std::cell::OnceCell::new()).collect();
    let result = condition.predicates.matches_with_input(
        |slot, declaration| {
            if let Some(input) = parent.get(slot.0) {
                return Ok(input.view(declaration)?);
            }
            let local = slot.0 - parent.len();
            if let Some(input) = row.get(local) {
                return Ok(input.view(declaration)?);
            }
            let index = local - row.len();
            let cell = slots.get(index).ok_or(Error::MissingInput)?;
            let value = cell.get_or_init(|| {
                let probe = &condition.on_probes[index];
                let prefixed;
                let pair = if parent.is_empty() {
                    row
                } else {
                    prefixed = [parent, row].concat();
                    &prefixed
                };
                let context = EvalContext { outer: Some(pair), ..eval };
                evaluate_probe(probe, inputs.rescanned(&state.rescans), None, reader, control, context, memory)
            });
            Ok(value.as_ref().map_err(|_| Error::InvalidRow)?.view(declaration)?)
        },
        parameters,
        eval,
        &state.workspace,
    );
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

use crate::operator::sort::Sort;
use crate::operator::projection::filter;
use crate::operator::retrieval::{AnnScan, FulltextScan};
use crate::operator::{
    with_partitions, BatchSource, Cursor, ExecContext, IndexIo, IndexReader, PartitionReader, ReadInterruption, Scan,
    ScanBounds, StatementReader, WorkerIo,
};

pub(super) type Pull<'a, E> = dyn FnMut(NonZeroUsize) -> Result<Option<Vec<Vec<ScalarValue>>>, E> + 'a;
pub(super) type Run<'a, E> = dyn FnMut(&mut Pull<'_, E>) -> Result<(), E> + 'a;

pub(super) fn collect_rows<E: From<Error>>(
    max: NonZeroUsize,
    mut pull: impl FnMut(NonZeroUsize) -> Result<Option<Vec<Vec<ScalarValue>>>, E>,
) -> Result<Option<Vec<Vec<ScalarValue>>>, E> {
    let mut remaining = max.get();
    let mut rows = Vec::new();
    while let Some(request) = NonZeroUsize::new(remaining) {
        let Some(mut batch) = pull(request)? else { break };
        remaining = remaining.checked_sub(batch.len()).ok_or(Error::InvalidRow)?;
        if rows.is_empty() {
            rows = batch;
        } else {
            rows.append(&mut batch);
        }
    }
    Ok((!rows.is_empty()).then_some(rows))
}

pub(super) fn limited<E>(
    child: &mut Pull<'_, E>,
    remaining: &mut u64,
    max: NonZeroUsize,
) -> Result<Option<Vec<Vec<ScalarValue>>>, E> {
    let Some(request) = NonZeroUsize::new(usize::try_from(*remaining).unwrap_or(usize::MAX)) else {
        return Ok(None);
    };
    let rows = child(max.min(request))?;
    *remaining -= rows.as_ref().map_or(0, |batch| batch.len() as u64);
    Ok(rows)
}

// Pull skipped rows in bounded batches without counting them towards
// LIMIT or requesting any rows beyond the end of the requested range.
fn page<E>(
    child: &mut Pull<'_, E>,
    skip: &mut u64,
    remaining: &mut u64,
    max: NonZeroUsize,
) -> Result<Option<Vec<Vec<ScalarValue>>>, E> {
    while *skip != 0 {
        if limited(child, skip, max)?.is_none() {
            return Ok(None);
        }
    }
    limited(child, remaining, max)
}

pub(super) fn send_rows<E>(
    mut source: impl BatchSource<Row = Vec<ScalarValue>, Error = E>,
    run: &mut Run<'_, E>,
) -> Result<(), E> {
    run(&mut |max| source.next_batch(max))
}

mod batch;
mod product;
pub use batch::{QueryBatches, RowBatch};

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
    let ordered = crate::operator::projection::needs_row_order(&plan.root);
    let slots = crate::operator::projection::scan_slots(&plan.root);
    let inputs = Inputs { parameters, worker: None, scan_slots: slots.as_deref(), constants: &apply::Constants::default() };
    if let Some(product) = product::Product::bind(&plan.root) {
        let ctx = Context { inputs, reader, control, eval, memory: &memory };
        return product.open(ctx, &mut |source, first_pass| {
            consume(QueryBatches::product(&plan.output, source, control, ordered, first_pass))
        });
    }
    instantiate(
        &plan.root,
        inputs,
        reader,
        control,
        eval,
        &memory,
        &mut |root| consume(QueryBatches::new(&plan.output, root, control, ordered)),
    )
}

#[derive(Clone, Copy)]
struct Inputs<'a> {
    worker: Option<PartitionWorker<'a>>,
    parameters: &'a [ScalarValue],
    scan_slots: Option<&'a [usize]>,
    constants: &'a apply::Constants,
}

fn instantiate<R: StatementReader>(
    node: &Operator<R::Table, R::Index>,
    inputs: Inputs<'_>,
    reader: &R,
    control: ExecContext<'_>,
    eval: EvalContext<'_>,
    memory: &MemoryBudget,
    run: &mut Run<'_, R::Error>,
) -> Result<(), R::Error> {
    OperatorState::run(node, Context { inputs, reader, control, eval, memory }, run)
}

fn instantiate_scoped<R: StatementReader>(
    node: &Operator<R::Table, R::Index>,
    inputs: Inputs<'_>,
    reader: &R,
    control: ExecContext<'_>,
    eval: EvalContext<'_>,
    memory: &MemoryBudget,
    run: &mut Run<'_, R::Error>,
) -> Result<(), R::Error> {
    if let Some(product) = product::Product::bind(node) {
        let ctx = Context { inputs, reader, control, eval, memory };
        return product.open(ctx, &mut |source, _| run(&mut |max| {
            let mut rows = Vec::new();
            Ok(source(max, Some(&mut rows))?.map(|_| rows))
        }));
    }
    let Some(metrics) = control.metrics else {
        return instantiate_node(node, inputs, reader, control, eval, memory, run);
    };
    instantiate_node(node, inputs, reader, control, eval, memory, &mut |pull| {
        measure(node, metrics, pull, run)
    })
}

// Parallel ranges open their own scan source instead of going through
// instantiate. Record one sample per participating cursor in both paths.
pub(super) fn measure<T, I, E>(
    node: &Operator<T, I>,
    metrics: &crate::operator::PlanMetrics,
    pull: &mut Pull<'_, E>,
    run: &mut Run<'_, E>,
) -> Result<(), E> {
    let mut sample = Invocation::new(metrics, node);
    run(&mut |max| sample.pull(|| pull(max), Vec::len))
}

// Bare table scans have the Append output layout. Preserve the parent's
// selected slots and keep a single live cursor, even when some children
// have an exclusive owner and others are split among workers.
fn append_scans<R: StatementReader>(
    children: &[Operator<R::Table, R::Index>],
    inputs: Inputs<'_>,
    reader: &R,
    control: ExecContext<'_>,
    memory: &MemoryBudget,
    run: &mut Run<'_, R::Error>,
) -> Result<(), R::Error> {
    // A cursor borrows its storage. Allocate stable slots, then prepare
    // each selected branch only when the consumer requests its first row.
    let mut held = memory.reserve();
    held.grow(children.len().saturating_mul(size_of::<Option<R::Storage>>()))?;
    let mut storage = Vec::new();
    storage.resize_with(children.len(), || None);
    let mut branches = children.iter().enumerate().zip(&mut storage);
    let mut active: Option<(R::Cursor<'_>, &RowLayout, Option<Invocation<'_, R::Table, R::Index>>)> = None;
    send_rows(Scan(|| loop {
        control.check()?;
        if let Some((cursor, layout, sample)) = &mut active {
            if let Some(row) = Invocation::row(sample, || cursor.advance())? {
                return Ok(Some(row.into_row_values(layout).map_err(Error::from)?));
            }
            active = None;
        }
        let Some(((index, child), slot)) = branches.next() else { return Ok(None) };
        let Some(branch) = inputs.append_child(index)? else { continue };
        let Operator::Scan { table, access: ScanAccess::Table(path) } = child else {
            return Err(Error::InvalidProgram.into());
        };
        let mut key = Vec::new();
        let Some(bounds) = branch.primary_bounds(path, &mut key)? else {
            if let Some(metrics) = control.metrics { metrics.record(child, 0, LoopEnd::Exhausted); }
            continue;
        };
        let store: &R::Storage = slot.insert(match branch.scan_slots {
            Some(slots) => reader.prepare_selected(table, slots)?,
            None => reader.prepare(table)?,
        });
        let sample = control.metrics.map(|metrics| Invocation::new(metrics, child));
        let cursor = match control.io_owner(child) {
            Some(owner) => reader.measured_scan(store, bounds, owner)?,
            None => reader.scan(store, bounds)?,
        };
        active = Some((cursor, R::layout(store), sample));
    }), run)
}

fn instantiate_node<R: StatementReader>(
    node: &Operator<R::Table, R::Index>,
    inputs: Inputs<'_>,
    reader: &R,
    control: ExecContext<'_>,
    eval: EvalContext<'_>,
    memory: &MemoryBudget,
    run: &mut Run<'_, R::Error>,
) -> Result<(), R::Error> {
    // No arm of an ordered merge can contribute more than the requested
    // number of rows. Filters and grouping still need the entire input.
    let control = match node {
        Operator::Projection { .. } | Operator::MergeAppend { .. } | Operator::Sort { .. } => control,
        Operator::Limit { count, offset, .. } =>
            control.with_sort_bound(count.checked_add(*offset).and_then(|n| n.try_into().ok())),
        _ => control.with_sort_bound(None),
    };
    let params = inputs.parameters;
    let check = || control.check().map_err(R::Error::from);
    if let Operator::Aggregate { input, keys, sets, expressions, hashed: false, .. } = node {
        let count_rows = match expressions.as_slice() {
            [physical_plan::AggregateExpr::CountAll] => true,
            [physical_plan::AggregateExpr::Call(call)] => call.is_row_count() && !call.is_partial(),
            _ => false,
        };
        if keys.is_empty() && sets.is_empty() && count_rows {
            if let Some(product) = product::Product::bind(input) {
                let ctx = Context { inputs, reader, control, eval, memory };
                return product.open(ctx, &mut |source, _| {
                    let mut pending = true;
                    run(&mut |_| {
                        if !std::mem::take(&mut pending) { return Ok(None); }
                        Ok(Some(vec![vec![ScalarValue::bigint(product::drain(source)?)]]))
                    })
                });
            }
        }
    }
    // Do not read beyond a directly enclosing LIMIT. Filters, ordering and
    // DISTINCT between the nodes must see the complete input.
    let (append, mut remaining, mut skip) = match node {
        Operator::Limit { input, count, offset } if *count != 0 => (&**input, *count, *offset),
        _ => (node, u64::MAX, 0),
    };
    if let Operator::Append { children } | Operator::ValueRows { children } = append {
        let (offset, count) = (skip, remaining);
        let mut dispatch = |run: &mut Run<'_, R::Error>| {
            let values = matches!(append, Operator::ValueRows { .. });
            if !values && children.iter().all(|child| matches!(child,
                Operator::Scan { access: ScanAccess::Table(path), .. }
                    if matches!(path, PrimaryScan::Serial(_)) || inputs.worker.is_some()))
            {
                return append_scans(children, inputs, reader, control, memory, &mut |pull| {
                    run(&mut |max| page(pull, &mut skip, &mut remaining, max))
                });
            }
            // A resumable arm can return a short batch without running its
            // sibling or evaluating later rows of its own projection.
            if !values && inputs.worker.is_none() {
                let mut state = OperatorState::start(append, memory);
                if !state.has_scoped_input() {
                    let ctx = Context { inputs, reader, control, eval, memory };
                    let mut measurements = control.metrics.map(state::Measurements::new);
                    // The enclosing invocation already measures Append itself.
                    let mut pull = |max| state.pull(append, &ctx, &mut measurements, &mut None, max);
                    return run(&mut |max| page(&mut pull, &mut skip, &mut remaining, max));
                }
            }
            // Workers and scoped subplans must release their borrowed cursor
            // inside the branch. Charge unread rows until they are delivered.
            let mut children = children.iter().enumerate();
            let mut rows = Vec::<Row>::new().into_iter();
            let mut reservation = memory.reserve();
            run(&mut |max| loop {
                if !rows.as_slice().is_empty() {
                    let batch = rows.by_ref().take(max.get()).collect::<Vec<_>>();
                    for row in &batch {
                        reservation.release(row_bytes(row));
                    }
                    return Ok(Some(batch));
                }
                if remaining == 0 {
                    return Ok(None);
                }
                let Some((index, child)) = children.next() else { return Ok(None) };
                let Some(mut branch) = inputs.append_child(index)? else { continue };
                drop(std::mem::take(&mut rows));
                reservation.resize(0)?;
                let mut buffer = Vec::new();
                let selected;
                if values || !matches!(child, Operator::Scan { access: ScanAccess::Table(_), .. }) {
                    selected = crate::operator::projection::scan_slots(child);
                    branch.scan_slots = selected.as_deref();
                }
                instantiate(child, branch, reader, control, eval, memory, &mut |source| {
                    let request = if crate::operator::projection::needs_row_order(child) {
                        NonZeroUsize::MIN
                    } else {
                        NonZeroUsize::new(64).unwrap()
                    };
                    while let Some(batch) = page(source, &mut skip, &mut remaining, request)? {
                        check()?;
                        for row in batch {
                            if values && !buffer.is_empty() { return Err(Error::InvalidProgram.into()); }
                            reservation.reserve_slot(&mut buffer)?;
                            reservation.grow(row_bytes(&row))?;
                            buffer.push(row);
                        }
                    }
                    Ok(())
                })?;
                rows = buffer.into_iter();
            })
        };
        // The fused limit bypasses instantiate(append). The page counters
        // include skipped rows, even when the requested offset exceeds EOF.
        let Some(metrics) = control.metrics.filter(|_| !std::ptr::eq(append, node)) else {
            return dispatch(run);
        };
        let mut end = None;
        let result = dispatch(&mut |pull| run(&mut |max| {
            let batch = pull(max);
            end = Some(match &batch {
                Err(_) => LoopEnd::Failed,
                Ok(None) => LoopEnd::Exhausted,
                Ok(Some(_)) => LoopEnd::Stopped,
            });
            batch
        }));
        if let Some(end) = end {
            // A LIMIT-generated EOF does not mean Append reached EOF.
            let end = match end {
                LoopEnd::Exhausted if remaining == 0 => LoopEnd::Stopped,
                other => other,
            };
            metrics.record(append, (offset - skip).saturating_add(count - remaining), end);
        }
        return result;
    }
    match node {
        Operator::ScalarApply { .. } | Operator::BindOuter { .. }
        | Operator::OneRow | Operator::Values { .. } | Operator::ScalarSubquery { .. }
        | Operator::Filter { .. } | Operator::Projection { .. } | Operator::Limit { .. }
            => unreachable!("streaming operator handled by OperatorState"),
        Operator::Recursive { input, lookup, traversal, joined, distinct, predicates, expressions, parent_width } => {
            if eval.outer.unwrap_or_default().len() != *parent_width {
                return Err(Error::MissingInput.into());
            }
            instantiate(input, inputs.subquery(), reader, control, eval, memory, &mut |child| {
                let mut stats = control.metrics.map(|_| crate::operator::RecursiveStats::default());
                recursive::iterate(child, reader, *lookup, traversal.as_deref(), joined.as_ref(),
                    *distinct, predicates, expressions, params, eval, memory, &check, stats.as_mut(),
                    control.io_owner(node), run)?;
                if let (Some(metrics), Some(sample)) = (control.metrics, stats) {
                    metrics.record_recursive(node, sample);
                }
                Ok(())
            })
        }
        Operator::Sample { input, block, percent, seed } => {
            let mut sample = sample::Sample::new(*block,percent,seed.as_deref(),params,eval)?;
            if sample.empty() {return run(&mut |_| Ok(None));}
            instantiate(input, inputs.subquery(), reader, control, eval, memory, &mut |child| {
                run(&mut |max| collect_rows(max, |request| {
                    let Some(batch) = child(request)? else {return Ok(None)};
                    let mut kept = Vec::new();
                    for row in batch {
                        check()?;
                        if sample.keep()? { kept.push(row); }
                    }
                    Ok(Some(kept))
                }))
            })
        }
        Operator::FunctionScan { input, functions, ordinality, .. } => {
            let mut reserved = memory.reserve();
            let mut rows = if let Some(input) = input {
                let mut result = None;
                instantiate(input, inputs, reader, control, eval, memory, &mut |child| {
                    let args = child(NonZeroUsize::MIN)?.and_then(|mut rows| rows.pop())
                        .ok_or(Error::MissingInput)?;
                    let context = EvalContext {
                        outer: Some(&args),
                        ..eval
                    };
                    result = Some(function_rows(
                        functions,
                        *ordinality,
                        params,
                        context,
                        &mut reserved,
                    )?);
                    Ok(())
                })?;
                result.ok_or(Error::MissingInput)?
            } else {
                function_rows(functions, *ordinality, params, eval, &mut reserved)?
            };
            send_rows(
                Scan(|| {
                    check()?;
                    Ok(rows.next().transpose()?)
                }),
                run,
            )
        }
        Operator::Append { .. } | Operator::ValueRows { .. } => unreachable!(),
        Operator::MergeAppend { children, keys, input_layout } => {
            let layout = crate::operator::groups::comparison_layout(input_layout, keys, eval)?;
            let bound = physical_plan::SortKey::bind_all(keys, &layout)?;
            let lhs = crate::operator::projection::scan_slots(&children[0]);
            let rhs = crate::operator::projection::scan_slots(&children[1]);
            let left_inputs = Inputs { scan_slots: lhs.as_deref(), ..inputs.subquery() };
            let right_inputs = Inputs { scan_slots: rhs.as_deref(), ..inputs.subquery() };
            instantiate(&children[0], left_inputs, reader, control, eval, memory, &mut |left| {
                instantiate(&children[1], right_inputs, reader, control, eval, memory, &mut |right| {
                    crate::operator::sort::merge(left, right, &bound, memory, &check, run)
                })
            })
        }
        Operator::ProjectSet { input, targets } => {
            instantiate(input, inputs, reader, control, eval, memory, &mut |child| {
                let mut active: Option<project_set::Expansion> = None;
                send_rows(Scan(|| loop {
                    check()?;
                    if let Some(expansion) = &mut active {
                        if let Some(row) = expansion.advance(targets, params, eval)? {
                            return Ok(Some(row));
                        }
                    }
                    let Some(mut batch) = child(NonZeroUsize::MIN)? else {
                        return Ok(None);
                    };
                    let row = batch.pop().ok_or(Error::MissingInput)?;
                    active = Some(project_set::Expansion::new(row, targets, params, eval)?);
                }), run)
            })
        }
        Operator::Images { rows } => {
            let mut rows = rows.iter();
            send_rows(Scan(|| {
                check()?;
                Ok(rows.next().cloned())
            }), run)
        }
        Operator::Join { outer, inner:physical_plan::Inner::Query(build),
            method:physical_plan::JoinMethod::CountedHash{probe}, .. } => {
            instantiate(&build.root, inputs, reader, control, eval, memory, &mut |keys| {
                let counts=crate::operator::full_hash::Counts::build(keys,control,memory,node)?;
                let context = Context { inputs, reader, control, eval, memory };
                counted_probe_input(outer, context, &mut |rows| counts.probe(rows, *probe, control, run))
            })
        }
        Operator::Join { outer, inner, method, condition } => {
            let mut state = JoinState::new(condition, control);
            instantiate(outer, inputs, reader, control, eval, memory, &mut |child| {
                use physical_plan::{Inner, InnerReuse, JoinMethod, JoinOutput};
                let record_build = |stored: usize| {
                    if let Some(metrics) = control.metrics {
                        metrics.record_build(node, stored as u64, Some(stored));
                    }
                };
                if condition.reuse == InnerReuse::ScalarHash {
                    let (Inner::Query(plan), JoinMethod::HashPairs { keys, widths, build_left: false }) =
                        (inner, method) else { return Err(Error::InvalidProgram.into()) };
                    // Stream into one bounded hash table. No probe row has
                    // been consumed if the speculative build runs out of space.
                    let (build, exhausted) = memory.for_inner_build();
                    let mut table = None;
                    let result = instantiate(&plan.root, inputs.subquery(), reader, control, eval, &build, &mut |right| {
                        table = Some(crate::operator::full_hash::ProbeState::build(
                            || match right(NonZeroUsize::MIN)? {
                                Some(mut rows) if rows.len() == 1 => Ok::<_, R::Error>(rows.pop()),
                                None => Ok(None),
                                _ => Err(Error::InvalidRow.into()),
                            }, keys, false, control, &build,
                        )?);
                        Ok(())
                    });
                    if let Err(error) = result {
                        if !exhausted.load(Ordering::Relaxed) { return Err(error); }
                        control.check()?;
                        let mut active = crate::operator::nested_loop::JoinState::new(memory);
                        let ctx = Context { reader, inputs: inputs.subquery(), control, eval, memory };
                        let mut measurements = control.metrics.map(state::Measurements::new);
                        record_build(0);
                        return run(&mut |max| active.pull_with(
                            child, None, None,
                            |_, _| Ok(OperatorState::start(&plan.root, memory)),
                            |inner, _, limit| inner.next(&plan.root, &ctx, &mut measurements, &mut None, limit),
                            JoinOutput::Matches,
                            |row| {
                                let (left, right) = row.split_at(widths.0);
                                Ok(crate::operator::full_hash::equal_keys(left, right, keys)?)
                            },
                            max,
                        ));
                    }
                    let mut table = table.ok_or(Error::InvalidProgram)?;
                    record_build(table.start_probing(memory));
                    return run(&mut |limit| table.pull(
                        || match child(NonZeroUsize::MIN)? {
                            Some(mut rows) if rows.len() == 1 => Ok::<_, R::Error>(rows.pop()),
                            None => Ok(None),
                            _ => Err(Error::InvalidRow.into()),
                        }, keys, *widths, false, JoinOutput::Matches, false, false,
                        control, limit, |_| Ok(true),
                    ));
                }
                // Read a projected hash input once, transferring each row
                // directly to the join instead of materializing a second copy.
                if let (
                    Inner::Query(plan), JoinMethod::HashPairs { keys, widths, build_left },
                    InnerReuse::Scan, JoinOutput::PreserveLeft { .. }, Some(_),
                ) = (inner, method, condition.reuse, condition.output, condition.left_nulls) {
                    if *widths == (1, 1) && plan.output.len() == 1
                        && matches!(&plan.root, Operator::Projection { input, .. }
                            if matches!(input.as_ref(), Operator::Scan { .. })) {
                        return instantiate(&plan.root, inputs.subquery(), reader, control, eval, memory, &mut |input| {
                            crate::operator::full_hash::execute(child, || {
                                let Some(mut batch) = input(NonZeroUsize::MIN)? else {
                                    return Ok(None);
                                };
                                if batch.len() != 1 {
                                    return Err(Error::InvalidRow.into());
                                }
                                let row = batch.pop().ok_or(Error::InvalidRow)?;
                                let row = values::Row::new(&plan.output, row).map_err(Error::from)?;
                                Ok(Some(row.into_values()))
                            }, keys, *widths, *build_left, condition.output, true, false,
                            record_build, control, memory, run,
                            |row| qualify(row, condition, inputs, eval, reader, control, memory, &mut state))
                        });
                    }
                }
                // Preparing a subquery normally executes it. A proven-empty
                // inner needs its row layout only, even for volatile projections.
                let build;
                let storage = match (inner, condition.reuse) {
                    (Inner::Query(plan), InnerReuse::EagerAggregate) => {
                        let JoinMethod::Hash { outer, .. } = method else { return Err(Error::InvalidProgram.into()) };
                        let [key] = outer.as_slice() else { return Err(Error::InvalidProgram.into()) };
                        let exhausted;
                        (build, exhausted) = memory.for_inner_build();
                        match inner::materialize(plan, inputs, reader, control, eval, &build) {
                            Ok(rows) => rows,
                            // No probe has been consumed and the partial build
                            // was discarded. Retry only its own budget failure.
                            Err(_) if exhausted.load(Ordering::Relaxed) => {
                                control.check()?;
                                return eager::rescan(plan, *key, child, reader, control, memory, run);
                            }
                            Err(error) => return Err(error),
                        }
                    }
                    (physical_plan::Inner::Query(plan), InnerReuse::Empty) => inner::Prepared::Rows {
                        layout: &plan.output, values: Vec::new(), _memory: memory.reserve(),
                    },
                    (physical_plan::Inner::Query(plan), _) if condition.left_nulls.is_some() => {
                        inner::materialize(plan, inputs, reader, control, eval, memory)?
                    }
                    _ => inner::prepare(inner, inputs, reader, control, eval, memory, node)?,
                };
                // Delay filtered products and parameterized hash builds until
                // a probe survives. The nested loop replays this first row.
                let mut first = None;
                let filtered = matches!(condition.reuse, InnerReuse::Filtered { .. })
                    && matches!(method, JoinMethod::NestedLoop { probe: None });
                if (filtered || matches!(method, JoinMethod::ParameterizedHash { .. }))
                    && condition.output == JoinOutput::Matches && condition.left_nulls.is_none()
                {
                    first = child(NonZeroUsize::MIN)?;
                    if first.is_none() {
                        if let Some(metrics) = control.metrics {
                            metrics.record_probes(node, crate::operator::ProbeStats::default());
                        }
                        return run(&mut |_| Ok(None));
                    }
                }
                let mut rejected = control.metrics.map(|_| 0u64);
                let reusable = !matches!(inner, physical_plan::Inner::Table(table) if !reader.cacheable(table));
                let storage = match condition.reuse {
                    InnerReuse::Materialize | InnerReuse::Filtered { .. } if !reusable => storage,
                    InnerReuse::Filtered { outer_width } => {
                        storage.reuse(reader, InnerReuse::Materialize, control, memory, |row| {
                            for predicate in &condition.predicates {
                                let value = predicate.evaluate_with_borrowed_input(
                                    |slot, ty| {
                                        let index = slot.0.checked_sub(outer_width).ok_or(Error::MissingInput)?;
                                        Ok(row.get(index).ok_or(Error::MissingInput)?.view(ty)?)
                                    }, params, eval,
                                )?;
                                if value.truth()? != values::Truth::True {
                                    if let Some(count) = &mut rejected { *count += 1; }
                                    return Ok(false);
                                }
                            }
                            Ok(true)
                        })?
                    }
                    reuse => storage.reuse(reader, reuse, control, memory, |_| Ok(true))?,
                };
                let prefiltered = matches!(condition.reuse, InnerReuse::Filtered { .. })
                    && matches!(storage, inner::Prepared::Buffered { .. });
                let (storage, probe) = match method {
                    JoinMethod::NestedLoop { probe } => (storage, *probe),
                    JoinMethod::PartitionLoop { .. } => (storage, None),
                    JoinMethod::Hash { .. } | JoinMethod::ParameterizedHash { .. } if !reusable => (storage, None),
                    JoinMethod::Hash { outer, inner } =>
                        (storage.with_lookup(reader, outer, inner::LookupKey::Column(*inner), control, memory, node)?, None),
                    JoinMethod::ParameterizedHash { outer, inner } => {
                        let key = inner::LookupKey::Expression(inner, eval);
                        (storage.with_lookup(reader, std::slice::from_ref(outer), key, control, memory, node)?, None)
                    }
                    JoinMethod::HashPairs { keys, widths, .. } | JoinMethod::HashRightSemi { keys, widths } => {
                        let build_left = matches!(method,JoinMethod::HashPairs{build_left:true,..});
                        // A semi join emits the hashed candidate row only on its first match.
                        let semi = matches!(method,JoinMethod::HashRightSemi{..})
                            || build_left && condition.output == physical_plan::JoinOutput::Semi;
                        let layout = storage.layout::<R>();
                        let mut cursor = storage.scan(reader, ScanBounds::Full, None)?;
                        // A direct table on the probe side has no instantiated
                        // child. Count cursor reads, including a first empty read.
                        let mut probe = control.metrics.filter(|_| build_left)
                            .map(|_| crate::operator::ProbeStats::default());
                        crate::operator::full_hash::execute(child, || {
                            let row = cursor.advance()?;
                            if let Some(stats) = &mut probe {
                                stats.loops = 1;
                                stats.rows += u64::from(row.is_some());
                            }
                            row.map(|row| row.into_row_values(layout)
                                .map_err(|e| R::Error::from(Error::from(e)))).transpose()
                        }, keys, *widths, build_left, condition.output, condition.left_nulls.is_some(), semi,
                        record_build, control, memory, run,
                        |row| qualify(row, condition, inputs, eval, reader, control, memory, &mut state))?;
                        if let (Some(metrics), Some(probe)) = (control.metrics, probe) {
                            metrics.record_probes(node, probe);
                        }
                        return Ok(());
                    }
                    JoinMethod::RecordHash { outer, inner } =>
                        (storage.with_record_lookup::<R>(outer, *inner, control)?, None),
                    JoinMethod::CountedHash { .. } => return Err(Error::InvalidProgram.into()),
                    JoinMethod::MergeRightAnti { .. } | JoinMethod::ConstantFull { .. }
                    | JoinMethod::Merge { .. } | JoinMethod::RecordMerge { .. }
                    | JoinMethod::MergeUsing { .. } | JoinMethod::MergeFromRight { .. }
                    | JoinMethod::MergeDescending { .. } | JoinMethod::OrderedFull { .. } => {
                        let layout = storage.layout::<R>();
                        let mut cursor = storage.scan(reader, ScanBounds::Full, None)?;
                        let mut reads = control.metrics.map(|_| crate::operator::ProbeStats::default());
                        let next = || {
                            let row = cursor.advance()?;
                            if let Some(stats) = &mut reads {
                                stats.loops = 1;
                                stats.rows += u64::from(row.is_some());
                            }
                            row.map(|row| row.into_row_values(layout)
                                .map_err(|e| R::Error::from(Error::from(e)))).transpose()
                        };
                        if let JoinMethod::MergeRightAnti { exclusion, candidate } = method {
                            crate::operator::merge_join::right_anti(child, next, *exclusion, *candidate, control, run)?;
                        } else {
                            let mut merge_inputs = control.metrics.map(|_| Default::default());
                            crate::operator::merge_join::execute(
                                child, next, method, merge_inputs.as_mut(), control, memory, run,
                                condition.output, condition.left_nulls,
                                |row| qualify(row, condition, inputs, eval, reader, control, memory, &mut state),
                            )?;
                            if let (Some(metrics), Some(inputs)) = (control.metrics, merge_inputs) {
                                metrics.record_merge(node, inputs);
                            }
                        }
                        if let (Some(metrics), Some(reads)) = (control.metrics, reads) {
                            metrics.record_probes(node, reads);
                        }
                        return Ok(());
                    }
                };
                let layout = storage.layout::<R>();
                if let Some(width) = condition.left_nulls {
                    let mut cursor = storage.scan(reader, ScanBounds::Full, None)?;
                    let null_width = match condition.output {
                        physical_plan::JoinOutput::PreserveLeft { null_width } => Some(null_width),
                        physical_plan::JoinOutput::Matches => None,
                        physical_plan::JoinOutput::Anti | physical_plan::JoinOutput::Semi => return Err(R::invalid_row()),
                    };
                    let mut counts = control.metrics.map(|_| Default::default());
                    crate::operator::nested_loop::preserve_right(child, || {
                        control.check()?;
                        cursor.advance()?.map(|row| {
                            row.into_row_values(layout).map_err(|e| R::Error::from(Error::from(e)))
                        }).transpose()
                    }, memory, run, counts.as_mut(), width, null_width, |row| {
                        control.check()?;
                        qualify(row, condition, inputs, eval, reader, control, memory, &mut state)
                    })?;
                    if let (Some(metrics), Some((stored, reads))) = (control.metrics, counts) {
                        metrics.record_build(node, stored as u64, Some(stored));
                        metrics.record_probes(node, reads);
                    }
                    return Ok(());
                }
                let measure = control.metrics.filter(|_| matches!(method,
                    JoinMethod::NestedLoop { .. } | JoinMethod::PartitionLoop { .. }));
                let mut probes = measure.map(|_| crate::operator::ProbeStats::default());
                crate::operator::nested_loop::join_where(
                    &mut |max| match first.take() {
                        Some(batch) => Ok(Some(batch)),
                        None => child(max),
                    },
                    probe,
                    probes.as_mut(),
                    |left, key| {
                        let bounds = match key {
                            None => inner::partition_bounds(method, left)?,
                            Some(key) => ScanBounds::PrimaryKey(
                                key.as_i64().ok().flatten().ok_or_else(R::invalid_row)?,
                            ),
                        };
                        let mut cursor = storage.scan(reader, bounds, Some((left, params, eval)))?;
                        Ok(Scan(move || {
                            control.check()?;
                            cursor
                                .advance()?
                                .map(|row| {
                                    row.into_row_values(layout).map_err(|e| R::Error::from(Error::from(e)))
                                })
                                .transpose()
                        }))
                    },
                    memory,
                    run,
                    condition.output,
                    |row| if prefiltered { Ok(true) } else {
                        qualify(row, condition, inputs, eval, reader, control, memory, &mut state)
                    },
                )?;
                if let (Some(metrics), Some(probes)) = (measure, probes) {
                    metrics.record_probes(node, probes);
                    if matches!(condition.reuse, InnerReuse::Materialize | InnerReuse::Filtered { .. })
                        && matches!(inner, physical_plan::Inner::Table(_)) {
                        match storage {
                            inner::Prepared::Buffered { ref values, .. } => {
                                let rows = values.len() as u64 + rejected.unwrap_or_default();
                                metrics.record_build(node, rows, Some(values.len()));
                            }
                            inner::Prepared::Table(..) => metrics.record_build(node, 0, None),
                            _ => {}
                        }
                    }
                }
                Ok(())
            })?;
            state.record(control, node);
            Ok(())
        }
        Operator::SubqueryFilter { outer, inner, predicates, test, materialize } => {
            use physical_plan::SubqueryTest;
            instantiate(outer, inputs, reader, control, eval, memory, &mut |child| {
                let prepare = || inner::prepare(inner, inputs, reader, control, eval, memory, node);
                // A table handle can be reopened. Independent queries either
                // supply one saved result or are executed afresh at each probe.
                let buffer = *materialize && matches!(inner, physical_plan::Inner::Table(table) if reader.cacheable(table));
                let rescan = !*materialize && matches!(inner, physical_plan::Inner::Query(_));
                // The planner opts in only for a repeatable single-column key
                // query. Ordinary independent queries retain their materialization.
                let mut stream = match (inner, test) {
                    (physical_plan::Inner::Query(plan), SubqueryTest::Quantified {
                        any: true, membership: Some((slot, physical_expr::InputSlot(0))),
                        text: None, numeric_probe: None, pair: None, ..
                    }) if rescan && predicates.is_empty() && plan.output.len() == 1 =>
                        Some((*slot, plan, inner::QueryKeys::Unbuilt)),
                    _ => None,
                };
                // Building a key set, reading a saved batch, and probing
                // after a failed build are separate physical operations.
                let mut build_rows = control.metrics.map(|_| 0u64);
                let report_build = |read: Option<u64>, kept| {
                    if let (Some(metrics), Some(rows)) = (control.metrics, read) {
                        metrics.record_build(node, rows, kept);
                    }
                };
                let mut probes = control.metrics.map(|_| crate::operator::ProbeStats::default());
                let mut removed = control.metrics.map(|_| 0u64);
                let mut membership = match test {
                    SubqueryTest::Exists { membership, .. } | SubqueryTest::Quantified { membership, .. } => {
                        *membership
                    }
                };
                let mut pair = match test {
                    SubqueryTest::Quantified { pair, .. } => *pair,
                    _ => None,
                };
                let mut numeric_probe = match test {
                    SubqueryTest::Quantified { numeric_probe, .. } => numeric_probe.as_ref(),
                    _ => None,
                };
                let mut numeric_keys = None;
                let mut text = match test {
                    SubqueryTest::Quantified { text: Some(probe), .. } if probe.hashed() => Some(probe),
                    _ => None,
                };
                let mut text_keys = None;
                let reusable = !matches!(inner, physical_plan::Inner::Table(table) if !reader.cacheable(table));
                if !reusable {
                    membership = None;
                    pair = None;
                    numeric_probe = None;
                    text = None;
                }
                let shared = if rescan { None } else { Some(match test {
                    SubqueryTest::Quantified { .. } if buffer =>
                        prepare()?.reuse(reader, physical_plan::InnerReuse::Materialize, control, memory, |_| {
                            if let Some(read) = &mut build_rows { *read += 1; }
                            Ok(true)
                        })?,
                    SubqueryTest::Exists { membership: None, local, outer_width, .. }
                        if buffer => {
                            prepare()?.reuse(reader, physical_plan::InnerReuse::Materialize, control, memory, |row| {
                                if let Some(read) = &mut build_rows { *read += 1; }
                                for &i in local {
                                    let value = predicates[i].evaluate_with_borrowed_input(
                                        |slot, declaration| {
                                            let index = slot.0.checked_sub(*outer_width).ok_or(Error::MissingInput)?;
                                            Ok(row.get(index).ok_or(Error::MissingInput)?.view(declaration)?)
                                        }, params, eval,
                                    )?;
                                    if value.truth()? != values::Truth::True { return Ok(false); }
                                }
                                Ok(true)
                            })?
                    }
                    _ => prepare()?,
                }) };
                // Hash builds operate on a single input, even if the memory
                // budget later forces a fallback to probing it directly.
                let build = || shared.as_ref().ok_or_else(R::invalid_row);
                if buffer {
                    let kept = match &shared {
                        Some(inner::Prepared::Buffered { values, .. }) => Some(values.len()),
                        _ => None,
                    };
                    report_build(build_rows, kept);
                }
                let mut keys = None;
                let mut decision = None;
                let mut pair_keys = None;
                run(&mut |max| {
                    collect_rows(max, |request| {
                        let request = if reusable { request } else { NonZeroUsize::MIN };
                        let Some(batch) = child(request)? else { return Ok(None) };
                        let candidates = batch.len();
                        let mut selected = Vec::new();
                        for left in batch {
                            if let Some((slot, plan, keys)) = &mut stream {
                                let Some(key) = left.get(slot.0).ok_or(Error::MissingInput)?
                                    .as_i64().map_err(Error::from)? else { continue };
                                let context = Context { inputs, reader, control, eval, memory };
                                if keys.contains(key, plan, node, context)? {
                                    selected.push(left);
                                }
                                continue;
                            }
                            if let Some((expr, slot)) = numeric_probe.take() {
                                let storage = build()?;
                                let layout = storage.layout::<R>();
                                let ty = &layout.column(slot.0).ok_or_else(R::invalid_row)?.sql_type;
                                numeric_keys = storage.numeric_keys(reader, *slot, ty, control, memory, build_rows.as_mut())?
                                    .map(|set| (expr, set));
                                report_build(build_rows, numeric_keys.as_ref().map(|(_, set)| set.len()));
                            }
                            if let Some((expr, set)) = &numeric_keys {
                                let negative = matches!(test, SubqueryTest::Quantified { any: false, .. });
                                let accept = if set.is_empty() {
                                    // The empty set decides ANY/ALL without evaluating the key.
                                    negative
                                } else {
                                    let value = expr.evaluate_with_values(&left, params, eval)?;
                                    let key = if expr.result_type().is_floating() {
                                        value.as_float().map_err(Error::from)?.map(inner::float_key)
                                    } else {
                                        value.as_i64().map_err(Error::from)?
                                    };
                                    if negative { set.excludes(key) } else { key.is_some_and(|k| set.contains(k)) }
                                };
                                if accept { selected.push(left); }
                                continue;
                            }
                            if let Some(probe) = text.take() {
                                text_keys = build()?.text_keys(reader, probe.inner, control, memory, build_rows.as_mut())?.map(|set| (probe, set));
                                report_build(build_rows, text_keys.as_ref().map(|(_, set)| set.keys.len()));
                            }
                            if let Some((probe, set)) = &text_keys {
                                // The conjuncts must match the same inner row.
                                // Separate successful lookups of distinct keys
                                // would incorrectly implement two ANY tests.
                                let mut key: Option<ScalarValue> = None;
                                let mut matched = !set.keys.is_empty();
                                if matched {
                                    for (expr, _) in &probe.keys {
                                        let value = expr.evaluate_with_values(&left, params, eval)?;
                                        let Some(bytes) = value.as_bytes().map_err(Error::from)? else {
                                            matched = false;
                                            break;
                                        };
                                        if let Some(first) = &key {
                                            if first.as_bytes().map_err(Error::from)? != Some(bytes) {
                                                matched = false;
                                                break;
                                            }
                                        } else if set.keys.contains(bytes) {
                                            key = Some(value);
                                        } else {
                                            matched = false;
                                            break;
                                        }
                                    }
                                }
                                if matched { selected.push(left); }
                                continue;
                            }
                            let matches = |expr: &physical_expr::PhysicalExpr, right: &dyn RowAccess| -> Result<bool, Error> {
                                let value = expr.evaluate_with_borrowed_input(
                                    |slot, declaration| {
                                        if let Some(value) = left.get(slot.0) {
                                            Ok(value.view(declaration)?)
                                        } else {
                                            Ok(right.value(slot.0 - left.len(), declaration)?)
                                        }
                                    },
                                    params,
                                    eval,
                                )?;
                                Ok(value.truth()? == values::Truth::True)
                            };
                            if let Some([(a, x), (b, y)]) = pair.take() {
                                let rows = build()?.scan(reader, ScanBounds::Full, None)?;
                                pair_keys = Some(([a, b], pair_keys::Probe::new(rows, [x, y], memory)));
                            }
                            if let Some(([a, b], index)) = &mut pair_keys {
                                let x = left.get(a.0).ok_or(Error::MissingInput)?.as_i64().map_err(Error::from)?;
                                let y = left.get(b.0).ok_or(Error::MissingInput)?.as_i64().map_err(Error::from)?;
                                let any = matches!(test, SubqueryTest::Quantified { any: true, .. });
                                let accepted = index.accepts(
                                    [x, y], any, !predicates.is_empty(), control, build_rows.as_mut(), |row| {
                                        for predicate in predicates {
                                            if !matches(predicate, row)? {
                                                return Ok(false);
                                            }
                                        }
                                        Ok(true)
                                    },
                                )?;
                                if let Some(accept) = accepted {
                                    if accept { selected.push(left); }
                                    continue;
                                }
                                // Do not reuse incomplete keys after a budget failure.
                                pair_keys = None;
                                report_build(build_rows, None);
                            }
                            if let Some((outer, inner)) = membership.take() {
                                keys = build()?
                                    .integer_keys(reader, inner, control, memory, build_rows.as_mut())?
                                    .map(|keys| (outer, keys));
                                report_build(build_rows, keys.as_ref().map(|(_, set)| set.len()));
                            }
                            if let Some((slot, set)) = &keys {
                                let key = left
                                    .get(slot.0)
                                    .ok_or(Error::MissingInput)?
                                    .as_i64()
                                    .map_err(Error::from)?;
                                let accept = match test {
                                    SubqueryTest::Quantified { any: false, .. } => set.excludes(key),
                                    _ => key.is_some_and(|k| set.contains(k))
                                        != matches!(test, SubqueryTest::Exists { negated: true, .. }),
                                };
                                if accept {
                                    selected.push(left);
                                }
                                continue;
                            }
                            if let Some(accept) = decision {
                                if accept {
                                    selected.push(left);
                                }
                                continue;
                            }
                            let fresh;
                            let storage = if let Some(storage) = &shared {
                                storage
                            } else {
                                fresh = prepare()?;
                                &fresh
                            };
                            let mut rows = storage.scan(reader, ScanBounds::Full, None)?;
                            if let Some(p) = &mut probes { p.loops += 1; }
                            let accept = 'probe: loop {
                                check()?;
                                let Some(right) = rows.advance()? else {
                                    break match test {
                                        SubqueryTest::Exists { negated, .. } => *negated,
                                        SubqueryTest::Quantified { any, .. } => !*any,
                                    };
                                };
                                if let Some(p) = &mut probes { p.rows += 1; }
                                for (index, predicate) in predicates.iter().enumerate() {
                                    if matches!(storage, inner::Prepared::Buffered { .. })
                                        && matches!(test, SubqueryTest::Exists { local, .. } if local.contains(&index)) {
                                        continue;
                                    }
                                    if !matches(predicate, &right)? {
                                        continue 'probe;
                                    }
                                }
                                match test {
                                    SubqueryTest::Exists { negated, .. } => break !*negated,
                                    SubqueryTest::Quantified { comparison, any, .. } => {
                                        // WHERE treats UNKNOWN as a failed test. ANY continues,
                                        // whereas ALL can already reject the outer row.
                                        let pass = matches(comparison, &right)?;
                                        if pass == *any {
                                            break pass;
                                        }
                                    }
                                }
                            };
                            if matches!(test, SubqueryTest::Exists { .. }) {
                                let mut independent = true;
                                for p in predicates {
                                    p.visit_inputs(&mut |slot| independent &= slot.0 >= left.len());
                                }
                                if independent {
                                    decision = Some(accept);
                                }
                            }
                            if accept {
                                selected.push(left);
                            }
                        }
                        if let Some(count) = &mut removed {
                            *count += (candidates - selected.len()) as u64;
                        }
                        Ok(Some(selected))
                    })
                })?;
                if let Some((_, index)) = &pair_keys {
                    report_build(build_rows, Some(index.len()));
                }
                if let (Some(metrics), Some(probes), Some(removed)) = (control.metrics, probes, removed) {
                    metrics.record_probes(node, probes);
                    metrics.record_filter(node, removed);
                }
                Ok(())
            })
        }
        Operator::Gather { input, mode: physical_plan::GatherMode::SingleCopy, .. } => {
            let workers = control.reserve_workers(1);
            if workers.count() == 0 {
                if let Some(metrics) = control.metrics { metrics.record_workers(node, 0); }
                instantiate(input, inputs, reader, control.without_workers(), eval, memory, run)
            } else {
                single_copy::gather(node, input, params, reader, control.without_workers(), run)
            }
        }
        Operator::Gather { input, keys, mode: physical_plan::GatherMode::Partitions { workers, owners }, .. } => {
            let workers = control.reserve_workers(*workers);
            if workers.count() > 0 && partition_workers::gather(
                node, input, workers.count(), owners, keys, params, reader, control, memory, run,
            )? {
                return Ok(());
            }
            control.check()?;
            if workers.count() == 0 {
                if let Some(metrics) = control.metrics { metrics.record_workers(node, 0); }
            }
            // With no workers or a discarded private build, run once with
            // the full statement budget and ownership of every range.
            let worker = Some(PartitionWorker { id: 0, count: 1, owners });
            instantiate(input, Inputs { worker, ..inputs }, reader, control.without_workers(), eval, memory, run)
        }
        Operator::Gather { input, splits, leader_end, keys, mode: physical_plan::GatherMode::Ranges } => {
            if crate::operator::parallel::gather(node, input, splits, *leader_end, keys, params, reader, control, memory, run)? {
                return Ok(());
            }
            control.check()?;
            instantiate(input, inputs, reader, control.without_workers(), eval, memory, run)
        }
        Operator::Scan { .. } => scan(node, inputs, reader, control, eval.outer, run),
        Operator::IndexNestedLoopJoin(join) => {
            let mut probes = control.metrics.map(|_| crate::operator::ProbeStats::default());
            let state = join_rows(join, inputs, reader, control, eval, memory, run, probes.as_mut(), control.io_owner(node))?;
            state.record(control, node);
            if let (Some(metrics), Some(probes)) = (control.metrics, probes) {
                metrics.record_probes(node, probes);
            }
            Ok(())
        }
        Operator::WindowAggregates { input, input_layout, partition, peers, conditions, expressions, outputs } => {
            let layout = crate::operator::groups::comparison_layout(input_layout, partition.iter().chain(peers), eval)?;
            instantiate(input, inputs, reader, control, eval, memory, &mut |child| {
                let mut storage = control.metrics.map(|_| crate::operator::WindowStats::default());
                crate::operator::groups::window_aggregates(child, partition, peers, &layout, expressions, outputs, eval, &check, memory, storage.as_mut(),
                    &mut |rows| crate::operator::groups::run_condition::apply(rows, partition, &layout, conditions, memory,
                        control.metrics.map(|metrics| |n| metrics.record_filter(node, n)), run))?;
                if let (Some(metrics), Some(storage)) = (control.metrics, storage) {
                    metrics.record_window(node, storage);
                }
                Ok(())
            })
        }
        Operator::WindowRows { input, input_layout, partition, peers, conditions, outputs, frame } => {
            let layout = crate::operator::groups::comparison_layout(input_layout, partition.iter().chain(peers), eval)?;
            instantiate(input, inputs, reader, control, eval, memory, &mut |child| {
                let mut storage = control.metrics.map(|_| crate::operator::WindowStats::default());
                crate::operator::groups::window_rows(child, partition, peers, &layout, outputs, frame.as_deref(), conditions, eval, &check, memory, storage.as_mut(),
                    &mut |rows| crate::operator::groups::run_condition::apply(rows, partition, &layout, conditions, memory,
                        control.metrics.map(|metrics| |n| metrics.record_filter(node, n)), run))?;
                if let (Some(metrics), Some(storage)) = (control.metrics, storage) {
                    metrics.record_window(node, storage);
                }
                Ok(())
            })
        }
        Operator::LockRows { input, marks, policy } => {
            let mut targets = Vec::with_capacity(marks.len());
            for mark in marks {
                let table = input.locking_table(mark.source).ok_or(Error::MissingInput)?;
                reader.prepare_row_lock(table)?;
                targets.push((table, &mark.slots));
            }
            instantiate(input, inputs, reader, control, eval, memory, &mut |child| {
                let mut skipped = control.metrics.map(|_| 0u64);
                run(&mut |max| loop {
                    let Some(batch) = child(max)? else { return Ok(None) };
                    let mut locked = Vec::with_capacity(batch.len());
                    'candidate: for row in batch {
                        // SKIP LOCKED keeps locks already taken on this candidate.
                        for &(table, slots) in &targets {
                            let key = row.get(slots.clone()).ok_or(Error::MissingInput)?;
                            if !reader.lock_row(table, key, *policy)? {
                                if let Some(count) = &mut skipped { *count += 1; }
                                continue 'candidate;
                            }
                        }
                        locked.push(row);
                    }
                    if !locked.is_empty() { return Ok(Some(locked)); }
                })?;
                if let (Some(metrics), Some(count)) = (control.metrics, skipped) {
                    metrics.record_filter(node, count);
                }
                Ok(())
            })
        }
        Operator::Page { input, count, offset, ties } => {
            use physical_plan::RowBound;
            use sql_error::SqlState;
            // Bounds run once when the page opens, before any row is read or locked.
            let resolve = |bound: &RowBound, default, state, message| -> Result<u64, Error> {
                let value = match bound {
                    RowBound::Constant(n) => return Ok(*n),
                    RowBound::Parameter(slot) => params.get(*slot).ok_or(Error::MissingInput)?.as_i64()?,
                    RowBound::Expression(expr) => expr.evaluate_with_values(
                        eval.outer.unwrap_or_default(), params, eval,
                    )?.as_i64()?,
                };
                match value {
                    None => Ok(default),
                    Some(n) => u64::try_from(n).map_err(|_| Error::Function(Box::new(
                        sql_error::Diagnostic::error(state, message),
                    ))),
                }
            };
            let mut skip = resolve(offset.as_ref().unwrap_or(&RowBound::Constant(0)), 0,
                SqlState::INVALID_ROW_COUNT_IN_RESULT_OFFSET_CLAUSE, "OFFSET must not be negative")?;
            let mut remaining = resolve(count, u64::MAX,
                SqlState::INVALID_ROW_COUNT_IN_LIMIT_CLAUSE, "LIMIT must not be negative")?;
            if remaining == 0 {
                validate_tables(input, reader)?;
                return run(&mut |_| Ok(None));
            }
            let bound = remaining.checked_add(skip).and_then(|n| n.try_into().ok());
            let control = control.with_sort_bound(bound.filter(|_| ties.is_none()));
            instantiate(input, inputs, reader, control, eval, memory, &mut |child| {
                let Some((layout, keys)) = ties else {
                    return run(&mut |max| page(child, &mut skip, &mut remaining, max));
                };
                let bound = physical_plan::SortKey::bind_all(keys, layout)?;
                let mut boundary = None;
                let mut reservation = memory.reserve();
                run(&mut |max| {
                    if remaining != 0 {
                        let rows = page(child, &mut skip, &mut remaining, max)?;
                        if remaining == 0 {
                            let last = rows.as_ref().and_then(|rows| rows.last()).ok_or(Error::InvalidRow)?;
                            let values = crate::operator::groups::group_keys(last, keys)?;
                            reservation.resize(row_bytes(&values))?;
                            boundary = Some(values);
                        }
                        return Ok(rows);
                    }
                    // Request one candidate at a time. Do not run expressions
                    // or acquire locks beyond the first non-peer.
                    let Some(values) = &boundary else { return Ok(None) };
                    let Some(rows) = child(NonZeroUsize::MIN)? else { return Ok(None) };
                    if crate::operator::groups::same_group(values, rows.first().ok_or(Error::InvalidRow)?, &bound)? {
                        Ok(Some(rows))
                    } else {
                        boundary = None;
                        Ok(None)
                    }
                })
            })
        }
        Operator::Sort { input, .. } | Operator::Distinct { input, .. }
        | Operator::SetOp { input, .. }
        | Operator::Aggregate { input, .. } =>
            unary(node, params, eval, memory, control, check, |child| {
                let child_control = if matches!(node, Operator::Sort { .. }) {
                    control.with_sort_bound(None)
                } else {control};
                instantiate(input, inputs, reader, child_control, eval, memory, child)
            }, run),

    }
}

/// The same operators can run over a storage cursor or a worker's partition.
pub(super) fn unary<T, I, E: From<Error> + From<crate::operator::MemoryLimit>>(
    node: &Operator<T, I>, params: &[ScalarValue], eval: EvalContext<'_>,
    memory: &MemoryBudget, control: ExecContext<'_>, check: impl Fn() -> Result<(), E>,
    open: impl FnOnce(&mut Run<'_, E>) -> Result<(), E>, run: &mut Run<'_, E>,
) -> Result<(), E> {
    match node {
        Operator::Filter { predicates, .. } => {
            let state = state::FilterState::start(node, params, eval, control, &check)?;
            if matches!(state, state::FilterState::Reject) {
                return run(&mut |_| Ok(None));
            }
            open(&mut |child| run(&mut |max| {
                state.pull(node, predicates, params, eval, control, &check, child, max)
            }))
        }
        Operator::Projection { expressions, .. } => {
            let workspace = expressions.workspace();
            open(&mut |child| {
                run(&mut |max| {
                    child(max)?
                        .map(|rows| expressions.project(rows, params, eval, &workspace))
                        .transpose()
                        .map_err(E::from)
                })
            })
        }
        Operator::Sort { input_layout, keys, presorted, window_order, .. } => {
            open(&mut |child| {
                let layout = crate::operator::groups::comparison_layout(input_layout, keys, eval)?;
                let mut sort = Sort::new(keys, &layout, &check, memory)?.with_prefix(*presorted)?;
                sort.window_order = *window_order;
                // Every prefix group can discard rows beyond the enclosing
                // LIMIT + OFFSET. Window peers and WITH TIES need the full group.
                if !*window_order {
                    sort.bound = control.sort_bound.filter(|&n| n > 0);
                }
                run(&mut |max| sort.next_batch(child, max))?;
                if let Some(metrics) = control.metrics {
                    metrics.record_sort(node, sort.stats);
                }
                Ok(())
            })
        }
        Operator::SetOp { input_layout, keys, operator, hashed, .. } => {
            open(&mut |child| {
                let layout = crate::operator::groups::comparison_layout(input_layout, keys, eval)?;
                if *hashed {
                    return crate::operator::groups::hash_set_op(child, &layout, keys, *operator, memory, &check, run);
                }
                crate::operator::groups::set_op(child, keys, &layout, *operator, memory, &check, run)
            })
        }
        Operator::Distinct { input_layout, keys, .. } => {
            open(&mut |child| {
                let layout = crate::operator::groups::comparison_layout(input_layout, keys, eval)?;
                crate::operator::groups::distinct(child, keys, &layout, memory, run)
            })
        }
        Operator::Aggregate { input_layout, keys, sets, expressions, hashed, .. } => {
            open(&mut |child| {
                let layout = crate::operator::groups::comparison_layout(input_layout, keys, eval)?;
                if *hashed {
                    crate::operator::groups::hash_aggregate(child, sets, keys, &layout, expressions, params, eval, &check, memory, run)
                } else if sets.is_empty() {
                    crate::operator::groups::aggregate(child, keys, &layout, expressions, params, eval, &check, memory, run)
                } else {
                    crate::operator::groups::grouping_sets(child, sets, &layout, expressions, params, eval, &check, memory, run)
                }
            })
        }
        Operator::Limit { count, offset, .. } => {
            let mut skip = *offset;
            let mut remaining = *count;
            open(&mut |child| {
                run(&mut |max| page(child, &mut skip, &mut remaining, max))
            })
        }
        _ => Err(Error::MissingInput.into()),
    }
}

// LIMIT 0 validates tables without opening a cursor or worker.
fn validate_tables<R: StatementReader>(
    mut node: &Operator<R::Table, R::Index>,
    reader: &R,
) -> Result<(), R::Error> {
    while let Some(input) = node.unary_input() {
        if let Operator::LockRows { marks, .. } = node {
            for mark in marks {
                reader.prepare_row_lock(input.locking_table(mark.source).ok_or(Error::MissingInput)?)?;
            }
        }
        node = input;
    }
    let condition = match node {
        Operator::Join { condition, .. } => Some(condition),
        Operator::IndexNestedLoopJoin(join) => Some(&join.condition),
        _ => None,
    };
    if let Some(condition) = condition {
        for probe in &condition.on_probes {
            validate_tables(&probe.input, reader)?;
        }
    }
    match node {
        Operator::MergeAppend { children, .. } => {
            for child in children.iter() {
                validate_tables(child, reader)?;
            }
        }
        Operator::Append { children } | Operator::ValueRows { children } => {
            for child in children {
                validate_tables(child, reader)?;
            }
        }
        Operator::FunctionScan { .. } => {}
        Operator::Scan { access: ScanAccess::Ann(_) | ScanAccess::Fulltext(_), .. }
        | Operator::OneRow
        | Operator::Images { .. }
        | Operator::Values { .. } => {}
        Operator::Scan { table, .. } => {
            reader.validate(table)?;
        }
        Operator::ScalarApply { outer, probes } => {
            validate_tables(outer, reader)?;
            for probe in probes {
                validate_tables(&probe.input, reader)?;
            }
        }
        Operator::Join { outer, inner, .. } | Operator::SubqueryFilter { outer, inner, .. } => {
            validate_tables(outer, reader)?;
            match inner {
                physical_plan::Inner::Table(table) => {
                    reader.validate(table)?;
                }
                physical_plan::Inner::Query(plan) => validate_tables(&plan.root, reader)?,
            }
        }
        Operator::IndexNestedLoopJoin(join) => {
            validate_tables(&join.outer, reader)?;
            reader.validate(&join.inner.table)?;
        }
        _ => unreachable!("unary inputs have been traversed"),
    }
    Ok(())
}

fn next_index_row<C: Cursor>(
    cursor: &mut C, layout: &RowLayout,
) -> Result<Option<Vec<ScalarValue>>, C::Error>
where
    C::Error: From<Error>,
{
    Ok(cursor.advance()?.map(|row| row.into_row_values(layout).map_err(Error::from)).transpose()?)
}

fn index_rows<'a, R: IndexReader>(
    reader: &'a R,
    table: &'a R::Storage,
    index: &'a R::Probe,
    key: &IndexSearch,
    control: ExecContext<'a>,
    mut io: impl IndexIo + 'a,
) -> Result<impl BatchSource<Row = Vec<ScalarValue>, Error = R::Error> + 'a, R::Error> {
    control.check()?;
    let (mut direct, mut keys) = match key {
        IndexSearch::Point(v) if v.is_null() => (None, None),
        IndexSearch::SignedRange { lower, upper } if lower > upper => (None, None),
        _ => match io.read(|| reader.clustered_scan(table, index, key))? {
            Some(cursor) => (Some(cursor), None),
            None => (None, Some(io.read(|| reader.lookup(table, index, key))?)),
        },
    };
    let layout = R::layout(table);
    Ok(Scan(move || io.read(|| loop {
        control.check()?;
        if let Some(cursor) = &mut direct {
            return next_index_row(cursor, layout);
        }
        let Some(key) = keys.as_mut().and_then(Iterator::next).transpose()? else {
            return Ok(None);
        };
        let mut point = reader.scan(table, ScanBounds::Encoded(key.as_ref()))?;
        if let Some(row) = next_index_row(&mut point, layout)? {
            return Ok(Some(row));
        }
    })))
}

fn counted_probe_input<R: StatementReader>(
    outer: &Operator<R::Table, R::Index>,
    context: Context<'_, R>,
    run: &mut Run<'_, R::Error>,
) -> Result<(), R::Error> {
    let Context { inputs, reader, control, eval, memory } = context;
    let (Some(worker), Operator::Scan {
        table, access: ScanAccess::Table(PrimaryScan::ParallelRanges(ranges)),
    }) = (inputs.worker, outer) else {
        return instantiate(outer, inputs, reader, control, eval, memory, run);
    };
    // The private hash build is serial per worker. Only its probe uses
    // planner ranges, which the snapshot anchors to the first heap locator.
    control.check()?;
    let range = crate::operator::parallel::worker_ranges(ranges, worker.count)
        .nth(worker.id).ok_or(Error::InvalidProgram)?;
    let storage = match inputs.scan_slots {
        Some(slots) => reader.prepare_selected(table, slots)?,
        None => reader.prepare(table)?,
    };
    let layout = R::layout(&storage);
    let snapshot = reader.snapshot(&storage, None)?;
    let mut cursor = snapshot.open(range, control.io_owner(outer))?;
    send_rows(Scan(|| {
        control.check()?;
        next_index_row(&mut cursor, layout)
    }), &mut |pull| match control.metrics {
        Some(metrics) => measure(outer, metrics, pull, run),
        None => run(pull),
    })
}

fn scan<R: StatementReader>(
    owner: &Operator<R::Table, R::Index>,
    inputs: Inputs<'_>,
    reader: &R,
    control: ExecContext<'_>,
    outer: Option<&[ScalarValue]>,
    run: &mut Run<'_, R::Error>,
) -> Result<(), R::Error> {
    control.check()?;
    let Operator::Scan { table, access } = owner else { return Err(R::invalid_row()) };
    let prepare = || match inputs.scan_slots {
        Some(slots) => reader.prepare_selected(table, slots),
        None => reader.prepare(table),
    };
    match access {
        ScanAccess::Fulltext(search) => {
            let source = reader.fulltext(table, search)?;
            retrieval_rows(FulltextScan::new(source, control)?, run)
        }
        ScanAccess::Ann(search) => {
            let (candidates, source) = reader.ann(table, search)?;
            retrieval_rows(AnnScan::new(candidates, source, control), run)
        }
        ScanAccess::Table(path) if matches!(path,PrimaryScan::Serial(_) | PrimaryScan::Point(_)) || inputs.worker.is_some() => {
            let storage = prepare()?;
            let mut key = Vec::new();
            let Some(selection) = inputs.primary_bounds(path, &mut key)? else {
                return run(&mut |_| Ok(None));
            };
            let layout = R::layout(&storage);
            let sample = control.metrics.map(|metrics| metrics.scan_owner(owner));
            let mut cursor = None;
            send_rows(
                Scan(|| {
                    control.check()?;
                    let cursor = match &mut cursor {
                        Some(cursor) => cursor,
                        None => cursor.insert(match sample {
                            Some(owner) => reader.measured_scan(&storage, selection, owner)?,
                            None => reader.scan(&storage, selection)?,
                        }),
                    };
                    cursor
                        .advance()?
                        .map(|row| row.into_row_values(layout).map_err(Error::from))
                        .transpose()
                        .map_err(R::Error::from)
                }),
                run,
            )?;
            drop(cursor);
            Ok(())
        }
        ScanAccess::BitmapOr(_) | ScanAccess::BitmapProbes { .. } => {
            use physical_plan::{HeapFetch, TupleSearch};
            let storage = prepare()?;
            let bound;
            let keys = match access {
                ScanAccess::BitmapProbes { intersection, paths } => {
                    let row = outer.ok_or(Error::MissingInput)?;
                    bound = paths.iter().enumerate().map(|(i, (index, expr))| {
                        let value = expr.evaluate(row).map_err(Error::from)?;
                        let heap = if *intersection && i > 0 {
                            HeapFetch::BitmapIntersection
                        } else {
                            HeapFetch::BitmapPoints
                        };
                        Ok::<_, R::Error>((index, TupleSearch {
                            bound: if value.is_null() { vec![] } else { vec![value] },
                            comparison: sql_types::postgres::Comparison::Eq,
                            bitmap: true,
                            heap: Some(heap),
                        }))
                    }).collect::<Result<Vec<_>, _>>()?;
                    bound.iter().map(|(index, key)| (*index, key)).collect::<Vec<_>>()
                }
                ScanAccess::BitmapOr(paths) => paths.iter().map(|(index, key)| (index, key)).collect(),
                _ => unreachable!(),
            };
            let probes = keys.iter().map(|(index, _)| reader.prepare_index(&storage, index))
                .collect::<Result<Vec<_>, _>>()?;
            let searches = probes.iter().zip(keys.into_iter().map(|(_, key)| key)).collect::<Vec<_>>();
            let mut check = || Ok(control.check()?);
            let mut merged = None;
            let mut inputs = control.metrics.map(|_| vec![crate::operator::ProbeStats::default(); searches.len()]);
            let sample = control.metrics.map(|_| &mut merged);
            let mut rows = reader.tuple_rows(
                &storage, &searches, sample, inputs.as_deref_mut(), control.io_owner(owner), &mut check,
            )?;
            if let (Some(metrics), Some(inputs), Some(rows)) = (control.metrics, inputs, merged) {
                metrics.record_probes(owner, crate::operator::ProbeStats { loops: 1, rows });
                metrics.scan_owner(owner).record(inputs);
            }
            send_rows(Scan(move || {
                control.check()?;
                rows.next().transpose()
            }), run)
        }
        ScanAccess::Secondary { index, key } => {
            // tuple_rows measures the bitmap inputs separately from heap visits.
            let bitmap = matches!(key, IndexSearch::OuterBitmap(_) | IndexSearch::OuterBitmapKeys(_)
                | IndexSearch::ParameterPrefix { bitmap: true, .. }
                | IndexSearch::Tuple(physical_plan::TupleSearch { bitmap: true, .. }));
            let mut io = R::index_io(control.io_owner(owner).filter(|_| !bitmap));
            let storage = io.read(prepare)?;
            let probe = io.read(|| reader.prepare_index(&storage, index))?;
            if let IndexSearch::Endpoint(bounds) = key {
                control.check()?;
                let mut resolved;
                let bounds = if let Some((slot, op)) = bounds.parameter {
                    let value = outer.and_then(|row| row.get(slot.0)).ok_or(Error::MissingInput)?;
                    let Some(value) = value.as_i64().map_err(Error::from)? else {
                        return run(&mut |_| Ok(None));
                    };
                    resolved = bounds.clone();
                    if !resolved.restrict(op, value) { return run(&mut |_| Ok(None)); }
                    &resolved
                } else {
                    bounds
                };
                let mut first = io.read(|| reader.index_endpoint(&storage, &probe, bounds))?;
                return send_rows(Scan(move || Ok(first.take().map(|n| vec![ScalarValue::bigint(n)]))), run);
            }
            let bound;
            let key = if let IndexSearch::ParameterPrefix { parameter, bitmap, .. } = key {
                let Some(search) = inputs.parameter_prefix(*parameter, *bitmap)? else {
                    if let Some(metrics) = control.metrics.filter(|_| *bitmap) {
                        metrics.record_probes(owner, crate::operator::ProbeStats::default());
                    }
                    return run(&mut |_| Ok(None));
                };
                bound = search;
                &bound
            } else if let IndexSearch::OuterTuple { slots, covered } = key {
                let row = outer.ok_or(Error::MissingInput)?;
                let mut values = Vec::with_capacity(slots.len());
                for slot in slots {
                    let value = row.get(slot.0).ok_or(Error::MissingInput)?;
                    if value.is_null() { return run(&mut |_| Ok(None)); }
                    values.push(value.clone());
                }
                bound = IndexSearch::Tuple(physical_plan::TupleSearch {
                    bound: values, comparison: sql_types::postgres::Comparison::Eq,
                    heap: Some(if *covered { physical_plan::HeapFetch::CoveredPrefix }
                        else { physical_plan::HeapFetch::Ordered }), bitmap: false,
                });
                &bound
            } else if let IndexSearch::OuterAny(slots) = key {
                let row = outer.ok_or(Error::MissingInput)?;
                // Each non-null key contributes its whole equal range once.
                // Equal outer values must not duplicate an inner tuple.
                let mut keys = std::collections::BTreeSet::new();
                for slot in slots {
                    let value = row.get(slot.0).ok_or(Error::MissingInput)?;
                    if let Some(value) = value.as_i64().map_err(Error::from)? {
                        keys.insert(value);
                    }
                }
                let mut checks = (0..keys.len()).map(|_| || Ok(control.check()?)).collect::<Vec<_>>();
                let mut ranges = Vec::with_capacity(keys.len());
                for (value, check) in keys.into_iter().zip(&mut checks) {
                    let bounds = physical_plan::TupleSearch {
                        heap: Some(physical_plan::HeapFetch::Member { position: 0, covered: true }),
                        bound: vec![ScalarValue::bigint(value)],
                        comparison: sql_types::postgres::Comparison::Eq,
                        bitmap: false,
                    };
                    ranges.push(io.read(|| reader.tuple_rows(&storage, &[(&probe, &bounds)], None, None, None, check))?);
                }
                let mut rows = ranges.into_iter().flatten();
                return send_rows(Scan(move || {
                    control.check()?;
                    io.read(|| rows.next().transpose())
                }), run);
            } else if let IndexSearch::OuterCoalesce(slots) = key {
                let row = outer.ok_or(Error::MissingInput)?;
                let mut value = None;
                for slot in slots {
                    let candidate = row.get(slot.0).ok_or(Error::MissingInput)?;
                    if !candidate.is_null() {
                        value = Some(candidate.clone());
                        break;
                    }
                }
                let Some(value) = value else { return run(&mut |_| Ok(None)) };
                bound = IndexSearch::Point(value);
                &bound
            } else if let IndexSearch::OuterBitmapKeys(slots) = key {
                let row = outer.ok_or(Error::MissingInput)?;
                let mut values = Vec::with_capacity(slots.len());
                for slot in slots {
                    let value = row.get(slot.0).ok_or(Error::MissingInput)?;
                    if !value.is_null() && !values.contains(value) {
                        values.push(value.clone());
                    }
                }
                // Record an observed skip even if no execution of this scan
                // opens the bitmap cursor. Other invocations retain their totals.
                if values.is_empty() {
                    if let Some(metrics) = control.metrics {
                        metrics.record_probes(owner, crate::operator::ProbeStats::default());
                    }
                    return run(&mut |_| Ok(None));
                }
                bound = IndexSearch::Tuple(physical_plan::TupleSearch {
                    heap: Some(physical_plan::HeapFetch::BitmapPoints),
                    bound: values, comparison: sql_types::postgres::Comparison::Eq, bitmap: true,
                });
                &bound
            } else if let IndexSearch::OuterBitmap(slot) = key {
                let value = outer.and_then(|row| row.get(slot.0)).ok_or(Error::MissingInput)?;
                if value.is_null() {
                    if let Some(metrics) = control.metrics {
                        metrics.record_probes(owner, crate::operator::ProbeStats::default());
                    }
                    return run(&mut |_| Ok(None));
                }
                bound = IndexSearch::Tuple(physical_plan::TupleSearch {
                    heap: Some(physical_plan::HeapFetch::BitmapPoints),
                    bound: vec![value.clone()], comparison: sql_types::postgres::Comparison::Eq, bitmap: true,
                });
                &bound
            } else if let IndexSearch::OuterSigned { slot, comparison } = key {
                use sql_types::postgres::Comparison::*;
                let value = outer.and_then(|row| row.get(slot.0)).ok_or(Error::MissingInput)?;
                let Some(n) = value.as_i64().map_err(Error::from)? else {
                    return run(&mut |_| Ok(None));
                };
                let limits = match comparison {
                    Lt => n.checked_sub(1).map(|end| (i64::MIN, end)),
                    Le => Some((i64::MIN, n)),
                    Gt => n.checked_add(1).map(|start| (start, i64::MAX)),
                    Ge => Some((n, i64::MAX)),
                    _ => return Err(Error::InvalidProgram.into()),
                };
                let Some((lower, upper)) = limits else { return run(&mut |_| Ok(None)) };
                bound = IndexSearch::SignedRange { lower, upper };
                &bound
            } else if let IndexSearch::OuterRange { slot, comparison } = key {
                let value = outer.and_then(|row| row.get(slot.0)).ok_or(Error::MissingInput)?;
                if value.is_null() {
                    return run(&mut |_| Ok(None));
                }
                // Tuple lower bounds are inclusive. Advance a strict
                // integer bound by one, with an empty range at MAX.
                let (comparison, value) = if *comparison == sql_types::postgres::Comparison::Gt {
                    let Some(next) = value.as_i64().map_err(Error::from)?.and_then(|n| n.checked_add(1)) else {
                        return run(&mut |_| Ok(None));
                    };
                    (sql_types::postgres::Comparison::Ge, ScalarValue::bigint(next))
                } else {
                    (*comparison, value.clone())
                };
                bound = IndexSearch::Tuple(physical_plan::TupleSearch {
                    heap: Some(physical_plan::HeapFetch::CoveredPrefix),
                    bound: vec![value], comparison, bitmap: false,
                });
                &bound
            } else if let IndexSearch::Outer { slot, position, covered } = key {
                let value = outer.and_then(|row| row.get(slot.0)).ok_or(Error::MissingInput)?;
                if value.is_null() {
                    return run(&mut |_| Ok(None));
                }
                bound = if *position == 0 && !covered {
                    IndexSearch::Point(value.clone())
                } else {
                    IndexSearch::Tuple(physical_plan::TupleSearch {
                        heap: Some(physical_plan::HeapFetch::Member { position: *position, covered: *covered }),
                        bound: vec![value.clone()], comparison: sql_types::postgres::Comparison::Eq, bitmap: false,
                    })
                };
                &bound
            } else { key };
            if let IndexSearch::Tuple(bounds) = key {
                let mut check = || Ok(control.check()?);
                let mut locators = None;
                let sample = control.metrics.filter(|_| bounds.bitmap).map(|_| &mut locators);
                let bitmap_io = control.io_owner(owner).filter(|_| bounds.bitmap);
                let mut rows = io.read(|| reader.tuple_rows(&storage, &[(&probe, bounds)], sample, None, bitmap_io, &mut check))?;
                if let (Some(metrics), Some(rows)) = (control.metrics, locators) {
                    metrics.record_probes(owner, crate::operator::ProbeStats { loops: 1, rows });
                }
                return send_rows(Scan(move || {
                    control.check()?;
                    io.read(|| rows.next().transpose())
                }), run);
            }
            let source = index_rows(reader, &storage, &probe, key, control, io)?;
            send_rows(source, run)
        }
        ScanAccess::Table(PrimaryScan::Serial(_) | PrimaryScan::Point(_)) => unreachable!(),
        ScanAccess::Table(PrimaryScan::ParallelRanges(partitions)) => {
            let storage = reader.prepare(table)?;
            let layout = R::layout(&storage);
            let snapshot = reader.snapshot(&storage, None)?;
            let workers = control.reserve_workers(partitions.len());
            let open = |range, cancelled: std::sync::Arc<AtomicBool>| {
                control.check()?;
                let mut cursor = snapshot.open(range, control.io_owner(owner))?;
                Ok(Scan(move || {
                    if cancelled.load(Ordering::Acquire) {
                        return Ok(None);
                    }
                    control.check()?;
                    cursor
                        .advance()?
                        .map(|row| row.into_row_values(layout).map_err(Error::from))
                        .transpose()
                        .map_err(R::Error::from)
                }))
            };
            if workers.count() == 0 {
                return send_rows(open(i64::MIN..=i64::MAX, Default::default())?, run);
            }
            with_partitions(
                crate::operator::parallel::worker_ranges(partitions, workers.count()),
                R::worker_io(),
                open,
                R::worker_unavailable,
                |rows| send_rows(rows, run),
            )
        }
    }
}

fn retrieval_rows<E>(
    mut source: impl BatchSource<Row = ScalarValue, Error = E>,
    run: &mut Run<'_, E>,
) -> Result<(), E> {
    run(&mut |max| {
        Ok(source.next_batch(max)?.map(|batch| batch.into_iter().map(|value| vec![value]).collect()))
    })
}

fn empty_index_input<R: StatementReader>(
    reader: &R,
    table: &R::Storage,
    control: ExecContext<'_>,
) -> Result<bool, R::Error> {
    control.check()?;
    let mut scan = reader.scan(table, ScanBounds::Full)?;
    let empty = scan.advance()?.is_none();
    Ok(empty)
}

fn join_rows<'a, R: StatementReader>(
    join: &IndexNestedLoopJoin<R::Table, R::Index>,
    inputs: Inputs<'_>,
    reader: &R,
    control: ExecContext<'_>,
    eval: EvalContext<'_>,
    memory: &'a MemoryBudget,
    run: &mut Run<'_, R::Error>,
    mut probes: Option<&mut crate::operator::ProbeStats>,
    owner: Option<crate::operator::ScanOwner<'_>>,
) -> Result<JoinState, R::Error> {
    let mut state = JoinState::new(&join.condition, control);
    instantiate(&join.outer, inputs, reader, control, eval, memory, &mut |outer| {
        let mut io = R::index_io(owner);
        let inner = io.read(|| reader.prepare(&join.inner.table))?;
        if join.condition.reuse == physical_plan::InnerReuse::CheckNonEmpty
            && io.read(|| empty_index_input(reader, &inner, control))?
        {
            return run(&mut |_| Ok(None));
        }
        let index = io.read(|| reader.prepare_index(&inner, &join.inner.index))?;
        crate::operator::nested_loop::join_where(
            outer,
            Some(join.outer_slot),
            probes.as_deref_mut(),
            |_, key| {
                let value = key.ok_or_else(R::invalid_row)?.clone();
                let search = match join.suffix {
                    Some(n) if !value.is_null() => IndexSearch::Tuple(physical_plan::TupleSearch {
                        bound: vec![value, ScalarValue::bigint(i64::from(n))],
                        heap: None, comparison: sql_types::postgres::Comparison::Eq, bitmap: false,
                    }),
                    _ => IndexSearch::Point(value),
                };
                index_rows(reader, &inner, &index, &search, control, R::index_io(owner))
            },
            memory,
            run,
            join.condition.output,
            |row| qualify(row, &join.condition, inputs, eval, reader, control, memory, &mut state),
        )
    })?;
    Ok(state)
}
/// Each worker owns its reader, evaluation state and per-participant budget.
/// The caller decides how demand arrives and how to publish each batch.
fn run_worker<R: StatementReader>(
    input: &Operator<R::Table, R::Index>,
    parameters: &[ScalarValue],
    worker: Option<PartitionWorker<'_>>,
    reader: R,
    control: ExecContext<'_>,
    budget: Option<MemoryBudget>,
    run: &mut Run<'_, R::Error>,
) -> Result<(), R::Error> {
    let slots = crate::operator::projection::scan_slots(input);
    let inputs = Inputs {
        parameters,
        worker,
        scan_slots: slots.as_deref(),
        constants: &apply::Constants::default(),
    };
    let metrics = control.worker_metrics(worker.map_or(0, |worker| worker.id));
    let control = metrics.as_ref().map_or(control, |metrics| control.with_metrics(metrics));
    super::streams::with_context(control, budget, |eval, memory| {
        instantiate(input, inputs, &reader, control, eval, memory, run)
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

mod inner;
mod eager;
mod partition_workers;
mod single_copy;
mod pair_keys;
mod sample;
mod recursive;
mod memoize;
mod project_set;

fn compare_probe_row(
    comparison: &physical_expr::PhysicalExpr,
    right: &[ScalarValue],
    parameters: &[ScalarValue],
    context: EvalContext<'_>,
) -> Result<ScalarValue, Error> {
    let left = context.outer.ok_or(Error::MissingInput)?;
    comparison.evaluate_with_borrowed_input(|slot, ty| {
        let value = if slot.0 < left.len() {
            &left[slot.0]
        } else {
            right.get(slot.0 - left.len()).ok_or(Error::MissingInput)?
        };
        Ok(value.view(ty)?)
    }, parameters, context)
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
        if matches!(probe.kind, ProbeKind::Exists(_)) {
            result = Some(ScalarValue::bigint(inner(NonZeroUsize::MIN)?.is_some().into()));
            return Ok(());
        }
        while let Some(batch) = inner(NonZeroUsize::MIN)? {
            for mut right in batch {
                control.check()?;
                if let ProbeKind::RowTest { comparison, any, .. } = &probe.kind {
                    let truth = compare_probe_row(comparison, &right, parameters, context)?
                        .truth().map_err(Error::from)?;
                    match truth {
                        values::Truth::Unknown => result=Some(ScalarValue::NULL),
                        t if (t==values::Truth::True)==*any => {
                            result=Some(ScalarValue::bigint(i64::from(*any)));
                            return Ok(());
                        }
                        _=>{}
                    }
                    continue;
                }
                let value = if let ProbeKind::Row(types) = &probe.kind {
                    if types.len() != right.len() {
                        return Err(physical_expr::Error::InvalidRow.into());
                    }
                    physical_expr::record::construct(right, types)?
                } else {
                    right.pop().ok_or(physical_expr::Error::InvalidRow)?
                };
                if let ProbeKind::Array(ty) = probe.kind {
                    let element = (!value.is_null()).then(|| physical_expr::postgres_text(&value, ty)).transpose()?;
                    reservation.grow(std::mem::size_of::<Option<String>>() + element.as_ref().map_or(0, String::capacity))?;
                    elements.push(element);
                } else if result.replace(value).is_some() {
                    return Err(physical_expr::Error::SubqueryCardinality.into());
                }
            }
        }
        Ok(())
    })?;
    Ok(if let ProbeKind::RowTest{any,..}=probe.kind {
        result.unwrap_or_else(||ScalarValue::bigint(i64::from(!any)))
    } else if let ProbeKind::Array(ty) = probe.kind {
        physical_expr::collect_array(elements, ty)?
    } else {
        result.unwrap_or(ScalarValue::NULL)
    })
}

fn function_rows(
    functions: &[physical_plan::RangeFunction],
    ordinality: bool,
    parameters: &[ScalarValue],
    eval: EvalContext<'_>,
    reserved: &mut crate::operator::Reservation,
) -> Result<physical_expr::SetRows, physical_expr::Error> {
    open_function_rows(functions, ordinality, |_, function| {
        function
            .expression
            .evaluate_set_reserved(parameters, eval, &mut |bytes| reserved.grow(bytes).is_ok())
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
pub use source::{OwnedScan, ResumableReader, ScanRows};
use state::OperatorState;

type Row = Vec<ScalarValue>;
pub(super) type Batch<E> = Result<Option<Vec<Row>>, E>;

struct Context<'a, R> {
    reader: &'a R,
    control: ExecContext<'a>,
    inputs: Inputs<'a>,
    eval: EvalContext<'a>,
    memory: &'a MemoryBudget,
}

mod portal;
pub use portal::QueryExecution;
