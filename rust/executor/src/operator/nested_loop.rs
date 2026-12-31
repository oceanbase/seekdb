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
use crate::operator::memory::{row_bytes, MemoryBudget};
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

type Rows = Vec<Vec<ScalarValue>>;

/// Function scans can build the final tuple directly. Both forms still
/// need ON qualification, unmatched handling and early termination.
pub(super) enum Candidates {
    Right(Rows),
    Joined(Rows),
}

impl From<Rows> for Candidates {
    fn from(rows: Rows) -> Self {
        Self::Right(rows)
    }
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
    pub(super) fn pull_with<E, B: Into<Candidates>>(
        &mut self,
        outer: &mut Pull<'_, E>,
        slot: Option<InputSlot>,
        mut stats: Option<&mut crate::operator::ProbeStats>,
        mut probe: impl FnMut(&[ScalarValue], Option<&ScalarValue>) -> Result<S, E>,
        mut advance: impl FnMut(&mut S, &[ScalarValue], NonZeroUsize) -> Result<Option<B>, E>,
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
                if let Some(batch) = advance(source, held, max)? {
                    let (mut rows, prefix) = match batch.into() {
                        Candidates::Right(rows) => (rows, held.as_slice()),
                        Candidates::Joined(rows) => (rows, &[][..]),
                    };
                    if let Some(sample) = &mut stats { sample.rows += rows.len() as u64; }
                    let mut accepted = 0;
                    for index in 0..rows.len() {
                        let right = std::mem::take(&mut rows[index]);
                        let row = if prefix.is_empty() {
                            right
                        } else {
                            let mut row = Vec::with_capacity(prefix.len() + right.len());
                            row.extend_from_slice(prefix);
                            row.extend(right);
                            row
                        };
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
                            rows[accepted] = row;
                            accepted += 1;
                        }
                    }
                    if accepted > 0 {
                        rows.truncate(accepted);
                        return Ok(Some(rows));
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
pub(super) fn preserve_right<E: From<Error> + From<MemoryLimit>>(
    outer: &mut Pull<'_, E>,
    mut next: impl FnMut() -> Result<Option<Vec<ScalarValue>>, E>,
    budget: &MemoryBudget,
    run: &mut Run<'_, E>,
    mut stats: Option<&mut (usize, crate::operator::ProbeStats)>,
    left_width: usize,
    right_width: Option<usize>,
    mut accept: impl FnMut(&[ScalarValue]) -> Result<bool, E>,
) -> Result<(), E> {
    let mut saved = budget.reserve();
    let mut inner = Vec::new();
    while let Some(row) = next()? {
        saved.grow(row_bytes(&row).saturating_add(size_of::<(Vec<ScalarValue>, bool)>()))?;
        inner.push((row, false));
    }
    if let Some((stored, _)) = &mut stats { *stored = inner.len(); }
    let mut reservation = budget.reserve();
    let mut held = None;
    let mut matched = false;
    let mut cursor = 0;
    let mut draining = false;
    run(&mut |limit| {
        let mut batch = Vec::new();
        while batch.len() < limit.get() {
            if draining {
                let Some((right, seen)) = inner.get_mut(cursor) else { break };
                cursor += 1;
                if !*seen {
                    let mut row = vec![ScalarValue::NULL; left_width];
                    row.append(right);
                    batch.push(row);
                }
                continue;
            }
            if held.is_none() {
                let Some(mut rows) = outer(NonZeroUsize::MIN)? else {
                    draining = true;
                    cursor = 0;
                    continue;
                };
                if rows.len() != 1 || rows[0].len() != left_width {
                    return Err(Error::InvalidRow.into());
                }
                reservation.resize(row_bytes(&rows[0]))?;
                if let Some((_, read)) = &mut stats { read.loops += 1; }
                held = rows.pop();
                cursor = 0;
                matched = false;
            }
            if let Some((right, seen)) = inner.get_mut(cursor) {
                if let Some((_, read)) = &mut stats { read.rows += 1; }
                cursor += 1;
                let mut row = held.as_ref().unwrap().clone();
                row.extend(right.iter().cloned());
                if accept(&row)? {
                    matched = true;
                    *seen = true;
                    batch.push(row);
                }
            } else {
                let mut row = held.take().unwrap();
                reservation.resize(0)?;
                if let Some(width) = right_width.filter(|_| !matched) {
                    row.resize(left_width + width, ScalarValue::NULL);
                    batch.push(row);
                }
            }
        }
        Ok((!batch.is_empty()).then_some(batch))
    })
}
