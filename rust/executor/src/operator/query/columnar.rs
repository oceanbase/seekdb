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
    Context, ReadInterruption,
    batch::{ColumnPull, PullResult},
    function_rows, project_set, row_bytes,
    state::{FilterState, Measurements, OperatorState},
};
use crate::operator::MemoryLimit;
use crate::operator::reader::StatementReader;
use column_batch::{ColumnWriter, DataChunk, MAX_ROWS, RowSet, Vector, VectorCache};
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

/// Keep the child batch until the consumer has finished with its current position.
#[derive(Default)]
pub(in crate::operator) struct ChunkCursor {
    chunk: DataChunk,
    position: usize,
}

impl ChunkCursor {
    pub(in crate::operator) fn remaining(&self) -> usize {
        self.chunk.logical_len() - self.position
    }

    pub(in crate::operator) fn clear(&mut self) {
        self.chunk.clear();
        self.position = 0;
    }

    pub(in crate::operator) fn chunk(&self) -> &DataChunk {
        &self.chunk
    }

    /// Advancing again may release the previous batch. A suspended consumer
    /// can keep the returned position without borrowing across calls.
    pub(in crate::operator) fn advance<E: From<Error>>(
        &mut self,
        child: &mut ColumnPull<'_, E>,
        max: NonZeroUsize,
    ) -> Result<Option<usize>, E> {
        let position = self.peek(child, max)?;
        if position.is_some() { self.consume(); }
        Ok(position)
    }

    pub(in crate::operator) fn peek<E: From<Error>>(
        &mut self,
        child: &mut ColumnPull<'_, E>,
        max: NonZeroUsize,
    ) -> Result<Option<usize>, E> {
        if self.remaining() == 0 {
            self.clear();
            if child(max, &mut self.chunk)? == PullResult::End {
                return Ok(None);
            }
            if !(1..=max.get()).contains(&self.chunk.logical_len()) {
                return Err(Error::InvalidRow.into());
            }
        }
        let position = self.chunk.rows().position(self.position, self.chunk.physical_len())
            .ok_or(Error::InvalidRow)?;
        Ok(Some(position))
    }

    pub(in crate::operator) fn consume(&mut self) {
        debug_assert!(self.remaining() > 0);
        self.position += 1;
    }

    pub(in crate::operator) fn read<E: From<Error>, T>(
        &mut self,
        child: &mut ColumnPull<'_, E>,
        max: NonZeroUsize,
        read: impl FnOnce(&DataChunk, usize) -> Result<T, Error>,
    ) -> Result<Option<T>, E> {
        let Some(position) = self.advance(child, max)? else { return Ok(None) };
        let result = read(&self.chunk, position);
        if self.remaining() == 0 {
            self.clear();
        }
        Ok(Some(result?))
    }

    pub(in crate::operator) fn next_value<E: From<Error>>(
        &mut self,
        child: &mut ColumnPull<'_, E>,
        layout: &RowLayout,
        max: NonZeroUsize,
        slot: usize,
    ) -> Result<Option<ScalarValue>, E> {
        self.read(child, max, |chunk, position| {
            Ok(chunk.value(layout, position, slot)?)
        })
    }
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
    singleton: Option<Vec<Vector>>,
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
            singleton: None,
        }
    }

    pub(in crate::operator) fn len(&self) -> usize {
        self.count
    }

    pub(in crate::operator) fn is_empty(&self) -> bool {
        self.count == 0
    }

    /// A completed group may have fewer rows left than the caller requested.
    /// Apply its bound only once a row actually passes the window conditions.
    pub(in crate::operator) fn append_group(
        &mut self,
        row: &[ScalarValue],
        group_rows: usize,
    ) -> Result<bool, Error> {
        self.limit_group(group_rows);
        self.append(row)
    }

    pub(in crate::operator) fn limit_group(&mut self, group_rows: usize) {
        if self.is_empty() {
            self.capacity = self.capacity.min(group_rows);
        }
    }

    // Reassign a completed row's reservation to the output. Only rows
    // already filling a batch on their own can bypass the variable writer.
    pub(in crate::operator) fn transfer(
        &mut self, row: &[ScalarValue], held: &mut crate::Reservation, bytes: usize,
    ) -> Result<bool, Error> {
        self.transfer_prefix_nulls(0, row, held, bytes)
    }

    pub(in crate::operator) fn transfer_prefix_nulls(
        &mut self, left_width: usize, row: &[ScalarValue],
        held: &mut crate::Reservation, bytes: usize,
    ) -> Result<bool, Error> {
        let width = left_width + row.len();
        let value = |slot: usize| slot.checked_sub(left_width)
            .map_or(&ScalarValue::NULL, |index| &row[index]);
        if self.is_empty() && self.slots.is_none() && width == self.layout.len()
            && row.iter().any(|v| v.retained_payload_bytes() >= SCAN_BYTES)
        {
            held.release(bytes);
            let vectors = self.layout.columns().iter().enumerate()
                .map(|(slot, column)| ColumnWriter::singleton(&column.sql_type, value(slot), self.cache))
                .collect::<Result<_, _>>()?;
            return self.forward(vectors);
        }
        let more = self.append_fields(width, |slot, writer| Ok(writer.append(value(slot))?))?;
        held.release(bytes);
        Ok(more)
    }

    pub(in crate::operator) fn append(&mut self, row: &[ScalarValue]) -> Result<bool, Error> {
        self.append_fields(row.len(), |slot, writer| Ok(writer.append(&row[slot])?))
    }

    pub(in crate::operator) fn wide_position(chunk: &DataChunk, position: usize) -> bool {
        let (visible, total) = chunk.position_bytes(position);
        visible >= SCAN_BYTES && visible >= total / 2
    }

    pub(in crate::operator) fn forward(&mut self, fields: Vec<Vector>) -> Result<bool, Error> {
        if !self.is_empty() || self.slots.is_some() || fields.len() != self.layout.len() {
            return Err(Error::InvalidRow);
        }
        self.singleton = Some(fields);
        self.count = 1;
        Ok(false)
    }

    pub(in crate::operator) fn append_position(
        &mut self, chunk: &DataChunk, position: usize,
    ) -> Result<bool, Error> {
        let columns = chunk.columns();
        // A narrow result should not keep a large batch alive.
        if self.is_empty() && self.slots.is_none()
            && (chunk.physical_len() == 1 && self.capacity == 1 || Self::wide_position(chunk, position))
        {
            let mut fields = Vec::with_capacity(columns.len());
            chunk.share_position(position, &mut fields)?;
            return self.forward(fields);
        }
        if !chunk.rows().contains(position, chunk.physical_len()) {
            return Err(Error::InvalidRow);
        }
        self.append_fields(columns.len(), |slot, writer| {
            Ok(writer.append_from(&columns[slot], position)?)
        })
    }

    pub(in crate::operator) fn append_fields(
        &mut self,
        width: usize,
        mut write: impl FnMut(usize, &mut ColumnWriter<'_>) -> Result<(), Error>,
    ) -> Result<bool, Error> {
        if width != self.layout.len() || self.count >= self.capacity {
            return Err(Error::InvalidRow);
        }
        if self.count == 0 {
            let columns = self.layout.columns();
            self.writers = match self.slots {
                Some(slots) => slots
                    .iter()
                    .map(|&slot| {
                        let desc = columns.get(slot).ok_or(Error::MissingInput)?;
                        ColumnWriter::new(&desc.sql_type, self.capacity, self.cache)
                            .map_err(Error::from)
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
            write(slot, writer)?;
            bytes = bytes.saturating_add(writer.bytes_written());
        }
        self.count += 1;
        Ok(self.count < self.capacity && bytes < SCAN_BYTES)
    }

    fn append_set<'v>(
        &mut self,
        row: Vec<ScalarValue>,
        forwarded: impl Fn(usize) -> Result<Option<(&'v Vector, usize)>, Error>,
        memory: &super::MemoryBudget,
    ) -> Result<bool, Error> {
        // The set iterator transfers owned values. Direct fields still
        // belong to the input and occupy only a NULL placeholder in row.
        let mut held = memory.reserve();
        held.grow(row_bytes(&row))
            .map_err(|_| column_batch::BatchError::MemoryLimit)?;
        self.append_fields(row.len(), |slot, writer| {
            match forwarded(slot)? {
                Some((vector, position)) => writer.append_from(vector, position)?,
                None => writer.append(&row[slot])?,
            }
            Ok(())
        })
    }

    pub(in crate::operator) fn finish(self, output: &mut DataChunk) -> Result<bool, Error> {
        if self.count == 0 {
            return Ok(false);
        }
        let columns = if let Some(vectors) = self.singleton {
            vectors
        } else if let Some(slots) = self.slots {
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
pub(super) enum FilterFailure<E> {
    Row(E),
    Selection(column_batch::BatchError),
}

impl<E> From<column_batch::BatchError> for FilterFailure<E> {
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
        let mut arguments = DataChunk::default();
        let binding = match (child.take(), input) {
            (Some(mut child), Some(plan)) => {
                if child.next(plan, ctx, measurements, stream, NonZeroUsize::MIN, &mut arguments)?
                    == PullResult::End
                {
                    return Err(Error::MissingInput.into());
                }
                let position = arguments.rows().position(0, arguments.physical_len())
                    .ok_or(Error::MissingInput)?;
                Some((&plan.output, position))
            }
            (None, None) => None,
            _ => return Err(R::invalid_row()),
        };
        let read = |slot| {
            let (layout, position) = binding.ok_or(Error::MissingInput)?;
            Ok(arguments.value(layout, position, slot)?)
        };
        let context = physical_expr::EvalContext {
            outer: binding
                .map(|(layout, _)| physical_expr::OuterBindings::new(layout.len(), &read))
                .or(ctx.eval.outer),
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
        if matches!(
            node.kind,
            OperatorKind::SubqueryFilter { .. } | OperatorKind::Join { .. }
        ) {
            self.open_outer(node, ctx, measurements, stream)?;
            if let Some(result) = self.try_replay(node, ctx, measurements, stream, max, output)? {
                return Ok(result == PullResult::Data);
            }
        }
        match (self, node) {
            (Self::Gather(state), _) => state.next(node, ctx, measurements, limit, output),
            (Self::Distinct(child, state), Operator {
                kind: OperatorKind::Distinct { input, input_layout, keys, .. }, ..
            }) => {
                let layout = crate::operator::groups::comparison_layout(input_layout, keys, eval)?;
                while child.next(input, ctx, measurements, stream, limit, output)? == PullResult::Data {
                    if state.select::<E>(output, &input.output, keys, &layout, cache)? {
                        return Ok(true);
                    }
                }
                Ok(false)
            }
            (Self::Window(child, state), Operator {
                kind: OperatorKind::WindowRows { input, conditions, .. }
                    | OperatorKind::WindowAggregates { input, conditions, .. }, ..
            }) => {
                if state.is_none() {
                    let window = crate::operator::groups::WindowStream::open::<_, _, E>(
                        &node.kind, ctx.memory, eval,
                    )?;
                    *state = Some(Box::new(window));
                }
                let window = state.as_mut().unwrap();
                let before = window.removed();
                let result = window.next(
                    &node.kind,
                    &mut |n, batch| child.next(input, ctx, measurements, stream, n, batch),
                    params, eval, ctx.memory, &|| ctx.control.check().map_err(E::from),
                    limit, cache, layout, output,
                );
                if let Some(metrics) = ctx.control.metrics {
                    metrics.record_window(node, window.stats);
                    if !conditions.pass_through && !conditions.recheck.is_empty() {
                        metrics.record_filter(node, window.removed() - before);
                    }
                }
                result
            }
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
                Self::Subquery(child, Some(state)),
                Operator {
                    kind: OperatorKind::SubqueryFilter { outer, .. },
                    ..
                },
            ) => state.next(
                node,
                ctx,
                &mut |max, batch| child.next(outer, ctx, measurements, stream, max, batch),
                &outer.output,
                limit,
                output,
            ),
            (
                Self::Scan {
                    source,
                    target_rows,
                    slots,
                },
                Operator { kind: OperatorKind::Scan { table, .. }, .. },
            ) => {
                // A policy or virtual column can fail on a row that a
                // callback or a short-circuiting parent never requests.
                if *target_rows > 1 && max > 1 && ctx.reader.scan_requires_row_order(table)? {
                    *target_rows = 1;
                }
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
                    if active.is_none() && child.next(plan, ctx, measurements, stream, NonZeroUsize::MIN, input)?
                        == PullResult::End
                    {
                        break;
                    }
                    let position = input.rows().position(0, input.physical_len()).ok_or(Error::MissingInput)?;
                    let read = |slot: physical_expr::InputSlot, _: &sql_types::SqlType| {
                        Ok(input.value(&plan.output, position, slot.0)?)
                    };
                    if active.is_none() {
                        let context = eval.at(position, cache);
                        let evaluation = physical_expr::ColumnEvaluation::borrowed(&read, params, context);
                        let expansion = project_set::Expansion::new(&evaluation, targets, context, ctx.memory)?;
                        let mut charge = ctx.memory.reserve();
                        charge.grow(input.retained_metadata_bytes(None))?;
                        *active = Some((expansion, charge));
                    }
                    let (expansion, _) = active.as_mut().ok_or(Error::InvalidProgram)?;
                    let evaluation = physical_expr::ColumnEvaluation::borrowed(&read, params, eval.at(columns.count, cache));
                    if let Some(row) = expansion.advance(&evaluation, targets)? {
                        let forwarded = |slot: usize| {
                            project_set::forwarded(&targets[slot]).map(|source| {
                                let vector = input.columns().get(source).ok_or(Error::MissingInput)?;
                                Ok((vector, position))
                            }).transpose()
                        };
                        if !columns.append_set(row, forwarded, ctx.memory)? {
                            break;
                        }
                    } else {
                        // A suspended expansion still owns its one input.
                        *active = None;
                        drop(evaluation);
                        input.clear();
                    }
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
                    let mut values = Vec::with_capacity(row.len());
                    workspace
                        .values(&[], params, eval.at(columns.count, cache))?
                        .project(row.iter().map(AsRef::as_ref), |_, value| {
                            values.push(value);
                            Ok(())
                        })?;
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
                    if !columns.append_set(row, |_| Ok(None), ctx.memory)? {
                        break;
                    }
                }
                columns.finish(output).map_err(E::from)
            }
            (
                Self::Bind(child, input, slots),
                Operator {
                    kind: OperatorKind::BindOuter { input: plan },
                    ..
                },
            ) => {
                let outer = eval.outer.ok_or(Error::MissingInput)?;
                if child.next(plan, ctx, measurements, stream, limit, input)? == PullResult::End {
                    return Ok(false);
                }
                // Keep the original slot numbers, including unused prefix
                // slots. Explicit OuterInput and index keys use eval directly.
                let mut prefix = vec![Vector::Constant(ScalarValue::NULL); outer.len()];
                if let Some(slots) = slots {
                    for &slot in slots.iter() {
                        *prefix.get_mut(slot).ok_or(Error::MissingInput)? =
                            Vector::Constant(outer.value(slot)?);
                    }
                } else {
                    for (slot, vector) in prefix.iter_mut().enumerate() {
                        *vector = Vector::Constant(outer.value(slot)?);
                    }
                }
                let columns = prefix.into_iter().chain(input.columns().iter().cloned());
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
                        )? == PullResult::Data);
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
                while child.next(child_plan, ctx, measurements, stream, limit, input)?
                    == PullResult::Data
                {
                    let physical_len = input.physical_len();
                    let mut rechecked = 0;
                    let rows = workspace.batch(input, params, eval, cache)?.select(
                        predicates.as_slice(),
                        |slot, count| {
                            if recheck == Some(slot) {
                                rechecked += count as u64;
                            }
                        },
                    )?;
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
                    if output.logical_len() > 1 && matches!(policy, physical_plan::LockPolicy::Wait)
                    {
                        if let [(table, slots)] = targets.as_slice() {
                            ctx.control.check()?;
                            if ctx.reader.try_lock_group(
                                table,
                                output,
                                &input.output,
                                slots.clone(),
                            )? {
                                return Ok(true);
                            }
                        }
                    }
                    let rows = output
                        .rows()
                        .filter(output.physical_len(), cache, |position| {
                            ctx.control
                                .check()
                                .map_err(|error| FilterFailure::Row(E::from(error)))?;
                            for (table, slots) in &targets {
                                key.clear();
                                for slot in slots.clone() {
                                    let column = output
                                        .columns()
                                        .get(slot)
                                        .ok_or_else(|| FilterFailure::Row(R::invalid_row()))?;
                                    let field = input
                                        .output
                                        .column(slot)
                                        .ok_or_else(|| FilterFailure::Row(R::invalid_row()))?;
                                    let value = column.read(&field.sql_type, position).map_err(
                                        |error| FilterFailure::Row(E::from(Error::from(error))),
                                    )?;
                                    key.push(value);
                                }
                                // SKIP LOCKED leaves earlier marks on this candidate locked.
                                if !ctx
                                    .reader
                                    .lock_row(table, &key, *policy)
                                    .map_err(FilterFailure::Row)?
                                {
                                    return Ok(false);
                                }
                            }
                            Ok(true)
                        })
                        .map_err(|failure| match failure {
                            FilterFailure::Row(error) => error,
                            FilterFailure::Selection(error) => E::from(Error::from(error)),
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
                project.deliver(expressions, layout, ctx, max, output)?;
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
                    crate::operator::order::needs_row_order(child)
                } else {
                    crate::operator::order::ordered_stream(child)
                };
                let request = if ordered { NonZeroUsize::MIN } else { limit };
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
                let mut columns = Columns::new(layout, cache, max);
                state.write_columns(node, ctx, measurements, stream, limit, &mut columns)?;
                columns.finish(output).map_err(E::from)
            }
        }
    }
}
