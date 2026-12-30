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

//! Streaming operators publish a batch into a caller-owned chunk.

use super::{
    batch::{ColumnPull, PullResult},
    function_rows, project_set, row_bytes,
    state::{FilterState, Measurements, OperatorState},
    Batch, Context, Pull, ReadInterruption,
};
use crate::operator::reader::StatementReader;
use crate::operator::MemoryLimit;
use column_batch::{ColumnWriter, DataChunk, RowSet, Vector, VectorCache, MAX_ROWS};
use physical_expr::Error;
use physical_plan::OperatorKind;
use physical_plan::{Operator, PrimaryScan, ScanAccess};
use sql_types::RowLayout;
use std::num::NonZeroUsize;
use values::ScalarValue;

const INITIAL_SCAN_ROWS: usize = 32;
pub(in crate::operator) const SCAN_BYTES: usize = 256 * 1024;

pub(super) fn initial_rows<T, I>(node: &Operator<T, I>) -> usize {
    match &node.kind {
        OperatorKind::Scan {
            access:
                ScanAccess::Table(
                    PrimaryScan::Point(_)
                    | PrimaryScan::Serial(physical_plan::PrimaryKeySelection::Point(_)),
                ),
            ..
        } => 1,
        _ => INITIAL_SCAN_ROWS,
    }
}

pub(super) fn read_rows<E: From<Error>>(
    pull: &mut ColumnPull<'_, E>,
    max: NonZeroUsize,
    layout: &RowLayout,
    output: &mut DataChunk,
) -> Batch<E> {
    if pull(max, output)? == PullResult::End {
        return Ok(None);
    }
    let result = output
        .rows()
        .iter(output.physical_len())
        .map(|position| {
            let mut row = Vec::with_capacity(output.columns().len());
            output
                .row(layout, position, &mut row)
                .map_err(Error::from)?;
            Ok(row)
        })
        .collect::<Result<Vec<_>, E>>();
    output.clear();
    result.map(Some)
}

/// Open column buffers only after the first row. A miss, empty source or
/// exhausted branch does not reserve an output batch.
pub(in crate::operator) struct Columns<'a> {
    layout: &'a RowLayout,
    cache: &'a VectorCache,
    capacity: usize,
    count: usize,
    slots: Option<&'a [usize]>,
    writers: Vec<ColumnWriter<'a>>,
}

impl<'a> Columns<'a> {
    pub(in crate::operator) fn new(
        layout: &'a RowLayout,
        cache: &'a VectorCache,
        capacity: usize,
    ) -> Self {
        Self {
            layout,
            cache,
            capacity,
            count: 0,
            slots: None,
            writers: Vec::new(),
        }
    }

    /// A completed group may have fewer rows left than the caller requested.
    /// Apply its bound only once a row actually passes the window conditions.
    pub(in crate::operator) fn append_group(
        &mut self,
        row: &[ScalarValue],
        group_rows: usize,
    ) -> Result<bool, Error> {
        if self.count == 0 {
            self.capacity = self.capacity.min(group_rows);
        }
        self.append(row)
    }

    pub(in crate::operator) fn append(&mut self, row: &[ScalarValue]) -> Result<bool, Error> {
        if row.len() != self.layout.len() || self.count >= self.capacity {
            return Err(Error::InvalidRow);
        }
        if self.count == 0 {
            let columns = self.layout.columns();
            self.writers = match self.slots {
                Some(slots) => slots
                    .iter()
                    .map(|&slot| {
                        let desc = columns.get(slot).ok_or(Error::MissingInput)?;
                        ColumnWriter::new(&desc.sql_type, self.capacity, self.cache).map_err(Error::from)
                    })
                    .collect::<Result<Vec<_>, _>>()?,
                None => columns
                    .iter()
                    .map(|desc| ColumnWriter::new(&desc.sql_type, self.capacity, self.cache))
                    .collect::<Result<Vec<_>, _>>()?,
            };
        }
        let mut bytes = 0usize;
        for (index, writer) in self.writers.iter_mut().enumerate() {
            let slot = self.slots.map_or(index, |slots| slots[index]);
            writer.append(&row[slot])?;
            bytes = bytes.saturating_add(writer.bytes_written());
        }
        self.count += 1;
        Ok(self.count < self.capacity && bytes < SCAN_BYTES)
    }

    // A set iterator transfers the row to us. Until the copy into
    // Arrow finishes both the source and the destination are live.
    fn append_set(
        &mut self,
        row: Vec<ScalarValue>,
        forwarded: usize,
        memory: &super::MemoryBudget,
    ) -> Result<bool, Error> {
        let mut held = memory.reserve();
        held.grow(row_bytes(&row).saturating_sub(forwarded))
            .map_err(|_| column_batch::BatchError::MemoryLimit)?;
        let result = self.append(&row);
        drop(row);
        result
    }

    pub(in crate::operator) fn finish(self, output: &mut DataChunk) -> Result<bool, Error> {
        if self.count == 0 {
            return Ok(false);
        }
        let columns = if let Some(slots) = self.slots {
            // Keep slot numbers intact for the bound expressions without
            // allocating even a validity buffer for an unused table field.
            let mut columns = vec![Vector::Constant(ScalarValue::NULL); self.layout.len()];
            for (&slot, writer) in slots.iter().zip(self.writers) {
                columns[slot] = writer.seal_written()?;
            }
            columns
        } else {
            self.writers
                .into_iter()
                .map(ColumnWriter::seal_written)
                .collect::<Result<Vec<_>, _>>()?
        };
        output.replace(self.layout, self.count, columns, RowSet::All)?;
        Ok(true)
    }
}

/// Local to a row-oriented kernel. The next operator always receives a
/// caller-owned column batch. A byte-limited delivery may leave a tail
/// already produced by the kernel, which must not be evaluated again.
pub(super) struct Remainder {
    rows: std::vec::IntoIter<super::Row>,
    charge: crate::operator::Reservation,
}

impl Remainder {
    fn deliver(
        &mut self,
        layout: &RowLayout,
        cache: &VectorCache,
        max: usize,
        output: &mut DataChunk,
    ) -> Result<bool, Error> {
        let mut columns = Columns::new(layout, cache, max.min(self.rows.len()));
        for row in self.rows.by_ref() {
            let more = columns.append(&row)?;
            self.charge.release(row_bytes(&row));
            if !more {
                break;
            }
        }
        columns.finish(output)
    }
}

fn pack<E: From<Error> + From<MemoryLimit>>(
    layout: &RowLayout,
    cache: &VectorCache,
    memory: &super::MemoryBudget,
    handoff: &super::RowHandoff,
    rows: Vec<super::Row>,
    max: usize,
    output: &mut DataChunk,
) -> Result<Option<Remainder>, E> {
    if rows.is_empty() || rows.len() > max {
        return Err(Error::InvalidRow.into());
    }
    let mut columns = Columns::new(layout, cache, rows.len());
    let slots = rows.capacity() * size_of::<super::Row>();
    let mut rows = rows.into_iter();
    let mut pending = handoff.take();
    for row in rows.by_ref() {
        let more = columns.append(&row)?;
        drop(row);
        if let Some(pending) = &mut pending {
            pending.copied(columns.count);
        }
        if !more {
            break;
        }
    }
    columns.finish(output)?;
    if rows.len() == 0 {
        return Ok(None);
    }
    // Preserve the charge for any unread rows and resize it to include
    // their actual retained payloads and slots.
    let bytes = rows.as_slice().iter().try_fold(slots, |bytes, row| {
        bytes.checked_add(row_bytes(row)).ok_or(MemoryLimit)
    })?;
    let mut charge = pending.map_or_else(|| memory.reserve(), |held| held.into_charge());
    charge.resize(bytes)?;
    Ok(Some(Remainder { rows, charge }))
}

pub(in crate::operator) fn from_rows<E: From<Error> + From<MemoryLimit>>(
    layout: &RowLayout,
    cache: &VectorCache,
    memory: &super::MemoryBudget,
    handoff: &super::RowHandoff,
    rows: &mut Pull<'_, E>,
    run: &mut super::ColumnRun<'_, E>,
) -> Result<(), E> {
    let mut tail: Option<Remainder> = None;
    run(&mut |limit, output| {
        output.clear();
        let max = limit.min(NonZeroUsize::new(MAX_ROWS).unwrap());
        if let Some(saved) = tail.as_mut() {
            saved.deliver(layout, cache, max.get(), output)?;
            if saved.rows.len() == 0 {
                tail = None;
            }
        } else {
            let Some(batch) = rows(max)? else {
                return Ok(PullResult::End);
            };
            tail = pack::<E>(layout, cache, memory, handoff, batch, max.get(), output)?;
        }
        Ok(PullResult::Data)
    })
}

pub(super) fn prepare_locks<R: StatementReader>(
    node: &Operator<R::Table, R::Index>,
    reader: &R,
) -> Result<(), R::Error> {
    let OperatorKind::LockRows { input, marks, .. } = &node.kind else {
        return Err(R::invalid_row());
    };
    for mark in marks {
        reader.prepare_row_lock(
            input
                .locking_table(mark.source)
                .ok_or(Error::MissingInput)?,
        )?;
    }
    Ok(())
}

// RowSet can fail while allocating a sparse selection. Keep storage
// diagnostics intact when locking the same positions.
enum LockFailure<E> {
    Row(E),
    Selection(column_batch::BatchError),
}

impl<E> From<column_batch::BatchError> for LockFailure<E> {
    fn from(error: column_batch::BatchError) -> Self {
        Self::Selection(error)
    }
}

impl<E: Send + From<Error> + From<ReadInterruption> + From<MemoryLimit> + 'static>
    OperatorState<E>
{
    /// Open the stream when its enclosing join is initialized. Consume
    /// scalar arguments once, leaving the first function row for the caller.
    pub(super) fn open_function<'a, R: StatementReader<Error = E>>(
        child: &mut Option<Box<Self>>,
        node: &'a Operator<R::Table, R::Index>,
        ctx: &Context<'_, R>,
        measurements: &mut Option<Measurements<'a, R::Table, R::Index>>,
        stream: &mut Option<&mut ColumnPull<'_, E>>,
    ) -> Result<physical_expr::SetRows, E> {
        let OperatorKind::FunctionScan {
            input,
            functions,
            ordinality,
        } = &node.kind
        else {
            return Err(R::invalid_row());
        };
        let arguments = match (child.take(), input) {
            (Some(mut child), Some(plan)) => Some(
                child
                    .read_rows(plan, ctx, measurements, stream, NonZeroUsize::MIN)?
                    .and_then(|mut rows| rows.pop())
                    .ok_or(Error::MissingInput)?,
            ),
            (None, None) => None,
            _ => return Err(R::invalid_row()),
        };
        let context = physical_expr::EvalContext {
            outer: arguments.as_deref().or(ctx.eval.outer),
            ..ctx.eval
        };
        function_rows(
            functions,
            *ordinality,
            ctx.inputs.parameters,
            context,
            ctx.memory,
        )
        .map_err(E::from)
    }

    pub(super) fn produce<'a, R: StatementReader<Error = E>>(
        &mut self,
        node: &'a Operator<R::Table, R::Index>,
        ctx: &Context<'_, R>,
        measurements: &mut Option<Measurements<'a, R::Table, R::Index>>,
        stream: &mut Option<&mut ColumnPull<'_, E>>,
        limit: NonZeroUsize,
        output: &mut DataChunk,
    ) -> Result<bool, E> {
        let cache = ctx.inputs.cache;
        let max = limit.get();
        let eval = ctx.eval;
        let params = ctx.inputs.parameters;
        let layout = &node.output;
        match (self, node) {
            (Self::Gather(state), _) => state.next(node, ctx, measurements, limit, output),
            (Self::Apply(child, cache), _) => {
                let application = node.scalar_application().ok_or_else(R::invalid_row)?;
                if cache.is_none() {
                    *cache = super::apply::Cache::start(&application, ctx)?;
                    if cache.is_none() {
                        return Ok(false);
                    }
                }
                let mut rejected = ctx
                    .control
                    .metrics
                    .filter(|_| !application.filters.is_empty())
                    .map(|_| 0);
                let result = cache.as_mut().unwrap().pull(
                    node,
                    &application,
                    ctx,
                    &mut |demand, chunk| {
                        child.next(application.outer, ctx, measurements, stream, demand, chunk)
                    },
                    limit,
                    output,
                    &mut rejected,
                );
                if let (Some(metrics), Some(count)) = (ctx.control.metrics, rejected) {
                    metrics.record_filter(node, count);
                }
                result
            }
            (
                Self::Window(child, state),
                Operator {
                    kind:
                        OperatorKind::WindowAggregates {
                            input, conditions, ..
                        },
                    ..
                },
            ) => {
                if state.is_none() {
                    *state = Some(Box::new(crate::operator::groups::WindowStream::open::<
                        _,
                        _,
                        E,
                    >(
                        &node.kind, ctx.memory, eval
                    )?));
                }
                let window = state.as_mut().unwrap();
                let before = window.removed();
                let mut columns = Columns::new(layout, cache, max);
                window.write_aggregates(
                    &node.kind,
                    &mut |request| child.read_rows(input, ctx, measurements, stream, request),
                    eval,
                    ctx.memory,
                    &|| ctx.control.check().map_err(E::from),
                    limit,
                    &mut columns,
                )?;
                if !conditions.pass_through && !conditions.recheck.is_empty() {
                    if let Some(metrics) = ctx.control.metrics {
                        metrics.record_filter(node, window.removed() - before);
                    }
                }
                columns.finish(output).map_err(E::from)
            }
            (Self::Scan { source, target_rows, slots }, _) => {
                let request = NonZeroUsize::new(max.min(*target_rows)).unwrap();
                let mut columns = Columns::new(layout, cache, request.get());
                columns.slots = slots.as_deref().filter(|slots| slots.len() < layout.len());
                let count = source.consume(node, ctx, request, columns.slots, |row| {
                    columns.append(&row).map_err(E::from)
                })?;
                if count == *target_rows {
                    *target_rows = match *target_rows {
                        32 => 256,
                        256 => MAX_ROWS,
                        other => other,
                    };
                }
                columns.finish(output).map_err(E::from)
            }
            (
                Self::Images(index),
                Operator {
                    kind: OperatorKind::Images { rows },
                    ..
                },
            ) => {
                let mut columns = Columns::new(layout, cache, max);
                while let Some(row) = rows.get(*index) {
                    ctx.control.check()?;
                    *index += 1;
                    if !columns.append(row)? {
                        break;
                    }
                }
                columns.finish(output).map_err(E::from)
            }
            (
                Self::Expand {
                    child,
                    input,
                    active,
                },
                Operator {
                    kind:
                        OperatorKind::ProjectSet {
                            input: plan,
                            targets,
                        },
                    ..
                },
            ) => {
                let mut columns = Columns::new(layout, cache, max);
                loop {
                    ctx.control.check()?;
                    if let Some((expansion, _)) = active {
                        if let Some(row) = expansion.advance(targets, params, eval)? {
                            let forwarded = targets
                                .iter()
                                .zip(&row)
                                .filter(|(expr, _)| expr.input_slot().is_some())
                                .map(|(_, value)| value.retained_payload_bytes())
                                .sum();
                            if !columns.append_set(row, forwarded, ctx.memory)? {
                                break;
                            }
                            continue;
                        }
                        *active = None;
                    }
                    // Expansion may produce arbitrary numbers of values.
                    // Fetch the next input only after the last set is exhausted.
                    if child.next(plan, ctx, measurements, stream, NonZeroUsize::MIN, input)?
                        == PullResult::End
                    {
                        break;
                    }
                    let position = input
                        .rows()
                        .position(0, input.physical_len())
                        .ok_or(Error::MissingInput)?;
                    let mut row = Vec::new();
                    input
                        .row(&plan.output, position, &mut row)
                        .map_err(Error::from)?;
                    input.clear();
                    let mut charge = ctx.memory.reserve();
                    charge.grow(row_bytes(&row))?;
                    *active = Some((
                        project_set::Expansion::new(row, targets, params, eval, ctx.memory)?,
                        charge,
                    ));
                }
                columns.finish(output).map_err(E::from)
            }
            (
                Self::Values(index, workspace),
                Operator {
                    kind: OperatorKind::Values { rows },
                    ..
                },
            ) => {
                let mut columns =
                    Columns::new(layout, cache, max.min(rows.len().saturating_sub(*index)));
                while let Some(row) = rows.get(*index) {
                    ctx.control.check()?;
                    let values =
                        row.evaluate_values(params, eval.at(columns.count, cache), workspace)?;
                    *index += 1;
                    if !columns.append(&values)? {
                        break;
                    }
                }
                columns.finish(output).map_err(E::from)
            }
            (Self::Function(child, source), _) => {
                if source.is_none() {
                    *source = Some(Self::open_function(child, node, ctx, measurements, stream)?);
                }
                let rows = source.as_mut().unwrap();
                let mut columns = Columns::new(layout, cache, max);
                loop {
                    ctx.control.check()?;
                    let Some(row) = rows.next().transpose()? else {
                        break;
                    };
                    if !columns.append_set(row, 0, ctx.memory)? {
                        break;
                    }
                }
                columns.finish(output).map_err(E::from)
            }
            (
                Self::Bind(child, input),
                Operator {
                    kind: OperatorKind::BindOuter { input: plan },
                    ..
                },
            ) => {
                let outer = eval.outer.ok_or(Error::MissingInput)?;
                if child.next(plan, ctx, measurements, stream, limit, input)? == PullResult::End {
                    return Ok(false);
                }
                let columns = outer
                    .iter()
                    .cloned()
                    .map(Vector::Constant)
                    .chain(input.columns().iter().cloned());
                output
                    .replace(layout, input.physical_len(), columns, input.rows().clone())
                    .map_err(Error::from)?;
                Ok(true)
            }
            (
                Self::Scalar(child, pending),
                Operator {
                    kind:
                        OperatorKind::ScalarSubquery {
                            input, result_type, ..
                        },
                    ..
                },
            ) => {
                if !std::mem::take(pending) {
                    return Ok(false);
                }
                if child.next(input, ctx, measurements, stream, NonZeroUsize::MIN, output)?
                    == PullResult::End
                {
                    output
                        .replace(
                            layout,
                            1,
                            [Vector::Constant(ScalarValue::NULL)],
                            RowSet::All,
                        )
                        .map_err(Error::from)?;
                    return Ok(true);
                }
                if output.columns().len() != 1 {
                    return Err(Error::InvalidRow.into());
                }
                let mut extra = DataChunk::default();
                if child.next(
                    input,
                    ctx,
                    measurements,
                    stream,
                    NonZeroUsize::MIN,
                    &mut extra,
                )? == PullResult::Data
                {
                    return Err(Error::SubqueryCardinality.into());
                }
                let index = output
                    .rows()
                    .iter(output.physical_len())
                    .next()
                    .ok_or(Error::InvalidRow)?;
                output.columns()[0]
                    .read(result_type, index)
                    .map_err(Error::from)?
                    .validate_type(result_type)
                    .map_err(Error::from)?;
                Ok(true)
            }
            (
                Self::Filter(child, filter, input),
                Operator {
                    kind:
                        OperatorKind::Filter {
                            input: child_plan,
                            predicates,
                        },
                    ..
                },
            ) => {
                if filter.is_none() {
                    *filter = Some(Box::new(FilterState::start(
                        node,
                        params,
                        eval,
                        ctx.control,
                        || ctx.control.check().map_err(E::from),
                    )?));
                }
                let (predicates, workspace, recheck) = match filter.as_deref().unwrap() {
                    FilterState::Pass => {
                        return Ok(child.next(
                            child_plan,
                            ctx,
                            measurements,
                            stream,
                            limit,
                            output,
                        )? == PullResult::Data)
                    }
                    FilterState::Reject => return Ok(false),
                    FilterState::Check {
                        specialized,
                        workspace,
                        recheck,
                    } => (
                        specialized.as_ref().unwrap_or(predicates),
                        workspace,
                        *recheck,
                    ),
                };
                // An executed filter over an empty input still has a measured
                // count. Pass and Reject above are one-time gates.
                if let Some(metrics) = ctx.control.metrics {
                    metrics.record_filter(node, 0);
                    if recheck.is_some() {
                        metrics.record_recheck(node, 0);
                    }
                }
                let mut row = Vec::new();
                while child.next(child_plan, ctx, measurements, stream, limit, input)?
                    == PullResult::Data
                {
                    let physical_len = input.physical_len();
                    let mut rechecked = 0;
                    let rows = if predicates.iter().all(|expr| expr.independent()) {
                        workspace.batch(input, params, eval, cache)?.select(
                            predicates.as_slice(),
                            |slot, count| {
                                if recheck == Some(slot) {
                                    rechecked += count as u64;
                                }
                            },
                        )?
                    } else {
                        input.rows().filter(physical_len, cache, |index| {
                            eval.check_iteration(index)?;
                            input.row(&child_plan.output, index, &mut row)?;
                            predicates.matches_observed(
                                &row,
                                params,
                                eval.at(index, cache),
                                workspace,
                                &mut |slot| {
                                    rechecked += u64::from(recheck == Some(slot));
                                },
                            )
                        })?
                    };
                    let selected = rows.len(physical_len);
                    if let Some(metrics) = ctx.control.metrics {
                        metrics.record_filter(node, (input.logical_len() - selected) as u64);
                        if recheck.is_some() {
                            metrics.record_recheck(node, rechecked);
                        }
                    }
                    if selected > 0 {
                        input.select(rows).map_err(Error::from)?;
                        std::mem::swap(input, output);
                        return Ok(true);
                    }
                }
                Ok(false)
            }
            (
                Self::Sample(child, sample),
                Operator {
                    kind:
                        OperatorKind::Sample {
                            input,
                            block,
                            percent,
                            seed,
                        },
                    ..
                },
            ) => {
                if sample.is_none() {
                    *sample = Some(super::sample::Sample::new(
                        *block,
                        percent,
                        seed.as_deref(),
                        params,
                        eval,
                    )?);
                }
                let sample = sample.as_mut().unwrap();
                if sample.empty() {
                    return Ok(false);
                }
                let subquery = Context {
                    inputs: ctx.inputs.subquery(),
                    ..*ctx
                };
                while child.next(input, &subquery, measurements, stream, limit, output)?
                    == PullResult::Data
                {
                    let rows = output.rows().filter(output.physical_len(), cache, |_| {
                        eval.functions.control.check()?;
                        sample.keep()
                    })?;
                    if rows.len(output.physical_len()) != 0 {
                        output.select(rows).map_err(Error::from)?;
                        return Ok(true);
                    }
                }
                Ok(false)
            }
            (
                Self::Lock(child, prepared),
                Operator {
                    kind:
                        OperatorKind::LockRows {
                            input,
                            marks,
                            policy,
                        },
                    ..
                },
            ) => {
                if !*prepared {
                    prepare_locks(node, ctx.reader)?;
                    *prepared = true;
                }
                // An executed empty lock node still has a measured zero.
                if let Some(metrics) = ctx.control.metrics {
                    metrics.record_filter(node, 0);
                }
                let targets = marks
                    .iter()
                    .map(|mark| {
                        let table = input
                            .locking_table(mark.source)
                            .ok_or(Error::MissingInput)?;
                        Ok((table, mark.slots.clone()))
                    })
                    .collect::<Result<Vec<_>, Error>>()?;
                let mut key = Vec::new();
                while child.next(input, ctx, measurements, stream, limit, output)?
                    == PullResult::Data
                {
                    if output.logical_len() > 1 && matches!(policy, physical_plan::LockPolicy::Wait) {
                        if let [(table, slots)] = targets.as_slice() {
                            ctx.control.check()?;
                            if ctx.reader.try_lock_group(table, output, &input.output, slots.clone())? {
                                return Ok(true);
                            }
                        }
                    }
                    let rows = output
                        .rows()
                        .filter(output.physical_len(), cache, |position| {
                            ctx.control
                                .check()
                                .map_err(|error| LockFailure::Row(E::from(error)))?;
                            for (table, slots) in &targets {
                                key.clear();
                                for slot in slots.clone() {
                                    let column = output
                                        .columns()
                                        .get(slot)
                                        .ok_or_else(|| LockFailure::Row(R::invalid_row()))?;
                                    let field = input
                                        .output
                                        .column(slot)
                                        .ok_or_else(|| LockFailure::Row(R::invalid_row()))?;
                                    let value = column.read(&field.sql_type, position).map_err(
                                        |error| LockFailure::Row(E::from(Error::from(error))),
                                    )?;
                                    key.push(value);
                                }
                                // SKIP LOCKED leaves earlier marks on this candidate locked.
                                if !ctx
                                    .reader
                                    .lock_row(table, &key, *policy)
                                    .map_err(LockFailure::Row)?
                                {
                                    return Ok(false);
                                }
                            }
                            Ok(true)
                        })
                        .map_err(|failure| match failure {
                            LockFailure::Row(error) => error,
                            LockFailure::Selection(error) => E::from(Error::from(error)),
                        })?;
                    let count = rows.len(output.physical_len());
                    if let Some(metrics) = ctx.control.metrics {
                        metrics.record_filter(node, (output.logical_len() - count) as u64);
                    }
                    if count != 0 {
                        output.select(rows).map_err(Error::from)?;
                        return Ok(true);
                    }
                }
                Ok(false)
            }
            (
                Self::Project(child, project),
                Operator {
                    kind:
                        OperatorKind::Projection {
                            input: child_plan,
                            expressions,
                        },
                    ..
                },
            ) => {
                if project.input.logical_len() == 0
                    && child.next(
                        child_plan,
                        ctx,
                        measurements,
                        stream,
                        limit,
                        &mut project.input,
                    )? == PullResult::End
                {
                    return Ok(false);
                }
                project.deliver(expressions, &child_plan.output, layout, ctx, max, output)?;
                Ok(true)
            }
            (
                Self::Page { child, state },
                Operator {
                    kind: OperatorKind::Page { input, .. } | OperatorKind::Limit { input, .. },
                    ..
                },
            ) => {
                if state.is_none() {
                    *state = Some(Self::open_page(child, node, ctx)?);
                }
                let page = state.as_mut().unwrap();
                let produced = page.pull(node, ctx, limit, output, &mut |request, batch| {
                    child.next(input, ctx, measurements, stream, request, batch)
                })?;
                if page.done() {
                    **child = Self::Empty;
                }
                Ok(produced)
            }
            (
                Self::Append { active, current },
                Operator {
                    kind: OperatorKind::Append { children },
                    ..
                }
                | Operator {
                    kind: OperatorKind::ValueRows { children },
                    ..
                },
            ) => loop {
                let Some(child) = children.get(*current) else {
                    return Ok(false);
                };
                ctx.control.check()?;
                // Parent slots refer to the Append output. Only a direct table
                // scan is guaranteed to use that same layout.
                let selected;
                let Some(mut inputs) = ctx.inputs.append_child(*current)? else {
                    *current += 1;
                    continue;
                };
                if !matches!(
                    child,
                    Operator {
                        kind: OperatorKind::Scan {
                            access: ScanAccess::Table(_),
                            ..
                        },
                        ..
                    }
                ) {
                    selected = crate::operator::projection::scan_slots(child);
                    inputs.scan_slots = selected.as_deref();
                }
                // Each arm can publish a successful prefix before its next
                // pull fails. Preserve this boundary even with a fused LIMIT.
                let ordered = if !inputs.emitting {
                    crate::operator::projection::needs_row_order(child)
                } else {
                    crate::operator::projection::ordered_stream(child)
                };
                let request = if ordered {
                    NonZeroUsize::MIN
                } else {
                    limit
                };
                // Skipped arms and siblings past a LIMIT never need a workspace.
                let branch = active.get_or_insert_with(|| Self::start(child, ctx.memory));
                let branch_ctx = Context { inputs, ..*ctx };
                if branch.next(child, &branch_ctx, measurements, stream, request, output)?
                    == PullResult::Data
                {
                    return Ok(true);
                }
                *active = None;
                *current += 1;
            },
            (Self::One(pending), _) => {
                if !std::mem::take(pending) {
                    return Ok(false);
                }
                output
                    .replace(layout, 1, [], RowSet::All)
                    .map_err(Error::from)?;
                Ok(true)
            }
            (Self::Input, _) => {
                Ok(stream.as_mut().ok_or_else(R::invalid_row)?(limit, output)? == PullResult::Data)
            }
            (state, _) => {
                if let Self::Buffered { tail, .. } = state {
                    let delivered = tail.deliver(layout, cache, max, output)?;
                    if tail.rows.len() == 0 {
                        let Self::Buffered { source, .. } = std::mem::replace(state, Self::Empty)
                        else {
                            unreachable!()
                        };
                        *state = *source;
                    }
                    return Ok(delivered);
                }
                let handoff = super::RowHandoff::default();
                let Some(rows) =
                    state.produce_rows(node, ctx, measurements, stream, limit, &handoff)?
                else {
                    return Ok(false);
                };
                if let Some(tail) =
                    pack::<E>(layout, cache, ctx.memory, &handoff, rows, max, output)?
                {
                    let source = Box::new(std::mem::replace(state, Self::Empty));
                    *state = Self::Buffered { source, tail };
                }
                Ok(true)
            }
        }
    }
}
