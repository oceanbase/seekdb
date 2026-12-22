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
use std::sync::atomic::Ordering;

use crate::plan::{PhysicalNode, PhysicalPlan, PrimaryScan, ScanAccess};
use scalar::{Error, EvalContext};
use sql_types::RowLayout;
use values::{RowAccess, ScalarValue};

use crate::memory::{row_bytes, MemoryBudget};
use crate::plan::IndexSearch;

impl<'a> Inputs<'a> {
    fn new(parameters: &'a [ScalarValue]) -> Self {
        Self { parameters, scan_slots: None }
    }
}

fn qualify(
    row: &[ScalarValue],
    condition: &crate::plan::JoinCondition,
    parameters: &[ScalarValue],
    eval: EvalContext<'_>,
) -> Result<bool, Error> {
    let parent = eval.outer.unwrap_or_default()
        .get(..condition.parent_width).ok_or(Error::MissingInput)?;
    for expr in &condition.predicates {
        let value = expr.evaluate_with_borrowed_input(
            |slot, declaration| {
                let input = if slot.0 < parent.len() {
                    &parent[slot.0]
                } else {
                    row.get(slot.0 - parent.len()).ok_or(Error::MissingInput)?
                };
                Ok(input.view(declaration)?)
            },
            parameters,
            eval,
        )?;
        if value.truth()? != scalar::Truth::True {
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

fn send_rows<E>(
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
        Inputs { parameters, scan_slots: slots.as_deref() },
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
    let ctx = Context { reader, control, inputs, eval, memory };
    let mut root = PlanState::start(node, memory);
    // A statement may borrow a storage cursor (including scoped workers) for
    // the duration of consumption. Append and correlated children open their
    // own sources lazily. All operators above a scan use the same pull path.
    let mut input = node;
    loop {
        input = match input {
            PhysicalNode::Limit { count: 0, .. } => break,
            PhysicalNode::ScalarApply { outer, .. }
            | PhysicalNode::NestedLoop { outer, .. }
            | PhysicalNode::SubqueryFilter { outer, .. } => outer,
            PhysicalNode::IndexNestedLoopJoin(join) => &join.outer,
            PhysicalNode::Scan { table, access } => {
                return scan(table, access, inputs, reader, control, &mut |source| {
                    let mut stream = Some(source);
                    run(&mut |max| root.next(node, &ctx, &mut stream, max))
                });
            }
            _ => match input.unary_input() {
                Some(child) => child,
                None => break,
            }
        };
    }
    run(&mut |max| root.next(node, &ctx, &mut None, max))
}

// LIMIT 0 validates tables without opening a cursor or worker.
fn validate_tables<R: StatementReader>(
    mut node: &PhysicalNode<R::Table, R::Index>,
    reader: &R,
) -> Result<(), R::Error> {
    while let Some(input) = node.unary_input() {
        node = input;
    }
    match node {
        PhysicalNode::Append { children } => {
            for child in children {
                validate_tables(child, reader)?;
            }
        }
        PhysicalNode::FunctionScan { .. } => {}
        PhysicalNode::Scan { access: ScanAccess::Ann(_) | ScanAccess::Fulltext(_), .. }
        | PhysicalNode::OneRow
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
        PhysicalNode::NestedLoop { outer, inner, .. } | PhysicalNode::SubqueryFilter { outer, inner, .. } => {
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
    let mut keys = match key {
        IndexSearch::Point(v) if v.is_null() => None,
        IndexSearch::SignedRange { lower, upper } if lower > upper => None,
        _ => Some(reader.lookup(table, index, key)?),
    };
    let layout = R::layout(table);
    Ok(Scan(move || loop {
        control.check()?;
        let Some(key) = keys.as_mut().and_then(Iterator::next).transpose()? else {
            return Ok(None);
        };
        let mut point = reader.scan(table, ScanBounds::PrimaryKey(key))?;
        if let Some(base) = point.advance()? {
            return Ok(Some(base.into_row_values(layout).map_err(Error::from)?));
        };
    }))
}

fn scan<R: StatementReader>(
    table: &R::Table,
    access: &ScanAccess<R::Index>,
    inputs: Inputs<'_>,
    reader: &R,
    control: ExecContext<'_>,
    run: &mut Run<'_, R::Error>,
) -> Result<(), R::Error> {
    let params = inputs.parameters;
    control.check()?;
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
        ScanAccess::Table(PrimaryScan::Serial(selection)) => {
            let storage = prepare()?;
            let Some(selection) = crate::access::resolve(*selection, params)? else {
                return run(&mut |_| Ok(None));
            };
            let layout = R::layout(&storage);
            let mut cursor = None;
            send_rows(
                Scan(|| {
                    control.check()?;
                    let cursor = match &mut cursor {
                        Some(cursor) => cursor,
                        None => cursor.insert(reader.scan(&storage, selection)?),
                    };
                    cursor
                        .advance()?
                        .map(|row| row.into_row_values(layout).map_err(Error::from))
                        .transpose()
                        .map_err(R::Error::from)
                }),
                run,
            )
        }
        ScanAccess::Secondary { index, key } => {
            let storage = prepare()?;
            let probe = reader.prepare_index(&storage, index)?;
            if let IndexSearch::Tuple(bounds) = key {
                let mut rows = reader.tuple_rows(&storage, &probe, bounds, &mut || Ok(control.check()?))?;
                return send_rows(Scan(move || {
                    control.check()?;
                    rows.next().transpose()
                }), run);
            }
            let source = index_rows(reader, &storage, &probe, key, control)?;
            send_rows(source, run)
        }
        ScanAccess::Table(PrimaryScan::ParallelRanges(partitions)) => {
            let storage = reader.prepare(table)?;
            let layout = R::layout(&storage);
            let snapshot = reader.snapshot(&storage)?;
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

fn probe_matches<E: From<Error> + From<ReadInterruption>>(
    mut next: impl FnMut() -> Result<Option<Row>, E>,
    left: &[ScalarValue],
    predicates: &[std::sync::Arc<scalar::PhysicalExpr>],
    test: &crate::plan::SubqueryTest,
    params: &[ScalarValue],
    eval: EvalContext<'_>,
    control: ExecContext<'_>,
) -> Result<bool, E> {
    use crate::plan::SubqueryTest;
    let accept = 'probe: loop {
        control.check()?;
        let Some(right) = next()? else {
            break match test {
                SubqueryTest::Exists { negated, .. } => *negated,
                SubqueryTest::Quantified { any, .. } => !*any,
            };
        };
        let matches = |expr: &scalar::PhysicalExpr| -> Result<bool, Error> {
            let value = expr.evaluate_with_borrowed_input(
                |slot, declaration| {
                    if let Some(value) = left.get(slot.0) {
                        Ok(value.view(declaration)?)
                    } else {
                        Ok(right.get(slot.0 - left.len()).ok_or(Error::MissingInput)?.view(declaration)?)
                    }
                },
                params,
                eval,
            )?;
            Ok(value.truth()? == scalar::Truth::True)
        };
        for predicate in predicates {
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
    Ok(accept)
}

mod apply;
mod inner;
mod state;
mod source;
pub use source::{ResumableReader, OwnedScan};
use state::PlanState;

type Row = Vec<ScalarValue>;
pub(super) type Batch<E> = Result<Option<Vec<Row>>, E>;

struct Context<'a, R> {
    reader: &'a R,
    control: ExecContext<'a>,
    inputs: Inputs<'a>,
    eval: EvalContext<'a>,
    memory: &'a MemoryBudget,
}

/// An execution that outlives its opening statement. The plan and its state
/// tree are paired once, so later calls cannot accidentally use another plan.
pub struct QueryExecution<T, I, E> {
    plan: PhysicalPlan<T, I>,
    parameters: Vec<ScalarValue>,
    root: Option<Box<PlanState<E>>>,
    slots: Option<Vec<usize>>,
    memory: MemoryBudget,
}

impl<T, I, E: Send + From<Error> + From<ReadInterruption> + From<crate::MemoryLimit> + 'static> QueryExecution<T, I, E> {
    pub fn start(plan: PhysicalPlan<T, I>, parameters: Vec<ScalarValue>, memory: &MemoryBudget) -> Self {
        Self {
            root: Some(PlanState::start(&plan.root, memory)),
            slots: crate::projection::scan_slots(&plan.root),
            memory: memory.clone(),
            plan,
            parameters,
        }
    }

    pub fn next<R: StatementReader<Table=T, Index=I, Error=E>>(
        &mut self, reader: &R, control: ExecContext<'_>, eval: EvalContext<'_>,
    ) -> Result<Option<Row>, E>
    where E: From<Error> + From<ReadInterruption> + From<crate::MemoryLimit> {
        let Some(root) = &mut self.root else { return Ok(None) };
        let execution = control.execution();
        let ctx = Context {
            reader, control, eval: eval.with_control(&execution),
            inputs: Inputs { parameters: &self.parameters, scan_slots: self.slots.as_deref() },
            memory: &self.memory,
        };
        let result = (|| {
            control.check()?;
            let batch = root.next(&self.plan.root, &ctx, &mut None, NonZeroUsize::MIN)?;
            control.check()?;
            Ok(batch.and_then(|mut rows| rows.pop()))
        })();
        if !matches!(result, Ok(Some(_))) {
            self.root = None;
        }
        result
    }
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
        if matches!(probe.kind, ProbeKind::Exists) {
            result = Some(ScalarValue::bigint(inner(NonZeroUsize::MIN)?.is_some().into()));
            return Ok(());
        }
        while let Some(batch) = inner(NonZeroUsize::MIN)? {
            for mut right in batch {
                control.check()?;
                let value = right.pop().ok_or(scalar::Error::InvalidRow)?;
                if matches!(probe.kind, ProbeKind::Array) {
                    let element = if let Some(bytes) = value.as_bytes().map_err(Error::from)? {
                        reservation.grow(bytes.len())?;
                        Some(std::str::from_utf8(bytes).map_err(|_| Error::InvalidText)?.to_owned())
                    } else {
                        None
                    };
                    reservation.grow(std::mem::size_of::<Option<String>>())?;
                    elements.push(element);
                } else if result.replace(value).is_some() {
                    return Err(scalar::Error::SubqueryCardinality.into());
                }
            }
        }
        Ok(())
    })?;
    Ok(if matches!(probe.kind, ProbeKind::Array) {
        scalar::text_array(elements)
    } else {
        result.unwrap_or(ScalarValue::NULL)
    })
}

fn function_rows(
    function: &scalar::PhysicalExpr,
    ordinality: bool,
    parameters: &[ScalarValue],
    eval: EvalContext<'_>,
    reserved: &mut crate::memory::Reservation,
) -> Result<Box<dyn Iterator<Item = Vec<ScalarValue>> + Send>, scalar::Error> {
    let rows = function.evaluate_set(parameters, eval, &mut |bytes| reserved.grow(bytes).is_ok())?;
    if !ordinality {
        return Ok(rows);
    }
    Ok(Box::new((1_i64..).zip(rows).map(|(number, mut row)| {
        row.push(ScalarValue::bigint(number));
        row
    })))
}
