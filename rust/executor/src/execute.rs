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

use std::num::NonZeroUsize;
use std::sync::atomic::{AtomicBool, Ordering};

use crate::plan::{IndexNestedLoopJoin, PhysicalNode, PhysicalPlan, PrimaryScan, ScanAccess};
use scalar::{Error, EvalContext};
use sql_types::RowLayout;
use values::{RowAccess, ScalarValue};

use crate::memory::{row_bytes, MemoryBudget};
use crate::plan::IndexSearch;
use crate::reader::{Invocation, LoopEnd};

impl<'a> Inputs<'a> {
    fn new(parameters: &'a [ScalarValue]) -> Self {
        Self { parameters, scan_slots: None, worker: None }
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
            PrimaryScan::Point(args) => crate::access::point(args, self.parameters, values),
            PrimaryScan::Serial(selection) => crate::access::resolve(*selection, self.parameters),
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
struct JoinState<'a> {
    constants: Vec<std::cell::OnceCell<(ScalarValue, crate::memory::Reservation<'a>)>>,
    rejected: Option<u64>,
}

impl JoinState<'_> {
    fn new<T, I>(condition: &crate::plan::JoinCondition<T, I>, control: ExecContext<'_>) -> Self {
        Self {
            constants: condition.on_probes.iter().map(|_| std::cell::OnceCell::new()).collect(),
            rejected: control.metrics.filter(|_| !condition.predicates.is_empty()).map(|_| 0),
        }
    }

    fn record<T, I>(&self, control: ExecContext<'_>, node: &PhysicalNode<T, I>) {
        if let (Some(metrics), Some(count)) = (control.metrics, self.rejected) {
            metrics.record_filter(node, count);
        }
    }
}

fn qualify<'a, R: StatementReader>(
    row: &[ScalarValue],
    condition: &crate::plan::JoinCondition<R::Table, R::Index>,
    parameters: &[ScalarValue],
    eval: EvalContext<'_>,
    reader: &R,
    control: ExecContext<'_>,
    memory: &'a MemoryBudget,
    state: &mut JoinState<'a>,
) -> Result<bool, R::Error> {
    let parent = eval.outer.unwrap_or_default()
        .get(..condition.parent_width).ok_or(Error::MissingInput)?;
    let slots: Vec<std::cell::OnceCell<Result<ScalarValue, R::Error>>> =
        condition.on_probes.iter().map(|_| std::cell::OnceCell::new()).collect();
    for expr in &condition.predicates {
        let value = expr.evaluate_with_borrowed_input(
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
                if let Some((value, _)) = state.constants[index].get() {
                    return Ok(value.view(declaration)?);
                }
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
                    let value = evaluate_probe(probe, parameters, reader, control, context, memory)?;
                    if probe.independent {
                        let mut held = memory.reserve();
                        held.grow(size_of::<ScalarValue>() + value.retained_payload_bytes())?;
                        state.constants[index].get_or_init(|| (value.clone(), held));
                    }
                    Ok(value)
                });
                Ok(value.as_ref().map_err(|_| Error::InvalidRow)?.view(declaration)?)
            },
            parameters,
            eval,
        );
        let value = match value {
            Ok(value) => value,
            Err(error) => {
                // The expression interface only transports scalar errors.
                // Prefer the original SQL error, e.g. a cardinality violation.
                for slot in slots {
                    if let Some(Err(error)) = slot.into_inner() {
                        return Err(error);
                    }
                }
                return Err(error.into());
            }
        };
        if value.truth().map_err(Error::from)? != scalar::Truth::True {
            if let Some(count) = &mut state.rejected {
                *count += 1;
            }
            return Ok(false);
        }
    }
    Ok(true)
}

use crate::operators::Sort;
use crate::projection::{filter, Project};
use crate::retrieval::{AnnScan, FulltextScan};
use crate::{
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

pub struct QueryBatches<'a, E> {
    layout: &'a RowLayout,
    root: Option<&'a mut Pull<'a, E>>,
    control: ExecContext<'a>,
}

impl<E: From<ReadInterruption>> QueryBatches<'_, E> {
    pub fn layout(&self) -> &RowLayout {
        self.layout
    }

    /// Pull up to `max_rows` owned rows. EOF or an error closes the stream.
    pub fn next_batch(&mut self, max_rows: NonZeroUsize) -> Result<Option<Vec<Vec<ScalarValue>>>, E> {
        let Some(root) = &mut self.root else {
            return Ok(None);
        };
        let result = self.control.check().map_err(E::from).and_then(|()| {
            let rows = root(max_rows)?;
            self.control.check()?;
            Ok(rows)
        });
        if !matches!(result, Ok(Some(_))) {
            self.root = None;
        }
        result
    }
}

pub fn execute<R: StatementReader>(
    plan: &PhysicalPlan<R::Table, R::Index>,
    parameters: &[ScalarValue],
    reader: &R,
    control: ExecContext<'_>,
    eval: EvalContext<'_>,
    mut consume: impl FnMut(QueryBatches<'_, R::Error>) -> Result<(), R::Error>,
) -> Result<(), R::Error> {
    let local;
    let memory = if let Some(budget) = reader.memory_budget() {
        budget
    } else {
        local = MemoryBudget::new(control.memory_budget_bytes(), control.spill_limit());
        &local
    };
    let execution = control.execution();
    let eval = eval.with_control(&execution);
    let ordered = crate::projection::needs_row_order(&plan.root);
    let slots = crate::projection::scan_slots(&plan.root);
    instantiate(
        &plan.root,
        Inputs { parameters, worker: None, scan_slots: slots.as_deref() },
        reader,
        control,
        eval,
        memory,
        &mut |root| {
            if ordered {
                let mut ordered_pull = |max| collect_rows(max, |_| root(NonZeroUsize::MIN));
                consume(QueryBatches { layout: &plan.output, root: Some(&mut ordered_pull), control })
            } else {
                consume(QueryBatches { layout: &plan.output, root: Some(root), control })
            }
        },
    )
}

#[derive(Clone, Copy)]
struct Inputs<'a> {
    worker: Option<(usize, &'a [Option<usize>])>,
    parameters: &'a [ScalarValue],
    scan_slots: Option<&'a [usize]>,
}

fn instantiate<R: StatementReader>(
    node: &PhysicalNode<R::Table, R::Index>,
    inputs: Inputs<'_>,
    reader: &R,
    control: ExecContext<'_>,
    eval: EvalContext<'_>,
    memory: &MemoryBudget,
    run: &mut Run<'_, R::Error>,
) -> Result<(), R::Error> {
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
    node: &PhysicalNode<T, I>,
    metrics: &crate::PlanMetrics,
    pull: &mut Pull<'_, E>,
    run: &mut Run<'_, E>,
) -> Result<(), E> {
    let mut sample = Invocation::new(metrics, node);
    run(&mut |max| {
        let result = pull(max);
        sample.observe(&result, Vec::len);
        result
    })
}

// Bare table scans have the Append output layout. Preserve the parent's
// selected slots and keep a single live cursor, even when some children
// have an exclusive owner and others are split among workers.
fn append_scans<R: StatementReader>(
    children: &[PhysicalNode<R::Table, R::Index>],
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
            if let Some(row) = Invocation::row(sample, cursor.advance())? {
                return Ok(Some(row.into_row_values(layout).map_err(Error::from)?));
            }
            active = None;
        }
        let Some(((index, child), slot)) = branches.next() else { return Ok(None) };
        let Some(branch) = inputs.append_child(index)? else { continue };
        let PhysicalNode::Scan { table, access: ScanAccess::Table(path) } = child else {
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
    node: &PhysicalNode<R::Table, R::Index>,
    inputs: Inputs<'_>,
    reader: &R,
    control: ExecContext<'_>,
    eval: EvalContext<'_>,
    memory: &MemoryBudget,
    run: &mut Run<'_, R::Error>,
) -> Result<(), R::Error> {
    // Only a cardinality-preserving projection may forward the tuple
    // bound. In particular, filters and grouping need the entire input.
    let control = match node {
        PhysicalNode::Projection { .. } | PhysicalNode::Sort { .. } => control,
        PhysicalNode::Limit { count, offset, .. } =>
            control.with_sort_bound(count.checked_add(*offset).and_then(|n| n.try_into().ok())),
        _ => control.with_sort_bound(None),
    };
    let params = inputs.parameters;
    let check = || control.check().map_err(R::Error::from);
    if let Some(crate::plan::ScalarApplication { outer, probes, filters, projection }) = node.scalar_application() {
        let projection = projection.map(Project::new);
        let mut rejected = control.metrics.filter(|_| !filters.is_empty()).map(|_| 0u64);
        let filters = scalar::bind_filter_constants(filters, params, eval)?;
        // Each invocation owns its snapshot and its optional key sets.
        // Keep the first scan lazy even for an unused CASE branch.
        let shared = crate::plan::ScalarProbe::shared_slots(probes);
        let memberships: Vec<_> = probes.iter().map(|_| std::cell::OnceCell::new()).collect();
        let lookups: Vec<_> = probes.iter().map(|_| std::cell::OnceCell::new()).collect();
        let buffered_tests: Vec<std::cell::OnceCell<Option<(Vec<Vec<ScalarValue>>, _)>>> =
            probes.iter().map(|_| std::cell::OnceCell::new()).collect();
        let constants: Vec<std::cell::OnceCell<(ScalarValue, _)>> =
            probes.iter().map(|_| std::cell::OnceCell::new()).collect();
        // This test reads only ancestor slots. Run it before opening the
        // local scan, with a new value for each enclosing invocation.
        for (probe, cell) in probes.iter().zip(&constants) {
            if !matches!(probe.kind, crate::plan::ProbeKind::StartupFilter) { continue; }
            control.check()?;
            let value = evaluate_probe(probe, params, reader, control, eval, memory)?;
            if value.truth().map_err(scalar::Error::from)? != scalar::Truth::True {
                return run(&mut |_| Ok(None));
            }
            let mut held = memory.reserve();
            held.grow(size_of::<ScalarValue>() + value.retained_payload_bytes())?;
            cell.get_or_init(|| (value, held));
        }
        instantiate(outer, inputs, reader, control, eval, memory, &mut |child| {
            let mut buffered = std::collections::VecDeque::new();
            let mut joined = None;
            let mut reservation = memory.reserve();
            let mut build = probes.iter().enumerate().find_map(|(i, probe)| {
                let crate::plan::ProbeKind::IntegerExists { outer, inner, strategy: crate::plan::ExistsStrategy::HashOuter } = probe.kind else { return None };
                let PhysicalNode::Scan { .. } = &probe.input else { return None };
                Some((i, &probe.input, outer, inner))
            });
            run(&mut |max| {
                if let Some((i, scan, outer, inner)) = build.take() {
                    let (rows, complete) = inner::right_semi_join(
                        child, reader, scan, node, outer, inner, control, &mut reservation,
                    )?;
                    buffered = rows;
                    if complete { joined = Some(i); }
                }
                collect_rows(max, |request| {
                    let batch = if !buffered.is_empty() {
                        buffered.drain(..request.get().min(buffered.len())).collect()
                    } else if joined.is_some() { return Ok(None); }
                    else if let Some(rows) = child(request)? { rows } else { return Ok(None) };
                    let mut output = Vec::new();
                    for left in batch {
                        // Treat each subquery as a lazy slot. CASE and COALESCE
                        // must not evaluate a branch the expression never reads.
                        let slots: Vec<_> = probes.iter().map(|_| std::cell::OnceCell::new()).collect();
                        let get = |slot: usize| -> Result<&ScalarValue, Error> {
                            if let Some(value) = left.get(slot) {
                                return Ok(value);
                            }
                            let index = slot - left.len();
                            let index = shared.as_ref().and_then(|map| map.get(index)).copied().unwrap_or(index);
                            let cell = slots.get(index).ok_or(scalar::Error::MissingInput)?;
                            if let Some((value, _)) = constants[index].get() {
                                return Ok(value);
                            }
                            let value = cell.get_or_init(|| {
                                let parent = left.as_slice();
                                if let crate::plan::ProbeKind::IntegerLookup { key, inner, output, first_only } =
                                    &probes[index].kind
                                {
                                    let scan = &probes[index].input;
                                    let previous = control.metrics.map(|_| lookups[index].get().map(Option::is_some));
                                    let result = inner::integer_lookup(
                                        &lookups[index],
                                        reader,
                                        scan,
                                        || key.evaluate_with_values(parent, params, eval),
                                        *inner,
                                        *output,
                                        *first_only,
                                        control,
                                        memory,
                                    )?;
                                    if let (Some(metrics), Some(previous)) = (control.metrics, previous) {
                                        let hit = previous == Some(true);
                                        metrics.record_probes(scan, crate::ProbeStats {
                                            loops: 1, rows: result.is_some().into(),
                                        });
                                        metrics.record_cache(scan, crate::CacheStats {
                                            hits: hit.into(), misses: (!hit).into(),
                                            overflows: (previous.is_none() && lookups[index].get().is_some_and(Option::is_none)).into(),
                                        });
                                    }
                                    return Ok(result.unwrap_or(ScalarValue::NULL));
                                }
                                if joined == Some(index) { return Ok(ScalarValue::bigint(1)); }
                                if let crate::plan::ProbeKind::IntegerExists { outer, inner, strategy } =
                                    probes[index].kind
                                {
                                    let value = inner::exists(
                                        (strategy != crate::plan::ExistsStrategy::Rescan).then_some(&memberships[index]),
                                        reader,
                                        &probes[index].input,
                                        inputs,
                                        parent.get(outer.0),
                                        inner,
                                        control,
                                        memory,
                                    )?;
                                    if let Some(metrics) = control.metrics {
                                        let matched = value.truth().map_err(scalar::Error::from)? == scalar::Truth::True;
                                        metrics.record_probes(&probes[index].input, crate::ProbeStats {
                                            loops: 1, rows: matched.into(),
                                        });
                                    }
                                    return Ok(value);
                                }
                                let context = EvalContext { outer: Some(parent), ..eval };
                                if let crate::plan::ProbeKind::RowTest {
                                    comparison, any, materialize: true, ..
                                } = &probes[index].kind {
                                    let cache = &buffered_tests[index];
                                    if cache.get().is_none() {
                                        let mut rows = Vec::new();
                                        let mut held = memory.reserve();
                                        let mut complete = true;
                                        instantiate(&probes[index].input, Inputs::new(params), reader,
                                            control, eval, memory, &mut |pull| {
                                                while let Some(batch) = pull(NonZeroUsize::MIN)? {
                                                    for row in batch {
                                                        let size = row_bytes(&row) + size_of::<Vec<ScalarValue>>();
                                                        if held.exceeds_sort_target(size) || held.grow(size).is_err() {
                                                            complete = false;
                                                            return Ok(());
                                                        }
                                                        rows.push(row);
                                                    }
                                                }
                                                Ok(())
                                            })?;
                                        // If it does not fit, discard the prefix and stream
                                        // on demand for this and all following outer rows.
                                        if let Some(metrics) = control.metrics {
                                            // A rejected row has already been read from the producer.
                                            let read = rows.len() as u64 + u64::from(!complete);
                                            metrics.record_build(&probes[index].input, read, complete.then_some(rows.len()));
                                        }
                                        cache.get_or_init(|| complete.then_some((rows, held)));
                                    }
                                    if let Some(Some((rows, _))) = cache.get() {
                                        let mut answer = ScalarValue::bigint(i64::from(!*any));
                                        let mut remaining = rows.iter();
                                        for row in remaining.by_ref() {
                                            control.check()?;
                                            let truth = compare_probe_row(comparison, row, params, context)?
                                                .truth().map_err(Error::from)?;
                                            match truth {
                                                scalar::Truth::Unknown => answer = ScalarValue::NULL,
                                                t if (t == scalar::Truth::True) == *any => {
                                                    answer = ScalarValue::bigint(i64::from(*any));
                                                    break;
                                                }
                                                _ => {}
                                            }
                                        }
                                        if let Some(metrics) = control.metrics {
                                            metrics.record_probes(&probes[index].input, crate::ProbeStats {
                                                loops: 1, rows: (rows.len() - remaining.len()) as u64,
                                            });
                                        }
                                        return Ok(answer);
                                    }
                                }
                                let value =
                                    evaluate_probe(&probes[index], params, reader, control, context, memory)?;
                                if probes[index].independent {
                                    let mut reservation = memory.reserve();
                                    reservation
                                        .grow(size_of::<ScalarValue>() + value.retained_payload_bytes())?;
                                    constants[index].get_or_init(|| (value.clone(), reservation));
                                }
                                Ok(value)
                            });
                            value.as_ref().map_err(|_| Error::InvalidRow)
                        };
                        let row = (|| -> Result<_, Error> {
                            for filter in filters.iter() {
                                let result = filter.evaluate_with_borrowed_input(
                                    |slot, ty| Ok(get(slot.0)?.view(ty)?),
                                    params,
                                    eval,
                                )?;
                                if result.truth()? != scalar::Truth::True {
                                    if let Some(count) = &mut rejected { *count += 1; }
                                    return Ok(None);
                                }
                            }
                            match &projection {
                                Some(project) => project.project_slots(get, params, eval).map(Some),
                                None => (0..left.len() + probes.len())
                                    .map(|slot| get(slot).cloned())
                                    .collect::<Result<Vec<_>, _>>()
                                    .map(Some),
                            }
                        })();
                        // The borrowed input interface can only carry scalar errors.
                        // Return the original storage or SQL error at this boundary.
                        if row.is_err() {
                            for slot in slots {
                                if let Some(Err(error)) = slot.into_inner() {
                                    return Err(error);
                                }
                            }
                        }
                        if let Some(row) = row? {
                            output.push(row);
                        }
                    }
                    Ok(Some(output))
                })
            })
        })?;
        if let (Some(metrics), Some(count)) = (control.metrics, rejected) {
            metrics.record_filter(node, count);
        }
        return Ok(());
    }
    // Do not read beyond a directly enclosing LIMIT. Filters, ordering and
    // DISTINCT between the nodes must see the complete input.
    let (append, mut remaining, mut skip) = match node {
        PhysicalNode::Limit { input, count, offset } if *count != 0 => (&**input, *count, *offset),
        _ => (node, u64::MAX, 0),
    };
    if let PhysicalNode::Append { children } | PhysicalNode::ValueRows { children } = append {
        let (offset, count) = (skip, remaining);
        let mut dispatch = |run: &mut Run<'_, R::Error>| {
            let values = matches!(append, PhysicalNode::ValueRows { .. });
            if !values && children.iter().all(|child| matches!(child,
                PhysicalNode::Scan { access: ScanAccess::Table(path), .. }
                    if matches!(path, PrimaryScan::Serial(_)) || inputs.worker.is_some()))
            {
                return append_scans(children, inputs, reader, control, memory, &mut |pull| {
                    run(&mut |max| page(pull, &mut skip, &mut remaining, max))
                });
            }
            let mut children = children.iter().enumerate();
            let mut rows = Vec::new().into_iter();
            let mut reservation = memory.reserve();
            send_rows(
                Scan(|| loop {
                    if let Some(row) = rows.next() {
                        return Ok(Some(row));
                    }
                    if remaining == 0 {
                        return Ok(None);
                    }
                    let Some((index,child)) = children.next() else { return Ok(None) };
                    let Some(mut branch) = inputs.append_child(index)? else { continue };
                    reservation.resize(0)?;
                    let mut buffer = Vec::new();
                    // Other branches can change the layout or require extra
                    // slots for filters or index probes. Bind those locally.
                    let selected;
                    if values || !matches!(child, PhysicalNode::Scan { access: ScanAccess::Table(_), .. }) {
                        selected = crate::projection::scan_slots(child);
                        branch.scan_slots = selected.as_deref();
                    }
                    instantiate(child, branch, reader, control, eval, memory, &mut |source| {
                        while let Some(batch) = page(source, &mut skip, &mut remaining, NonZeroUsize::new(64).unwrap())? {
                            check()?;
                            for row in batch {
                                if values && !buffer.is_empty() { return Err(Error::InvalidProgram.into()); }
                                reservation.grow(size_of::<Vec<ScalarValue>>().saturating_add(row_bytes(&row)))?;
                                buffer.push(row);
                            }
                        }
                        Ok(())
                    })?;
                    rows = buffer.into_iter();
                }),
                run,
            )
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
        PhysicalNode::ScalarApply { .. } => unreachable!(),
        PhysicalNode::Recursive { input, lookup, traversal, joined, distinct, predicates, expressions, parent_width } => {
            if eval.outer.unwrap_or_default().len() != *parent_width {
                return Err(Error::MissingInput.into());
            }
            instantiate(input, Inputs::new(params), reader, control, eval, memory, &mut |child| {
                let mut stats = control.metrics.map(|_| crate::RecursiveStats::default());
                recursive::iterate(child, reader, *lookup, traversal.as_deref(), joined.as_ref(),
                    *distinct, predicates, expressions, params, eval, memory, &check, stats.as_mut(), run)?;
                if let (Some(metrics), Some(sample)) = (control.metrics, stats) {
                    metrics.record_recursive(node, sample);
                }
                Ok(())
            })
        }
        PhysicalNode::Sample { input, block, percent, seed } => {
            let mut sample = sample::Sample::new(*block,percent,seed.as_deref(),params,eval)?;
            if sample.empty() {return run(&mut |_| Ok(None));}
            instantiate(input, Inputs::new(params), reader, control, eval, memory, &mut |child| {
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
        PhysicalNode::BindOuter { input } => {
            let outer = eval.outer.ok_or(Error::MissingInput)?;
            instantiate(input, inputs, reader, control, eval, memory, &mut |child| {
                run(&mut |max| {
                    Ok(child(max)?.map(|rows| rows.into_iter().map(|r| [outer, &r].concat()).collect()))
                })
            })
        }
        PhysicalNode::FunctionScan { input, function, ordinality, .. } => {
            let mut rows = if let Some(input) = input {
                let mut result = None;
                instantiate(input, inputs, reader, control, eval, memory, &mut |child| {
                    let args = child(NonZeroUsize::MIN)?.and_then(|mut rows| rows.pop())
                        .ok_or(Error::MissingInput)?;
                    let context = EvalContext { outer: Some(&args), ..eval };
                    result = Some(function_rows(function, *ordinality, params, context)?);
                    Ok(())
                })?;
                result.ok_or(Error::MissingInput)?
            } else {
                function_rows(function, *ordinality, params, eval)?
            };
            send_rows(
                Scan(|| {
                    check()?;
                    Ok(rows.next().transpose()?)
                }),
                run,
            )
        }
        PhysicalNode::Append { .. } | PhysicalNode::ValueRows { .. } => unreachable!(),
        PhysicalNode::MergeAppend { children, keys, input_layout } => {
            let layout = crate::groups::comparison_layout(input_layout, keys, eval)?;
            let bound = crate::plan::SortKey::bind_all(keys, &layout)?;
            let lhs = crate::projection::scan_slots(&children[0]);
            let rhs = crate::projection::scan_slots(&children[1]);
            let left_inputs = Inputs { parameters: params, worker: None, scan_slots: lhs.as_deref() };
            let right_inputs = Inputs { parameters: params, worker: None, scan_slots: rhs.as_deref() };
            instantiate(&children[0], left_inputs, reader, control, eval, memory, &mut |left| {
                instantiate(&children[1], right_inputs, reader, control, eval, memory, &mut |right| {
                    crate::operators::merge(left, right, &bound, memory, &check, run)
                })
            })
        }
        PhysicalNode::ProjectSet { input, targets } => {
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
        PhysicalNode::OneRow => {
            let mut pending = Some(vec![Vec::new()]);
            run(&mut |_| Ok(pending.take()))
        }
        PhysicalNode::Images { rows } => {
            let mut rows = rows.iter();
            send_rows(Scan(|| {
                check()?;
                Ok(rows.next().cloned())
            }), run)
        }
        PhysicalNode::Values { rows } => {
            let mut rows = rows.iter();
            send_rows(
                Scan(|| {
                    check()?;
                    rows.next()
                        .map(|row| {
                            row.iter().map(|e| e.evaluate_without_row(params, eval)).collect::<Result<_, _>>()
                        })
                        .transpose()
                        .map_err(R::Error::from)
                }),
                run,
            )
        }
        PhysicalNode::ScalarSubquery { input, result_type, .. } => {
            instantiate(input, inputs, reader, control, eval, memory, &mut |child| {
                let mut pending = true;
                run(&mut |_| {
                    if !std::mem::take(&mut pending) {
                        return Ok(None);
                    }
                    check()?;
                    let Some(result) = child(NonZeroUsize::MIN)? else {
                        return Ok(Some(vec![vec![ScalarValue::NULL]]));
                    };
                    if result.first().is_none_or(|row| row.len() != 1) {
                        return Err(Error::InvalidRow.into());
                    }
                    if result.len() != 1 || child(NonZeroUsize::MIN)?.is_some() {
                        return Err(Error::SubqueryCardinality.into());
                    }
                    result[0][0].validate_type(result_type).map_err(Error::from)?;
                    Ok(Some(result))
                })
            })
        }
        PhysicalNode::Join { outer, inner:crate::plan::Inner::Query(build),
            method:crate::plan::JoinMethod::CountedHash{probe}, .. } => {
            instantiate(&build.root, inputs, reader, control, eval, memory, &mut |keys| {
                let counts=crate::full_hash::Counts::build(keys,control,memory)?;
                instantiate(outer,inputs,reader,control,eval,memory,&mut |rows|counts.probe(rows,*probe,control,run))
            })
        }
        PhysicalNode::Join { outer, inner, condition, .. } if condition.lateral => {
            let mut state = JoinState::new(condition, control);
            let mut cache = memoize::Cache::new(condition.reuse, memory);
            let mut samples = control.metrics.map(|_| crate::ProbeStats::default());
            let mut events = control.metrics.map(|_| crate::CacheStats::default());
            instantiate(outer, inputs, reader, control, eval, memory, &mut |child| {
                crate::nested_loop::join_where(
                    child,
                    None,
                    samples.as_mut(),
                    |left, _| {
                        // A lateral child may reference both its left input
                        // and ancestors of the enclosing correlated query.
                        let prefixed;
                        let outer = if condition.parent_width == 0 {
                            left
                        } else {
                            let parent = eval.outer.unwrap_or_default()
                                .get(..condition.parent_width).ok_or(Error::MissingInput)?;
                            prefixed = [parent, left].concat();
                            &prefixed
                        };
                        let context = EvalContext { outer: Some(outer), ..eval };
                        let mut rows = cache.rows(left, events.as_mut(), || {
                            let crate::plan::Inner::Query(plan) = inner else { return Err(R::invalid_row()) };
                            let inner::Prepared::Rows { values, _memory, .. } =
                                inner::materialize(plan, params, reader, control, context, memory)?
                            else { return Err(R::invalid_row()) };
                            Ok::<_, R::Error>((values, _memory))
                        })?;
                        Ok(Scan(move || {
                            control.check()?;
                            Ok(rows.next())
                        }))
                    },
                    memory,
                    run,
                    condition.output,
                    |row| qualify(row, condition, params, eval, reader, control, memory, &mut state),
                )
            })?;
            state.record(control, node);
            if let (Some(metrics), Some(samples), Some(events)) = (control.metrics, samples, events) {
                metrics.record_probes(node, samples);
                if events.hits != 0 || events.misses != 0 {
                    metrics.record_cache(node, events);
                }
            }
            Ok(())
        }
        PhysicalNode::Join { outer, inner, method, condition } => {
            let mut state = JoinState::new(condition, control);
            instantiate(outer, inputs, reader, control, eval, memory, &mut |child| {
                use crate::plan::InnerReuse;
                // Preparing a subquery normally executes it. A proven-empty
                // inner needs its row layout only, even for volatile projections.
                let storage = match (inner, condition.reuse) {
                    (crate::plan::Inner::Query(plan), InnerReuse::Empty) => inner::Prepared::Rows {
                        layout: &plan.output, values: Vec::new(), _memory: memory.reserve(),
                    },
                    _ => inner::prepare(inner, params, reader, control, eval, memory, node)?,
                };
                let mut rejected = control.metrics.map(|_| 0u64);
                let storage = match condition.reuse {
                    InnerReuse::Filtered { outer_width } => {
                        storage.reuse(reader, InnerReuse::Materialize, control, memory, |row| {
                            for predicate in &condition.predicates {
                                let value = predicate.evaluate_with_borrowed_input(
                                    |slot, ty| {
                                        let index = slot.0.checked_sub(outer_width).ok_or(Error::MissingInput)?;
                                        Ok(row.get(index).ok_or(Error::MissingInput)?.view(ty)?)
                                    }, params, eval,
                                )?;
                                if value.truth()? != scalar::Truth::True {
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
                use crate::plan::JoinMethod;
                let (storage, probe) = match method {
                    JoinMethod::NestedLoop { probe } => (storage, *probe),
                    JoinMethod::Hash { outer, inner } =>
                        (storage.with_lookup(reader, outer, *inner, control, memory, node)?, None),
                    JoinMethod::HashPairs { keys, widths, .. } | JoinMethod::HashRightSemi { keys, widths } => {
                        let build_left = matches!(method,JoinMethod::HashPairs{build_left:true,..});
                        // A semi join emits the hashed candidate row only on its first match.
                        let semi = matches!(method,JoinMethod::HashRightSemi{..})
                            || build_left && condition.output == crate::plan::JoinOutput::Semi;
                        let layout = storage.layout::<R>();
                        let mut cursor = storage.scan(reader, ScanBounds::Full, None)?;
                        // A direct table on the probe side has no instantiated
                        // child. Count cursor reads, including a first empty read.
                        let mut probe = control.metrics.filter(|_| build_left)
                            .map(|_| crate::ProbeStats::default());
                        crate::full_hash::execute(child, || {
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
                        }, control, memory, run,
                        |row| qualify(row, condition, params, eval, reader, control, memory, &mut state))?;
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
                        let mut reads = control.metrics.map(|_| crate::ProbeStats::default());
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
                            crate::merge_join::right_anti(child, next, *exclusion, *candidate, control, run)?;
                        } else {
                            let mut inputs = control.metrics.map(|_| Default::default());
                            crate::merge_join::execute(
                                child, next, method, inputs.as_mut(), control, memory, run,
                                condition.output, condition.left_nulls,
                                |row| qualify(row, condition, params, eval, reader, control, memory, &mut state),
                            )?;
                            if let (Some(metrics), Some(inputs)) = (control.metrics, inputs) {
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
                        crate::plan::JoinOutput::PreserveLeft { null_width } => Some(null_width),
                        crate::plan::JoinOutput::Matches => None,
                        crate::plan::JoinOutput::Anti | crate::plan::JoinOutput::Semi => return Err(R::invalid_row()),
                    };
                    let mut counts = control.metrics.map(|_| Default::default());
                    crate::nested_loop::preserve_right(child, || {
                        control.check()?;
                        cursor.advance()?.map(|row| {
                            row.into_row_values(layout).map_err(|e| R::Error::from(Error::from(e)))
                        }).transpose()
                    }, memory, run, counts.as_mut(), width, null_width, |row| {
                        control.check()?;
                        qualify(row, condition, params, eval, reader, control, memory, &mut state)
                    })?;
                    if let (Some(metrics), Some((stored, reads))) = (control.metrics, counts) {
                        metrics.record_build(node, stored as u64, Some(stored));
                        metrics.record_probes(node, reads);
                    }
                    return Ok(());
                }
                let measure = control.metrics.filter(|_| matches!(method, JoinMethod::NestedLoop { .. }));
                let mut probes = measure.map(|_| crate::ProbeStats::default());
                crate::nested_loop::join_where(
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
                        qualify(row, condition, params, eval, reader, control, memory, &mut state)
                    },
                )?;
                if let (Some(metrics), Some(probes)) = (measure, probes) {
                    metrics.record_probes(node, probes);
                    if matches!(condition.reuse, InnerReuse::Materialize | InnerReuse::Filtered { .. })
                        && matches!(inner, crate::plan::Inner::Table(_)) {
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
        PhysicalNode::SubqueryFilter { outer, inner, predicates, test } => {
            use crate::plan::SubqueryTest;
            instantiate(outer, inputs, reader, control, eval, memory, &mut |child| {
                let storage = inner::prepare(inner, params, reader, control, eval, memory, node)?;
                // Building a key set, reading a saved batch, and probing
                // after a failed build are separate physical operations.
                let mut build_rows = control.metrics.map(|_| 0u64);
                let report_build = |read: Option<u64>, kept| {
                    if let (Some(metrics), Some(rows)) = (control.metrics, read) {
                        metrics.record_build(node, rows, kept);
                    }
                };
                let mut probes = control.metrics.map(|_| crate::ProbeStats::default());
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
                let mut pair_keys = None;
                let mut floating = match test {
                    SubqueryTest::Quantified { floating, .. } => floating.as_ref(),
                    _ => None,
                };
                let mut float_keys = None;
                let mut text = match test {
                    SubqueryTest::Quantified { text: Some(probe), .. } if probe.hashed() => Some(probe),
                    _ => None,
                };
                let mut text_keys = None;
                let buffer = matches!(storage, inner::Prepared::Table(..))
                    && test.materializes(predicates.len());
                let storage = match test {
                    SubqueryTest::Quantified { .. } if buffer =>
                        storage.reuse(reader, crate::plan::InnerReuse::Materialize, control, memory, |_| {
                            if let Some(read) = &mut build_rows { *read += 1; }
                            Ok(true)
                        })?,
                    SubqueryTest::Exists { membership: None, local, outer_width, .. }
                        if buffer => {
                            storage.reuse(reader, crate::plan::InnerReuse::Materialize, control, memory, |row| {
                                if let Some(read) = &mut build_rows { *read += 1; }
                                for &i in local {
                                    let value = predicates[i].evaluate_with_borrowed_input(
                                        |slot, declaration| {
                                            let index = slot.0.checked_sub(*outer_width).ok_or(Error::MissingInput)?;
                                            Ok(row.get(index).ok_or(Error::MissingInput)?.view(declaration)?)
                                        }, params, eval,
                                    )?;
                                    if value.truth()? != scalar::Truth::True { return Ok(false); }
                                }
                                Ok(true)
                            })?
                    }
                    _ => storage,
                };
                if buffer {
                    let kept = match &storage {
                        inner::Prepared::Buffered { values, .. } => Some(values.len()),
                        _ => None,
                    };
                    report_build(build_rows, kept);
                }
                let mut keys = None;
                let mut decision = None;
                run(&mut |max| {
                    collect_rows(max, |request| {
                        let Some(batch) = child(request)? else { return Ok(None) };
                        let candidates = batch.len();
                        let mut selected = Vec::new();
                        for left in batch {
                            if let Some((expr, slot)) = floating.take() {
                                let layout = storage.layout::<R>();
                                let ty = &layout.column(slot.0).ok_or_else(R::invalid_row)?.sql_type;
                                float_keys = storage.numeric_keys(reader, *slot, ty, control, memory, build_rows.as_mut())?
                                    .map(|set| (expr, set));
                                report_build(build_rows, float_keys.as_ref().map(|(_, set)| set.len()));
                            }
                            if let Some((expr, set)) = &float_keys {
                                let value = expr.evaluate_with_values(&left, params, eval)?;
                                if value.as_float().map_err(Error::from)?
                                    .is_some_and(|v| set.contains(inner::float_key(v))) {
                                    selected.push(left);
                                }
                                continue;
                            }
                            if let Some(probe) = text.take() {
                                text_keys = storage.text_keys(reader, probe.inner, control, memory, build_rows.as_mut())?.map(|set| (probe, set));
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
                            if let Some([(a, x), (b, y)]) = pair.take() {
                                pair_keys = pair_keys::build(&storage, reader, [x, y], control, memory, build_rows.as_mut())?
                                    .map(|index| ([a,b],index));
                                report_build(build_rows, pair_keys.as_ref().map(|(_, set)| set.len()));
                            }
                            if let Some(([a,b],index)) = &pair_keys {
                                let x = left.get(a.0).ok_or(Error::MissingInput)?.as_i64().map_err(Error::from)?;
                                let y = left.get(b.0).ok_or(Error::MissingInput)?.as_i64().map_err(Error::from)?;
                                if index.accepts(x,y,matches!(test,SubqueryTest::Quantified { any:true,.. })) {
                                    selected.push(left);
                                }
                                continue;
                            }
                            if let Some((outer, inner)) = membership.take() {
                                keys = storage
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
                                let matches = |expr: &scalar::PhysicalExpr| -> Result<bool, Error> {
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
                                    Ok(value.truth()? == scalar::Truth::True)
                                };
                                for (index, predicate) in predicates.iter().enumerate() {
                                    if matches!(storage, inner::Prepared::Buffered { .. })
                                        && matches!(test, SubqueryTest::Exists { local, .. } if local.contains(&index)) {
                                        continue;
                                    }
                                    if !matches(predicate)? {
                                        continue 'probe;
                                    }
                                }
                                match test {
                                    SubqueryTest::Exists { negated, .. } => break !*negated,
                                    SubqueryTest::Quantified { comparison, any, .. } => {
                                        // WHERE treats UNKNOWN as a failed test. ANY continues,
                                        // whereas ALL can already reject the outer row.
                                        let pass = matches(comparison)?;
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
                if let (Some(metrics), Some(probes), Some(removed)) = (control.metrics, probes, removed) {
                    metrics.record_probes(node, probes);
                    metrics.record_filter(node, removed);
                }
                Ok(())
            })
        }
        PhysicalNode::Gather { input, mode: crate::plan::GatherMode::SingleCopy, .. } =>
            single_copy::gather(node, input, params, reader, control, run),
        PhysicalNode::Gather { input, keys, mode: crate::plan::GatherMode::Partitions { workers, owners }, .. } =>
            partition_workers::gather(node, input, *workers, owners, keys, params, reader, control, memory, run),
        PhysicalNode::Gather { input, splits, leader_end, keys, mode: crate::plan::GatherMode::Ranges } =>
            crate::parallel::gather(node, input, splits, *leader_end, keys, params, reader, control, memory, run),
        PhysicalNode::Scan { .. } => scan(node, inputs, reader, control, eval.outer, run),
        PhysicalNode::IndexNestedLoopJoin(join) => {
            let mut probes = control.metrics.map(|_| crate::ProbeStats::default());
            let state = join_rows(join, inputs, reader, control, eval, memory, run, probes.as_mut())?;
            state.record(control, node);
            if let (Some(metrics), Some(probes)) = (control.metrics, probes) {
                metrics.record_probes(node, probes);
            }
            Ok(())
        }
        PhysicalNode::WindowAggregates { input, input_layout, partition, peers, conditions, expressions, outputs } => {
            let layout = crate::groups::comparison_layout(input_layout, partition.iter().chain(peers), eval)?;
            instantiate(input, inputs, reader, control, eval, memory, &mut |child| {
                crate::groups::window_aggregates(child, partition, peers, &layout, expressions, outputs, eval, &check, memory,
                    &mut |rows| crate::groups::run_condition::apply(rows, partition, &layout, conditions, memory,
                        control.metrics.map(|metrics| |n| metrics.record_filter(node, n)), run))
            })
        }
        PhysicalNode::WindowRows { input, input_layout, partition, peers, conditions, outputs, frame } => {
            let layout = crate::groups::comparison_layout(input_layout, partition.iter().chain(peers), eval)?;
            instantiate(input, inputs, reader, control, eval, memory, &mut |child| {
                crate::groups::window_rows(child, partition, peers, &layout, outputs, frame.as_deref(), conditions, eval, &check, memory,
                    &mut |rows| crate::groups::run_condition::apply(rows, partition, &layout, conditions, memory,
                        control.metrics.map(|metrics| |n| metrics.record_filter(node, n)), run))
            })
        }
        PhysicalNode::LockRows { input, marks, policy } => {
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
        PhysicalNode::Page { input, count, offset, ties } => {
            use crate::plan::RowBound;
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
                let bound = crate::plan::SortKey::bind_all(keys, layout)?;
                let mut boundary = None;
                let mut reservation = memory.reserve();
                run(&mut |max| {
                    if remaining != 0 {
                        let rows = page(child, &mut skip, &mut remaining, max)?;
                        if remaining == 0 {
                            let last = rows.as_ref().and_then(|rows| rows.last()).ok_or(Error::InvalidRow)?;
                            let values = crate::groups::group_keys(last, keys)?;
                            reservation.resize(row_bytes(&values))?;
                            boundary = Some(values);
                        }
                        return Ok(rows);
                    }
                    // Request one candidate at a time. Do not run expressions
                    // or acquire locks beyond the first non-peer.
                    let Some(values) = &boundary else { return Ok(None) };
                    let Some(rows) = child(NonZeroUsize::MIN)? else { return Ok(None) };
                    if crate::groups::same_group(values, rows.first().ok_or(Error::InvalidRow)?, &bound)? {
                        Ok(Some(rows))
                    } else {
                        boundary = None;
                        Ok(None)
                    }
                })
            })
        }
        PhysicalNode::Limit { input, count: 0, .. } => {
            validate_tables(input, reader)?;
            run(&mut |_| Ok(None))
        }
        PhysicalNode::Filter { input, .. } | PhysicalNode::Projection { input, .. }
        | PhysicalNode::Sort { input, .. } | PhysicalNode::Distinct { input, .. }
        | PhysicalNode::SetOp { input, .. }
        | PhysicalNode::Aggregate { input, .. } | PhysicalNode::Limit { input, .. } =>
            unary(node, params, eval, memory, control, check, |child| {
                let child_control = if matches!(node, PhysicalNode::Sort { .. }) {
                    control.with_sort_bound(None)
                } else {control};
                instantiate(input, inputs, reader, child_control, eval, memory, child)
            }, run),

    }
}

/// The same operators can run over a storage cursor or a worker's partition.
pub(super) fn unary<T, I, E: From<Error> + From<crate::MemoryLimit>>(
    node: &PhysicalNode<T, I>, params: &[ScalarValue], eval: EvalContext<'_>,
    memory: &MemoryBudget, control: ExecContext<'_>, check: impl Fn() -> Result<(), E>,
    open: impl FnOnce(&mut Run<'_, E>) -> Result<(), E>, run: &mut Run<'_, E>,
) -> Result<(), E> {
    match node {
        PhysicalNode::Filter { predicates, input } => {
            if let (Some(slot), Some(row)) = (node.comparison_slot(), eval.outer) {
                if slot.0 < row.len() {
                    check()?;
                    let value = predicates[0].evaluate_with_values(row, params, eval)?;
                    return if value.truth().map_err(scalar::Error::from)? == scalar::Truth::True {
                        open(run)
                    } else {
                        run(&mut |_| Ok(None))
                    };
                }
            }
            if let Some((slot, negated)) = node.outer_null_test() {
                if let Some(value) = eval.outer.and_then(|row| row.get(slot.0)) {
                    check()?;
                    return if value.is_null() != negated {
                        open(run)
                    } else {
                        run(&mut |_| Ok(None))
                    };
                }
            }
            if let [predicate] = predicates.as_slice() {
                if matches!(**input, PhysicalNode::Join { .. }) && scalar::startup_test(predicate) {
                    check()?;
                    return if predicate.evaluate_without_row(params, eval)?.truth().map_err(scalar::Error::from)? == scalar::Truth::True {
                        open(run)
                    } else {
                        run(&mut |_| Ok(None))
                    };
                }
                if let scalar::PhysicalExprKind::Constant(value) = predicate.kind() {
                    if value.truth().map_err(scalar::Error::from)? != scalar::Truth::True {
                        return run(&mut |_| Ok(None));
                    }
                }
            }
            let mut recheck = control.metrics.and_then(|_| input.bitmap_recheck());
            let mut predicates = predicates.as_slice();
            if let (Some(row), Some(last)) = (eval.outer, node.parameter_comparison()) {
                if last.0 < row.len() {
                    check()?;
                    let value = predicates[0].evaluate_with_values(row, params, eval)?;
                    if value.truth().map_err(scalar::Error::from)? != scalar::Truth::True {
                        return run(&mut |_| Ok(None));
                    }
                    predicates = &predicates[1..];
                    recheck = recheck.and_then(|i| i.checked_sub(1));
                }
            }
            let predicates = scalar::bind_filter_constants(predicates, params, eval)?;
            open(&mut |child| {
                // Opening a filter does not imply the parent requested rows.
                let mut removed = None;
                let mut rechecked = 0;
                run(&mut |max| {
                    let removed = removed.get_or_insert(0);
                    collect_rows(max, |request| {
                        check()?;
                        let Some(batch) = child(request)? else { return Ok(None) };
                        let before = batch.len();
                        // Specialize the ordinary path with an empty observer.
                        // Never evaluate a losing predicate a second time.
                        let passed = match recheck {
                            Some(slot) => filter(batch, &predicates, params, eval, |i| {
                                rechecked += u64::from(i == slot);
                            })?,
                            None => filter(batch, &predicates, params, eval, |_| {})?,
                        };
                        if control.metrics.is_some() { *removed += (before - passed.len()) as u64; }
                        Ok(Some(passed))
                    })
                })?;
                if let (Some(metrics), Some(removed)) = (control.metrics, removed) {
                    metrics.record_filter(node, removed);
                    if recheck.is_some() {
                        metrics.record_recheck(node, rechecked);
                    }
                }
                Ok(())
            })
        }
        PhysicalNode::Projection { expressions, .. } => {
            let projection = Project::new(expressions);
            open(&mut |child| {
                run(&mut |max| {
                    child(max)?
                        .map(|rows| projection.apply(rows, params, eval))
                        .transpose()
                        .map_err(E::from)
                })
            })
        }
        PhysicalNode::Sort { input_layout, keys, presorted, window_order, .. } => {
            open(&mut |child| {
                let layout = crate::groups::comparison_layout(input_layout, keys, eval)?;
                let mut sort = Sort::new(keys, &layout, &check, memory)?.with_prefix(*presorted)?;
                sort.window_order = *window_order;
                if *presorted == 0 && !*window_order {
                    sort.bound = control.sort_bound.filter(|&n| n > 0);
                }
                run(&mut |max| sort.next_batch(child, max))?;
                if let Some(metrics) = control.metrics {
                    metrics.record_sort(node, sort.stats);
                }
                Ok(())
            })
        }
        PhysicalNode::SetOp { input_layout, keys, operator, hashed, .. } => {
            open(&mut |child| {
                let layout = crate::groups::comparison_layout(input_layout, keys, eval)?;
                if *hashed {
                    return crate::groups::hash_set_op(child, &layout, keys, *operator, memory, &check, run);
                }
                crate::groups::set_op(child, keys, &layout, *operator, memory, &check, run)
            })
        }
        PhysicalNode::Distinct { input_layout, keys, .. } => {
            open(&mut |child| {
                let layout = crate::groups::comparison_layout(input_layout, keys, eval)?;
                crate::groups::distinct(child, keys, &layout, memory, run)
            })
        }
        PhysicalNode::Aggregate { input_layout, keys, sets, expressions, hashed, .. } => {
            open(&mut |child| {
                let layout = crate::groups::comparison_layout(input_layout, keys, eval)?;
                if *hashed {
                    crate::groups::hash_aggregate(child, !sets.is_empty(), keys, &layout, expressions, params, eval, &check, memory, run)
                } else if sets.is_empty() {
                    crate::groups::aggregate(child, keys, &layout, expressions, params, eval, &check, memory, run)
                } else {
                    crate::groups::grouping_sets(child, sets, &layout, expressions, params, eval, &check, memory, run)
                }
            })
        }
        PhysicalNode::Limit { count, offset, .. } => {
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
    mut node: &PhysicalNode<R::Table, R::Index>,
    reader: &R,
) -> Result<(), R::Error> {
    while let Some(input) = node.unary_input() {
        if let PhysicalNode::LockRows { marks, .. } = node {
            for mark in marks {
                reader.prepare_row_lock(input.locking_table(mark.source).ok_or(Error::MissingInput)?)?;
            }
        }
        node = input;
    }
    let condition = match node {
        PhysicalNode::Join { condition, .. } => Some(condition),
        PhysicalNode::IndexNestedLoopJoin(join) => Some(&join.condition),
        _ => None,
    };
    if let Some(condition) = condition {
        for probe in &condition.on_probes {
            validate_tables(&probe.input, reader)?;
        }
    }
    match node {
        PhysicalNode::MergeAppend { children, .. } => {
            for child in children.iter() {
                validate_tables(child, reader)?;
            }
        }
        PhysicalNode::Append { children } | PhysicalNode::ValueRows { children } => {
            for child in children {
                validate_tables(child, reader)?;
            }
        }
        PhysicalNode::FunctionScan { .. } => {}
        PhysicalNode::Scan { access: ScanAccess::Ann(_) | ScanAccess::Fulltext(_), .. }
        | PhysicalNode::OneRow
        | PhysicalNode::Images { .. }
        | PhysicalNode::Values { .. } => {}
        PhysicalNode::Scan { table, .. } => {
            reader.prepare(table)?;
        }
        PhysicalNode::ScalarApply { outer, probes } => {
            validate_tables(outer, reader)?;
            for probe in probes {
                validate_tables(&probe.input, reader)?;
            }
        }
        PhysicalNode::Join { outer, inner, .. } | PhysicalNode::SubqueryFilter { outer, inner, .. } => {
            validate_tables(outer, reader)?;
            match inner {
                crate::plan::Inner::Table(table) => {
                    reader.prepare(table)?;
                }
                crate::plan::Inner::Query(plan) => validate_tables(&plan.root, reader)?,
            }
        }
        PhysicalNode::IndexNestedLoopJoin(join) => {
            validate_tables(&join.outer, reader)?;
            reader.prepare(&join.inner.table)?;
        }
        _ => unreachable!("unary inputs have been traversed"),
    }
    Ok(())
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
            return Ok(cursor.advance()?.map(|row| row.into_row_values(layout).map_err(Error::from)).transpose()?);
        }
        let Some(key) = keys.as_mut().and_then(Iterator::next).transpose()? else {
            return Ok(None);
        };
        let mut point = reader.scan(table, ScanBounds::Encoded(key.as_ref()))?;
        if let Some(base) = point.advance()? {
            return Ok(Some(base.into_row_values(layout).map_err(Error::from)?));
        };
    }))
}

fn scan<R: StatementReader>(
    owner: &PhysicalNode<R::Table, R::Index>,
    inputs: Inputs<'_>,
    reader: &R,
    control: ExecContext<'_>,
    outer: Option<&[ScalarValue]>,
    run: &mut Run<'_, R::Error>,
) -> Result<(), R::Error> {
    control.check()?;
    let PhysicalNode::Scan { table, access } = owner else { return Err(R::invalid_row()) };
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
            use crate::plan::{HeapFetch, TupleSearch};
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
                            comparison: scalar::Comparison::Eq,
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
            let mut inputs = control.metrics.map(|_| vec![crate::ProbeStats::default(); searches.len()]);
            let sample = control.metrics.map(|_| &mut merged);
            let mut rows = reader.tuple_rows(&storage, &searches, sample, inputs.as_deref_mut(), &mut check)?;
            if let (Some(metrics), Some(inputs), Some(rows)) = (control.metrics, inputs, merged) {
                metrics.record_probes(owner, crate::ProbeStats { loops: 1, rows });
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
                let mut first = reader.index_endpoint(&storage, &probe, bounds)?;
                return send_rows(Scan(move || Ok(first.take().map(|n| vec![ScalarValue::bigint(n)]))), run);
            }
            let bound;
            let key = if let IndexSearch::OuterTuple { slots, covered } = key {
                let row = outer.ok_or(Error::MissingInput)?;
                let mut values = Vec::with_capacity(slots.len());
                for slot in slots {
                    let value = row.get(slot.0).ok_or(Error::MissingInput)?;
                    if value.is_null() { return run(&mut |_| Ok(None)); }
                    values.push(value.clone());
                }
                bound = IndexSearch::Tuple(crate::plan::TupleSearch {
                    bound: values, comparison: scalar::Comparison::Eq,
                    heap: Some(if *covered { crate::plan::HeapFetch::CoveredPrefix }
                        else { crate::plan::HeapFetch::Ordered }), bitmap: false,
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
                    let bounds = crate::plan::TupleSearch {
                        heap: Some(crate::plan::HeapFetch::Member { position: 0, covered: true }),
                        bound: vec![ScalarValue::bigint(value)],
                        comparison: scalar::Comparison::Eq,
                        bitmap: false,
                    };
                    ranges.push(reader.tuple_rows(&storage, &[(&probe, &bounds)], None, None, check)?);
                }
                let mut rows = ranges.into_iter().flatten();
                return send_rows(Scan(move || {
                    control.check()?;
                    rows.next().transpose()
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
                        metrics.record_probes(owner, crate::ProbeStats::default());
                    }
                    return run(&mut |_| Ok(None));
                }
                bound = IndexSearch::Tuple(crate::plan::TupleSearch {
                    heap: Some(crate::plan::HeapFetch::BitmapPoints),
                    bound: values, comparison: scalar::Comparison::Eq, bitmap: true,
                });
                &bound
            } else if let IndexSearch::OuterBitmap(slot) = key {
                let value = outer.and_then(|row| row.get(slot.0)).ok_or(Error::MissingInput)?;
                if value.is_null() {
                    if let Some(metrics) = control.metrics {
                        metrics.record_probes(owner, crate::ProbeStats::default());
                    }
                    return run(&mut |_| Ok(None));
                }
                bound = IndexSearch::Tuple(crate::plan::TupleSearch {
                    heap: Some(crate::plan::HeapFetch::BitmapPoints),
                    bound: vec![value.clone()], comparison: scalar::Comparison::Eq, bitmap: true,
                });
                &bound
            } else if let IndexSearch::OuterSigned { slot, comparison } = key {
                use scalar::Comparison::*;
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
                let (comparison, value) = if *comparison == scalar::Comparison::Gt {
                    let Some(next) = value.as_i64().map_err(Error::from)?.and_then(|n| n.checked_add(1)) else {
                        return run(&mut |_| Ok(None));
                    };
                    (scalar::Comparison::Ge, ScalarValue::bigint(next))
                } else {
                    (*comparison, value.clone())
                };
                bound = IndexSearch::Tuple(crate::plan::TupleSearch {
                    heap: Some(crate::plan::HeapFetch::CoveredPrefix),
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
                    IndexSearch::Tuple(crate::plan::TupleSearch {
                        heap: Some(crate::plan::HeapFetch::Member { position: *position, covered: *covered }),
                        bound: vec![value.clone()], comparison: scalar::Comparison::Eq, bitmap: false,
                    })
                };
                &bound
            } else { key };
            if let IndexSearch::Tuple(bounds) = key {
                let mut check = || Ok(control.check()?);
                let mut locators = None;
                let sample = control.metrics.filter(|_| bounds.bitmap).map(|_| &mut locators);
                let mut rows = reader.tuple_rows(&storage, &[(&probe, bounds)], sample, None, &mut check)?;
                if let (Some(metrics), Some(rows)) = (control.metrics, locators) {
                    metrics.record_probes(owner, crate::ProbeStats { loops: 1, rows });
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
            let storage = reader.prepare(table)?;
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
    mut probes: Option<&mut crate::ProbeStats>,
) -> Result<JoinState<'a>, R::Error> {
    let mut state = JoinState::new(&join.condition, control);
    instantiate(&join.outer, inputs, reader, control, eval, memory, &mut |outer| {
        let inner = reader.prepare(&join.inner.table)?;
        let index = reader.prepare_index(&inner, &join.inner.index)?;
        crate::nested_loop::join_where(
            outer,
            Some(join.outer_slot),
            probes.as_deref_mut(),
            |_, key| {
                let value = key.ok_or_else(R::invalid_row)?.clone();
                let search = match join.suffix {
                    Some(n) if !value.is_null() => IndexSearch::Tuple(crate::plan::TupleSearch {
                        bound: vec![value, ScalarValue::bigint(i64::from(n))],
                        heap: None, comparison: scalar::Comparison::Eq, bitmap: false,
                    }),
                    _ => IndexSearch::Point(value),
                };
                index_rows(reader, &inner, &index, &search, control)
            },
            memory,
            run,
            join.condition.output,
            |row| qualify(row, &join.condition, inputs.parameters, eval, reader, control, memory, &mut state),
        )
    })?;
    Ok(state)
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
pub(crate) mod portal;
mod partition_workers;
mod single_copy;
mod pair_keys;
mod sample;
mod recursive;
mod memoize;
mod project_set;

fn compare_probe_row(
    comparison: &scalar::PhysicalExpr,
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
    probe: &crate::plan::ScalarProbe<R::Table, R::Index>,
    parameters: &[ScalarValue],
    reader: &R,
    control: ExecContext<'_>,
    context: EvalContext<'_>,
    memory: &MemoryBudget,
) -> Result<ScalarValue, R::Error> {
    use crate::plan::ProbeKind;
    let mut result = None;
    let mut elements = Vec::new();
    let mut reservation = memory.reserve();
    instantiate(&probe.input, Inputs::new(parameters), reader, control, context, memory, &mut |inner| {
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
                        scalar::Truth::Unknown => result=Some(ScalarValue::NULL),
                        t if (t==scalar::Truth::True)==*any => {
                            result=Some(ScalarValue::bigint(i64::from(*any)));
                            return Ok(());
                        }
                        _=>{}
                    }
                    continue;
                }
                let value = if let ProbeKind::Row(types) = &probe.kind {
                    if types.len() != right.len() {
                        return Err(scalar::Error::InvalidRow.into());
                    }
                    scalar::record::construct(right, types)?
                } else {
                    right.pop().ok_or(scalar::Error::InvalidRow)?
                };
                if let ProbeKind::Array(ty) = probe.kind {
                    let element = (!value.is_null()).then(|| scalar::postgres_text(&value, ty)).transpose()?;
                    reservation.grow(std::mem::size_of::<Option<String>>() + element.as_ref().map_or(0, String::capacity))?;
                    elements.push(element);
                } else if result.replace(value).is_some() {
                    return Err(scalar::Error::SubqueryCardinality.into());
                }
            }
        }
        Ok(())
    })?;
    Ok(if let ProbeKind::RowTest{any,..}=probe.kind {
        result.unwrap_or_else(||ScalarValue::bigint(i64::from(!any)))
    } else if let ProbeKind::Array(ty) = probe.kind {
        scalar::collect_array(elements, ty)?
    } else {
        result.unwrap_or(ScalarValue::NULL)
    })
}

fn function_rows(
    function: &scalar::PhysicalExpr,
    ordinality: bool,
    parameters: &[ScalarValue],
    eval: EvalContext<'_>,
) -> Result<scalar::SetRows, scalar::Error> {
    let rows = function.evaluate_set(parameters, eval)?;
    if !ordinality {
        return Ok(rows);
    }
    Ok(Box::new((1_i64..).zip(rows).map(|(number, row)| {
        let mut row = row?;
        row.push(ScalarValue::bigint(number));
        Ok(row)
    })))
}
