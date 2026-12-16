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
use crate::{BatchSource, MemoryLimit};
use values::ScalarValue;
use scalar::{Error, InputSlot};
use std::num::NonZeroUsize;

/// Retain the outer row until its inner probe is exhausted.
pub(super) fn join<S, E>(
    outer: &mut Pull<'_, E>,
    slot: Option<InputSlot>,
    mut probe: impl FnMut(Option<&ScalarValue>) -> Result<S, E>,
    budget: &MemoryBudget,
    run: &mut Run<'_, E>,
) -> Result<(), E>
where
    S: BatchSource<Row = Vec<ScalarValue>, Error = E>,
    E: From<Error> + From<MemoryLimit>,
{
    let mut inner: Option<S> = None;
    let mut held = Vec::<ScalarValue>::new();
    let mut reservation = budget.reserve();
    run(&mut |max| loop {
        if let Some(source) = &mut inner {
            if let Some(rows) = source.next_batch(max)? {
                return Ok(Some(
                    rows.into_iter()
                        .map(|inner| {
                            let mut row = Vec::with_capacity(held.len() + inner.len());
                            row.extend(held.iter().cloned());
                            row.extend(inner);
                            row
                        })
                        .collect(),
                ));
            }
            inner = None;
            held = Vec::new();
            reservation.resize(0)?;
        }
        let Some(mut rows) = outer(NonZeroUsize::MIN)? else {
            return Ok(None);
        };
        if rows.len() != 1 {
            return Err(Error::InvalidRow.into());
        }
        held = rows.pop().unwrap();
        let key = slot
            .map(|slot| held.get(slot.0).ok_or(Error::MissingInput))
            .transpose()?;
        if key.is_some_and(ScalarValue::is_null) {
            continue;
        }
        reservation.resize(row_bytes(&held))?;
        inner = Some(probe(key)?);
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
        let mut keys = [
            ScalarValue::NULL,
            ScalarValue::bigint(1),
            ScalarValue::bigint(2),
            ScalarValue::bigint(3),
        ]
        .into_iter();
        let mut outer = |_| {
            Ok::<_, TestError>(
                keys.next()
                    .map(|v| vec![vec![v]]),
            )
        };
        let mut result = Vec::new();
        join(
            &mut outer,
            Some(InputSlot(0)),
            |key| {
                let n = match key.unwrap().view() {
                    values::ScalarValueView::Signed { value: 1, .. } => 5,
                    values::ScalarValueView::Signed { value: 2, .. } => 0,
                    values::ScalarValueView::Signed { value: 3, .. } => 3,
                    _ => panic!(),
                };
                let mut matches = 0..n;
                Ok(Scan(move || {
                    Ok(matches.next().map(|i| vec![ScalarValue::bigint(i)]))
                }))
            },
            &MemoryBudget::new(1 << 16, None),
            &mut |pull| {
                for limit in [2, 1, 3, 1, 4] {
                    let batch = pull(NonZeroUsize::new(limit).unwrap())?.unwrap();
                    assert!((1..=limit).contains(&batch.len()));
                    for row in batch {
                        assert_eq!(row.len(), 2);
                        result.push((
                            row[0].as_i64().unwrap().unwrap(),
                            row[1].as_i64().unwrap().unwrap(),
                        ));
                    }
                }
                assert!(pull(NonZeroUsize::MIN)?.is_none());
                Ok(())
            },
        )
        .unwrap();
        assert_eq!(
            result,
            [
                (1, 0),
                (1, 1),
                (1, 2),
                (1, 3),
                (1, 4),
                (3, 0),
                (3, 1),
                (3, 2)
            ]
        );
    }
}
