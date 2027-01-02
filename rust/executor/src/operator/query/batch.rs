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

//! The consumer owns the demand and the buffer. A large demand does not
//! reserve memory until rows arrive, including for a point lookup that misses.

use super::{Error, ExecContext, Pull, ReadInterruption, Row, Run};
use sql_types::RowLayout;
use std::num::NonZeroUsize;

/// An absent destination requests the cardinality of the next batch only.
/// The producer still obeys demand and applies all visibility and filter checks.
pub(super) type Stream<'a, E> =
    dyn FnMut(NonZeroUsize, Option<&mut Vec<Row>>) -> Result<Option<NonZeroUsize>, E> + 'a;

pub(super) fn drain<E: From<Error>>(source: &mut Stream<'_, E>) -> Result<i64, E> {
    let mut count = 0i64;
    while let Some(size) = source(NonZeroUsize::new(1024).unwrap(), None)? {
        count = count
            .checked_add(size.get() as i64)
            .ok_or(Error::IntegerDomainOutOfRange)?;
    }
    Ok(count)
}

pub(super) fn count<E: From<Error>>(
    source: &mut Stream<'_, E>,
    run: &mut Run<'_, E>,
) -> Result<(), E> {
    let mut pending = true;
    run(&mut |_| {
        if !std::mem::take(&mut pending) {
            return Ok(None);
        }
        Ok(Some(vec![vec![values::ScalarValue::bigint(drain(
            source,
        )?)]]))
    })
}

pub(super) type FlatPull<'a, E> = dyn FnMut(&mut Row) -> Result<Option<NonZeroUsize>, E> + 'a;

/// Pull selected columns into a dense batch before evaluating expressions.
/// Preserve the ordinary scan's order of read errors and projection diagnostics.
pub(super) fn projected_scan<R: super::StatementReader>(
    ctx: &super::Context<'_, R>,
    scan: &super::Operator<R::Table, R::Index>,
    storage: &R::Storage,
    bounds: Option<super::ScanBounds<'_>>,
    slots: &[usize],
    projection: &physical_plan::Projection,
    consume: &mut impl FnMut(&mut FlatPull<'_, R::Error>) -> Result<(), R::Error>,
) -> Result<(), R::Error> {
    use super::{Cursor, Invocation, ProjectionExt};
    use crate::operator::projection::append_projection;
    use values::ScalarValue;

    let layout = R::layout(storage);
    if slots.is_empty() || slots.iter().any(|&slot| slot >= layout.len()) {
        return Err(Error::MissingInput.into());
    }
    let control = ctx.control;
    let mut sample = control.metrics.map(|m| Invocation::new(m, scan));
    let mut cursor = None;
    let workspace = projection.workspace();
    let integer = match projection {
        physical_plan::Projection::Expressions { items, .. } => match items.as_slice() {
            [physical_plan::ProjectionItem::Compute { expr, .. }] => expr.json_integer(),
            _ => None,
        },
        _ => None,
    };
    let mut columns = Vec::new();
    let mut scratch = ctx.memory.reserve();
    consume(&mut |out| {
        let mut read = || {
            let Some(bounds) = bounds else {
                return Ok::<_, R::Error>(None);
            };
            let cursor = match &mut cursor {
                Some(cursor) => cursor,
                None => cursor.insert(match control.metrics {
                    Some(m) => ctx
                        .reader
                        .measured_scan(storage, bounds, m.scan_owner(scan))?,
                    None => ctx.reader.scan(storage, bounds)?,
                }),
            };
            let mut direct = integer.as_ref().filter(|_| control.metrics.is_none());
            let start = out.len();
            let count = cursor.visit_batch(
                layout,
                super::INPUT_BATCH.get(),
                direct.and_then(|p| p.borrow_slots()),
                || control.check().map_err(Into::into),
                |input| {
                    let row = match input {
                        values::BatchRow::Json(fields) => {
                            if let Some(integer) = direct {
                                ctx.eval.check_iteration(out.len() - start)?;
                                if let Some(value) = integer.borrowed(fields, ctx.eval)? {
                                    out.push(value);
                                    return Ok(true);
                                }
                            }
                            return Ok(false);
                        }
                        values::BatchRow::Decoded(row) => row,
                    };
                    // Consume a projected JSON scalar while the source is
                    // borrowed. After a miss, defer the remaining expressions
                    // together so that a later row cannot overtake the miss.
                    if let Some(integer) = direct {
                        ctx.eval.check_iteration(out.len() - start)?;
                        if let Some(value) = integer.project(|slot| row.get(slot), ctx.eval)? {
                            out.push(value);
                            return Ok(true);
                        }
                        direct = None;
                    }
                    for &slot in slots {
                        columns.push(std::mem::replace(&mut row[slot], ScalarValue::NULL));
                    }
                    Ok(true)
                },
            )?;
            Ok(NonZeroUsize::new(count))
        };
        let count = match &mut sample {
            Some(sample) => sample.pull(read, |n| n.get()),
            None => read(),
        }?;
        for (index, row) in columns.chunks_exact(slots.len()).enumerate() {
            ctx.eval.check_iteration(index)?;
            if let Some(integer) = &integer {
                if let Some(value) = integer.project(|slot| slots.binary_search(&slot).ok().map(|i| &row[i]), ctx.eval)? {
                    out.push(value);
                    continue;
                }
            }
            append_projection(
                projection,
                |slot| {
                    slots
                        .binary_search(&slot)
                        .map(|i| &row[i])
                        .map_err(|_| Error::MissingInput)
                },
                ctx.inputs.parameters,
                ctx.eval,
                &workspace,
                out,
            )?;
        }
        scratch.recycle(&mut columns)?;
        Ok(count)
    })
}

/// Both JSON_TABLE and projected heap scans supply contiguous aggregate inputs.
pub(super) fn aggregate<R: super::StatementReader>(
    ctx: &super::Context<'_, R>,
    node: &super::Operator<R::Table, R::Index>,
    layout: &RowLayout,
    expressions: &[physical_plan::AggregateExpr],
    pull: &mut FlatPull<'_, R::Error>,
    run: &mut Run<'_, R::Error>,
) -> Result<(), R::Error> {
    let mut sample = ctx.control.metrics.map(|m| super::Invocation::new(m, node));
    let mut pending = true;
    run(&mut |_| {
        if !std::mem::take(&mut pending) {
            return Ok(None);
        }
        let row = crate::operator::groups::aggregate_flat(
            |slots| match &mut sample {
                Some(sample) => sample.pull(|| pull(slots), |n| n.get()),
                None => pull(slots),
            },
            layout,
            expressions,
            ctx.inputs.parameters,
            ctx.eval,
            &|| ctx.control.check().map_err(R::Error::from),
            ctx.memory,
        )?;
        Ok(Some(vec![row]))
    })
}

pub struct RowBatch {
    rows: Vec<Row>,
    required_rows: NonZeroUsize,
}

impl RowBatch {
    pub fn new(required_rows: NonZeroUsize) -> Self {
        Self {
            rows: Vec::new(),
            required_rows,
        }
    }

    pub fn required_rows(&self) -> NonZeroUsize {
        self.required_rows
    }
    pub fn set_required_rows(&mut self, demand: NonZeroUsize) {
        self.required_rows = demand;
    }
    pub fn rows(&self) -> &[Row] {
        &self.rows
    }
    pub fn len(&self) -> usize {
        self.rows.len()
    }
    pub fn is_empty(&self) -> bool {
        self.rows.is_empty()
    }
    pub fn take_rows(&mut self) -> Vec<Row> {
        std::mem::take(&mut self.rows)
    }
    pub fn drain(&mut self) -> std::vec::Drain<'_, Row> {
        self.rows.drain(..)
    }

    pub(super) fn clear(&mut self) {
        self.rows.clear();
    }

    fn append(&mut self, mut rows: Vec<Row>) {
        debug_assert!(self.len() + rows.len() <= self.required_rows.get());
        if self.rows.capacity() < rows.len() && self.is_empty() {
            self.rows = rows;
        } else {
            self.rows.append(&mut rows);
        }
    }
}

enum Source<'a, E> {
    Rows(&'a mut Pull<'a, E>),
    Product {
        pull: &'a mut Stream<'a, E>,
        first_pass: Option<usize>,
    },
}

pub struct QueryBatches<'a, E> {
    ordered: bool,
    layout: &'a RowLayout,
    root: Option<Source<'a, E>>,
    control: ExecContext<'a>,
}

impl<'a, E: From<ReadInterruption>> QueryBatches<'a, E> {
    pub(super) fn new(
        layout: &'a RowLayout,
        root: &'a mut Pull<'a, E>,
        control: ExecContext<'a>,
        ordered: bool,
    ) -> Self {
        Self {
            layout,
            root: Some(Source::Rows(root)),
            control,
            ordered,
        }
    }

    pub(super) fn product(
        layout: &'a RowLayout,
        root: &'a mut Stream<'a, E>,
        control: ExecContext<'a>,
        ordered: bool,
        first_pass: Option<usize>,
    ) -> Self {
        Self {
            layout,
            root: Some(Source::Product {
                pull: root,
                first_pass,
            }),
            control,
            ordered,
        }
    }

    /// Consume the remaining rows without retaining their values. Sources
    /// with expressions still evaluate every row through the normal path.
    pub fn drain(mut self, max_rows: NonZeroUsize) -> Result<(), E>
    where
        E: From<physical_expr::Error>,
    {
        if let Some(Source::Product { pull, .. }) = &mut self.root {
            drain(pull)?;
        } else {
            while self.next_batch(max_rows)?.is_some() {}
        }
        Ok(())
    }

    pub fn layout(&self) -> &RowLayout {
        self.layout
    }

    /// The first pass validates the saved rows on demand. Later pulls may
    /// batch those rows without advancing the outer input more than once.
    pub fn can_batch_replay(&self) -> bool {
        !self.ordered
            && matches!(
                self.root,
                Some(Source::Product {
                    first_pass: Some(0),
                    ..
                })
            )
    }

    /// A closed stream always yields an empty batch, even after cancellation.
    /// No partially produced rows escape on failure.
    pub fn read_into(&mut self, output: &mut RowBatch) -> Result<(), E> {
        output.clear();
        let Some(root) = &mut self.root else {
            return Ok(());
        };
        let request = if self.ordered {
            NonZeroUsize::MIN
        } else {
            output.required_rows()
        };
        // Where diagnostics depend on row order, evaluate one row through all
        // stages before starting the next. Keep the consumer's batch size.
        let result = (|| {
            self.control.check()?;
            loop {
                let rows = match root {
                    Source::Rows(pull) => pull(request)?,
                    Source::Product { pull, first_pass } => {
                        let mut rows = Vec::new();
                        let size = pull(request, Some(&mut rows))?;
                        if let Some(remaining) = first_pass {
                            *remaining = remaining.saturating_sub(rows.len());
                        }
                        size.map(|_| rows)
                    }
                };
                self.control.check()?;
                let Some(rows) = rows.filter(|rows| !rows.is_empty()) else {
                    return Ok(true);
                };
                output.append(rows);
                if !self.ordered || output.len() == output.required_rows().get() {
                    return Ok(false);
                }
            }
        })();
        match result {
            Ok(false) => Ok(()),
            Ok(true) => {
                self.close();
                Ok(())
            }
            Err(error) => {
                output.clear();
                self.close();
                Err(error)
            }
        }
    }

    pub fn close(&mut self) {
        self.root = None;
    }

    /// Transfer the entire batch to a consumer that needs to keep it.
    pub fn next_batch(&mut self, max_rows: NonZeroUsize) -> Result<Option<Vec<Row>>, E> {
        let mut output = RowBatch::new(max_rows);
        self.read_into(&mut output)?;
        Ok((!output.is_empty()).then(|| output.take_rows()))
    }
}
