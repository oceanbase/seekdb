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

//! Replay one outer tuple against a saved inner slice. A strict integer
//! predicate can select matching pairs before expanding any output rows.
use super::*;
use crate::operator::{MemoryLimit, ProbeStats, Reservation};
use physical_expr::InputSlot;
use physical_plan::{Inner, InnerReuse, JoinMethod, JoinOutput, Projection, ProjectionItem};
use sql_types::postgres::Comparison;

pub(super) type Stream<'a, E> =
    dyn FnMut(NonZeroUsize, Option<&mut Vec<Row>>) -> Result<Option<NonZeroUsize>, E> + 'a;

pub(super) struct Product<'a, T, I> {
    join: &'a Operator<T, I>,
    outer: &'a Operator<T, I>,
    inner: &'a Inner<T, I>,
    comparison: Option<(Comparison, InputSlot, InputSlot)>,
    null_width: Option<usize>,
    projection: Option<&'a Operator<T, I>>,
    columns: Columns<'a>,
}

impl<'a, T, I> Product<'a, T, I> {
    pub(super) fn bind(root: &'a Operator<T, I>) -> Option<Self> {
        let (join, projection, columns) = match root {
            Operator::Projection { input, expressions } => {
                (input.as_ref(), Some(root), Columns::bind(expressions)?)
            }
            _ => (root, None, Columns::All),
        };
        let Operator::Join {
            outer,
            inner,
            method: JoinMethod::NestedLoop { probe: None },
            condition,
        } = join
        else {
            return None;
        };
        if condition.reuse != InnerReuse::Materialize
            || condition.lateral
            || condition.left_nulls.is_some()
            || condition.parent_width != 0
            || !condition.on_probes.is_empty()
        {
            return None;
        }
        let comparison = match (inner, condition.predicates.as_slice()) {
            (Inner::Query(plan), []) if plan.root.parameterized_function().is_none() => None,
            (Inner::Table(_), [test]) if condition.output == JoinOutput::Matches => {
                Some(physical_plan::integer_slot_comparison(test)?)
            }
            _ => return None,
        };
        let null_width = match condition.output {
            JoinOutput::Matches => None,
            JoinOutput::PreserveLeft { null_width } => Some(null_width),
            _ => return None,
        };
        Some(Self {
            join,
            outer,
            inner,
            comparison,
            null_width,
            projection,
            columns,
        })
    }

    pub(super) fn open<R: StatementReader<Table = T, Index = I>>(
        self,
        ctx: Context<'_, R>,
        consume: &mut impl FnMut(&mut Stream<'_, R::Error>, Option<usize>) -> Result<(), R::Error>,
    ) -> Result<(), R::Error> {
        let Context {
            inputs,
            reader,
            control,
            eval,
            memory,
        } = ctx;
        let control = control.with_sort_bound(None);
        instantiate(
            self.outer,
            inputs,
            reader,
            control,
            eval,
            memory,
            &mut |outer| {
                let mut saved =
                    inner::prepare(self.inner, inputs, reader, control, eval, memory, self.join)?;
                if matches!(self.inner, Inner::Table(table) if reader.cacheable(table)) {
                    saved =
                        saved.reuse(reader, InnerReuse::Materialize, control, memory, |_| {
                            Ok(true)
                        })?;
                }
                let layout = saved.layout::<R>();
                let values: &[Row] = match &saved {
                    inner::Prepared::Rows { values, .. }
                    | inner::Prepared::Buffered { values, .. } => values,
                    inner::Prepared::Table(..) => &[],
                    _ => return Err(Error::InvalidProgram.into()),
                };
                let mut scan = None;
                let mut measured = control
                    .metrics
                    .map(|metrics| Invocation::new(metrics, self.join));
                let mut projected = self.projection.and_then(|node| {
                    control
                        .metrics
                        .map(|metrics| Invocation::new(metrics, node))
                });
                let mut cursor = ProductCursor {
                    values,
                    layout,
                    null_width: self.null_width,
                    columns: &self.columns,
                    probes: control.metrics.map(|_| ProbeStats::default()),
                    reservation: memory.reserve(),
                    held: Vec::new(),
                    rejected: 0,
                    checked: 0,
                    position: if self.comparison.is_some() {
                        0
                    } else {
                        values.len()
                    },
                };
                // A table that exceeded the reservation must be reopened
                // for each probe. Keep the cursor across batch boundaries.
                let mut rescan = |start: bool| {
                    if !matches!(saved, inner::Prepared::Table(..)) {
                        return Ok(None);
                    }
                    if start {
                        scan = Some(saved.scan(reader, ScanBounds::Full, None)?);
                    }
                    let row = scan.as_mut().ok_or(Error::InvalidProgram)?.advance()?;
                    row.map(|row| {
                        row.into_row_values(layout)
                            .map_err(|error| R::Error::from(Error::from(error)))
                    })
                    .transpose()
                };
                // Only the unfiltered product replays exactly one output per saved
                // row, without rescanning or crossing the next outer tuple.
                let first_pass = self.comparison.is_none().then_some(values.len());
                let result = consume(&mut |max, output| {
                    let next = || match self.comparison {
                        None => cursor.pull(outer, control, max, output),
                        Some(test) => {
                            cursor.pull_matching(outer, control, max, output, test, &mut rescan)
                        }
                    };
                    let pull = || match &mut measured {
                        Some(sample) => sample.pull(next, |size| size.get()),
                        None => next(),
                    };
                    match &mut projected {
                        Some(sample) => sample.pull(pull, |size| size.get()),
                        None => pull(),
                    }
                }, first_pass);
                if let (Some(metrics), Some(probes)) = (control.metrics, cursor.probes) {
                    metrics.record_probes(self.join, probes);
                    if self.comparison.is_some() {
                        metrics.record_filter(self.join, cursor.rejected);
                        let kept = matches!(saved, inner::Prepared::Buffered { .. })
                            .then_some(values.len());
                        metrics.record_build(self.join, values.len() as u64, kept);
                    }
                }
                result
            },
        )
    }
}

// Table scans can include hidden columns. Preserve slot order, gaps and
// repetitions. Computed expressions always use the ordinary projection.
enum Columns<'a> {
    All,
    Prefix(usize),
    Slots(&'a [ProjectionItem], usize),
}

impl<'a> Columns<'a> {
    fn bind(projection: &'a Projection) -> Option<Self> {
        if let Some(width) = projection.prefix_width() {
            return Some(Self::Prefix(width));
        }
        let Projection::Expressions { items, .. } = projection else {
            return None;
        };
        let mut width = 0;
        for item in items {
            let ProjectionItem::Forward(slot) = item else {
                return None;
            };
            width = width.max(slot.0.checked_add(1)?);
        }
        Some(Self::Slots(items, width))
    }

    fn expand(&self, left: &[ScalarValue], right: Option<&Row>, width: usize) -> Row {
        let at = |index: usize| {
            left.get(index)
                .or_else(|| right.and_then(|row| row.get(index - left.len())))
                .cloned()
                .unwrap_or(ScalarValue::NULL)
        };
        match self {
            Self::Slots(items, _) => items
                .iter()
                .map(|item| {
                    let ProjectionItem::Forward(slot) = item else {
                        unreachable!()
                    };
                    at(slot.0)
                })
                .collect(),
            Self::All | Self::Prefix(_) => {
                let keep = match self {
                    Self::Prefix(n) => *n,
                    _ => width,
                };
                let mut row = Vec::with_capacity(keep);
                row.extend_from_slice(&left[..left.len().min(keep)]);
                if let Some(right) = right {
                    row.extend_from_slice(&right[..keep - row.len()]);
                } else {
                    row.resize(keep, ScalarValue::NULL);
                }
                row
            }
        }
    }
}

struct ProductCursor<'a> {
    values: &'a [Row],
    layout: &'a RowLayout,
    columns: &'a Columns<'a>,
    null_width: Option<usize>,
    probes: Option<ProbeStats>,
    reservation: Reservation,
    held: Row,
    rejected: u64,
    checked: usize,
    position: usize,
}

impl ProductCursor<'_> {
    fn advance_outer<E: From<Error> + From<MemoryLimit>>(
        &mut self,
        outer: &mut Pull<'_, E>,
    ) -> Result<bool, E> {
        let Some(mut batch) = outer(NonZeroUsize::MIN)? else {
            return Ok(false);
        };
        if batch.len() != 1 {
            return Err(Error::InvalidRow.into());
        }
        self.held = batch.pop().ok_or(Error::InvalidRow)?;
        self.reservation.resize(row_bytes(&self.held))?;
        if let Some(stats) = &mut self.probes {
            stats.loops += 1;
        }
        self.position = 0;
        Ok(true)
    }

    // Only forwarding projections can use this cursor. A consumer which
    // discards values still evaluates the predicate on every candidate.
    fn pull_matching<E: From<Error> + From<MemoryLimit> + From<ReadInterruption>>(
        &mut self,
        outer: &mut Pull<'_, E>,
        control: ExecContext<'_>,
        max: NonZeroUsize,
        mut output: Option<&mut Vec<Row>>,
        (comparison, first, second): (Comparison, InputSlot, InputSlot),
        mut rescan: impl FnMut(bool) -> Result<Option<Row>, E>,
    ) -> Result<Option<NonZeroUsize>, E> {
        loop {
            control.check()?;
            if self.position == 0 && !self.advance_outer(outer)? {
                return Ok(None);
            }
            let width = self.held.len() + self.layout.len();
            let mut accepted = 0;
            while accepted < max.get() {
                if self.position.is_multiple_of(256) {
                    control.check()?;
                }
                let current;
                let right = if self.values.is_empty() {
                    current = rescan(self.position == 0)?;
                    current.as_ref()
                } else {
                    self.values.get(self.position)
                };
                let Some(right) = right else { break };
                self.position += 1;
                if let Some(stats) = &mut self.probes {
                    stats.rows += 1;
                }
                let read = |slot: InputSlot| -> Result<Option<i64>, Error> {
                    let value = if slot.0 < self.held.len() {
                        &self.held[slot.0]
                    } else {
                        right
                            .get(slot.0 - self.held.len())
                            .ok_or(Error::MissingInput)?
                    };
                    Ok(value.as_i64()?)
                };
                if !read(first)?
                    .zip(read(second)?)
                    .is_some_and(|(a, b)| comparison.test(a.cmp(&b)))
                {
                    self.rejected += 1;
                    continue;
                }
                if matches!(self.columns, Columns::Prefix(n) | Columns::Slots(_, n) if *n > width) {
                    return Err(Error::InvalidRow.into());
                }
                if let Some(rows) = &mut output {
                    rows.push(self.columns.expand(&self.held, Some(right), width));
                }
                accepted += 1;
            }
            if accepted < max.get() || self.position == self.values.len() {
                self.position = 0;
                self.held = Vec::new();
                self.reservation.resize(0)?;
            }
            if let Some(size) = NonZeroUsize::new(accepted) {
                return Ok(Some(size));
            }
        }
    }

    fn pull<E: From<Error> + From<MemoryLimit> + From<ReadInterruption>>(
        &mut self,
        outer: &mut Pull<'_, E>,
        control: ExecContext<'_>,
        max: NonZeroUsize,
        output: Option<&mut Vec<Row>>,
    ) -> Result<Option<NonZeroUsize>, E> {
        control.check()?;
        while self.position == self.values.len() {
            if !self.advance_outer(outer)? {
                return Ok(None);
            }
            if !self.values.is_empty() || self.null_width.is_some() {
                break;
            }
            self.held = Vec::new();
            self.reservation.resize(0)?;
            control.check()?;
        }
        let end = self
            .position
            .saturating_add(max.get())
            .min(self.values.len());
        // Validate each saved row once and only on demand.
        while self.checked < end {
            control.check()?;
            let row = &self.values[self.checked];
            if row.len() != self.layout.len() {
                return Err(Error::InvalidRow.into());
            }
            for (value, column) in row.iter().zip(self.layout.columns()) {
                value.validate_type(&column.sql_type).map_err(Error::from)?;
            }
            self.checked += 1;
        }
        let right_width = if self.values.is_empty() {
            self.null_width.ok_or(Error::InvalidProgram)?
        } else {
            self.layout.len()
        };
        let width = self.held.len() + right_width;
        if matches!(self.columns, Columns::Prefix(n) | Columns::Slots(_, n) if *n > width) {
            return Err(Error::InvalidRow.into());
        }
        let slice = &self.values[self.position..end];
        if let Some(rows) = output {
            if slice.is_empty() {
                rows.push(self.columns.expand(&self.held, None, width));
            }
            for right in slice {
                control.check()?;
                rows.push(self.columns.expand(&self.held, Some(right), width));
            }
        }
        if let Some(stats) = &mut self.probes {
            stats.rows += slice.len() as u64;
        }
        self.position = end;
        // Once the last match (or NULL extension) has been delivered,
        // the parent can retain that row without a second input charge.
        if end == self.values.len() {
            self.held = Vec::new();
            self.reservation.resize(0)?;
        }
        Ok(NonZeroUsize::new(slice.len().max(1)))
    }
}

pub(super) fn drain<E: From<Error>>(source: &mut Stream<'_, E>) -> Result<i64, E> {
    let mut count = 0i64;
    while let Some(size) = source(NonZeroUsize::new(1024).unwrap(), None)? {
        count = count
            .checked_add(size.get() as i64)
            .ok_or(Error::IntegerDomainOutOfRange)?;
    }
    Ok(count)
}
