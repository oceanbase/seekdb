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
use values::{DataChunk, DataChunkWriter, RowAccess, ScalarValueView, ScalarValue};
use types::RowLayout;
use scalar::{Error, EvalContext};

use crate::memory::MemoryBudget;
use crate::operators::Sort;
use crate::projection::{filter, Project};
use crate::retrieval::{AnnScan, FulltextScan};
use crate::{
    with_partitions, BatchSource, Cursor, ExecContext, IndexReader, PartitionReader,
    ReadInterruption, Scan, ScanBounds, StatementReader,
};

pub(super) type Pull<'a, E> = dyn FnMut(NonZeroUsize) -> Result<Option<DataChunk>, E> + 'a;
pub(super) type Run<'a, E> = dyn FnMut(&mut Pull<'_, E>) -> Result<(), E> + 'a;

pub(super) fn collect_chunks<E: From<Error>>(
    max: NonZeroUsize,
    mut pull: impl FnMut(NonZeroUsize) -> Result<Option<DataChunk>, E>,
) -> Result<Option<DataChunk>, E> {
    let mut remaining = max.get();
    let mut pieces = Vec::new();
    while let Some(request) = NonZeroUsize::new(remaining) {
        let Some(chunk) = pull(request)? else { break };
        remaining = remaining
            .checked_sub(chunk.row_count())
            .ok_or(Error::InvalidRow)?;
        if remaining == 0 && pieces.is_empty() {
            return Ok(Some(chunk));
        }
        if chunk.row_count() != 0 {
            pieces.push(chunk);
        }
    }
    if pieces.is_empty() {
        Ok(None)
    } else {
        Ok(Some(DataChunk::concat(pieces).map_err(Error::from)?))
    }
}

pub(super) fn limited<E>(
    child: &mut Pull<'_, E>,
    remaining: &mut u64,
    max: NonZeroUsize,
) -> Result<Option<DataChunk>, E> {
    let Some(request) = NonZeroUsize::new(usize::try_from(*remaining).unwrap_or(usize::MAX)) else {
        return Ok(None);
    };
    let chunk = child(max.min(request))?;
    *remaining -= chunk.as_ref().map_or(0, |b| b.row_count() as u64);
    Ok(chunk)
}

fn send_rows<E: From<Error>>(
    mut source: impl BatchSource<Row = Vec<ScalarValue>, Error = E>,
    run: &mut Run<'_, E>,
) -> Result<(), E> {
    run(&mut |max| {
        source
            .next_batch(max)?
            .map(DataChunk::from_rows)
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

    /// Pull up to `max_rows` in a single [`DataChunk`]. EOF or an error closes the stream.
    pub fn next_chunk(&mut self, max_rows: NonZeroUsize) -> Result<Option<DataChunk>, E> {
        let Some(root) = &mut self.root else {
            return Ok(None);
        };
        let result = self.control.check().map_err(E::from).and_then(|()| {
            let chunk = root(max_rows)?;
            self.control.check()?;
            Ok(chunk)
        });
        if !matches!(result, Ok(Some(_))) {
            self.root = None;
        }
        result
    }

    /// Row result adapter for consumers that serialize individual records.
    pub fn next_batch(&mut self, max: NonZeroUsize) -> Result<Option<Vec<Vec<ScalarValue>>>, E> {
        Ok(self.next_chunk(max)?.map(DataChunk::into_rows))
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
                let mut ordered_pull = |max| collect_chunks(max, |_| root(NonZeroUsize::MIN));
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
    let params = inputs.parameters;
    let check = || control.check().map_err(R::Error::from);
    match node {
        PhysicalNode::Filter { input, predicates } => {
            instantiate(input, inputs, reader, control, eval, memory, &mut |child| {
                run(&mut |max| {
                    collect_chunks(max, |request| {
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
                    // A fixed-scale vector cannot represent mixed NUMERIC scales.
                    child(if projection.variable_scale { NonZeroUsize::MIN } else { max })?
                        .map(|chunk| projection.apply(chunk, params, eval))
                        .transpose()
                        .map_err(R::Error::from)
                })
            })
        }
        PhysicalNode::OneRow => {
            let mut pending = Some(DataChunk::empty_columns(1));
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
        PhysicalNode::ScalarSubquery { input, result_type } => {
            instantiate(input, inputs, reader, control, eval, memory, &mut |child| {
                let mut pending = true;
                run(&mut |_| {
                    if !std::mem::take(&mut pending) {
                        return Ok(None);
                    }
                    check()?;
                    let Some(result) = child(NonZeroUsize::MIN)? else {
                        return Ok(Some(
                            DataChunk::from_rows(vec![vec![ScalarValue::null(
                                result_type.clone(),
                            )]])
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
        PhysicalNode::NestedLoop { outer, inner, probe } => {
            instantiate(outer, inputs, reader, control, eval, memory, &mut |child| {
                let storage = reader.prepare(inner)?;
                crate::nested_loop::join(child, *probe, |key| {
                    let bounds = match key.map(ScalarValue::view) {
                        None => ScanBounds::Full,
                        Some(ScalarValueView::Signed { value, .. }) => ScanBounds::PrimaryKey(value),
                        _ => return Err(R::invalid_row()),
                    };
                    let mut cursor = reader.scan(&storage, bounds)?;
                    Ok(Scan(move || {
                        control.check()?;
                        cursor.advance()?.map(|row| row.into_row_values()
                            .map_err(|e| R::Error::from(Error::from(e)))).transpose()
                    }))
                }, memory, run)
            })
        }
        PhysicalNode::SubqueryFilter { outer, inner, predicates, test } => {
            use crate::plan::SubqueryTest;
            instantiate(outer, inputs, reader, control, eval, memory, &mut |child| {
                let storage = reader.prepare(inner)?;
                run(&mut |max| {
                    collect_chunks(max, |request| {
                        let Some(chunk) = child(request)? else { return Ok(None) };
                        let mut selected = Vec::new();
                        for index in 0..chunk.row_count() {
                            let left = chunk.row(index).map_err(Error::from)?;
                            let mut rows = reader.scan(&storage, ScanBounds::Full)?;
                            let accept = 'probe: loop {
                                check()?;
                                let Some(right) = rows.advance()? else {
                                    break match test {
                                        SubqueryTest::Exists { negated } => *negated,
                                        SubqueryTest::Quantified { any, .. } => !*any,
                                    };
                                };
                                let matches = |expr: &scalar::PhysicalExpr| -> Result<bool, Error> {
                                    let value = expr.evaluate_with_borrowed_input(|slot| {
                                        if slot.0 < left.column_count() {
                                            Ok(left.value(slot.0)?)
                                        } else {
                                            Ok(right.value(slot.0 - left.column_count())?)
                                        }
                                    }, params, eval)?;
                                    Ok(value.truth()? == scalar::Truth::True)
                                };
                                for predicate in predicates {
                                    if !matches(predicate)? { continue 'probe; }
                                }
                                match test {
                                    SubqueryTest::Exists { negated } => break !*negated,
                                    SubqueryTest::Quantified { comparison, any } => {
                                        // WHERE treats UNKNOWN as a failed test. ANY continues,
                                        // whereas ALL can already reject the outer row.
                                        let pass = matches(comparison)?;
                                        if pass == *any { break pass; }
                                    }
                                }
                            };
                            if accept { selected.push(index); }
                        }
                        Ok(Some(chunk.select(selected).map_err(Error::from)?))
                    })
                })
            })
        }
        PhysicalNode::Scan { table, access } => scan(table, access, inputs, reader, control, run),
        PhysicalNode::IndexNestedLoopJoin(join) => {
            join_rows(join, inputs, reader, control, eval, memory, run)
        }
        PhysicalNode::Sort { input, keys } => {
            instantiate(input, inputs, reader, control, eval, memory, &mut |child| {
                let mut sort = Sort::new(keys, &check, memory);
                run(&mut |max| sort.next_chunk(child, max))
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
        PhysicalNode::NestedLoop { outer, inner, .. } | PhysicalNode::SubqueryFilter { outer, inner, .. } => {
            validate_tables(outer, reader)?;
            reader.prepare(inner)?;
        }
        _ => unreachable!("unary inputs have been traversed"),
    }
    Ok(())
}

fn index_rows<'a, R: IndexReader>(
    reader: &'a R,
    table: &'a R::Storage,
    index: &'a R::Probe,
    key: &ScalarValue,
    control: ExecContext<'a>,
) -> Result<impl BatchSource<Row = Vec<ScalarValue>, Error = R::Error> + 'a, R::Error> {
    control.check()?;
    let mut keys = reader.lookup(table, index, key)?;
    Ok(Scan(move || loop {
        control.check()?;
        let Some(key) = keys.next().transpose()? else {
            return Ok(None);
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
                let mut out = DataChunkWriter::with_types(
                    max.get(),
                    (0..width).map(|slot| layout.column(slot).map(|column| &column.logical_type)),
                );
                let mut count = 0;
                while count < max.get() {
                    control.check()?;
                    if !cursor.advance_into(&mut out, count)? {
                        break;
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
            let probe = reader.prepare_index(&storage, index)?;
            let source = index_rows(reader, &storage, &probe, key, control)?;
            send_rows(source, run)
        }
        ScanAccess::Table(PrimaryScan::ParallelRanges(partitions)) => {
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
                R::worker_unavailable,
                |rows| send_rows(rows, run),
            )
        }
    }
}

fn retrieval_rows<E: From<Error>>(
    mut source: impl BatchSource<Row = ScalarValue, Error = E>,
    run: &mut Run<'_, E>,
) -> Result<(), E> {
    run(&mut |max| {
        source
            .next_batch(max)?
            .map(|values| {
                let mut out = values::DataChunkWriter::new(values.len(), 1);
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
            let index = reader.prepare_index(&inner, &join.inner.index)?;
            crate::nested_loop::join(
                outer,
                Some(join.outer_slot),
                |key| index_rows(reader, &inner, &index, key.ok_or_else(R::invalid_row)?, control),
                memory,
                run,
            )
        },
    )
}
