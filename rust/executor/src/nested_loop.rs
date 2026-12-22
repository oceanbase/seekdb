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

use crate::execute::{Pull, Run};
use crate::memory::{row_bytes, MemoryBudget};
use crate::plan::{JoinCondition, JoinOutput};
use std::collections::HashMap;
use crate::{BatchSource, MemoryLimit};
use scalar::{Error, InputSlot};
use std::num::NonZeroUsize;
use values::ScalarValue;

/// Retain the outer row until its inner probe is exhausted.
pub(super) fn join_where<S, E>(
    outer: &mut Pull<'_, E>,
    slot: Option<InputSlot>,
    mut probe: impl FnMut(&[ScalarValue], Option<&ScalarValue>) -> Result<S, E>,
    budget: &MemoryBudget,
    run: &mut Run<'_, E>,
    output: JoinOutput,
    mut accept: impl FnMut(&[ScalarValue]) -> Result<bool, Error>,
) -> Result<(), E>
where
    S: BatchSource<Row = Vec<ScalarValue>, Error = E>,
    E: From<Error> + From<MemoryLimit>,
{
    let mut state = JoinState::default();
    let mut reservation = budget.reserve();
    run(&mut |max| state.pull(max, outer, slot, &mut probe, &mut reservation, output, &mut accept))
}

pub(super) struct JoinState<S> {
    inner: Option<S>,
    unmatched: bool,
    held: Vec<ScalarValue>,
}

impl<S> Default for JoinState<S> {
    fn default() -> Self {
        Self { inner: None, unmatched: false, held: Vec::new() }
    }
}

impl<S> JoinState<S> {
    pub(super) fn pull<E>(
        &mut self,
        max: NonZeroUsize,
        outer: &mut Pull<'_, E>,
        slot: Option<InputSlot>,
        mut probe: impl FnMut(&[ScalarValue], Option<&ScalarValue>) -> Result<S, E>,
        reservation: &mut crate::memory::Reservation,
        output: JoinOutput,
        mut accept: impl FnMut(&[ScalarValue]) -> Result<bool, Error>,
    ) -> Result<Option<Vec<Vec<ScalarValue>>>, E>
    where
        S: BatchSource<Row = Vec<ScalarValue>, Error = E>,
        E: From<Error> + From<MemoryLimit>,
    {
        loop {
            if let Some(source) = &mut self.inner {
                if let Some(rows) = source.next_batch(max)? {
                    let mut accepted = Vec::new();
                    for right in rows {
                        let mut row = Vec::with_capacity(self.held.len() + right.len());
                        row.extend(self.held.iter().cloned());
                        row.extend(right);
                        if accept(&row)? {
                            self.unmatched = false;
                            if output == JoinOutput::Anti {
                                self.inner = None;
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
                self.inner = None;
            }
            reservation.resize(0)?;
            if std::mem::take(&mut self.unmatched) {
                let mut row = std::mem::take(&mut self.held);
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
            self.held = rows.pop().unwrap();
            let key = slot.map(|slot| self.held.get(slot.0).ok_or(Error::MissingInput)).transpose()?;
            self.unmatched = output != JoinOutput::Matches;
            if key.is_some_and(ScalarValue::is_null) {
                continue;
            }
            reservation.resize(row_bytes(&self.held))?;
            self.inner = Some(probe(&self.held, key)?);
        }
    }

}

#[derive(Default)]
pub(super) struct OuterJoin {
    buckets: HashMap<i64, Vec<usize>>,
    inner: Vec<(Vec<ScalarValue>, bool)>,
    saved: Option<crate::memory::Reservation>,
    held: Option<Vec<ScalarValue>>,
    reservation: Option<crate::memory::Reservation>,
    matched: bool,
    cursor: usize,
    draining: bool,
}

/// RIGHT and FULL need a stable identity for every right row, including
/// duplicates and NULL keys. Materialize that side once under the query
/// budget. Only rows passing the complete ON predicate count as matches.
pub(super) fn preserve_right<E: From<Error> + From<MemoryLimit>>(
    state: &mut OuterJoin,
    outer: &mut Pull<'_, E>,
    mut next: impl FnMut() -> Result<Option<Vec<ScalarValue>>, E>,
    budget: &MemoryBudget,
    run: &mut Run<'_, E>,
    condition: &JoinCondition,
    mut accept: impl FnMut(&[ScalarValue]) -> Result<bool, E>,
) -> Result<(), E> {
    let left_width = condition.left_nulls.ok_or(Error::InvalidRow)?;
    let right_width = match condition.output {
        JoinOutput::PreserveLeft { null_width } => Some(null_width),
        JoinOutput::Matches => None,
        JoinOutput::Anti => return Err(Error::InvalidRow.into()),
    };
    let keys = condition.full_hash_keys();
    let key = |row: &[ScalarValue], slot: InputSlot| {
        row.get(slot.0).ok_or(Error::MissingInput)?.as_i64().map_err(Error::from)
    };
    let OuterJoin { buckets, inner, saved, held, reservation, matched, cursor, draining } = state;
    if saved.is_none() {
        let mut charge = budget.reserve();
        while let Some(row) = next()? {
            charge.grow(row_bytes(&row).saturating_add(size_of::<(Vec<ScalarValue>, bool)>()))?;
            if let Some((_, slot)) = keys {
                if let Some(value) = key(&row, slot)? {
                    // Include hash table and vector capacity in the query budget.
                    charge.grow(2 * size_of::<(i64, Vec<usize>)>() + 4 * size_of::<usize>())?;
                    buckets.entry(value).or_default().push(inner.len());
                }
            }
            inner.push((row, false));
        }
        *saved = Some(charge);
    }
    let reservation = reservation.get_or_insert_with(|| budget.reserve());
    let candidates_for = |row: &[ScalarValue]| -> Result<&[usize], Error> {
        let Some((slot, _)) = keys else { return Ok(&[]) };
        Ok(key(row, slot)?.and_then(|v| buckets.get(&v)).map(Vec::as_slice).unwrap_or_default())
    };
    let mut candidates = held.as_deref().map(candidates_for).transpose()?.unwrap_or_default();
    run(&mut |limit| {
        let mut batch = Vec::new();
        while batch.len() < limit.get() {
            if *draining {
                let Some((right, seen)) = inner.get_mut(*cursor) else { break };
                *cursor += 1;
                if !*seen {
                    let mut row = vec![ScalarValue::NULL; left_width];
                    row.append(right);
                    batch.push(row);
                }
                continue;
            }
            if held.is_none() {
                let Some(mut rows) = outer(NonZeroUsize::MIN)? else {
                    *draining = true;
                    *cursor = 0;
                    continue;
                };
                if rows.len() != 1 || rows[0].len() != left_width {
                    return Err(Error::InvalidRow.into());
                }
                reservation.resize(row_bytes(&rows[0]))?;
                candidates = candidates_for(&rows[0])?;
                *held = rows.pop();
                *cursor = 0;
                *matched = false;
            }
            let index = if keys.is_some() { candidates.get(*cursor).copied() } else { Some(*cursor) };
            if let Some((right, seen)) = index.and_then(|i| inner.get_mut(i)) {
                *cursor += 1;
                let mut row = held.as_ref().unwrap().clone();
                row.extend(right.iter().cloned());
                if accept(&row)? {
                    *matched = true;
                    *seen = true;
                    batch.push(row);
                }
            } else {
                let mut row = held.take().unwrap();
                reservation.resize(0)?;
                if let Some(width) = right_width.filter(|_| !*matched) {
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
    use crate::Scan;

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
