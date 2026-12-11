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

use physical_plan::{
    IndexNestedLoopJoin, PhysicalNode, PhysicalPlan, PrimaryScan, Projection,
    ScanAccess,
};
use row_data::{OwnedRow, Row, RowLayout, Truth, Value, ValueRef};

use crate::retrieval::{AnnScan, FulltextScan};
use crate::{Cursor, IndexReader, PartitionReader, ExecContext, ReadInterruption, ScanBounds, StatementReader};
use crate::operators::{Aggregate, Distinct, RowNumber, Sort};
use crate::memory::{MemoryBudget, MemoryLimit, row_bytes};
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
    index: &'a R::Index,
    key: &Value,
    control: ExecContext<'a>,
    mut consume: impl FnMut(&dyn Row) -> Result<Option<Vec<Value>>, R::Error> + 'a,
) -> Result<impl BatchSource<Row = Vec<Value>, Error = R::Error> + 'a, R::Error> {
    control.check()?;
    let mut keys = reader.lookup(table, index, key)?;
    Ok(Scan(move || loop {
        control.check()?;
        let Some(entry) = keys.advance()? else {
            return Ok(None);
        };
        let ValueRef::Signed(key) = entry.value(1).map_err(scalar::Error::from)? else {
            return Err(R::INVALID_ROW);
        };
        let mut point = reader.scan(table, ScanBounds::PrimaryKey(key))?;
        let row = point.advance()?;
        if let Some(row) = row {
            if let Some(output) = consume(&row)? {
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
                return scan(table, access, &pipeline, reader, control, memory, run);
            }
            PhysicalNode::IndexNestedLoopJoin(join) => {
                return join_rows(join, &pipeline, reader, control, memory, run);
            }
            PhysicalNode::FulltextLookup { input, searches } => {
                let mut query_memory = memory.reserve();
                let mut lookups = Vec::new();
                lookups.try_reserve_exact(searches.len()).map_err(|_| MemoryLimit)?;
                let mut added_columns = 0;
                for lookup in searches {
                    let query = lookup.search.search.evaluate_without_row(parameters, eval)?;
                    let source = reader.fulltext(&lookup.table, &lookup.search, query.as_ref(), control, &mut |bytes| {
                        query_memory.grow(bytes)
                    })?;
                    let scorer = FulltextScan::new(source, physical_plan::FulltextOutput::Scores, control, &mut query_memory)?;
                    let phrase = lookup.search.has_phrase_filter();
                    added_columns += 1 + usize::from(phrase);
                    lookups.push((lookup.first_table_slot, phrase, scorer));
                }
                return instantiate(input, parameters, reader, control, eval, memory, &mut |child| {
                    pipeline.batches(&mut FilterProject {
                        input: child,
                        evaluate: |mut row: Vec<Value>| {
                            row.try_reserve_exact(added_columns).map_err(|_| MemoryLimit)?;
                            for (first, phrase, lookup) in &mut lookups {
                                lookup.append_score(&mut row, *first, *phrase)?;
                            }
                            Ok::<_, R::Error>(Some(row))
                        },
                    }, run)
                });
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
            PhysicalNode::Limit { input, limit } if limit.count == 0 => {
                validate_tables(input, reader)?;
                return run(&mut Scan(|| Ok(None)));
            }
            PhysicalNode::Limit { input, limit } => {
                return instantiate(input, parameters, reader, control, eval, memory, &mut |child| {
                    pipeline.batches(&mut Limit::new(child, *limit), run)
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
        PhysicalNode::Scan { access: ScanAccess::Ann(_) | ScanAccess::Fulltext(_), .. }
        | PhysicalNode::OneRow | PhysicalNode::Values { .. } => {}
        PhysicalNode::Scan { table, .. } => {
            reader.prepare(table)?;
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
    memory: &MemoryBudget,
    run: &mut Run<'_, R::Error>,
) -> Result<(), R::Error> {
    control.check()?;
    let storage;
    match access {
        ScanAccess::Fulltext(search) => {
            let query = search.search.evaluate_without_row(pipeline.parameters, pipeline.eval)?;
            let mut query_memory = memory.reserve();
            let source = reader.fulltext(table, search, query.as_ref(), control, &mut |bytes| {
                query_memory.grow(bytes)
            })?;
            let mut scan = FulltextScan::new(source, search.output, control, &mut query_memory)?;
            run(&mut Scan(|| {
                while let Some(row) = scan.next()? {
                    if let Some(values) = pipeline.evaluate(RowValues::Owned(row))? {
                        return Ok(Some(values));
                    }
                }
                Ok(None)
            }))
        }
        ScanAccess::Ann(search) => {
            let (candidates, source) = reader.ann(table, search)?;
            let mut scan = AnnScan::new(candidates, source, control);
            retrieval_rows(&mut scan, pipeline, run)
        }
        ScanAccess::Table(PrimaryScan::Serial(selection)) => {
            storage = reader.prepare(table)?;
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
            storage = reader.prepare(table)?;
            let mut source = index_rows(reader, &storage, index, key, control, |row| {
                pipeline.borrowed(row).map_err(R::Error::from)
            })?;
            run(&mut source)
        }
        ScanAccess::Table(PrimaryScan::Partitioned(partitions)) => {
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
                R::WORKER_UNAVAILABLE,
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
        let probe = |row: Vec<Value>| {
            let key = row.get(join.outer_slot.0).ok_or(R::INVALID_ROW)?;
            if key.is_null() {
                return Ok(None);
            }
            let key = key.clone();
            let mut reservation = memory.reserve();
            reservation.grow(row_bytes(&row))?;
            index_rows(reader, inner, &join.inner.index, &key, control, move |base| {
                let _hold = &reservation;
                let width = row.len() + base.layout().len();
                pipeline.evaluate(RowValues::Borrowed {
                    width,
                    get: &|slot| match row.get(slot) {
                        Some(value) => Ok(value.as_ref()),
                        None => Ok(base.value(slot - row.len())?),
                    },
                }).map_err(R::Error::from)
            }).map(Some)
        };
        run(&mut IndexNestedLoop::new(outer, probe))
    })
}
