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

use crate::operator::memory::{row_bytes, MemoryBudget, Reservation};
use crate::operator::query::columnar::{ChunkCursor, Columns};
use crate::operator::query::ColumnPull;
use crate::operator::{MemoryLimit, ProbeStats};
use physical_expr::{Error, InputSlot};
use physical_plan::JoinOutput;
use sql_types::RowLayout;
use std::num::NonZeroUsize;
use values::ScalarValue;

type Row = Vec<ScalarValue>;

pub(super) struct JoinState<S> {
    outer: ChunkCursor,
    active: Probe<S>,
}

impl<S> JoinState<S> {
    pub(super) fn new(budget: &MemoryBudget) -> Self {
        Self {
            outer: ChunkCursor::default(),
            active: Probe::new(budget.reserve()),
        }
    }

    // A lateral probe can run effects between successive outer rows.
    // Acquire the next binding only after exhausting this probe.
    pub(super) fn pull_with<E: From<Error> + From<MemoryLimit>>(
        &mut self,
        outer: &mut ColumnPull<'_, E>,
        layout: &RowLayout,
        slot: Option<InputSlot>,
        stats: Option<&mut ProbeStats>,
        mut probe: impl FnMut(&[ScalarValue], Option<&ScalarValue>) -> Result<S, E>,
        advance: impl FnMut(&mut S, &[ScalarValue]) -> Result<Option<Row>, E>,
        output: JoinOutput,
        accept: impl FnMut(&[ScalarValue]) -> Result<bool, E>,
        max: NonZeroUsize,
        columns: &mut Columns<'_>,
    ) -> Result<(), E> {
        self.active.pull(
            |reservation| {
                let Some(row) = self.outer.next(outer, layout, NonZeroUsize::MIN)? else {
                    return Ok(None);
                };
                reservation.grow(row_bytes(&row))?;
                let key = slot
                    .map(|slot| row.get(slot.0).ok_or(Error::MissingInput))
                    .transpose()?;
                let inner = if key.is_some_and(ScalarValue::is_null) {
                    None
                } else {
                    Some(probe(&row, key)?)
                };
                Ok(Some((row, inner)))
            },
            stats,
            advance,
            output,
            accept,
            max,
            columns,
        )
    }
}

/// The inner cursor may be a storage scan, a lateral execution or a
/// matching range of a sorted merge input. Keep its outer binding alive
/// across output boundaries, including when only part of a group fits.
pub(super) struct Probe<S> {
    inner: Option<S>,
    unmatched: bool,
    held: Row,
    reservation: Reservation,
}

impl<S> Probe<S> {
    pub(super) fn new(reservation: Reservation) -> Self {
        Self {
            inner: None,
            unmatched: false,
            held: Vec::new(),
            reservation,
        }
    }

    // A streaming input acquires its row charge when binding. A sorted
    // input already owns it in the reservation for the materialized side.
    pub(super) fn pull<E: From<Error>, R: IntoIterator<Item = ScalarValue>>(
        &mut self,
        mut bind: impl FnMut(&mut Reservation) -> Result<Option<(Row, Option<S>)>, E>,
        mut stats: Option<&mut ProbeStats>,
        mut advance: impl FnMut(&mut S, &[ScalarValue]) -> Result<Option<R>, E>,
        output: JoinOutput,
        mut accept: impl FnMut(&[ScalarValue]) -> Result<bool, E>,
        max: NonZeroUsize,
        columns: &mut Columns<'_>,
    ) -> Result<(), E> {
        let Self {
            inner,
            unmatched,
            held,
            reservation,
        } = self;
        let mut pair = Vec::new();
        loop {
            if let Some(source) = inner {
                while let Some(right) = advance(source, held)? {
                    if let Some(read) = &mut stats {
                        read.rows += 1;
                    }
                    pair.extend_from_slice(held);
                    pair.extend(right);
                    if accept(&pair)? {
                        *unmatched = false;
                        match output {
                            JoinOutput::Semi => {
                                columns.append_group(held, 1)?;
                                break;
                            }
                            JoinOutput::Anti => break,
                            _ => {
                                // Lateral execution may limit this probe to one
                                // pair even with a larger parent demand.
                                if !columns.append_group(&pair, max.get())? {
                                    return Ok(());
                                }
                            }
                        }
                    }
                    pair.clear();
                }
                *inner = None;
                pair.clear();
            }
            let bytes = row_bytes(held);
            if std::mem::take(unmatched) {
                if let JoinOutput::PreserveLeft { null_width } = output {
                    held.resize(held.len() + null_width, ScalarValue::NULL);
                }
                columns.append_group(held, 1)?;
            }
            *held = Vec::new();
            reservation.release(bytes);
            if !columns.is_empty() {
                return Ok(());
            }
            let Some((row, source)) = bind(reservation)? else {
                return Ok(());
            };
            *held = row;
            *inner = source;
            *unmatched = matches!(output, JoinOutput::Anti | JoinOutput::PreserveLeft { .. });
            if let Some(read) = &mut stats {
                read.loops += u64::from(inner.is_some());
            }
        }
    }
}

/// RIGHT and FULL need a stable identity for every right row, including
/// duplicates and NULL keys. Materialize that side once under the query
/// budget. Only rows passing the complete ON predicate count as matches.
pub(super) struct Preserved {
    outer: ChunkCursor,
    inner: Vec<(Row, bool)>,
    saved: Reservation,
    reservation: Reservation,
    held: Option<Row>,
    matched: bool,
    cursor: usize,
    draining: bool,
}

impl Preserved {
    pub(super) fn build<E: From<MemoryLimit>>(
        mut next: impl FnMut() -> Result<Option<Row>, E>,
        budget: &MemoryBudget,
    ) -> Result<Self, E> {
        let mut saved = budget.reserve();
        let mut inner = Vec::new();
        while let Some(mut row) = next()? {
            // The storage decoder can leave spare slots for system columns.
            // Retain only cells used by this side of the join.
            row.shrink_to_fit();
            saved.reserve_slot(&mut inner)?;
            saved.grow(row_bytes(&row))?;
            inner.push((row, false));
        }
        Ok(Self {
            outer: ChunkCursor::default(),
            inner,
            saved,
            reservation: budget.reserve(),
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
        mut accept: impl FnMut(&[ScalarValue]) -> Result<bool, E>,
        columns: &mut Columns<'_>,
    ) -> Result<(), E> {
        let right_width = match output {
            JoinOutput::PreserveLeft { null_width } => Some(null_width),
            JoinOutput::Matches => None,
            JoinOutput::Anti | JoinOutput::Semi => return Err(Error::InvalidProgram.into()),
        };
        let mut pair = Vec::new();
        while columns.len() < limit.get() {
            if self.draining {
                let Some((right, seen)) = self.inner.get_mut(self.cursor) else {
                    break;
                };
                let mut row = std::mem::take(right);
                let bytes = row_bytes(&row);
                let more = if *seen {
                    self.saved.release(bytes);
                    true
                } else {
                    pair.resize(left_width, ScalarValue::NULL);
                    pair.append(&mut row);
                    let more = columns.transfer(&pair, &mut self.saved, bytes)?;
                    pair.clear();
                    more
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
                let Some(row) = self.outer.next(outer, layout, NonZeroUsize::MIN)? else {
                    self.draining = true;
                    self.cursor = 0;
                    continue;
                };
                if row.len() != left_width {
                    return Err(Error::InvalidRow.into());
                }
                self.reservation.resize(row_bytes(&row))?;
                if let Some(read) = &mut stats {
                    read.loops += 1;
                }
                self.held = Some(row);
                self.cursor = 0;
                self.matched = false;
            }
            let left = self.held.as_ref().ok_or(Error::InvalidRow)?;
            let mut more = true;
            if let Some((right, seen)) = self.inner.get_mut(self.cursor) {
                if let Some(read) = &mut stats {
                    read.rows += 1;
                }
                self.cursor += 1;
                pair.extend_from_slice(left);
                pair.extend_from_slice(right);
                if accept(&pair)? {
                    self.matched = true;
                    *seen = true;
                    more = columns.append(&pair)?;
                }
                pair.clear();
            }
            if self.cursor == self.inner.len() {
                if let Some(width) = right_width.filter(|_| !self.matched) {
                    pair.extend_from_slice(left);
                    pair.resize(left_width + width, ScalarValue::NULL);
                    let bytes = self.reservation.bytes();
                    more = columns.transfer(&pair, &mut self.reservation, bytes)?;
                    pair.clear();
                }
                self.held = None;
                self.reservation.resize(0)?;
            }
            if !more {
                break;
            }
        }
        Ok(())
    }
}
