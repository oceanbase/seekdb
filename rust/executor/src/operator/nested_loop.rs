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

use crate::operator::query::{Pull, Run};
use crate::operator::memory::{row_bytes, MemoryBudget, RowHandoff};
use physical_plan::JoinOutput;
use crate::operator::{BatchSource, MemoryLimit};
use physical_expr::{Error, InputSlot};
use std::num::NonZeroUsize;
use values::ScalarValue;

/// Retain the outer row until its inner probe is exhausted.
pub(super) fn join_where<S, E>(
    outer: &mut Pull<'_, E>,
    slot: Option<InputSlot>,
    mut stats: Option<&mut crate::operator::ProbeStats>,
    mut probe: impl FnMut(&[ScalarValue], Option<&ScalarValue>) -> Result<S, E>,
    budget: &MemoryBudget,
    run: &mut Run<'_, E>,
    output: JoinOutput,
    mut accept: impl FnMut(&[ScalarValue]) -> Result<bool, E>,
) -> Result<(), E>
where
    S: BatchSource<Row = Vec<ScalarValue>, Error = E>,
    E: From<Error> + From<MemoryLimit>,
{
    let mut state = JoinState::new(budget);
    run(&mut |max| state.pull(
        outer, slot, stats.as_deref_mut(), &mut probe, output, &mut accept, max,
    ))
}

pub(super) struct JoinState<S> {
    inner: Option<S>,
    unmatched: bool,
    held: Vec<ScalarValue>,
    reservation: crate::operator::Reservation,
}

impl<S> JoinState<S> {
    pub(super) fn new(budget: &MemoryBudget) -> Self {
        Self { inner: None, unmatched: false, held: Vec::new(), reservation: budget.reserve() }
    }

    pub(super) fn pull<E>(
        &mut self,
        outer: &mut Pull<'_, E>,
        slot: Option<InputSlot>,
        stats: Option<&mut crate::operator::ProbeStats>,
        probe: impl FnMut(&[ScalarValue], Option<&ScalarValue>) -> Result<S, E>,
        output: JoinOutput,
        accept: impl FnMut(&[ScalarValue]) -> Result<bool, E>,
        max: NonZeroUsize,
    ) -> crate::operator::query::Batch<E>
    where
        S: BatchSource<Row = Vec<ScalarValue>, Error = E>,
        E: From<Error> + From<MemoryLimit>,
    {
        self.pull_with(outer, slot, stats, probe, |source, _, max| source.next_batch(max), output, accept, max)
    }

    // A suspended lateral probe retains its position and borrows the reader
    // and outer tuple only for the duration of each pull.
    pub(super) fn pull_with<E>(
        &mut self,
        outer: &mut Pull<'_, E>,
        slot: Option<InputSlot>,
        mut stats: Option<&mut crate::operator::ProbeStats>,
        mut probe: impl FnMut(&[ScalarValue], Option<&ScalarValue>) -> Result<S, E>,
        mut advance: impl FnMut(&mut S, &[ScalarValue], NonZeroUsize) -> crate::operator::query::Batch<E>,
        output: JoinOutput,
        mut accept: impl FnMut(&[ScalarValue]) -> Result<bool, E>,
        max: NonZeroUsize,
    ) -> crate::operator::query::Batch<E>
    where
        E: From<Error> + From<MemoryLimit>,
    {
        let Self { inner, unmatched, held, reservation } = self;
        loop {
            if let Some(source) = inner {
                if let Some(rows) = advance(source, held, max)? {
                    if let Some(sample) = &mut stats { sample.rows += rows.len() as u64; }
                    let mut accepted = Vec::new();
                    for right in rows {
                        let mut row = Vec::with_capacity(held.len() + right.len());
                        row.extend(held.iter().cloned());
                        row.extend(right);
                        if accept(&row)? {
                            *unmatched = false;
                            if output == JoinOutput::Semi {
                                *inner = None;
                                reservation.resize(0)?;
                                return Ok(Some(vec![std::mem::take(held)]));
                            }
                            if output == JoinOutput::Anti {
                                *inner = None;
                                break;
                            }
                            accepted.push(row);
                        }
                    }
                    if !accepted.is_empty() {
                        return Ok(Some(accepted));
                    }
                    continue;
                }
                *inner = None;
            }
            reservation.resize(0)?;
            if std::mem::take(unmatched) {
                let mut row = std::mem::take(held);
                if let JoinOutput::PreserveLeft { null_width } = output {
                    row.resize(row.len() + null_width, ScalarValue::NULL);
                }
                return Ok(Some(vec![row]));
            }
            let Some(mut rows) = outer(NonZeroUsize::MIN)? else {
                return Ok(None);
            };
            if rows.len() != 1 {
                return Err(Error::InvalidRow.into());
            }
            *held = rows.pop().unwrap();
            let key = slot.map(|slot| held.get(slot.0).ok_or(Error::MissingInput)).transpose()?;
            *unmatched = matches!(output, JoinOutput::Anti | JoinOutput::PreserveLeft { .. });
            if key.is_some_and(ScalarValue::is_null) {
                continue;
            }
            reservation.resize(row_bytes(held))?;
            *inner = Some(probe(held, key)?);
            if let Some(sample) = &mut stats { sample.loops += 1; }
        }
    }
}

/// RIGHT and FULL need a stable identity for every right row, including
/// duplicates and NULL keys. Materialize that side once under the query
/// budget. Only rows passing the complete ON predicate count as matches.
pub(super) struct Preserved {
    inner: Vec<(Vec<ScalarValue>, bool)>,
    saved: crate::operator::memory::Reservation,
    reservation: crate::operator::memory::Reservation,
    held: Option<Vec<ScalarValue>>,
    matched: bool,
    cursor: usize,
    draining: bool,
}

impl Preserved {
    pub(super) fn build<E: From<MemoryLimit>>(
        mut next: impl FnMut() -> Result<Option<Vec<ScalarValue>>, E>,
        budget: &MemoryBudget,
    ) -> Result<Self, E> {
        let mut saved = budget.reserve();
        let mut inner = Vec::new();
        while let Some(row) = next()? {
            saved.reserve_slot(&mut inner)?;
            saved.grow(row_bytes(&row))?;
            inner.push((row, false));
        }
        Ok(Self {
            inner, saved, reservation: budget.reserve(),
            held: None, matched: false, cursor: 0, draining: false,
        })
    }

    pub(super) fn len(&self) -> usize { self.inner.len() }

    pub(super) fn next<E: From<Error> + From<MemoryLimit>>(
        &mut self,
        outer: &mut Pull<'_, E>,
        mut stats: Option<&mut crate::operator::ProbeStats>,
        left_width: usize,
        output: JoinOutput,
        limit: NonZeroUsize,
        handoff: &RowHandoff,
        mut accept: impl FnMut(&[ScalarValue]) -> Result<bool, E>,
    ) -> Result<Option<Vec<Vec<ScalarValue>>>, E> {
        let Self { inner, saved, reservation, held, matched, cursor, draining } = self;
        let right_width = match output {
            JoinOutput::PreserveLeft { null_width } => Some(null_width),
            JoinOutput::Matches => None,
            JoinOutput::Anti | JoinOutput::Semi => return Err(Error::InvalidProgram.into()),
        };
        let mut delivered = 0;
        let mut uses_outer = false;
        crate::operator::Scan(|| loop {
            if *draining {
                let Some((right, seen)) = inner.get_mut(*cursor) else { return Ok(None) };
                let mut right = std::mem::take(right);
                let emit = !*seen;
                if emit {
                    delivered += 1;
                    handoff.transfer(saved, row_bytes(&right), delivered)?;
                } else {
                    saved.release(row_bytes(&right));
                }
                *cursor += 1;
                if *cursor == inner.len() {
                    *inner = Vec::new();
                    saved.resize(0)?;
                }
                if emit {
                    let mut row = vec![ScalarValue::NULL; left_width];
                    row.append(&mut right);
                    return Ok(Some(row));
                }
                continue;
            }
            if held.is_none() {
                let Some(mut rows) = outer(NonZeroUsize::MIN)? else {
                    *draining = true;
                    *cursor = 0;
                    // Pack matches before retiring their shared build rows.
                    if delivered != 0 { return Ok(None); }
                    continue;
                };
                if rows.len() != 1 || rows[0].len() != left_width {
                    return Err(Error::InvalidRow.into());
                }
                reservation.resize(row_bytes(&rows[0]))?;
                if let Some(read) = &mut stats { read.loops += 1; }
                *held = rows.pop();
                uses_outer = false;
                *cursor = 0;
                *matched = false;
            }
            if let Some((right, seen)) = inner.get_mut(*cursor) {
                if let Some(read) = &mut stats { read.rows += 1; }
                *cursor += 1;
                let mut row = held.as_ref().unwrap().clone();
                row.extend(right.iter().cloned());
                if accept(&row)? {
                    *matched = true;
                    *seen = true;
                    delivered += 1;
                    uses_outer = true;
                    if *cursor == inner.len() {
                        *held = None;
                        handoff.transfer(reservation, reservation.bytes(), delivered)?;
                    }
                    return Ok(Some(row));
                }
            } else {
                let mut row = held.take().unwrap();
                let padding = right_width.filter(|_| !*matched);
                if uses_outer || padding.is_some() {
                    handoff.transfer(reservation, reservation.bytes(), delivered + usize::from(padding.is_some()))?;
                } else {
                    reservation.resize(0)?;
                }
                if let Some(width) = padding {
                    delivered += 1;
                    row.resize(left_width + width, ScalarValue::NULL);
                    return Ok(Some(row));
                }
            }
        }).next_batch(limit)
    }
}
