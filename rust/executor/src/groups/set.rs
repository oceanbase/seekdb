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

use super::{
    Error, MemoryBudget, MemoryLimit, NullOrder, Ordering, Pull, RowLayout, Run, ScalarValue, row_bytes,
};
use crate::memory::Reservation;
use std::num::NonZeroUsize;

struct RightBatch<'a> {
    rows: std::vec::IntoIter<Vec<ScalarValue>>,
    memory: Reservation<'a>,
    exhausted: bool,
}

impl RightBatch<'_> {
    fn clear(&mut self) -> Result<(), MemoryLimit> {
        self.rows = Vec::new().into_iter();
        self.memory.resize(0)
    }

    fn advance(&mut self) -> Result<(), MemoryLimit> {
        if let Some(row) = self.rows.next() {
            self.memory.release(row_bytes(&row));
        }
        if self.rows.len() == 0 {
            self.clear()?;
        }
        Ok(())
    }

    fn contains<E: From<Error> + From<MemoryLimit>>(
        &mut self,
        row: &[ScalarValue],
        right: &mut Pull<'_, E>,
        layout: &RowLayout,
        check: &dyn Fn() -> Result<(), E>,
    ) -> Result<bool, E> {
        while !self.exhausted {
            check()?;
            if self.rows.len() == 0 {
                // Sort also uses this request size to load its entire input,
                // even when a LIMIT above the merge asks for just one row.
                let Some(batch) = right(NonZeroUsize::new(64).unwrap())? else {
                    self.exhausted = true;
                    break;
                };
                if batch.is_empty() {
                    continue;
                }
                let slots = batch.capacity().saturating_mul(size_of::<Vec<ScalarValue>>());
                let bytes = batch
                    .iter()
                    .fold(slots, |n, row| n.saturating_add(row_bytes(row)));
                self.memory.resize(bytes)?;
                self.rows = batch.into_iter();
            }
            let candidate = &self.rows.as_slice()[0];
            match compare(row, candidate, layout)? {
                Ordering::Less => return Ok(false),
                Ordering::Equal => {
                    self.advance()?;
                    return Ok(true);
                }
                Ordering::Greater => self.advance()?,
            }
        }
        Ok(false)
    }
}

fn compare(left: &[ScalarValue], right: &[ScalarValue], layout: &RowLayout) -> Result<Ordering, Error> {
    if left.len() != layout.len() || right.len() != layout.len() {
        return Err(Error::InvalidRow);
    }
    for ((a, b), column) in left.iter().zip(right).zip(layout.columns()) {
        let a = a.view(&column.sql_type)?;
        let b = b.view(&column.sql_type)?;
        let order = a.compare_for_ordering(b, NullOrder::First)?;
        if order != Ordering::Equal {
            return Ok(order);
        }
    }
    Ok(Ordering::Equal)
}

/// Both inputs are sorted by the full row, NULLs first. The left input
/// is distinct, so a match can consume the current right row immediately.
pub(crate) fn merge_set<E: From<Error> + From<MemoryLimit>>(
    left: &mut Pull<'_, E>,
    right: &mut Pull<'_, E>,
    layout: &RowLayout,
    intersect: bool,
    check: &dyn Fn() -> Result<(), E>,
    budget: &MemoryBudget,
    run: &mut Run<'_, E>,
) -> Result<(), E> {
    let mut cursor = RightBatch {
        rows: Vec::new().into_iter(),
        memory: budget.reserve(),
        exhausted: false,
    };
    run(&mut |max| loop {
        if intersect && cursor.exhausted {
            return Ok(None);
        }
        check()?;
        let Some(rows) = left(max)? else {
            cursor.clear()?;
            return Ok(None);
        };
        let mut keep = Vec::new();
        for row in rows {
            if cursor.contains(&row, right, layout, check)? == intersect {
                keep.push(row);
            }
            if intersect && cursor.exhausted {
                break;
            }
        }
        if !keep.is_empty() {
            return Ok(Some(keep));
        }
    })
}

#[test]
fn sorted_set_inputs_keep_unread_rows_across_fetches() {
    use super::{InputSlot, SortKey, distinct};
    use crate::operators::Sort;
    use sql_types::{ColumnDesc, Oid};
    use std::num::NonZeroUsize;

    let layout = RowLayout::new(vec![ColumnDesc::new(Oid::INT4.sql_type(), false)]);
    let keys = [SortKey {
        slot: InputSlot(0),
        descending: false,
        nulls_first: true,
    }];
    let budget = MemoryBudget::new(256 * 1024, None);
    let check = || Ok::<_, error::Error>(());
    let source = |start: i32, end: i32| {
        let mut iter = (start..=end).rev().flat_map(|i| [i, i]);
        move |max: NonZeroUsize| {
            let rows: Vec<_> = iter
                .by_ref()
                .take(max.get())
                .map(|i| vec![ScalarValue::integer(i)])
                .collect();
            Ok((!rows.is_empty()).then_some(rows))
        }
    };
    for intersect in [true, false] {
        let mut left = source(1, 321);
        let mut right = source(65, 257);
        let mut a = Sort::new(&keys, &layout, &check, &budget).unwrap();
        let mut b = Sort::new(&keys, &layout, &check, &budget).unwrap();
        let mut pulls = Vec::new();
        let mut result = Vec::new();
        distinct(
            &mut |n| a.next_batch(&mut left, n),
            &keys,
            &layout,
            &budget,
            &mut |first| {
                merge_set(
                    first,
                    &mut |n| {
                        b.next_batch(
                            &mut |max| {
                                pulls.push(max.get());
                                right(max)
                            },
                            n,
                        )
                    },
                    &layout,
                    intersect,
                    &check,
                    &budget,
                    &mut |fetch| {
                        for n in [1, 3, 63, 65].into_iter().cycle() {
                            let Some(batch) = fetch(NonZeroUsize::new(n).unwrap())? else {
                                break;
                            };
                            assert!(!batch.is_empty() && batch.len() <= n);
                            result.extend(batch);
                        }
                        Ok(())
                    },
                )
            },
        )
        .unwrap();
        let expected: Vec<_> = (1..=321)
            .filter(|i| (65..=257).contains(i) == intersect)
            .map(|i| vec![ScalarValue::integer(i)])
            .collect();
        assert_eq!(result, expected);
        assert!(pulls[0] > 1 && pulls.len() > 2 && pulls.len() < 386);
    }
}

#[test]
fn retained_batch_charges_capacity_and_payload_and_releases_on_exit() {
    use sql_error::{Diagnostic, SqlState};
    use sql_types::{ColumnDesc, Oid};
    use std::cell::Cell;

    let ty = Oid::TEXT.sql_type();
    let layout = RowLayout::new(vec![ColumnDesc::new(ty.clone(), false)]);
    let row = |key| vec![ScalarValue::from_bytes(&ty, &[key; 512]).unwrap()];
    let first = row_bytes(&row(b'b'));
    let bytes = 4 * size_of::<Vec<ScalarValue>>() + 2 * first;
    for (limit, cancel) in [(bytes - 1, false), (bytes, false), (bytes, true)] {
        let budget = MemoryBudget::new(limit, None);
        let cancelled = Cell::new(false);
        let check = || -> Result<(), error::Error> {
            if cancelled.get() {
                return Err(Diagnostic::error(SqlState::QUERY_CANCELED, "cancelled").into());
            }
            Ok(())
        };
        let mut left = [b'a', b'c', b'e'].into_iter();
        let mut batch = Vec::with_capacity(4);
        batch.extend([row(b'b'), row(b'd')]);
        let mut right = Some(batch);
        let result = merge_set(
            &mut |_| Ok(left.next().map(|key| vec![row(key)])),
            &mut |_| Ok(right.take()),
            &layout,
            false,
            &check,
            &budget,
            &mut |fetch| {
                assert_eq!(fetch(NonZeroUsize::MIN)?, Some(vec![row(b'a')]));
                assert!(budget.reserve().grow(1).is_err());
                assert_eq!(fetch(NonZeroUsize::MIN)?, Some(vec![row(b'c')]));
                assert!(budget.reserve().grow(first).is_ok());
                assert!(budget.reserve().grow(first + 1).is_err());
                cancelled.set(cancel);
                assert_eq!(fetch(NonZeroUsize::MIN)?, Some(vec![row(b'e')]));
                assert!(budget.reserve().grow(bytes).is_ok());
                Ok(())
            },
        );
        if limit < bytes || cancel {
            let error = result.unwrap_err();
            let state = error.downcast_ref::<Diagnostic>().unwrap().state;
            assert_eq!(
                state,
                if cancel {
                    SqlState::QUERY_CANCELED
                } else {
                    SqlState::OUT_OF_MEMORY
                }
            );
        } else {
            result.unwrap();
        }
        assert!(budget.reserve().grow(limit).is_ok());
    }
}

#[test]
fn inner_set_releases_right_lookahead_before_its_consumer_finishes() {
    use sql_types::{ColumnDesc, Oid};

    let layout = RowLayout::new(vec![ColumnDesc::new(Oid::INT4.sql_type(), false)]);
    let budget = MemoryBudget::new(4096, None);
    let mut left = Some(vec![vec![ScalarValue::integer(1)]]);
    let mut right = Some(vec![vec![ScalarValue::integer(2)], vec![ScalarValue::integer(3)]]);
    merge_set::<error::Error>(
        &mut |_| Ok(left.take()),
        &mut |_| Ok(right.take()),
        &layout,
        false,
        &|| Ok(()),
        &budget,
        &mut |fetch| {
            assert_eq!(fetch(NonZeroUsize::MIN)?, Some(vec![vec![ScalarValue::integer(1)]]));
            assert!(budget.reserve().grow(4096).is_err());
            assert_eq!(fetch(NonZeroUsize::MIN)?, None);
            assert!(budget.reserve().grow(4096).is_ok());
            Ok(())
        },
    )
    .unwrap();
}
