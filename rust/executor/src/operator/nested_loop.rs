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

use crate::operator::memory::{MemoryBudget, Reservation};
use crate::operator::query::columnar::{ChunkCursor, Columns};
use crate::operator::query::{ColumnPull, Payload};
use crate::operator::{MemoryLimit, ProbeStats};
use column_batch::{ColumnWriter, DataChunk, Vector};
use physical_expr::{Error, InputSlot};
use physical_plan::JoinOutput;
use sql_types::RowLayout;
use std::num::NonZeroUsize;
use values::ScalarValue;

/// A logical input to ON and to the join output. Streaming and materialized
/// queries keep their columns. Heap and index scans lend the decoded tuple.
#[derive(Clone, Copy)]
pub(super) enum Side<'a> {
    Position(&'a DataChunk, usize, &'a RowLayout),
    Values(&'a [ScalarValue]),
    // A rescanned eager aggregate computes its partial states directly
    // in the corresponding output slots.
    Partial(usize, &'a dyn Fn(usize) -> Result<ScalarValue, Error>),
    Nulls(usize),
}

impl Side<'_> {
    pub(super) fn len(self) -> usize {
        match self {
            Self::Position(_, _, layout) => layout.len(),
            Self::Values(values) => values.len(),
            Self::Nulls(width) | Self::Partial(width, _) => width,
        }
    }

    pub(super) fn value(self, slot: usize) -> Result<ScalarValue, Error> {
        match self {
            Self::Position(batch, position, layout) => Ok(batch.value(layout, position, slot)?),
            Self::Values(values) => values.get(slot).cloned().ok_or(Error::MissingInput),
            Self::Partial(_, read) => read(slot),
            Self::Nulls(width) if slot < width => Ok(ScalarValue::NULL),
            Self::Nulls(_) => Err(Error::MissingInput),
        }
    }

    fn wide(self) -> bool {
        match self {
            Self::Position(batch, position, _) => Columns::wide_position(batch, position),
            Self::Values(values) => values.iter().any(|value| {
                value.retained_payload_bytes() >= super::query::columnar::SCAN_BYTES
            }),
            _ => false,
        }
    }

    fn share(self, fields: &mut Vec<Vector>) -> Result<(), Error> {
        if let Self::Position(batch, position, _) = self {
            batch.share_position(position, fields)?;
        } else {
            for slot in 0..self.len() {
                fields.push(Vector::Constant(self.value(slot)?));
            }
        }
        Ok(())
    }

    fn write(self, slot: usize, writer: &mut ColumnWriter<'_>) -> Result<(), Error> {
        match self {
            Self::Position(batch, position, _) => {
                writer.append_from(
                    batch.columns().get(slot).ok_or(Error::MissingInput)?,
                    position,
                )?;
            }
            Self::Values(values) => writer.append(values.get(slot).ok_or(Error::MissingInput)?)?,
            Self::Partial(_, read) => writer.append(&read(slot)?)?,
            Self::Nulls(_) => writer.append(&ScalarValue::NULL)?,
        }
        Ok(())
    }

    pub(super) fn append(self, columns: &mut Columns<'_>) -> Result<bool, Error> {
        match self {
            Self::Position(batch, position, _) => columns.append_position(batch, position),
            Self::Values(values) => columns.append(values),
            Self::Nulls(width) | Self::Partial(width, _) => {
                columns.append_fields(width, |slot, writer| self.write(slot, writer))
            }
        }
    }
}

/// The SQL slot order may differ from the physical build or driving order.
#[derive(Clone, Copy)]
pub(super) struct Pair<'a>(pub(super) Side<'a>, pub(super) Side<'a>);

impl<'a> Pair<'a> {
    pub(super) fn len(self) -> usize {
        self.0.len() + self.1.len()
    }

    fn field(self, slot: usize) -> (Side<'a>, usize) {
        if slot < self.0.len() {
            (self.0, slot)
        } else {
            (self.1, slot - self.0.len())
        }
    }

    pub(super) fn value(self, slot: usize) -> Result<ScalarValue, Error> {
        let (side, index) = self.field(slot);
        side.value(index)
    }

    pub(super) fn append(self, columns: &mut Columns<'_>) -> Result<bool, Error> {
        // Matched pairs and null-extended rows can both forward a wide
        // field. Rebuilding every alias could exceed the memory limit.
        if columns.is_empty() && (self.0.wide() || self.1.wide()) {
            let mut fields = Vec::with_capacity(self.len());
            self.0.share(&mut fields)?;
            self.1.share(&mut fields)?;
            return columns.forward(fields);
        }
        columns.append_fields(self.len(), |slot, writer| {
            let (side, index) = self.field(slot);
            side.write(index, writer)
        })
    }
}

// Yield a borrowed candidate before moving a storage or memoization cursor.
// Returning false denotes exhaustion. Neither the callback nor the pair
// can survive the call that lends the current position.
pub(super) type Visit<'a, E> = dyn FnMut(Side<'_>) -> Result<(), E> + 'a;

/// A single binding can survive FETCH. Arrow buffers account for
/// themselves, while the active binding owns constants and the directory.
pub(super) struct Binding {
    cursor: ChunkCursor,
    held: Reservation,
}

impl Binding {
    pub(super) fn new(budget: &MemoryBudget) -> Self {
        Self {
            cursor: ChunkCursor::default(),
            held: budget.reserve(),
        }
    }

    pub(super) fn advance<E: From<Error> + From<MemoryLimit>>(
        &mut self,
        outer: &mut ColumnPull<'_, E>,
        request: NonZeroUsize,
    ) -> Result<Option<usize>, E> {
        let refill = self.cursor.remaining() == 0;
        let position = self.cursor.advance(outer, request)?;
        if refill && position.is_some() {
            self.held
                .resize(self.cursor.chunk().retained_metadata_bytes(None))?;
        }
        Ok(position)
    }

    pub(super) fn side<'a>(&'a self, position: usize, layout: &'a RowLayout) -> Side<'a> {
        Side::Position(self.cursor.chunk(), position, layout)
    }

    pub(super) fn clear(&mut self) {
        self.cursor.clear();
        self.held.release(self.held.bytes());
    }
}

pub(super) struct JoinState<S> {
    outer: Binding,
    active: Option<(usize, Probe<S>)>,
}

impl<S> JoinState<S> {
    pub(super) fn new(budget: &MemoryBudget) -> Self {
        Self {
            outer: Binding::new(budget),
            active: None,
        }
    }

    pub(super) fn pull_with<E: From<Error> + From<MemoryLimit>>(
        &mut self,
        outer: &mut ColumnPull<'_, E>,
        layout: &RowLayout,
        outer_request: NonZeroUsize,
        slot: Option<InputSlot>,
        mut stats: Option<&mut ProbeStats>,
        mut bind: impl FnMut(Side<'_>, Option<ScalarValue>) -> Result<S, E>,
        mut advance: impl FnMut(&mut S, Side<'_>, &mut Visit<'_, E>) -> Result<bool, E>,
        output: JoinOutput,
        mut accept: impl FnMut(Pair<'_>) -> Result<bool, E>,
        max: NonZeroUsize,
        columns: &mut Columns<'_>,
    ) -> Result<(), E> {
        loop {
            if self.active.is_none() {
                let Some(position) = self.outer.advance(outer, outer_request)? else {
                    return Ok(());
                };
                let left = self.outer.side(position, layout);
                let key = slot.map(|slot| left.value(slot.0)).transpose()?;
                let inner = if key.as_ref().is_some_and(ScalarValue::is_null) {
                    None
                } else {
                    if let Some(read) = &mut stats {
                        read.loops += 1;
                    }
                    Some(bind(left, key)?)
                };
                self.active = Some((position, Probe::new(inner)));
            }
            let (position, probe) = self.active.as_mut().ok_or(Error::InvalidRow)?;
            let left = self.outer.side(*position, layout);
            if !columns.is_empty() && left.wide() {
                return Ok(());
            }
            if !probe.pull(
                left,
                stats.as_deref_mut(),
                &mut advance,
                output,
                &mut accept,
                max,
                columns,
            )? {
                return Ok(());
            }
            self.active = None;
            // Keep unread positions across probes and FETCH. Return a short
            // batch at the end of the input chunk before pulling more rows.
            if self.outer.cursor.remaining() == 0 {
                self.outer.clear();
                if !columns.is_empty() {
                    return Ok(());
                }
            }
        }
    }
}

/// One outer binding may span several deliveries. Only a qualifying ON
/// result consumes a semi/anti probe or prevents left null extension.
pub(super) struct Probe<S> {
    inner: Option<S>,
    matched: bool,
}

impl<S> Probe<S> {
    pub(super) fn new(inner: Option<S>) -> Self {
        Self {
            inner,
            matched: false,
        }
    }

    /// False leaves the inner cursor positioned after the last delivered match.
    pub(super) fn pull<E: From<Error>>(
        &mut self,
        left: Side<'_>,
        mut stats: Option<&mut ProbeStats>,
        mut advance: impl FnMut(&mut S, Side<'_>, &mut Visit<'_, E>) -> Result<bool, E>,
        output: JoinOutput,
        mut accept: impl FnMut(Pair<'_>) -> Result<bool, E>,
        max: NonZeroUsize,
        columns: &mut Columns<'_>,
    ) -> Result<bool, E> {
        if let Some(inner) = &mut self.inner {
            let existence = matches!(output, JoinOutput::Semi | JoinOutput::Anti);
            loop {
                let mut more = true;
                let read = advance(inner, left, &mut |right| {
                    if let Some(read) = &mut stats {
                        read.rows += 1;
                    }
                    let pair = Pair(left, right);
                    if accept(pair)? {
                        self.matched = true;
                        if !existence {
                            columns.limit_group(max.get());
                            more = pair.append(columns)?;
                        }
                    }
                    Ok(())
                })?;
                if !more {
                    return Ok(false);
                }
                if !read || (existence && self.matched) {
                    break;
                }
            }
        }
        match (output, self.matched) {
            (JoinOutput::Semi, true) | (JoinOutput::Anti, false) => {
                columns.limit_group(1);
                left.append(columns)?;
            }
            (JoinOutput::PreserveLeft { null_width }, false) => {
                columns.limit_group(1);
                Pair(left, Side::Nulls(null_width)).append(columns)?;
            }
            _ => {}
        }
        Ok(true)
    }
}

/// RIGHT and FULL need a stable identity for every right row, including
/// duplicates and NULL keys. Only rows passing the complete ON predicate
/// count as matches.
pub(super) struct Preserved {
    outer: Binding,
    inner: Vec<(Payload, bool)>,
    saved: Reservation,
    held: Option<usize>,
    matched: bool,
    cursor: usize,
    draining: bool,
}

impl Preserved {
    pub(super) fn build<E: From<MemoryLimit>>(
        mut next: impl FnMut() -> Result<Option<Payload>, E>,
        budget: &MemoryBudget,
    ) -> Result<Self, E> {
        let mut saved = budget.reserve();
        let mut inner = Vec::new();
        while let Some(mut row) = next()? {
            if let Payload::Stored(values) = &mut row {
                values.shrink_to_fit();
            }
            saved.reserve_slot(&mut inner)?;
            saved.grow(row.bytes())?;
            inner.push((row, false));
        }
        Ok(Self {
            outer: Binding::new(budget),
            inner,
            saved,
            held: None,
            matched: false,
            cursor: 0,
            draining: false,
        })
    }

    pub(super) fn len(&self) -> usize {
        self.inner.len()
    }

    pub(super) fn next<E: From<Error> + From<MemoryLimit>>(
        &mut self,
        outer: &mut ColumnPull<'_, E>,
        layout: &RowLayout,
        mut stats: Option<&mut ProbeStats>,
        left_width: usize,
        output: JoinOutput,
        limit: NonZeroUsize,
        mut accept: impl FnMut(Pair<'_>) -> Result<bool, E>,
        columns: &mut Columns<'_>,
    ) -> Result<(), E> {
        let right_width = match output {
            JoinOutput::PreserveLeft { null_width } => Some(null_width),
            JoinOutput::Matches => None,
            JoinOutput::Anti | JoinOutput::Semi => return Err(Error::InvalidProgram.into()),
        };
        if left_width != layout.len() {
            return Err(Error::InvalidRow.into());
        }
        while columns.len() < limit.get() {
            if self.draining {
                let Some((right, seen)) = self.inner.get_mut(self.cursor) else {
                    break;
                };
                let row = std::mem::take(right);
                let more = if *seen {
                    self.saved.release(row.bytes());
                    true
                } else if let Payload::Stored(values) = &row {
                    columns.transfer_prefix_nulls(
                        left_width,
                        values,
                        &mut self.saved,
                        row.bytes(),
                    )?
                } else {
                    Pair(Side::Nulls(left_width), row.side()).append(columns)?
                };
                self.cursor += 1;
                if self.cursor == self.inner.len() {
                    self.inner = Vec::new();
                    self.saved.resize(0)?;
                }
                if !more {
                    break;
                }
                continue;
            }
            if self.held.is_none() {
                let Some(position) = self.outer.advance(outer, NonZeroUsize::MIN)? else {
                    self.draining = true;
                    self.cursor = 0;
                    continue;
                };
                if let Some(read) = &mut stats {
                    read.loops += 1;
                }
                self.held = Some(position);
                self.cursor = 0;
                self.matched = false;
            }
            let left = self.outer.side(self.held.ok_or(Error::InvalidRow)?, layout);
            let mut more = true;
            if let Some((right, seen)) = self.inner.get_mut(self.cursor) {
                if let Some(read) = &mut stats {
                    read.rows += 1;
                }
                self.cursor += 1;
                let pair = Pair(left, right.side());
                if accept(pair)? {
                    self.matched = true;
                    *seen = true;
                    more = pair.append(columns)?;
                }
            }
            if self.cursor == self.inner.len() {
                if let Some(width) = right_width.filter(|_| !self.matched) {
                    more = Pair(left, Side::Nulls(width)).append(columns)?;
                }
                self.held = None;
                self.outer.clear();
            }
            if !more {
                break;
            }
        }
        Ok(())
    }
}
