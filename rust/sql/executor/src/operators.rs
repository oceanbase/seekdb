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

use std::cmp::Ordering;
use std::num::NonZeroUsize;
use std::vec::IntoIter;

use physical_plan::{ReadOperator, SortKey, Sum};
use row_data::{NullOrder, Value, ValueRef};
use scalar::{Decimal, Error};

use crate::{BatchSource, Limit};

type Row = Vec<Value>;
type Input<'a, E> = Box<dyn BatchSource<Row = Row, Error = E> + 'a>;
type Check<'a, E> = &'a dyn Fn() -> Result<(), E>;

pub(super) fn pipeline<'a, E: From<Error> + 'a>(
    source: impl BatchSource<Row = Row, Error = E> + 'a,
    operators: &'a [ReadOperator],
    check: Check<'a, E>,
) -> Input<'a, E> {
    let mut root: Input<'a, E> = Box::new(source);
    for operator in operators {
        root = match operator {
            ReadOperator::Sort(keys) => Box::new(Sort {
                input: Some(root),
                keys,
                check,
                sorted: Vec::new().into_iter(),
            }),
            ReadOperator::Distinct(keys) => Box::new(Distinct {
                input: root,
                keys,
                previous: None,
            }),
            ReadOperator::Sum(sums) => Box::new(Aggregate {
                input: Some(root),
                sums,
                check,
            }),
            ReadOperator::Limit(count) => Box::new(Limit::new(root, *count)),
        };
    }
    root
}

fn compare(left: &Row, right: &Row, keys: &[SortKey]) -> Result<Ordering, Error> {
    for key in keys {
        let left = left.get(key.slot).ok_or(Error::InvalidRow)?.as_ref();
        let right = right.get(key.slot).ok_or(Error::InvalidRow)?.as_ref();
        let nulls = if key.nulls_first {
            NullOrder::First
        } else {
            NullOrder::Last
        };
        let order = left.compare_for_ordering(right, nulls)?;
        if order != Ordering::Equal {
            return Ok(
                if key.descending
                    && !matches!(left, ValueRef::Null)
                    && !matches!(right, ValueRef::Null)
                {
                    order.reverse()
                } else {
                    order
                },
            );
        }
    }
    Ok(Ordering::Equal)
}

fn sort<E: From<Error>>(rows: &mut [Row], keys: &[SortKey], check: Check<'_, E>) -> Result<(), E> {
    // A fallible heapsort keeps memory bounded and can abort between comparisons.
    let mut comparisons = 0usize;
    let mut greater = |left: &Row, right: &Row| -> Result<bool, E> {
        comparisons += 1;
        if comparisons.is_multiple_of(1024) {
            check()?;
        }
        Ok(compare(left, right, keys)? == Ordering::Greater)
    };
    fn sift<E>(
        rows: &mut [Row],
        mut root: usize,
        greater: &mut impl FnMut(&Row, &Row) -> Result<bool, E>,
    ) -> Result<(), E> {
        while root < rows.len() / 2 {
            let mut child = root * 2 + 1;
            if child + 1 < rows.len() && greater(&rows[child + 1], &rows[child])? {
                child += 1;
            }
            if !greater(&rows[child], &rows[root])? {
                break;
            }
            rows.swap(root, child);
            root = child;
        }
        Ok(())
    }
    for root in (0..rows.len() / 2).rev() {
        sift(rows, root, &mut greater)?;
    }
    for last in (1..rows.len()).rev() {
        rows.swap(0, last);
        sift(&mut rows[..last], 0, &mut greater)?;
    }
    Ok(())
}

struct Sort<'a, E> {
    input: Option<Input<'a, E>>,
    keys: &'a [SortKey],
    check: Check<'a, E>,
    sorted: IntoIter<Row>,
}

impl<E: From<Error>> BatchSource for Sort<'_, E> {
    type Row = Row;
    type Error = E;

    fn next_batch(&mut self, max_rows: NonZeroUsize) -> Result<Option<Vec<Row>>, E> {
        if let Some(mut input) = self.input.take() {
            const MEMORY_LIMIT: usize = 64 * 1024 * 1024;
            let mut bytes = 0usize;
            let mut rows = Vec::new();
            while let Some(batch) = input.next_batch(max_rows)? {
                (self.check)()?;
                for row in &batch {
                    bytes = bytes
                        .saturating_add(std::mem::size_of::<Row>() * 2)
                        .saturating_add(
                            row.capacity().saturating_mul(std::mem::size_of::<Value>()),
                        );
                    for value in row {
                        if let Value::Text(data, _) | Value::Binary(data) = value {
                            bytes = bytes.saturating_add(data.len());
                        }
                    }
                }
                if bytes > MEMORY_LIMIT {
                    return Err(Error::ValueTooLong.into());
                }
                rows.try_reserve(batch.len())
                    .map_err(|_| Error::ValueTooLong)?;
                rows.extend(batch);
            }
            sort(&mut rows, self.keys, self.check)?;
            self.sorted = rows.into_iter();
        }
        (self.check)()?;
        let batch: Vec<_> = self.sorted.by_ref().take(max_rows.get()).collect();
        Ok((!batch.is_empty()).then_some(batch))
    }
}

struct Distinct<'a, E> {
    input: Input<'a, E>,
    keys: &'a [SortKey],
    previous: Option<Row>,
}

impl<E: From<Error>> BatchSource for Distinct<'_, E> {
    type Row = Row;
    type Error = E;

    fn next_batch(&mut self, max_rows: NonZeroUsize) -> Result<Option<Vec<Row>>, E> {
        while let Some(batch) = self.input.next_batch(max_rows)? {
            let mut output = Vec::new();
            for row in batch {
                if let Some(previous) = &self.previous {
                    if compare(previous, &row, self.keys)? == Ordering::Equal {
                        continue;
                    }
                }
                self.previous = Some(row.clone());
                output.push(row);
            }
            if !output.is_empty() {
                return Ok(Some(output));
            }
        }
        Ok(None)
    }
}

struct Aggregate<'a, E> {
    input: Option<Input<'a, E>>,
    sums: &'a [Sum],
    check: Check<'a, E>,
}

impl<E: From<Error>> BatchSource for Aggregate<'_, E> {
    type Row = Row;
    type Error = E;

    fn next_batch(&mut self, max_rows: NonZeroUsize) -> Result<Option<Vec<Row>>, E> {
        let Some(mut input) = self.input.take() else {
            return Ok(None);
        };
        let mut states: Vec<Option<i128>> = vec![None; self.sums.len()];
        while let Some(batch) = input.next_batch(max_rows)? {
            (self.check)()?;
            for row in batch {
                for (sum, state) in self.sums.iter().zip(&mut states) {
                    let number = match row.get(sum.slot).ok_or(Error::InvalidRow)? {
                        Value::Null => continue,
                        Value::Signed(value) => i128::from(*value),
                        Value::Unsigned(value) => i128::from(*value),
                        _ => return Err(Error::TypeMismatch.into()),
                    };
                    *state = Some(
                        state
                            .unwrap_or_default()
                            .checked_add(number)
                            .ok_or(Error::IntegerDomainOutOfRange)?,
                    );
                }
            }
        }
        let row = self
            .sums
            .iter()
            .zip(states)
            .map(|(sum, state)| {
                let Some(value) = state else {
                    return Ok(Value::Null);
                };
                let decimal = Decimal::parse_literal(value.to_string().as_bytes(), sum.ty)
                    .map_err(Error::Decimal)?;
                Ok(Value::Decimal(decimal.into()))
            })
            .collect::<Result<_, Error>>()?;
        Ok(Some(vec![row]))
    }
}
