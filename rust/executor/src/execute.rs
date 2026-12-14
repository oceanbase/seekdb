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

use crate::plan::{IndexNestedLoopJoin, PhysicalNode, PhysicalPlan, PrimaryScan, ScanAccess};
use row_data::{ColumnBatch, ColumnBatchWriter, RowAccess, RowLayout, ScalarView, TypedValue};
use scalar::{Error, EvalContext};

use crate::memory::MemoryBudget;
use crate::operators::Sort;
use crate::projection::{filter, Project};
use crate::retrieval::{AnnScan, FulltextScan};
use crate::{
    with_partitions, BatchSource, Cursor, ExecContext, IndexReader, PartitionReader,
    ReadInterruption, Scan, ScanBounds, StatementReader,
};

pub(super) type Pull<'a, E> = dyn FnMut(NonZeroUsize) -> Result<Option<ColumnBatch>, E> + 'a;
pub(super) type Run<'a, E> = dyn FnMut(&mut Pull<'_, E>) -> Result<(), E> + 'a;

pub(super) fn collect_batches<E: From<Error>>(
    max: NonZeroUsize,
    mut pull: impl FnMut(NonZeroUsize) -> Result<Option<ColumnBatch>, E>,
) -> Result<Option<ColumnBatch>, E> {
    let mut remaining = max.get();
    let mut pieces = Vec::new();
    while let Some(request) = NonZeroUsize::new(remaining) {
        let Some(batch) = pull(request)? else { break };
        remaining = remaining
            .checked_sub(batch.row_count())
            .ok_or(Error::InvalidRow)?;
        if remaining == 0 && pieces.is_empty() {
            return Ok(Some(batch));
        }
        if batch.row_count() != 0 {
            pieces.push(batch);
        }
    }
    if pieces.is_empty() {
        Ok(None)
    } else {
        Ok(Some(ColumnBatch::concat(pieces).map_err(Error::from)?))
    }
}

pub(super) fn limited<E>(
    child: &mut Pull<'_, E>,
    remaining: &mut u64,
    max: NonZeroUsize,
) -> Result<Option<ColumnBatch>, E> {
    let Some(request) = NonZeroUsize::new(usize::try_from(*remaining).unwrap_or(usize::MAX)) else {
        return Ok(None);
    };
    let batch = child(max.min(request))?;
    *remaining -= batch.as_ref().map_or(0, |b| b.row_count() as u64);
    Ok(batch)
}

/// Row-oriented sorting/spilling and cursor protocols materialize only at their boundaries.
struct Rows<'a, 'b, E>(&'a mut Pull<'b, E>);

impl<E> BatchSource for Rows<'_, '_, E> {
    type Row = Vec<TypedValue>;
    type Error = E;
    fn next_batch(&mut self, max: NonZeroUsize) -> Result<Option<Vec<Self::Row>>, E> {
        Ok((self.0)(max)?.map(ColumnBatch::into_rows))
    }
}

fn send_rows<E: From<Error>>(
    mut source: impl BatchSource<Row = Vec<TypedValue>, Error = E>,
    run: &mut Run<'_, E>,
) -> Result<(), E> {
    run(&mut |max| {
        source
            .next_batch(max)?
            .map(ColumnBatch::from_rows)
            .transpose()
            .map_err(|e| E::from(e.into()))
    })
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

    /// Pull one immutable, positionally addressed batch. An error closes the stream.
    pub fn next_columns(&mut self, max: NonZeroUsize) -> Result<Option<ColumnBatch>, E> {
        let Some(root) = &mut self.root else {
            return Ok(None);
        };
        let result = self.control.check().map_err(E::from).and_then(|()| {
            let batch = root(max)?;
            self.control.check()?;
            Ok(batch)
        });
        if !matches!(result, Ok(Some(_))) {
            self.root = None;
        }
        result
    }

    /// Row result adapter for consumers that serialize individual records.
    pub fn next_batch(&mut self, max: NonZeroUsize) -> Result<Option<Vec<Vec<TypedValue>>>, E> {
        Ok(self.next_columns(max)?.map(ColumnBatch::into_rows))
    }
}

pub fn execute<R: StatementReader>(
    plan: &PhysicalPlan<R::Table, R::Index>,
    parameters: &[TypedValue],
    reader: &R,
    control: ExecContext<'_>,
    eval: EvalContext<'_>,
    mut consume: impl FnMut(QueryBatches<'_, R::Error>) -> Result<(), R::Error>,
) -> Result<(), R::Error> {
    let memory = MemoryBudget::new(control.memory_budget_bytes(), control.spill_limit());
    let eval = EvalContext {
        control: control.execution(),
        ..eval
    };
    let ordered = crate::projection::needs_row_order(&plan.root);
    let slots = crate::projection::scan_slots(&plan.root);
    instantiate(
        &plan.root,
        Inputs {
            parameters,
            scan_slots: slots.as_deref(),
        },
        reader,
        control,
        eval,
        &memory,
        &mut |root| {
            if ordered {
                let mut ordered_pull = |max| collect_batches(max, |_| root(NonZeroUsize::MIN));
                consume(QueryBatches {
                    layout: &plan.output,
                    root: Some(&mut ordered_pull),
                    control,
                })
            } else {
                consume(QueryBatches {
                    layout: &plan.output,
                    root: Some(root),
                    control,
                })
            }
        },
    )
}

#[derive(Clone, Copy)]
struct Inputs<'a> {
    parameters: &'a [TypedValue],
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
    let params = inputs.parameters;
    let check = || control.check().map_err(R::Error::from);
    match node {
        PhysicalNode::Filter { input, predicates } => {
            instantiate(input, inputs, reader, control, eval, memory, &mut |child| {
                run(&mut |max| {
                    collect_batches(max, |request| {
                        check()?;
                        child(request)?
                            .map(|b| filter(b, predicates, params, eval))
                            .transpose()
                            .map_err(R::Error::from)
                    })
                })
            })
        }
        PhysicalNode::Projection { input, expressions } => {
            let projection = Project::new(expressions);
            instantiate(input, inputs, reader, control, eval, memory, &mut |child| {
                run(&mut |max| {
                    child(max)?
                        .map(|batch| projection.apply(batch, params, eval))
                        .transpose()
                        .map_err(R::Error::from)
                })
            })
        }
        PhysicalNode::OneRow => {
            let mut pending = Some(ColumnBatch::empty_columns(1));
            run(&mut |_| Ok(pending.take()))
        }
        PhysicalNode::Values { rows } => {
            let mut rows = rows.iter();
            send_rows(
                Scan(|| {
                    check()?;
                    rows.next()
                        .map(|row| {
                            row.iter()
                                .map(|e| e.evaluate_without_row(params, eval))
                                .collect::<Result<_, _>>()
                        })
                        .transpose()
                        .map_err(R::Error::from)
                }),
                run,
            )
        }
        PhysicalNode::ScalarSubquery { input } => {
            instantiate(input, inputs, reader, control, eval, memory, &mut |child| {
                let mut pending = true;
                run(&mut |_| {
                    if !std::mem::take(&mut pending) {
                        return Ok(None);
                    }
                    check()?;
                    let Some(result) = child(NonZeroUsize::MIN)? else {
                        return Ok(Some(
                            ColumnBatch::from_rows(vec![vec![TypedValue::NULL]])
                                .map_err(Error::from)?,
                        ));
                    };
                    if result.column_count() != 1 {
                        return Err(Error::InvalidRow.into());
                    }
                    if result.row_count() != 1 || child(NonZeroUsize::MIN)?.is_some() {
                        return Err(Error::SubqueryCardinality.into());
                    }
                    Ok(Some(result))
                })
            })
        }
        PhysicalNode::Scan { table, access } => scan(table, access, inputs, reader, control, run),
        PhysicalNode::IndexNestedLoopJoin(join) => {
            join_rows(join, inputs, reader, control, eval, memory, run)
        }
        PhysicalNode::Sort { input, keys } => {
            instantiate(input, inputs, reader, control, eval, memory, &mut |child| {
                send_rows(Sort::new(Rows(child), keys, &check, memory), run)
            })
        }
        PhysicalNode::Distinct { input, keys } => {
            instantiate(input, inputs, reader, control, eval, memory, &mut |child| {
                crate::groups::distinct(child, keys, memory, run)
            })
        }
        PhysicalNode::Aggregate {
            input,
            keys,
            expressions,
        } => instantiate(input, inputs, reader, control, eval, memory, &mut |child| {
            crate::groups::aggregate(child, keys, expressions, &check, memory, run)
        }),
        PhysicalNode::RowNumber {
            input,
            partition,
            output,
        } => instantiate(input, inputs, reader, control, eval, memory, &mut |child| {
            crate::groups::row_number(child, partition, *output, memory, run)
        }),
        PhysicalNode::Limit { input, count: 0 } => {
            validate_tables(input, reader)?;
            run(&mut |_| Ok(None))
        }
        PhysicalNode::Limit { input, count } => {
            let mut remaining = *count;
            instantiate(input, inputs, reader, control, eval, memory, &mut |child| {
                run(&mut |max| limited(child, &mut remaining, max))
            })
        }
    }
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
        PhysicalNode::Scan {
            access: ScanAccess::Ann(_) | ScanAccess::Fulltext(_),
            ..
        }
        | PhysicalNode::OneRow
        | PhysicalNode::Values { .. } => {}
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

fn index_rows<'a, R: IndexReader>(
    reader: &'a R,
    table: &'a R::Storage,
    index: &'a R::Index,
    key: &TypedValue,
    control: ExecContext<'a>,
) -> Result<impl BatchSource<Row = Vec<TypedValue>, Error = R::Error> + 'a, R::Error> {
    control.check()?;
    let mut keys = reader.lookup(table, index, key)?;
    Ok(Scan(move || loop {
        control.check()?;
        let Some(entry) = keys.advance()? else {
            return Ok(None);
        };
        let ScalarView::Signed(key, _) = entry.value(1).map_err(Error::from)? else {
            return Err(R::INVALID_ROW);
        };
        let mut point = reader.scan(table, ScanBounds::PrimaryKey(key))?;
        if let Some(base) = point.advance()? {
            return Ok(Some(base.into_row_values().map_err(Error::from)?));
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
            let mut cursor = None;
            let layout = R::layout(&storage);
            let width = layout.len();
            run(&mut |max| {
                let cursor = match &mut cursor {
                    Some(c) => c,
                    None => cursor.insert(reader.scan(&storage, selection)?),
                };
                let mut out = ColumnBatchWriter::with_types(
                    max.get(),
                    (0..width).map(|slot| layout.column(slot).map(|column| &column.logical_type)),
                );
                let mut count = 0;
                while count < max.get() {
                    control.check()?;
                    let Some(row) = cursor.advance()? else { break };
                    if row.column_count() != width {
                        return Err(R::INVALID_ROW);
                    }
                    for slot in 0..width {
                        let value = row.value(slot).map_err(Error::from)?;
                        out.column(slot)
                            .and_then(|col| col.set_view(count, value))
                            .map_err(Error::from)?;
                    }
                    count += 1;
                }
                if count == 0 {
                    Ok(None)
                } else {
                    Ok(Some(out.finish_rows(count).map_err(Error::from)?))
                }
            })
        }
        ScanAccess::Secondary { index, key } => {
            let storage = prepare()?;
            let source = index_rows(reader, &storage, index, key, control)?;
            send_rows(source, run)
        }
        ScanAccess::Table(PrimaryScan::Partitioned(partitions)) => {
            let storage = reader.prepare(table)?;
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
                            .map(|row| row.into_row_values().map_err(Error::from))
                            .transpose()
                            .map_err(R::Error::from)
                    }))
                },
                R::WORKER_UNAVAILABLE,
                |rows| send_rows(rows, run),
            )
        }
    }
}

fn retrieval_rows<E: From<Error>>(
    mut source: impl BatchSource<Row = TypedValue, Error = E>,
    run: &mut Run<'_, E>,
) -> Result<(), E> {
    run(&mut |max| {
        source
            .next_batch(max)?
            .map(|values| {
                let mut out = row_data::ColumnBatchWriter::new(values.len(), 1);
                let col = out.column(0)?;
                for (i, v) in values.into_iter().enumerate() {
                    col.set(i, v)?;
                }
                out.finish()
            })
            .transpose()
            .map_err(|e| E::from(Error::from(e)))
    })
}

fn join_rows<R: StatementReader>(
    join: &IndexNestedLoopJoin<R::Table, R::Index>,
    inputs: Inputs<'_>,
    reader: &R,
    control: ExecContext<'_>,
    eval: EvalContext<'_>,
    memory: &MemoryBudget,
    run: &mut Run<'_, R::Error>,
) -> Result<(), R::Error> {
    instantiate(
        &join.outer,
        inputs,
        reader,
        control,
        eval,
        memory,
        &mut |outer| {
            let inner = reader.prepare(&join.inner.table)?;
            crate::nested_loop::join(
                outer,
                join.outer_slot,
                |key| index_rows(reader, &inner, &join.inner.index, key, control),
                memory,
                run,
            )
        },
    )
}
