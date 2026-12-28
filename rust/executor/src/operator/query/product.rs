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

//! A batch of a predicate-free nested loop is one outer tuple and a
//! contiguous slice of its saved inner. Expand only when values are needed.
use super::*;
use crate::operator::{MemoryLimit, ProbeStats, Reservation};
use physical_plan::{Inner, InnerReuse, JoinMethod, JoinOutput, Projection, ProjectionItem};

pub(super) type Stream<'a, E> =
    dyn FnMut(NonZeroUsize, Option<&mut Vec<Row>>) -> Result<Option<NonZeroUsize>, E> + 'a;

pub(super) struct Product<'a, T, I> {
    join: &'a Operator<T, I>,
    outer: &'a Operator<T, I>,
    inner: &'a PhysicalPlan<T, I>,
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
            inner: Inner::Query(inner),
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
            || !condition.predicates.is_empty()
            || !condition.on_probes.is_empty()
            || inner.root.parameterized_function().is_some()
        {
            return None;
        }
        let null_width = match condition.output {
            JoinOutput::Matches => None,
            JoinOutput::PreserveLeft { null_width } => Some(null_width),
            _ => return None,
        };
        Some(Self {
            join,
            outer,
            inner,
            null_width,
            projection,
            columns,
        })
    }

    pub(super) fn open<R: StatementReader<Table = T, Index = I>>(
        self,
        ctx: Context<'_, R>,
        consume: &mut impl FnMut(&mut Stream<'_, R::Error>) -> Result<(), R::Error>,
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
                let saved = inner::materialize(self.inner, inputs, reader, control, eval, memory)?;
                let inner::Prepared::Rows { values, layout, .. } = &saved else {
                    return Err(Error::InvalidProgram.into());
                };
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
                    checked: 0,
                    position: values.len(),
                };
                let result = consume(&mut |max, output| {
                    let next = || cursor.pull(outer, control, max, output);
                    let pull = || match &mut measured {
                        Some(sample) => sample.pull(next, |size| size.get()),
                        None => next(),
                    };
                    match &mut projected {
                        Some(sample) => sample.pull(pull, |size| size.get()),
                        None => pull(),
                    }
                });
                if let (Some(metrics), Some(probes)) = (control.metrics, cursor.probes) {
                    metrics.record_probes(self.join, probes);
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
    checked: usize,
    position: usize,
}

impl ProductCursor<'_> {
    fn pull<E: From<Error> + From<MemoryLimit> + From<ReadInterruption>>(
        &mut self,
        outer: &mut Pull<'_, E>,
        control: ExecContext<'_>,
        max: NonZeroUsize,
        output: Option<&mut Vec<Row>>,
    ) -> Result<Option<NonZeroUsize>, E> {
        control.check()?;
        while self.position == self.values.len() {
            let Some(mut batch) = outer(NonZeroUsize::MIN)? else {
                return Ok(None);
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
