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

fn column_cache(memory: &MemoryBudget) -> VectorCache {
    VectorCache::with_account(column_batch::DEFAULT_IDLE_BYTES, std::sync::Arc::new(memory.clone()))
}

use crate::operator::projection::ProjectionExt;
use std::num::NonZeroUsize;
use std::sync::atomic::{AtomicBool, Ordering};

use physical_plan::{IndexNestedLoopJoin, Operator, PhysicalPlan, PrimaryScan, ScanAccess};
use physical_expr::{Error, EvalContext};
use sql_types::RowLayout;
use values::{RowAccess, ScalarValue};

use crate::operator::memory::{row_bytes, MemoryBudget, RowHandoff};
use physical_plan::IndexSearch;
use crate::operator::reader::{Invocation, LoopEnd};

impl<'a> Inputs<'a> {
    fn subquery(self) -> Self {
        Self { scan_slots: None, worker: None, range: None, ..self }
    }

    // An assigned branch runs serially on one owner. A shared branch
    // keeps its worker id to select the matching primary-key range.
    fn append_child(self, index: usize) -> Result<Option<Self>, Error> {
        let worker = match self.worker {
            Some((id, owners)) => match owners.get(index).ok_or(Error::InvalidProgram)? {
                Some(owner) if *owner != id => return Ok(None),
                Some(_) => None,
                None => Some((id, &[][..])),
            },
            None => None,
        };
        Ok(Some(Self { worker, ..self }))
    }

    fn primary_bounds<'key>(self, path: &PrimaryScan, values: &'key mut Vec<ScalarValue>) -> Result<Option<ScanBounds<'key>>, Error> {
        match path {
            PrimaryScan::Point(args) => crate::operator::access::point(args, self.parameters, values),
            PrimaryScan::Serial(selection) => crate::operator::access::resolve(*selection, self.parameters),
            PrimaryScan::ParallelRanges(ranges) => {
                let (id, _) = self.worker.ok_or(Error::InvalidProgram)?;
                let range = ranges.get(id).ok_or(Error::InvalidProgram)?;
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

// A scan that cannot retain a filtered build must test the full
// predicate during probing. Both execution modes make the same choice.
fn reuse_inner<'a, R: StatementReader>(
    storage: inner::Prepared<'a, R::Storage>,
    inner: &physical_plan::Inner<R::Table, R::Index>,
    condition: &physical_plan::JoinCondition<R::Table, R::Index>,
    inputs: Inputs<'_>, reader: &R, control: ExecContext<'_>, eval: EvalContext<'_>,
    memory: &'a MemoryBudget, rejected: &mut Option<u64>,
) -> Result<(inner::Prepared<'a, R::Storage>, bool), R::Error> {
    use physical_plan::InnerReuse;
    let params = inputs.parameters;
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

use crate::operator::sort::{Sort, SortContext};
use crate::operator::projection::filter;
use crate::operator::retrieval::{AnnScan, FulltextScan};
use crate::operator::{
    with_partitions, BatchSource, Cursor, ExecContext, IndexReader, PartitionReader, ReadInterruption, Scan,
    ScanBounds, StatementReader,
};

pub(super) type Pull<'a, E> = dyn FnMut(NonZeroUsize) -> Result<Option<Vec<Vec<ScalarValue>>>, E> + 'a;
pub(super) type Run<'a, E> = dyn FnMut(&mut Pull<'_, E>) -> Result<(), E> + 'a;

pub(super) fn collect_rows<E: From<Error>>(
    max: NonZeroUsize,
    mut pull: impl FnMut(NonZeroUsize) -> Result<Option<Vec<Vec<ScalarValue>>>, E>,
) -> Result<Option<Vec<Vec<ScalarValue>>>, E> {
    let mut remaining = max.get();
    let mut bytes = 0usize;
    let mut rows = Vec::new();
    while let Some(request) = NonZeroUsize::new(remaining) {
        let Some(mut batch) = pull(request)? else { break };
        remaining = remaining.checked_sub(batch.len()).ok_or(Error::InvalidRow)?;
        for row in &batch { bytes = bytes.saturating_add(row_bytes(row)); }
        if rows.is_empty() {
            rows = batch;
        } else {
            rows.append(&mut batch);
        }
        if bytes >= columnar::SCAN_BYTES { break; }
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
pub(super) mod columnar;
mod pagination;
mod project;
pub use batch::{QueryBatches, RowBatch};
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
        None => {
            let mut budget = MemoryBudget::new(control.memory_budget_bytes(), control.spill_limit());
            budget.sort_target = control.sort_target;
            budget
        }
    };
    let execution = control.execution();
    let eval = eval.with_control(&execution);
    let order = batch::Order::bind(&plan.root);
    let slots = crate::operator::projection::scan_slots(&plan.root);
    let constants = apply::Constants::default();
    let cache = column_cache(&memory);
    let inputs = Inputs { cache: &cache, parameters, emitting: true, worker: None, range: None, scan_slots: slots.as_deref(), constants: &constants };
    let ctx = Context { reader, control, eval, inputs, memory: &memory };
    OperatorState::run(
        &plan.root, ctx,
        &mut |root| consume(QueryBatches::new(&plan.output, root, control, order)),
    )
}

#[derive(Clone, Copy)]
struct Inputs<'a> {
    cache: &'a VectorCache,
    worker: Option<(usize, &'a [Option<usize>])>,
    range: Option<(i64, i64)>,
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
    run: &mut Run<'_, R::Error>,
) -> Result<(), R::Error> {
    let mut output = DataChunk::default();
    OperatorState::run(node, Context { inputs, reader, control, eval, memory }, &mut |next| {
        run(&mut |max| columnar::read_rows(next, max, &node.output, &mut output))
    })
}

fn instantiate_scoped<R: StatementReader>(
    node: &Operator<R::Table, R::Index>,
    inputs: Inputs<'_>,
    reader: &R,
    control: ExecContext<'_>,
    eval: EvalContext<'_>,
    memory: &MemoryBudget,
    run: &mut ColumnRun<'_, R::Error>,
) -> Result<(), R::Error> {
    let execute = |run: &mut ColumnRun<'_, R::Error>| {
        let params = inputs.parameters;
        match node {
            Operator { kind: OperatorKind::Gather { input, mode: physical_plan::GatherMode::SingleCopy, .. }, .. } =>
                single_copy::gather(node, input, params, reader, control, memory, run),
            Operator { kind: OperatorKind::Gather { input, keys, mode: physical_plan::GatherMode::Partitions { workers, owners }, .. }, .. } =>
                partition_workers::gather(node, input, *workers, owners, keys, params, reader, control, memory, run),
            Operator { kind: OperatorKind::Gather { input, splits, leader_end, keys, mode: physical_plan::GatherMode::Ranges }, .. } =>
                crate::operator::parallel::gather(node, input, splits, *leader_end, keys, params, reader, control, memory, run),
            _ => {
                let handoff = RowHandoff::default();
                instantiate_node(node, inputs, reader, control, eval, memory, &handoff, &mut |rows| {
                    columnar::from_rows(&node.output, inputs.cache, memory, &handoff, rows, run)
                })
            }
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
            metrics.record_batch(node, max, count.map(|_| &mut *out));
            Ok(if count.is_some() { PullResult::Data } else { PullResult::End })
        })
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
    run(&mut |max| {
        let batch = sample.pull(|| pull(max), Vec::len)?;
        metrics.record_delivery(node, max, batch.as_ref().map(|rows| (rows.len(), rows.len(), 0)));
        Ok(batch)
    })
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
        let Operator { kind: OperatorKind::Scan { table, access: ScanAccess::Table(path) }, .. } = child else {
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
        active = Some((reader.scan(store, bounds)?, R::layout(store), sample));
    }), run)
}

fn instantiate_node<R: StatementReader>(
    node: &Operator<R::Table, R::Index>,
    inputs: Inputs<'_>,
    reader: &R,
    control: ExecContext<'_>,
    eval: EvalContext<'_>,
    memory: &MemoryBudget,
    handoff: &RowHandoff,
    run: &mut Run<'_, R::Error>,
) -> Result<(), R::Error> {
    // Only a cardinality-preserving projection may forward the tuple
    // bound. In particular, filters and grouping need the entire input.
    let control = match node {
        Operator { kind: OperatorKind::Projection { .. }, .. } | Operator { kind: OperatorKind::Sort { .. }, .. } => control,
        Operator { kind: OperatorKind::Limit { count, offset, .. }, .. } =>
            control.with_sort_bound(count.checked_add(*offset).and_then(|n| n.try_into().ok())),
        _ => control.with_sort_bound(None),
    };
    let params = inputs.parameters;
    let check = || control.check().map_err(R::Error::from);
    // Do not read beyond a directly enclosing LIMIT. Filters, ordering and
    // DISTINCT between the nodes must see the complete input.
    let (append, mut remaining, mut skip) = match node {
        Operator { kind: OperatorKind::Limit { input, count, offset }, .. } if *count != 0 => (&**input, *count, *offset),
        _ => (node, u64::MAX, 0),
    };
    if let Operator { kind: OperatorKind::Append { children }, .. } | Operator { kind: OperatorKind::ValueRows { children }, .. } = append {
        let (offset, count) = (skip, remaining);
        let mut dispatch = |run: &mut Run<'_, R::Error>| {
            let values = matches!(append, Operator { kind: OperatorKind::ValueRows { .. }, .. });
            if !values && children.iter().all(|child| matches!(child,
                Operator { kind: OperatorKind::Scan { access: ScanAccess::Table(path), .. }, .. }
                    if matches!(path, PrimaryScan::Serial(_)) || inputs.worker.is_some()))
            {
                return append_scans(children, inputs, reader, control, memory, &mut |pull| {
                    run(&mut |max| page(pull, &mut skip, &mut remaining, max))
                });
            }
            // A resumable arm can return a short batch without running its
            // sibling or evaluating later rows of its own projection.
            // The page bounds Append output, not sorts inside an arm's subqueries.
            let control = control.with_sort_bound(None);
            let mut state = OperatorState::start(append, memory);
            let ctx = Context { inputs, reader, control, eval, memory };
            let mut measurements = control.metrics.map(state::Measurements::new);
            // Only measure the children of this already timed invocation.
            let mut chunk = DataChunk::default();
            let mut pull = |max| {
                columnar::read_rows(&mut |max, output| {
                    output.clear();
                    let max = max.min(NonZeroUsize::new(column_batch::MAX_ROWS).unwrap());
                    if state.produce(append, &ctx, &mut measurements, &mut None, max, output)? {
                        Ok(batch::PullResult::Data)
                    } else {
                        Ok(batch::PullResult::End)
                    }
                }, max, &append.output, &mut chunk)
            };
            run(&mut |max| page(&mut pull, &mut skip, &mut remaining, max))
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
        Operator { kind: OperatorKind::ScalarApply { .. }, .. } | Operator { kind: OperatorKind::BindOuter { .. }, .. }
        | Operator { kind: OperatorKind::OneRow, .. } | Operator { kind: OperatorKind::Values { .. }, .. } | Operator { kind: OperatorKind::ScalarSubquery { .. }, .. }
        | Operator { kind: OperatorKind::Filter { .. }, .. } | Operator { kind: OperatorKind::Projection { .. }, .. } | Operator { kind: OperatorKind::Limit { .. }, .. }
        | Operator { kind: OperatorKind::Images { .. } | OperatorKind::ProjectSet { .. } | OperatorKind::Page { .. }
            | OperatorKind::Sample { .. } | OperatorKind::LockRows { .. } | OperatorKind::Recursive { .. }
            | OperatorKind::WindowAggregates { .. }, .. }
            => unreachable!("streaming operator handled by OperatorState"),
        Operator { kind: OperatorKind::FunctionScan { input, functions, ordinality, .. }, .. } => {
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
                        memory,
                    )?);
                    Ok(())
                })?;
                result.ok_or(Error::MissingInput)?
            } else {
                function_rows(functions, *ordinality, params, eval, memory)?
            };
            send_rows(
                Scan(|| {
                    check()?;
                    Ok(rows.next().transpose()?)
                }),
                run,
            )
        }
        Operator { kind: OperatorKind::Append { .. }, .. } | Operator { kind: OperatorKind::ValueRows { .. }, .. } => unreachable!(),
        Operator { kind: OperatorKind::MergeAppend { children, keys, input_layout }, .. } => {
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
        Operator { kind: OperatorKind::Join { outer, inner:physical_plan::Inner::Query(build),
            method:physical_plan::JoinMethod::CountedHash{probe}, .. }, .. } => {
            instantiate(&build.root, inputs, reader, control, eval, memory, &mut |keys| {
                let mut counts = crate::operator::full_hash::Counts::build(keys, control, memory)?;
                instantiate(outer, inputs, reader, control, eval, memory, &mut |rows| {
                    run(&mut |max| counts.next(rows, *probe, control, max))
                })
            })
        }
        Operator { kind: OperatorKind::Join { outer, inner, method, condition }, .. } => {
            let mut state = JoinState::new(condition, control);
            instantiate(outer, inputs, reader, control, eval, memory, &mut |child| {
                use physical_plan::InnerReuse;
                // Preparing a subquery normally executes it. A proven-empty
                // inner needs its row layout only, even for volatile projections.
                let storage = match (inner, condition.reuse) {
                    (physical_plan::Inner::Query(plan), InnerReuse::Empty) => inner::Prepared::Rows {
                        layout: &plan.output, values: Vec::new(), _memory: memory.reserve(),
                    },
                    (physical_plan::Inner::Query(plan), _) if condition.left_nulls.is_some() => {
                        inner::materialize(plan, inputs, reader, control, eval, memory)?
                    }
                    _ => inner::prepare(inner, inputs, reader, control, eval, memory, node)?,
                };
                let mut rejected = control.metrics.map(|_| 0u64);
                let (storage, reusable) = reuse_inner::<R>(
                    storage, inner, condition, inputs, reader, control, eval, memory, &mut rejected,
                )?;
                let prefiltered = matches!(condition.reuse, InnerReuse::Filtered { .. })
                    && matches!(storage, inner::Prepared::Buffered { .. });
                use physical_plan::JoinMethod;
                let (storage, probe) = match method {
                    JoinMethod::NestedLoop { probe } => (storage, *probe),
                    JoinMethod::Hash { .. } if !reusable => (storage, None),
                    JoinMethod::Hash { outer, inner } =>
                        (storage.with_lookup(reader, outer, *inner, control, memory, node)?, None),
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
                        |stored| {
                            if let Some(metrics) = control.metrics {
                                metrics.record_build(node, stored as u64, Some(stored));
                            }
                        }, control, memory, handoff, run,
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
                    let mut join = crate::operator::nested_loop::Preserved::build(|| {
                        control.check()?;
                        cursor.advance()?.map(|row| {
                            row.into_row_values(layout).map_err(|e| R::Error::from(Error::from(e)))
                        }).transpose()
                    }, memory)?;
                    let stored = join.len();
                    let mut counts = control.metrics.map(|_| Default::default());
                    run(&mut |limit| join.next(child, counts.as_mut(), width, condition.output, limit, handoff, |row| {
                        control.check()?;
                        qualify(row, condition, inputs, eval, reader, control, memory, &mut state)
                    }))?;
                    if let (Some(metrics), Some(reads)) = (control.metrics, counts) {
                        metrics.record_build(node, stored as u64, Some(stored));
                        metrics.record_probes(node, reads);
                    }
                    return Ok(());
                }
                let measure = control.metrics.filter(|_| matches!(method, JoinMethod::NestedLoop { .. }));
                let mut probes = measure.map(|_| crate::operator::ProbeStats::default());
                crate::operator::nested_loop::join_where(
                    child,
                    probe,
                    probes.as_mut(),
                    |left, key| {
                        let bounds = match key {
                            None => ScanBounds::Full,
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
        Operator { kind: OperatorKind::SubqueryFilter { outer, .. }, .. } => {
            instantiate(outer, inputs, reader, control, eval, memory, &mut |child| {
                let ctx = Context { inputs, reader, control, eval, memory };
                let (mut filter, mut active) = subquery::Filter::open(node, &ctx)?;
                run(&mut |max| filter.next(node, &ctx, &mut active, child, max))
            })
        }
        Operator { kind: OperatorKind::Gather { .. }, .. } => unreachable!("gather owns a column stream"),
        Operator { kind: OperatorKind::Scan { .. }, .. } => scan(node, inputs, reader, control, eval.outer, run),
        Operator { kind: OperatorKind::IndexNestedLoopJoin(join), .. } => {
            let mut probes = control.metrics.map(|_| crate::operator::ProbeStats::default());
            let state = join_rows(join, inputs, reader, control, eval, memory, run, probes.as_mut())?;
            state.record(control, node);
            if let (Some(metrics), Some(probes)) = (control.metrics, probes) {
                metrics.record_probes(node, probes);
            }
            Ok(())
        }
        Operator { kind: OperatorKind::WindowRows { input, conditions, .. }, .. } => {
            instantiate(input, inputs, reader, control, eval, memory, &mut |child| {
                let mut window = crate::operator::groups::WindowStream::open::<_, _, R::Error>(&node.kind, memory, eval)?;
                run(&mut |max| window.next(&node.kind, child, params, eval, &check, max))?;
                if !conditions.pass_through && !conditions.recheck.is_empty() {
                    if let Some(metrics) = control.metrics {
                        metrics.record_filter(node, window.removed());
                    }
                }
                Ok(())
            })
        }
        Operator { kind: OperatorKind::Sort { input, .. }, .. } | Operator { kind: OperatorKind::Distinct { input, .. }, .. }
        | Operator { kind: OperatorKind::SetOp { input, .. }, .. }
        | Operator { kind: OperatorKind::Aggregate { input, .. }, .. } =>
            unary(node, params, eval, memory, control, check, |child| {
                let child_control = if matches!(node, Operator { kind: OperatorKind::Sort { .. }, .. }) {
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
        Operator { kind: OperatorKind::Filter { predicates, .. }, .. } => {
            let state = state::FilterState::start(node, params, eval, control, &check)?;
            if matches!(state, state::FilterState::Reject) {
                return run(&mut |_| Ok(None));
            }
            open(&mut |child| run(&mut |max| {
                state.pull(node, predicates, params, eval, control, &check, child, max)
            }))
        }
        Operator { kind: OperatorKind::Projection { expressions, .. }, .. } => {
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
        Operator { kind: OperatorKind::Sort { input, input_layout, keys, presorted, window_order, .. }, .. } => {
            open(&mut |child| {
                let layout = crate::operator::groups::comparison_layout(input_layout, keys, eval)?;
                let order = SortContext::bind(keys, &layout, &check, memory)?;
                let mut sort = Sort::new(memory, *presorted, *window_order, control.sort_bound, crate::operator::projection::needs_row_order(input));
                run(&mut |max| sort.next_batch(&order, child, max))?;
                if let Some(metrics) = control.metrics {
                    metrics.record_sort(node, sort.stats);
                }
                Ok(())
            })
        }
        Operator { kind: OperatorKind::SetOp { .. } | OperatorKind::Aggregate { .. }, .. } => {
            open(&mut |child| {
                let mut state = crate::operator::groups::GroupStream::open(&node.kind, memory, eval)?;
                run(&mut |max| state.next(&node.kind, child, params, eval, memory, &check, max))
            })
        }
        Operator { kind: OperatorKind::Distinct { input_layout, keys, .. }, .. } => {
            open(&mut |child| {
                let layout = crate::operator::groups::comparison_layout(input_layout, keys, eval)?;
                crate::operator::groups::distinct(child, keys, &layout, memory, run)
            })
        }
        Operator { kind: OperatorKind::Limit { count, offset, .. }, .. } => {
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
) -> Result<impl BatchSource<Row = Vec<ScalarValue>, Error = R::Error> + 'a, R::Error> {
    control.check()?;
    let (mut direct, mut keys) = match key {
        IndexSearch::Point(v) if v.is_null() => (None, None),
        IndexSearch::SignedRange { lower, upper } if lower > upper => (None, None),
        _ => match reader.clustered_scan(table, index, key)? {
            Some(cursor) => (Some(cursor), None),
            None => (None, Some(reader.lookup(table, index, key)?)),
        },
    };
    let layout = R::layout(table);
    Ok(Scan(move || loop {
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
    }))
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
    let Operator { kind: OperatorKind::Scan { table, access }, .. } = owner else { return Err(R::invalid_row()) };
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
                        None => cursor.insert(match sample.clone() {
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
            let storage = prepare()?;
            let mut bound = Vec::new();
            let probes = search::bitmap(reader, &storage, access, outer, &mut bound)?;
            let searches = probes.iter().map(|(probe, key)| (probe, *key)).collect::<Vec<_>>();
            let mut check = || Ok(control.check()?);
            let mut merged = None;
            let mut inputs = control.metrics.map(|_| vec![crate::operator::ProbeStats::default(); searches.len()]);
            let sample = control.metrics.map(|_| &mut merged);
            let mut rows = reader.tuple_rows(&storage, &searches, sample, inputs.as_deref_mut(), &mut check)?;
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
            let storage = prepare()?;
            let probe = reader.prepare_index(&storage, index)?;
            if let IndexSearch::Endpoint(bounds) = key {
                let mut first = search::endpoint(reader, &storage, &probe, bounds, outer, control)?;
                return send_rows(Scan(move || Ok(first.take())), run);
            }
            if let IndexSearch::OuterAny(slots) = key {
                let keys = search::keys(slots, outer)?;
                let mut checks = (0..keys.len()).map(|_| || Ok(control.check()?)).collect::<Vec<_>>();
                let mut ranges = Vec::with_capacity(keys.len());
                for (value, check) in keys.into_iter().zip(&mut checks) {
                    let bounds = search::member(value);
                    ranges.push(reader.tuple_rows(&storage, &[(&probe, &bounds)], None, None, check)?);
                }
                let mut rows = ranges.into_iter().flatten();
                return send_rows(Scan(move || {
                    control.check()?;
                    rows.next().transpose()
                }), run);
            }
            let mut resolved = None;
            let Some(key) = search::resolve(key, outer, &mut resolved, || {
                if let Some(metrics) = control.metrics {
                    metrics.record_probes(owner, crate::operator::ProbeStats::default());
                }
            })? else { return run(&mut |_| Ok(None)) };
            if let IndexSearch::Tuple(bounds) = key {
                let mut check = || Ok(control.check()?);
                let mut locators = None;
                let sample = control.metrics.filter(|_| bounds.bitmap).map(|_| &mut locators);
                let mut rows = reader.tuple_rows(&storage, &[(&probe, bounds)], sample, None, &mut check)?;
                if let (Some(metrics), Some(rows)) = (control.metrics, locators) {
                    metrics.record_probes(owner, crate::operator::ProbeStats { loops: 1, rows });
                }
                return send_rows(Scan(move || {
                    control.check()?;
                    rows.next().transpose()
                }), run);
            }
            let source = index_rows(reader, &storage, &probe, key, control)?;
            send_rows(source, run)
        }
        ScanAccess::Table(PrimaryScan::Serial(_) | PrimaryScan::Point(_)) => unreachable!(),
        ScanAccess::Table(PrimaryScan::ParallelRanges(partitions)) => {
            let storage = prepare()?;
            let layout = R::layout(&storage);
            let snapshot = reader.snapshot(&storage, None)?;
            with_partitions(
                partitions.iter().cloned(),
                |range, cancelled| {
                    control.check()?;
                    let mut cursor = snapshot.open(range)?;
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
                },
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

fn join_rows<'a, R: StatementReader>(
    join: &IndexNestedLoopJoin<R::Table, R::Index>,
    inputs: Inputs<'_>,
    reader: &R,
    control: ExecContext<'_>,
    eval: EvalContext<'_>,
    memory: &'a MemoryBudget,
    run: &mut Run<'_, R::Error>,
    mut probes: Option<&mut crate::operator::ProbeStats>,
) -> Result<JoinState, R::Error> {
    let mut state = JoinState::new(&join.condition, control);
    instantiate(&join.outer, inputs, reader, control, eval, memory, &mut |outer| {
        let inner = reader.prepare(&join.inner.table)?;
        let index = reader.prepare_index(&inner, &join.inner.index)?;
        crate::operator::nested_loop::join_where(
            outer,
            Some(join.outer_slot),
            probes.as_deref_mut(),
            |_, key| {
                let search = search::nested(join, key.ok_or_else(R::invalid_row)?.clone());
                index_rows(reader, &inner, &index, &search, control)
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
    worker: Option<(usize, &[Option<usize>])>,
    reader: R,
    control: ExecContext<'_>,
    cache: &VectorCache,
    run: &mut ColumnRun<'_, R::Error>,
) -> Result<(), R::Error> {
    let slots = crate::operator::projection::scan_slots(input);
    super::streams::with_context(control, |eval, memory| {
        let local = column_cache(memory);
        let inputs = Inputs {
            cache: &local,
            emitting: true,
            parameters,
            worker,
            range: None,
            scan_slots: slots.as_deref(),
            constants: &apply::Constants::default(),
        };
        let ctx = Context { inputs, reader: &reader, control, eval, memory };
        OperatorState::run(input, ctx, &mut |pull| {
            let mut batch = DataChunk::default();
            run(&mut |max, output| {
                output.clear();
                if pull(max, &mut batch)? == PullResult::End {
                    return Ok(PullResult::End);
                }
                // Only the compact reply belongs to the receiving account.
                *output = batch.copy_to(&input.output, cache).map_err(Error::from)?;
                if let Some(metrics) = control.metrics {
                    // A merge may consume and rebuild this reply before the
                    // receiving edge can observe the original copy.
                    metrics.record_copy(input, output.take_copied_bytes());
                }
                batch.clear();
                Ok(PullResult::Data)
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

mod inner;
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
                } else if result.replace(value).is_some() {
                    return Err(physical_expr::Error::SubqueryCardinality.into());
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
    open_function_rows(functions, ordinality, |_, function| {
        function
            .expression
            .evaluate_set_reserved(parameters, eval, memory)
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
