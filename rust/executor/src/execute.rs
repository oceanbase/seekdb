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
use std::sync::{atomic::Ordering, Arc};

use crate::plan::{
    IndexSearch, IndexNestedLoopJoin, PhysicalNode, PhysicalPlan, PrimaryScan, Projection,
    ScanAccess,
};
use row_data::{OwnedRow, Row, RowLayout, Truth, Value, ValueRef};

use crate::retrieval::{AnnScan, FulltextScan};
use crate::{Cursor, IndexReader, PartitionReader, ExecContext, ReadInterruption, ScanBounds, StatementReader};
use crate::operators::{Aggregate, Distinct, RowNumber, Sort};
use crate::memory::{MemoryBudget, row_bytes};
use scalar::{EvalContext, PhysicalExpr};
use crate::{with_partitions, BatchSource, FilterProject, IndexNestedLoop, Limit, Scan};

enum RowValues<'a> {
    Borrowed {
        width: usize,
        get: &'a dyn Fn(usize) -> Result<ValueRef<'a>, scalar::Error>,
    },
    Owned(Vec<Value>),
}

impl RowValues<'_> {
    fn evaluate(&self, expression: &PhysicalExpr, parameters: &[Value], eval: EvalContext<'_>) -> Result<Value, scalar::Error> {
        match self {
            Self::Borrowed { get, .. } => expression.evaluate_with_borrowed_input(|slot| get(slot.0), parameters, eval),
            Self::Owned(values) => expression.evaluate_with_values(values, parameters, eval),
        }
    }

    fn into_values(self, count: usize) -> Result<Vec<Value>, scalar::Error> {
        match self {
            Self::Borrowed { width, get } if count <= width =>
                (0..count).map(|slot| get(slot).map(ValueRef::into_owned)).collect(),
            Self::Owned(mut values) if count <= values.len() => {
                values.truncate(count);
                Ok(values)
            }
            _ => Err(scalar::Error::InvalidRow),
        }
    }

    fn width(&self) -> usize {
        match self {
            Self::Borrowed { width, .. } => *width,
            Self::Owned(values) => values.len(),
        }
    }
}

enum RowStep<'a> {
    Filter(&'a [Arc<PhysicalExpr>]),
    Projection(&'a Projection, usize),
}

/// Adjacent row operators evaluate from the leaf toward the root. With a
/// storage cursor the first step reads slots directly from its borrowed row.
#[derive(Default)]
struct RowPipeline<'a> {
    steps: Vec<RowStep<'a>>,
    parameters: &'a [Value],
    eval: EvalContext<'a>,
}

impl RowPipeline<'_> {
    // Only operators below the first projection address physical table slots.
    fn input_slots(&self) -> Option<Vec<usize>> {
        let mut slots = Vec::new();
        for step in self.steps.iter().rev() {
            let expressions = match step {
                RowStep::Filter(predicates) => *predicates,
                RowStep::Projection(Projection::Expressions { expressions, .. }, _) => expressions.as_ref(),
                RowStep::Projection(Projection::Prefix, width) => {
                    slots.extend(0..*width);
                    break;
                }
            };
            for expr in expressions {
                expr.visit_inputs(&mut |slot| slots.push(slot.0));
            }
            if matches!(step, RowStep::Projection(..)) { break; }
        }
        if !self.steps.iter().any(|s| matches!(s, RowStep::Projection(..))) { return None; }
        slots.sort_unstable();
        slots.dedup();
        Some(slots)
    }

    fn evaluate(&self, mut row: RowValues<'_>) -> Result<Option<Vec<Value>>, scalar::Error> {
        for step in self.steps.iter().rev() {
            match step {
                RowStep::Filter(predicates) => {
                    for predicate in *predicates {
                        if row.evaluate(predicate, self.parameters, self.eval)?.truth()? != Truth::True {
                            return Ok(None);
                        }
                    }
                }
                RowStep::Projection(Projection::Expressions { expressions, memo_slots }, _) => {
                    let input = |slot: scalar::InputSlot| match &row {
                        RowValues::Borrowed { get, .. } => get(slot.0),
                        RowValues::Owned(values) => values.get(slot.0).map(Value::as_ref).ok_or(scalar::Error::MissingInput),
                    };
                    let values = PhysicalExpr::evaluate_projection(expressions, *memo_slots, input, self.parameters, self.eval)?;
                    row = RowValues::Owned(values);
                }
                RowStep::Projection(Projection::Prefix, width) => {
                    row = RowValues::Owned(row.into_values(*width)?);
                }
            }
        }
        let width = row.width();
        row.into_values(width).map(Some)
    }

    fn borrowed(&self, row: &dyn Row) -> Result<Option<Vec<Value>>, scalar::Error> {
        self.evaluate(RowValues::Borrowed {
            width: row.layout().len(),
            get: &|slot| Ok(row.value(slot)?),
        })
    }

    fn batches<E: From<scalar::Error>>(
        &self,
        input: &mut Rows<'_, E>,
        run: &mut Run<'_, E>,
    ) -> Result<(), E> {
        if self.steps.is_empty() {
            return run(input);
        }
        run(&mut PipelineBatches { input, pipeline: self })
    }
}

type Rows<'a, E> = dyn BatchSource<Row = Vec<Value>, Error = E> + 'a;
type Run<'a, E> = dyn FnMut(&mut Rows<'_, E>) -> Result<(), E> + 'a;

struct PipelineBatches<'a, 'source, 'plan, E> {
    input: &'a mut Rows<'source, E>,
    pipeline: &'a RowPipeline<'plan>,
}

impl<E: From<scalar::Error>> BatchSource for PipelineBatches<'_, '_, '_, E> {
    type Row = Vec<Value>;
    type Error = E;

    fn next_batch(&mut self, max_rows: NonZeroUsize) -> Result<Option<Vec<Self::Row>>, E> {
        while let Some(mut rows) = self.input.next_batch(max_rows)? {
            let mut kept = 0;
            for index in 0..rows.len() {
                let row = std::mem::take(&mut rows[index]);
                if let Some(result) = self.pipeline.evaluate(RowValues::Owned(row))? {
                    rows[kept] = result;
                    kept += 1;
                }
            }
            if kept != 0 {
                rows.truncate(kept);
                return Ok(Some(rows));
            }
        }
        Ok(None)
    }
}

/// Preserve index and base cursor lifetimes while passing each borrowed base row to its consumer.
fn index_rows<'a, R: IndexReader>(
    reader: &'a R,
    table: &'a R::Storage,
    probe: &'a R::Probe,
    key: &IndexSearch,
    control: ExecContext<'a>,
    mut consume: impl FnMut(Option<&dyn Row>) -> Result<Option<Vec<Value>>, R::Error> + 'a,
) -> Result<impl BatchSource<Row = Vec<Value>, Error = R::Error> + 'a, R::Error> {
    control.check()?;
    let mut keys = match key {
        IndexSearch::Point(Value::Null) => None,
        IndexSearch::SignedRange { lower, upper } if lower > upper => None,
        _ => Some(reader.lookup(table, probe, key)?),
    };
    Ok(Scan(move || loop {
        control.check()?;
        let Some(key) = keys.as_mut().and_then(Iterator::next).transpose()? else {
            return consume(None);
        };
        let mut point = reader.scan(table, ScanBounds::PrimaryKey(key))?;
        let row = point.advance()?;
        if let Some(row) = row {
            if let Some(output) = consume(Some(&row))? {
                return Ok(Some(output));
            }
        }
    }))
}

/// Pullable rows and their output layout. The stream borrows the execution
/// state, including its cursors, for the duration of the consumer callback.
pub struct QueryBatches<'a, E> {
    layout: &'a RowLayout,
    root: Option<&'a mut Rows<'a, E>>,
    control: ExecContext<'a>,
}

impl<E: From<ReadInterruption>> QueryBatches<'_, E> {
    pub fn layout(&self) -> &RowLayout {
        self.layout
    }

    pub fn next_batch(&mut self, max_rows: NonZeroUsize) -> Result<Option<Vec<Vec<Value>>>, E> {
        let Some(root) = &mut self.root else { return Ok(None) };
        let result = self.control.check().map_err(E::from).and_then(|()| {
            let batch = root.next_batch(max_rows)?;
            self.control.check()?;
            Ok(batch)
        });
        if !matches!(result, Ok(Some(_))) {
            self.root = None;
        }
        result
    }
}

/// Instantiate a read on a live statement. Returning from the callback,
/// including on error or before EOF, releases its cursors and joins workers.
pub fn execute<R: StatementReader>(
    plan: &PhysicalPlan<R::Table, R::Index>,
    parameters: &[Value],
    reader: &R,
    control: ExecContext<'_>,
    eval: EvalContext<'_>,
    mut consume: impl FnMut(QueryBatches<'_, R::Error>) -> Result<(), R::Error>,
) -> Result<(), R::Error> {
    let memory = MemoryBudget::new(control.memory_budget_bytes(), control.spill_limit());
    let eval = EvalContext { control: control.execution(), ..eval };
    instantiate(&plan.root, parameters, reader, control, eval, &memory, &mut |root| {
        consume(QueryBatches { layout: &plan.output, root: Some(&mut &mut *root), control })
    })
}

mod inner;

fn evaluate_probe<R: StatementReader>(
    probe: &crate::plan::ScalarProbe<R::Table, R::Index>,
    parameters: &[Value],
    reader: &R,
    control: ExecContext<'_>,
    context: EvalContext<'_>,
    memory: &MemoryBudget,
) -> Result<Value, R::Error> {
    use crate::plan::ProbeKind;
    let mut result = None;
    let mut elements = Vec::new();
    let mut reservation = memory.reserve();
    instantiate(&probe.input, parameters, reader, control, context, memory, &mut |inner| {
        if matches!(probe.kind, ProbeKind::Exists) {
            result = Some(Value::Signed(inner.next_batch(NonZeroUsize::MIN)?.is_some().into()));
            return Ok(());
        }
        while let Some(batch) = inner.next_batch(NonZeroUsize::MIN)? {
            for mut right in batch {
                control.check()?;
                let value = right.pop().ok_or(scalar::Error::InvalidRow)?;
                if matches!(probe.kind, ProbeKind::Array) {
                    let element = match value {
                        Value::Null => None,
                        Value::Text(bytes, _) => {
                            reservation.grow(bytes.len())?;
                            Some(std::str::from_utf8(&bytes).map_err(|_| scalar::Error::InvalidText)?.to_owned())
                        }
                        _ => return Err(scalar::Error::TypeMismatch.into()),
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
    Ok(if matches!(probe.kind, ProbeKind::Array) { scalar::text_array(elements) } else { result.unwrap_or(Value::Null) })
}

fn instantiate<R: StatementReader>(
    mut node: &PhysicalNode<R::Table, R::Index>,
    parameters: &[Value],
    reader: &R,
    control: ExecContext<'_>,
    eval: EvalContext<'_>,
    memory: &MemoryBudget,
    run: &mut Run<'_, R::Error>,
) -> Result<(), R::Error> {
    let mut pipeline = RowPipeline { steps: Vec::new(), parameters, eval };
    let mut append_limit = u64::MAX;
    let check = || control.check().map_err(R::Error::from);
    loop {
        match node {
            PhysicalNode::Filter { input, predicates } => {
                pipeline.steps.push(RowStep::Filter(predicates));
                node = input;
            }
            PhysicalNode::Projection { input, expressions, output } => {
                pipeline.steps.push(RowStep::Projection(expressions, output.len()));
                node = input;
            }
            PhysicalNode::OneRow => {
                let mut pending = true;
                return run(&mut Scan(|| {
                    if !std::mem::take(&mut pending) {
                        return Ok(None);
                    }
                    Ok(pipeline.evaluate(RowValues::Owned(Vec::new()))?)
                }));
            }
            PhysicalNode::BindOuter { input } => {
                let outer = eval.outer.ok_or(scalar::Error::MissingInput)?;
                return instantiate(input, parameters, reader, control, eval, memory, &mut |inner| {
                    run(&mut FilterProject {
                        input:inner,
                        evaluate: |right:Vec<Value>| pipeline.evaluate(RowValues::Borrowed {
                            width:outer.len()+right.len(),
                            get:&|slot|outer.get(slot).or_else(||right.get(slot-outer.len()))
                                .map(Value::as_ref).ok_or(scalar::Error::MissingInput),
                        }).map_err(R::Error::from),
                    })
                });
            }
            PhysicalNode::FunctionScan { function, ordinality } => {
                let mut values = function_rows(function, *ordinality, parameters, eval)?;
                return run(&mut Scan(|| {
                    for value in values.by_ref() {
                        check()?;
                        if let Some(row) = pipeline.evaluate(RowValues::Owned(value))? {
                            return Ok(Some(row));
                        }
                    }
                    Ok(None)
                }));
            }
            PhysicalNode::Append { children } => {
                let mut children = children.iter();
                let mut rows = Vec::new().into_iter();
                let mut reservation = memory.reserve();
                return run(&mut Scan(|| loop {
                    if let Some(row) = rows.next() {
                        if let Some(result) = pipeline.evaluate(RowValues::Owned(row))? {
                            return Ok(Some(result));
                        }
                        continue;
                    }
                    if append_limit == 0 { return Ok(None); }
                    let Some(child) = children.next() else { return Ok(None) };
                    reservation.resize(0)?;
                    let mut buffer = Vec::new();
                    instantiate(child, parameters, reader, control, eval, memory, &mut |source| {
                        let mut source = Limit::new(source, append_limit);
                        while let Some(batch) = source.next_batch(NonZeroUsize::new(64).unwrap())? {
                            append_limit -= batch.len() as u64;
                            check()?;
                            for row in batch {
                                reservation.grow(row_bytes(&row))?;
                                buffer.push(row);
                            }
                        }
                        Ok(())
                    })?;
                    rows = buffer.into_iter();
                }));
            }
            PhysicalNode::Values { rows } => {
                let mut rows = rows.iter();
                return run(&mut Scan(|| {
                    for row in rows.by_ref() {
                        check()?;
                        let values = row.iter().map(|expr| expr.evaluate_without_row(parameters, eval))
                            .collect::<Result<_, _>>()?;
                        if let Some(values) = pipeline.evaluate(RowValues::Owned(values))? {
                            return Ok(Some(values));
                        }
                    }
                    Ok(None)
                }));
            }
            PhysicalNode::ScalarApply { outer, probes } => {
                // Each invocation owns its snapshot and its optional key sets.
                // Keep the first scan lazy even for an unused CASE branch.
                let memberships: Vec<_> = probes.iter().map(|_| std::cell::OnceCell::new()).collect();
                let lookups: Vec<_> = probes.iter().map(|_| std::cell::OnceCell::new()).collect();
                let constants: Vec<std::cell::OnceCell<(Value, _)>> =
                    probes.iter().map(|_| std::cell::OnceCell::new()).collect();
                return instantiate(outer, parameters, reader, control, eval, memory, &mut |input| {
                    run(&mut FilterProject {
                        input,
                        evaluate: |left: Vec<Value>| {
                            // Treat each subquery as a lazy slot. CASE and COALESCE
                            // must not evaluate a branch the expression never reads.
                            let slots: Vec<_> = probes.iter().map(|_| std::cell::OnceCell::new()).collect();
                            let row = pipeline.evaluate(RowValues::Borrowed {
                                width: left.len() + probes.len(),
                                get: &|slot| {
                                    if let Some(value) = left.get(slot) {
                                        return Ok(value.as_ref());
                                    }
                                    let index = slot - left.len();
                                    let cell = slots.get(index).ok_or(scalar::Error::MissingInput)?;
                                    if let Some((value, _)) = constants[index].get() {
                                        return Ok(value.as_ref());
                                    }
                                    let value = cell.get_or_init(|| {
                                        let parent = left.get(probes[index].outer_skip..).ok_or(scalar::Error::MissingInput)?;
                                        if let crate::plan::ProbeKind::FirstInteger { key, inner, output } = &probes[index].kind {
                                            let PhysicalNode::Scan { table, .. } = &probes[index].input else {
                                                return Err(R::invalid_row());
                                            };
                                            return inner::first_integer(&lookups[index], reader, table,
                                                || key.evaluate_with_values(parent, parameters, eval),
                                                *inner, *output, control, memory);
                                        }
                                        if let crate::plan::ProbeKind::IntegerExists { outer, inner } = probes[index].kind {
                                            let PhysicalNode::Scan { table, .. } = &probes[index].input else {
                                                return Err(R::invalid_row());
                                            };
                                            return inner::exists(&memberships[index], reader, table,
                                                parent.get(outer.0), inner, control, memory);
                                        }
                                        let context = EvalContext { outer: Some(parent), ..eval };
                                        let value = evaluate_probe(&probes[index], parameters, reader, control, context, memory)?;
                                        if probes[index].independent {
                                            let mut reservation = memory.reserve();
                                            reservation.grow(size_of::<Value>() + crate::memory::payload_bytes(&value))?;
                                            constants[index].get_or_init(|| (value.clone(), reservation));
                                        }
                                        Ok(value)
                                    });
                                    value.as_ref().map(Value::as_ref).map_err(|_| scalar::Error::InvalidRow)
                                },
                            });
                            // The borrowed input interface can only carry scalar errors.
                            // Return the original storage or SQL error at this boundary.
                            if row.is_err() {
                                for slot in slots {
                                    if let Some(Err(error)) = slot.into_inner() { return Err(error); }
                                }
                            }
                            row.map_err(R::Error::from)
                        },
                    })
                });
            }
            PhysicalNode::ScalarSubquery { input } => {
                return instantiate(input, parameters, reader, control, eval, memory, &mut |child| {
                    let mut pending = true;
                    run(&mut Scan(|| {
                        if !std::mem::take(&mut pending) {
                            return Ok(None);
                        }
                        check()?;
                        let row = match child.next_batch(NonZeroUsize::MIN)? {
                            None => vec![Value::Null],
                            Some(mut batch) => {
                                let row = batch.pop().filter(|row| row.len() == 1).ok_or(scalar::Error::InvalidRow)?;
                                if !batch.is_empty() || child.next_batch(NonZeroUsize::MIN)?.is_some() {
                                    return Err(scalar::Error::SubqueryCardinality.into());
                                }
                                row
                            }
                        };
                        Ok(pipeline.evaluate(RowValues::Owned(row))?)
                    }))
                });
            }
            PhysicalNode::Scan { table, access } => {
                return scan(table, access, &pipeline, reader, control, run);
            }
            PhysicalNode::SubqueryFilter { outer, inner, predicates, test } => {
                use crate::plan::SubqueryTest;
                return instantiate(outer, parameters, reader, control, eval, memory, &mut |input| {
                    let storage = inner::prepare(inner, parameters, reader, control, eval, memory)?;
                    let mut pending = match test {
                        SubqueryTest::Quantified { membership, .. }
                        | SubqueryTest::Exists { membership, .. } => *membership,
                    };
                    let mut keys = None;
                    // An independent EXISTS is a statement parameter. Delay
                    // its first evaluation until the outer input yields a row.
                    let mut independent = matches!(test, SubqueryTest::Exists { .. });
                    let mut decision = None;
                    run(&mut FilterProject {
                        input,
                        evaluate: |left: Vec<Value>| {
                            if let Some(accept) = decision {
                                return if accept {
                                    pipeline.evaluate(RowValues::Owned(left)).map_err(R::Error::from)
                                } else { Ok(None) };
                            }
                            if independent {
                                for predicate in predicates {
                                    predicate.visit_inputs(&mut |slot| independent &= slot.0 >= left.len());
                                }
                            }
                            if let Some((outer_slot, inner_slot)) = pending.take() {
                                keys = storage.integer_keys(reader, inner_slot, control, memory)?
                                    .map(|set| (outer_slot, set));
                            }
                            if let Some((slot, set)) = &keys {
                                let matched = match left.get(slot.0) {
                                    Some(Value::Signed(value)) => set.contains(*value),
                                    Some(Value::Null) => false,
                                    _ => return Err(R::invalid_row()),
                                };
                                // NULL never satisfies equality. NOT EXISTS keeps
                                // an outer NULL, independent of any inner NULL.
                                let negated = matches!(test, SubqueryTest::Exists { negated: true, .. });
                                return if matched != negated {
                                    pipeline.evaluate(RowValues::Owned(left)).map_err(R::Error::from)
                                } else {
                                    Ok(None)
                                };
                            }
                            let mut rows = storage.scan(reader, ScanBounds::Full, None)?;
                            let accept = 'probe: loop {
                                control.check()?;
                                let Some(right) = rows.advance()? else {
                                    break match test {
                                        SubqueryTest::Exists { negated, .. } => *negated,
                                        SubqueryTest::Quantified { any, .. } => !*any,
                                    };
                                };
                                let row = RowValues::Borrowed {
                                    width: left.len() + right.layout().len(),
                                    get: &|slot| match left.get(slot) {
                                        Some(value) => Ok(value.as_ref()),
                                        None => Ok(right.value(slot - left.len())?),
                                    },
                                };
                                for predicate in predicates {
                                    if row.evaluate(predicate, parameters, eval)?.truth().map_err(scalar::Error::from)? != Truth::True {
                                        continue 'probe;
                                    }
                                }
                                match test {
                                    SubqueryTest::Exists { negated, .. } => break !*negated,
                                    SubqueryTest::Quantified { comparison, any, .. } => {
                                        // In a WHERE clause UNKNOWN never qualifies. For ALL
                                        // it rules out success, for ANY keep searching.
                                        let pass = row.evaluate(comparison, parameters, eval)?.truth().map_err(scalar::Error::from)? == Truth::True;
                                        if pass == *any { break pass; }
                                    }
                                }
                            };
                            if independent { decision = Some(accept); }
                            if !accept { return Ok(None); }
                            pipeline.evaluate(RowValues::Owned(left)).map_err(R::Error::from)
                        }
                    })
                });
            }
            PhysicalNode::NestedLoop { outer, inner, condition, .. } if condition.lateral => {
                return instantiate(outer, parameters, reader, control, eval, memory, &mut |child| {
                    let lookup = |left: Vec<Value>| {
                        let context = EvalContext { outer: Some(&left), ..eval };
                        let inner::Prepared::Rows { layout, values, _memory } =
                            inner::prepare(inner, parameters, reader, control, context, memory)?
                        else { return Err(R::invalid_row()) };
                        let mut rows = values.into_iter();
                        let mut join = join_matcher(left, condition, &pipeline, memory)?;
                        Ok(Some(Scan(move || {
                            let _hold = &_memory;
                            for row in rows.by_ref() {
                                control.check()?;
                                let row = row_data::OwnedRow::new(layout, row).map_err(|_| R::invalid_row())?;
                                if let Some(output) = join(Some(&row))? { return Ok(Some(output)); }
                            }
                            join(None).map_err(R::Error::from)
                        })))
                    };
                    run(&mut IndexNestedLoop::new(child, lookup))
                });
            }
            PhysicalNode::NestedLoop { outer, inner, probe, condition } => {
                return instantiate(outer, parameters, reader, control, eval, memory, &mut |child| {
                    let storage = inner::prepare(inner, parameters, reader, control, eval, memory)?;
                    let storage = if let Some((outer_slots, inner_slot)) = &condition.lookup {
                        storage.with_lookup(reader, outer_slots, *inner_slot, control, memory)?
                    } else { storage };
                    let lookup = |left: Vec<Value>| {
                        let bounds = match probe {
                            None => Some(ScanBounds::Full),
                            Some(slot) => match left.get(slot.0) {
                                Some(Value::Signed(key)) => Some(ScanBounds::PrimaryKey(*key)),
                                Some(Value::Null) => None,
                                _ => return Err(R::invalid_row()),
                            },
                        };
                        let mut rows = bounds.map(|b| storage.scan(reader, b, Some((&left, parameters, eval)))).transpose()?;
                        let mut join = join_matcher(left, condition, &pipeline, memory)?;
                        Ok(Some(Scan(move || loop {
                            control.check()?;
                            if let Some(rows) = &mut rows {
                                if let Some(right) = rows.advance()? {
                                    if let Some(output) = join(Some(&right))? {
                                        return Ok(Some(output));
                                    }
                                    continue;
                                }
                            }
                            return join(None).map_err(R::Error::from);
                        })))
                    };
                    let result = run(&mut IndexNestedLoop::new(child, lookup));
                    result
                });
            }
            PhysicalNode::IndexNestedLoopJoin(join) => {
                return join_rows(join, &pipeline, reader, control, memory, run);
            }
            PhysicalNode::Sort { input, keys } => {
                return instantiate(input, parameters, reader, control, eval, memory, &mut |child| {
                    pipeline.batches(&mut Sort::new(child, keys, &check, memory), run)
                });
            }
            PhysicalNode::Distinct { input, keys } => {
                return instantiate(input, parameters, reader, control, eval, memory, &mut |child| {
                    pipeline.batches(&mut Distinct::new(child, keys, memory), run)
                });
            }
            PhysicalNode::Aggregate { input, keys, expressions } => {
                return instantiate(input, parameters, reader, control, eval, memory, &mut |child| {
                    pipeline.batches(&mut Aggregate::new(child, keys, expressions, &check, memory), run)
                });
            }
            PhysicalNode::RowNumber { input, partition, output } => {
                return instantiate(input, parameters, reader, control, eval, memory, &mut |child| {
                    pipeline.batches(&mut RowNumber::new(child, partition, *output, memory), run)
                });
            }
            PhysicalNode::Limit { input, count: 0 } => {
                validate_tables(input, reader)?;
                return run(&mut Scan(|| Ok(None)));
            }
            // Append materializes one branch at a time. A directly enclosing
            // LIMIT bounds that read, but must not cross a filter, sort or DISTINCT.
            PhysicalNode::Limit { input, count } if matches!(**input, PhysicalNode::Append { .. }) => {
                append_limit = *count;
                node = input;
            }
            PhysicalNode::Limit { input, count } => {
                return instantiate(input, parameters, reader, control, eval, memory, &mut |child| {
                    pipeline.batches(&mut Limit::new(child, *count), run)
                });
            }
        }
    }
}

// LIMIT 0 preserves table validation without opening a cursor or a worker.
fn validate_tables<R: StatementReader>(
    mut node: &PhysicalNode<R::Table, R::Index>, reader: &R,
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
        | PhysicalNode::OneRow | PhysicalNode::Values { .. } => {}
        PhysicalNode::Scan { table, .. } => {
            reader.prepare(table)?;
        }
        PhysicalNode::ScalarApply { outer, probes } => {
            validate_tables(outer, reader)?;
            for probe in probes { validate_tables(&probe.input, reader)?; }
        }
        PhysicalNode::NestedLoop { outer, inner, .. } | PhysicalNode::SubqueryFilter { outer, inner, .. } => {
            validate_tables(outer, reader)?;
            match inner {
                crate::plan::Inner::Table(table) => { reader.prepare(table)?; }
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

fn scan<R: StatementReader>(
    table: &R::Table,
    access: &ScanAccess<R::Index>,
    pipeline: &RowPipeline<'_>,
    reader: &R,
    control: ExecContext<'_>,
    run: &mut Run<'_, R::Error>,
) -> Result<(), R::Error> {
    control.check()?;
    let prepare = || match pipeline.input_slots() {
        Some(slots) => reader.prepare_selected(table, &slots),
        None => reader.prepare(table),
    };
    let storage;
    match access {
        ScanAccess::Fulltext(search) => {
            let source = reader.fulltext(table, search)?;
            let mut scan = FulltextScan::new(source, control)?;
            retrieval_rows(&mut scan, pipeline, run)
        }
        ScanAccess::Ann(search) => {
            let (candidates, source) = reader.ann(table, search)?;
            let mut scan = AnnScan::new(candidates, source, control);
            retrieval_rows(&mut scan, pipeline, run)
        }
        ScanAccess::Table(PrimaryScan::Serial(selection)) => {
            storage = prepare()?;
            let Some(selection) = crate::access::resolve(*selection, pipeline.parameters)? else {
                return run(&mut Scan(|| Ok(None)));
            };
            let mut cursor = None;
            run(&mut Scan(|| {
                let cursor = match &mut cursor {
                    Some(cursor) => cursor,
                    None => cursor.insert(reader.scan(&storage, selection)?),
                };
                loop {
                    control.check()?;
                    let Some(row) = cursor.advance()? else {
                        return Ok(None);
                    };
                    if let Some(row) = pipeline.borrowed(&row)? {
                        return Ok(Some(row));
                    }
                }
            }))
        }
        ScanAccess::Secondary { index, key } => {
            storage = prepare()?;
            let probe = reader.prepare_index(&storage, index)?;
            let mut source = index_rows(reader, &storage, &probe, key, control, |row| {
                let Some(row) = row else { return Ok(None) };
                pipeline.borrowed(row).map_err(R::Error::from)
            })?;
            run(&mut source)
        }
        ScanAccess::Table(PrimaryScan::ParallelRanges(partitions)) => {
            storage = reader.prepare(table)?;
            let snapshot = reader.snapshot(&storage)?;
            let layout = R::layout(&storage);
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
                        let Some(row) = cursor.advance()? else {
                            return Ok(None);
                        };
                        Ok(Some(
                            OwnedRow::materialize(layout, &row).map_err(scalar::Error::from)?,
                        ))
                    }))
                },
                R::worker_unavailable,
                |input| {
                    run(&mut FilterProject {
                        input,
                        evaluate: |row: OwnedRow<'_>| {
                            if pipeline.steps.is_empty() {
                                return Ok(Some(row.into_values()));
                            }
                            pipeline.borrowed(&row).map_err(R::Error::from)
                        },
                    })
                },
            )
        }
    }
}

fn retrieval_rows<E: From<scalar::Error>>(
    input: &mut dyn BatchSource<Row = Value, Error = E>,
    pipeline: &RowPipeline<'_>,
    run: &mut Run<'_, E>,
) -> Result<(), E> {
    run(&mut FilterProject {
        input,
        evaluate: |value: Value| {
            pipeline.evaluate(RowValues::Borrowed {
                width: 1,
                get: &|slot| (slot == 0).then(|| value.as_ref()).ok_or(scalar::Error::MissingInput),
            }).map_err(E::from)
        },
    })
}

/// A probe ends with None. An ON match consumes the unmatched row even
/// when the downstream WHERE filter rejects the joined row.
fn join_matcher<'a>(
    left: Vec<Value>,
    condition: &'a crate::plan::JoinCondition,
    pipeline: &'a RowPipeline<'_>,
    memory: &'a MemoryBudget,
) -> Result<impl FnMut(Option<&dyn Row>) -> Result<Option<Vec<Value>>, scalar::Error> + 'a, crate::memory::MemoryLimit> {
    let mut reservation = memory.reserve();
    reservation.grow(row_bytes(&left))?;
    let mut unmatched = condition.null_width;
    Ok(move |right: Option<&dyn Row>| {
        let _hold = &reservation;
        let width = match right {
            Some(row) => row.layout().len(),
            None => match unmatched.take() {
                Some(width) => width,
                None => return Ok(None),
            },
        };
        let local = |slot: usize| match (left.get(slot), right) {
            (Some(v), _) => Ok(v.as_ref()),
            (None, Some(base)) => Ok(base.value(slot - left.len())?),
            (None, None) => Ok(ValueRef::Null),
        };
        if right.is_some() {
            let parent = pipeline.eval.outer.unwrap_or_default()
                .get(..condition.parent_width).ok_or(scalar::Error::MissingInput)?;
            let input = |slot: scalar::InputSlot| match parent.get(slot.0) {
                Some(value) => Ok(value.as_ref()),
                None => local(slot.0 - parent.len()),
            };
            for predicate in &condition.predicates {
                let value = predicate.evaluate_with_borrowed_input(input, pipeline.parameters, pipeline.eval)?;
                if value.truth()? != Truth::True {
                    return Ok(None);
                }
            }
            unmatched = None;
        }
        pipeline.evaluate(RowValues::Borrowed { width: left.len() + width, get: &local })
    })
}

fn join_rows<R: StatementReader>(
    join: &IndexNestedLoopJoin<R::Table, R::Index>,
    pipeline: &RowPipeline<'_>,
    reader: &R,
    control: ExecContext<'_>,
    memory: &MemoryBudget,
    run: &mut Run<'_, R::Error>,
) -> Result<(), R::Error> {
    instantiate(&join.outer, pipeline.parameters, reader, control, pipeline.eval, memory, &mut |outer| {
        let inner = reader.prepare(&join.inner.table)?;
        let inner = &inner;
        let index = reader.prepare_index(inner, &join.inner.index)?;
        let probe = |row: Vec<Value>| {
            let key = row.get(join.outer_slot.0).ok_or_else(R::invalid_row)?;
            let key = IndexSearch::Point(key.clone());
            let mut join = join_matcher(row, &join.condition, pipeline, memory)?;
            index_rows(reader, inner, &index, &key, control, move |base| {
                join(base).map_err(R::Error::from)
            }).map(Some)
        };
        run(&mut IndexNestedLoop::new(outer, probe))
    })
}

// Number each invocation before filters and joins. A lateral invocation
// starts a fresh sequence for each of its input rows.
fn function_rows(
    function: &scalar::PhysicalExpr,
    ordinality: bool,
    parameters: &[Value],
    eval: EvalContext<'_>,
) -> Result<Box<dyn Iterator<Item = Vec<Value>>>, scalar::Error> {
    let rows = function.evaluate_set(parameters, eval)?;
    if !ordinality {
        return Ok(rows);
    }
    Ok(Box::new((1_i64..).zip(rows).map(|(number, mut row)| {
        row.push(Value::Signed(number));
        row
    })))
}
