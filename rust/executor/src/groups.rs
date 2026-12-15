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

//! Ordered grouping and window operators compare bound slots in the incoming chunk.
use crate::execute::{Pull, Run};
use crate::memory::{row_bytes, MemoryBudget};
use crate::plan::{AggregateExpr, SortKey};
use crate::MemoryLimit;
use values::{DataChunk, DataChunkWriter, NullOrder, ScalarValueView, ScalarValue};
use scalar::{Decimal, Error, InputSlot, LogicalType};
use std::cmp::Ordering;

fn same_group(
    previous: &[ScalarValue],
    chunk: &DataChunk,
    row: usize,
    keys: &[SortKey],
) -> Result<bool, Error> {
    for (value, key) in previous.iter().zip(keys) {
        let next = chunk.column(key.slot.0)?.get(row)?;
        if value.view().compare_for_ordering(next, NullOrder::First)? != Ordering::Equal {
            return Ok(false);
        }
    }
    Ok(true)
}

fn group_keys(chunk: &DataChunk, row: usize, keys: &[SortKey]) -> Result<Vec<ScalarValue>, Error> {
    let mut values = Vec::with_capacity(keys.len());
    for key in keys {
        values.push(chunk.column(key.slot.0)?.get_value(row)?);
    }
    Ok(values)
}

pub(super) fn distinct<E: From<Error> + From<MemoryLimit>>(
    child: &mut Pull<'_, E>,
    keys: &[SortKey],
    budget: &MemoryBudget,
    run: &mut Run<'_, E>,
) -> Result<(), E> {
    let mut previous: Option<Vec<ScalarValue>> = None;
    let mut memory = budget.reserve();
    run(&mut |max| loop {
        let Some(chunk) = child(max)? else {
            return Ok(None);
        };
        let mut keep = Vec::new();
        for row in 0..chunk.row_count() {
            if let Some(prior) = &previous {
                if same_group(prior, &chunk, row, keys)? {
                    continue;
                }
            }
            let key = group_keys(&chunk, row, keys)?;
            memory.resize(row_bytes(&key))?;
            previous = Some(key);
            keep.push(row);
        }
        if keep.len() == chunk.row_count() {
            return Ok(Some(chunk));
        }
        if !keep.is_empty() {
            return Ok(Some(chunk.select(keep).map_err(Error::from)?));
        }
    })
}

pub(super) fn row_number<E: From<Error> + From<MemoryLimit>>(
    child: &mut Pull<'_, E>,
    keys: &[SortKey],
    output: InputSlot,
    budget: &MemoryBudget,
    run: &mut Run<'_, E>,
) -> Result<(), E> {
    let mut number = 0_u64;
    let mut previous: Option<Vec<ScalarValue>> = None;
    let mut memory = budget.reserve();
    run(&mut |max| {
        let Some(chunk) = child(max)? else {
            return Ok(None);
        };
        let mut out = DataChunkWriter::new(chunk.row_count(), chunk.column_count());
        for slot in 0..chunk.column_count() {
            if slot != output.0 {
                out.forward(slot, &chunk, slot).map_err(Error::from)?;
            }
        }
        let signed = chunk.column(output.0).map_err(Error::from)?.logical_type() == &LogicalType::I64;
        let column = out.column(output.0).map_err(Error::from)?;
        for row in 0..chunk.row_count() {
            if !keys.is_empty()
                && !previous
                    .as_deref()
                    .map(|p| same_group(p, &chunk, row, keys))
                    .transpose()?
                    .unwrap_or(false)
            {
                let key = group_keys(&chunk, row, keys)?;
                memory.resize(row_bytes(&key))?;
                previous = Some(key);
                number = 0;
            }
            number = number
                .checked_add(1)
                .ok_or(Error::IntegerDomainOutOfRange)?;
            let value = if signed {
                ScalarValue::bigint(i64::try_from(number).map_err(|_| Error::IntegerDomainOutOfRange)?)
            } else {
                ScalarValue::unsigned(number)
            };
            column.set(row, value).map_err(Error::from)?;
        }
        Ok(Some(out.finish().map_err(Error::from)?))
    })
}

struct Group {
    key: Vec<ScalarValue>,
    states: Vec<Option<i128>>,
}

impl Group {
    fn new(
        chunk: &DataChunk,
        row: usize,
        keys: &[SortKey],
        expressions: &[AggregateExpr],
    ) -> Result<Self, Error> {
        let key = group_keys(chunk, row, keys)?;
        Ok(Self {
            key,
            states: vec![None; expressions.len()],
        })
    }

    fn bytes(&self) -> usize {
        row_bytes(&self.key).saturating_add(
            self.states
                .capacity()
                .saturating_mul(size_of::<Option<i128>>()),
        )
    }

    fn accumulate(
        &mut self,
        chunk: &DataChunk,
        row: usize,
        expressions: &[AggregateExpr],
    ) -> Result<(), Error> {
        for (expr, state) in expressions.iter().zip(&mut self.states) {
            let value = match expr {
                AggregateExpr::GroupKey(_) => continue,
                AggregateExpr::CountAll => 1,
                AggregateExpr::Count(slot) => match chunk.column(slot.0)?.get(row)? {
                    ScalarValueView::Null(_) => continue,
                    _ => 1,
                },
                AggregateExpr::Sum { slot, .. } => match chunk.column(slot.0)?.get(row)? {
                    ScalarValueView::Null(_) => continue,
                    ScalarValueView::Signed { value: x, .. } => i128::from(x),
                    ScalarValueView::Unsigned { value: x, .. } => i128::from(x),
                    _ => return Err(Error::TypeMismatch),
                },
            };
            *state = Some(
                state
                    .unwrap_or_default()
                    .checked_add(value)
                    .ok_or(Error::IntegerDomainOutOfRange)?,
            );
        }
        Ok(())
    }

    fn emit(
        self,
        out: &mut DataChunkWriter,
        row: usize,
        keys: &[SortKey],
        expressions: &[AggregateExpr],
    ) -> Result<(), Error> {
        for (slot, (expr, state)) in expressions.iter().zip(self.states).enumerate() {
            let value = match expr {
                // Reuse the comparison key, including repeated or reordered projections.
                AggregateExpr::GroupKey(input) => {
                    let index = keys
                        .iter()
                        .position(|key| key.slot == *input)
                        .ok_or(Error::InvalidRow)?;
                    out.column(slot)?.set_view(row, self.key[index].view())?;
                    continue;
                }
                AggregateExpr::CountAll | AggregateExpr::Count(_) => ScalarValue::bigint(
                    i64::try_from(state.unwrap_or_default())
                        .map_err(|_| Error::IntegerDomainOutOfRange)?,
                ),
                AggregateExpr::Sum { result_type, .. } => match state {
                    Some(n) if result_type == &LogicalType::I64 => ScalarValue::bigint(
                        i64::try_from(n).map_err(|_| Error::IntegerDomainOutOfRange)?,
                    ),
                    Some(n) => {
                        let value = Decimal::from_integer(n).cast(result_type).map_err(Error::Decimal)?;
                        ScalarValue::decimal_with_type(result_type, value)?
                    }
                    None => ScalarValue::null(result_type.clone()),
                },
            };
            out.column(slot)?.set(row, value)?;
        }
        Ok(())
    }
}

pub(super) fn aggregate<E: From<Error> + From<MemoryLimit>>(
    child: &mut Pull<'_, E>,
    keys: &[SortKey],
    exprs: &[AggregateExpr],
    check: &dyn Fn() -> Result<(), E>,
    budget: &MemoryBudget,
    run: &mut Run<'_, E>,
) -> Result<(), E> {
    let mut pending = DataChunk::empty_columns(0);
    let mut next = 0;
    let mut group: Option<Group> = None;
    let mut end = false;
    let mut memory = budget.reserve();
    run(&mut |max| {
        if end {
            return Ok(None);
        }
        let mut out = DataChunkWriter::new(max.get(), exprs.len());
        let mut count = 0;
        while count < max.get() {
            if next == pending.row_count() {
                check()?;
                if let Some(chunk) = child(max)? {
                    pending = chunk;
                    next = 0;
                    continue;
                }
                end = true;
                if group.is_none() && keys.is_empty() {
                    group = Some(Group {
                        key: Vec::new(),
                        states: vec![None; exprs.len()],
                    });
                }
                if let Some(last) = group.take() {
                    last.emit(&mut out, count, keys, exprs)?;
                    count += 1;
                }
                memory.resize(0)?;
                break;
            }
            if !group
                .as_ref()
                .map(|g| same_group(&g.key, &pending, next, keys))
                .transpose()?
                .unwrap_or(false)
            {
                let new = Group::new(&pending, next, keys, exprs)?;
                memory.resize(new.bytes())?;
                if let Some(old) = group.replace(new) {
                    old.emit(&mut out, count, keys, exprs)?;
                    count += 1;
                }
            }
            group.as_mut().unwrap().accumulate(&pending, next, exprs)?;
            next += 1;
        }
        if count == 0 {
            Ok(None)
        } else {
            Ok(Some(out.finish_rows(count).map_err(Error::from)?))
        }
    })
}

#[test]
fn integer_sum_uses_the_bound_integer_or_numeric_result() {
    let input = DataChunk::from_rows(vec![
        vec![ScalarValue::integer(2), ScalarValue::bigint(i64::MAX)],
        vec![ScalarValue::integer(3), ScalarValue::bigint(1)],
    ])
    .unwrap();
    let numeric = types::Builtin::Numeric.logical_type();
    let expressions = [
        AggregateExpr::Sum {
            slot: InputSlot(0),
            result_type: LogicalType::I64,
        },
        AggregateExpr::Sum {
            slot: InputSlot(1),
            result_type: numeric.clone(),
        },
    ];
    let mut group = Group::new(&input, 0, &[], &expressions).unwrap();
    for row in 0..input.row_count() {
        group.accumulate(&input, row, &expressions).unwrap();
    }
    let mut out = DataChunkWriter::new(1, expressions.len());
    group.emit(&mut out, 0, &[], &expressions).unwrap();
    let result = out.finish().unwrap();
    assert_eq!(
        result.column(0).unwrap().get_value(0).unwrap(),
        ScalarValue::bigint(5)
    );
    let sum = result.column(1).unwrap().get_value(0).unwrap();
    assert_eq!(sum.to_logical_type(), numeric);
    assert_eq!(
        sum.as_decimal().unwrap().unwrap().to_sql_text(),
        "9223372036854775808"
    );
}

#[test]
fn group_projection_can_repeat_and_reorder_the_retained_keys() {
    let key = |slot| SortKey {
        slot: InputSlot(slot),
        descending: false,
        nulls_first: false,
    };
    let keys = [key(2), key(0)];
    let expressions = [0, 2, 0].map(|slot| AggregateExpr::GroupKey(InputSlot(slot)));
    let value = ScalarValue::bigint;
    let input = DataChunk::from_rows(vec![vec![value(17), value(21), value(42)]]).unwrap();
    let group = Group::new(&input, 0, &keys, &expressions).unwrap();
    drop(input);
    let mut out = DataChunkWriter::new(1, expressions.len());
    group.emit(&mut out, 0, &keys, &expressions).unwrap();
    assert_eq!(
        out.finish().unwrap().into_rows(),
        [vec![value(17), value(42), value(17)]]
    );
}
