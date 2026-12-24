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
use crate::plan::JoinOutput;
use crate::operator::{BatchSource, MemoryLimit};
use crate::expression::{Error, InputSlot};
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::operator::Scan;

    #[derive(Debug)]
    struct TestError;
    impl From<Error> for TestError {
        fn from(_: Error) -> Self {
            Self
        }
    }
    impl From<MemoryLimit> for TestError {
        fn from(_: MemoryLimit) -> Self {
            Self
        }
    }

    #[test]
    fn preserves_both_cursors_across_short_and_full_batches() {
        let mut keys =
            [ScalarValue::NULL, ScalarValue::bigint(1), ScalarValue::bigint(2), ScalarValue::bigint(3)]
                .into_iter();
        let mut outer = |_| Ok::<_, TestError>(keys.next().map(|v| vec![vec![v]]));
        let mut result = Vec::new();
        join_where(
            &mut outer,
            Some(InputSlot(0)),
            None,
            |_, key| {
                let n = match key.unwrap().as_i64() {
                    Ok(Some(1)) => 5,
                    Ok(Some(2)) => 0,
                    Ok(Some(3)) => 3,
                    _ => panic!(),
                };
                let mut matches = 0..n;
                Ok(Scan(move || Ok(matches.next().map(|i| vec![ScalarValue::bigint(i)]))))
            },
            &MemoryBudget::new(1 << 16, None),
            &mut |pull| {
                for limit in [2, 1, 3, 1, 4] {
                    let batch = pull(NonZeroUsize::new(limit).unwrap())?.unwrap();
                    assert!((1..=limit).contains(&batch.len()));
                    for row in batch {
                        assert_eq!(row.len(), 2);
                        result.push((row[0].as_i64().unwrap().unwrap(), row[1].as_i64().unwrap().unwrap()));
                    }
                }
                assert!(pull(NonZeroUsize::MIN)?.is_none());
                Ok(())
            },
            JoinOutput::Matches,
            |_| Ok(true),
        )
        .unwrap();
        assert_eq!(result, [(1, 0), (1, 1), (1, 2), (1, 3), (1, 4), (3, 0), (3, 1), (3, 2)]);
    }
}
