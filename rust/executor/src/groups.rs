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

//! Ordered grouping and window operators compare bound slots in the incoming rows.
use sql_types::{Oid, RowLayout};
use crate::execute::{Pull, Run};
use crate::memory::{row_bytes, MemoryBudget};
use crate::plan::{AggregateExpr, BoundSortKey, SortKey};
use crate::MemoryLimit;
use values::{NullOrder, ScalarValue};
use scalar::{Decimal, Error, InputSlot};
use std::cmp::Ordering;

fn same_group(
    previous: &[ScalarValue],
    row: &[ScalarValue],
    keys: &[BoundSortKey<'_>],
) -> Result<bool, Error> {
    for (value, &BoundSortKey { key, declaration }) in previous.iter().zip(keys) {
        let slot = key.slot.0;
        let next = row.get(slot).ok_or(Error::MissingInput)?.view(declaration)?;
        if value.view(declaration)?.compare_for_ordering(next, NullOrder::First)? != Ordering::Equal {
            return Ok(false);
        }
    }
    Ok(true)
}

fn group_keys(row: &[ScalarValue], keys: &[SortKey]) -> Result<Vec<ScalarValue>, Error> {
    keys.iter()
        .map(|key| row.get(key.slot.0).cloned().ok_or(Error::MissingInput))
        .collect()
}

pub(super) fn distinct<E: From<Error> + From<MemoryLimit>>(
    child: &mut Pull<'_, E>,
    keys: &[SortKey],
    layout: &RowLayout,
    budget: &MemoryBudget,
    run: &mut Run<'_, E>,
) -> Result<(), E> {
    let bound_keys = SortKey::bind_all(keys, layout)?;
    let mut previous: Option<Vec<ScalarValue>> = None;
    let mut memory = budget.reserve();
    run(&mut |max| loop {
        let Some(rows) = child(max)? else {
            return Ok(None);
        };
        let mut keep = Vec::new();
        for row in rows {
            if let Some(prior) = &previous {
                if same_group(prior, &row, &bound_keys)? {
                    continue;
                }
            }
            let key = group_keys(&row, keys)?;
            memory.resize(row_bytes(&key))?;
            previous = Some(key);
            keep.push(row);
        }
        if !keep.is_empty() {
            return Ok(Some(keep));
        }
    })
}

pub(super) fn row_number<E: From<Error> + From<MemoryLimit>>(
    child: &mut Pull<'_, E>,
    keys: &[SortKey],
    layout: &RowLayout,
    output: InputSlot,
    budget: &MemoryBudget,
    run: &mut Run<'_, E>,
) -> Result<(), E> {
    let bound_keys = SortKey::bind_all(keys, layout)?;
    let mut number = 0_i64;
    let mut previous: Option<Vec<ScalarValue>> = None;
    let mut memory = budget.reserve();
    run(&mut |max| {
        let Some(mut rows) = child(max)? else {
            return Ok(None);
        };
        for row in &mut rows {
            if !keys.is_empty()
                && !previous
                    .as_deref()
                    .map(|prior| same_group(prior, row, &bound_keys))
                    .transpose()?
                    .unwrap_or(false)
            {
                let key = group_keys(row, keys)?;
                memory.resize(row_bytes(&key))?;
                previous = Some(key);
                number = 0;
            }
            number = number
                .checked_add(1)
                .ok_or(Error::IntegerDomainOutOfRange)?;
            *row.get_mut(output.0).ok_or(Error::MissingInput)? = ScalarValue::bigint(number);
        }
        Ok(Some(rows))
    })
}

struct Group {
    key: Vec<ScalarValue>,
    states: Vec<Option<i128>>,
}

impl Group {
    fn new(
        row: &[ScalarValue],
        keys: &[SortKey],
        expressions: &[AggregateExpr],
    ) -> Result<Self, Error> {
        let key = group_keys(row, keys)?;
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
        row: &[ScalarValue],
        expressions: &[AggregateExpr],
    ) -> Result<(), Error> {
        for (expr, state) in expressions.iter().zip(&mut self.states) {
            let value = match expr {
                AggregateExpr::GroupKey(_) => continue,
                AggregateExpr::CountAll => 1,
                AggregateExpr::Count(slot) => {
                    if row.get(slot.0).ok_or(Error::MissingInput)?.is_null() {
                        continue;
                    }
                    1
                }
                AggregateExpr::Sum { slot, .. } => {
                    let Some(value) = row.get(slot.0).ok_or(Error::MissingInput)?.as_i64()? else {
                        continue;
                    };
                    i128::from(value)
                }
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
        keys: &[SortKey],
        expressions: &[AggregateExpr],
    ) -> Result<Vec<ScalarValue>, Error> {
        let mut row = Vec::with_capacity(expressions.len());
        for (expr, state) in expressions.iter().zip(self.states) {
            let value = match expr {
                // Reuse the comparison key, including repeated or reordered projections.
                AggregateExpr::GroupKey(input) => {
                    let index = keys
                        .iter()
                        .position(|key| key.slot == *input)
                        .ok_or(Error::InvalidRow)?;
                    self.key[index].clone()
                }
                AggregateExpr::CountAll | AggregateExpr::Count(_) => ScalarValue::bigint(
                    i64::try_from(state.unwrap_or_default())
                        .map_err(|_| Error::IntegerDomainOutOfRange)?,
                ),
                AggregateExpr::Sum { result_type, .. } => match state {
                    Some(n) if result_type == &Oid::INT8.sql_type() => ScalarValue::bigint(
                        i64::try_from(n).map_err(|_| Error::IntegerDomainOutOfRange)?,
                    ),
                    Some(n) => {
                        let value = Decimal::from_integer(n).cast(result_type).map_err(Error::Decimal)?;
                        ScalarValue::decimal_with_type(result_type, value)?
                    }
                    None => ScalarValue::NULL,
                },
            };
            row.push(value);
        }
        Ok(row)
    }
}

pub(super) fn aggregate<E: From<Error> + From<MemoryLimit>>(
    child: &mut Pull<'_, E>,
    keys: &[SortKey],
    layout: &RowLayout,
    exprs: &[AggregateExpr],
    check: &dyn Fn() -> Result<(), E>,
    budget: &MemoryBudget,
    run: &mut Run<'_, E>,
) -> Result<(), E> {
    let bound_keys = SortKey::bind_all(keys, layout)?;
    let mut pending = Vec::new().into_iter();
    let mut group: Option<Group> = None;
    let mut end = false;
    let mut memory = budget.reserve();
    run(&mut |max| {
        if end {
            return Ok(None);
        }
        let mut out = Vec::new();
        while out.len() < max.get() {
            let Some(row) = pending.next() else {
                check()?;
                if let Some(batch) = child(max)? {
                    pending = batch.into_iter();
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
                    out.push(last.emit(keys, exprs)?);
                }
                memory.resize(0)?;
                break;
            };
            if !group
                .as_ref()
                .map(|g| same_group(&g.key, &row, &bound_keys))
                .transpose()?
                .unwrap_or(false)
            {
                let new = Group::new(&row, keys, exprs)?;
                memory.resize(new.bytes())?;
                if let Some(old) = group.replace(new) {
                    out.push(old.emit(keys, exprs)?);
                }
            }
            group.as_mut().unwrap().accumulate(&row, exprs)?;
        }
        Ok((!out.is_empty()).then_some(out))
    })
}

#[test]
fn integer_sum_uses_the_bound_integer_or_numeric_result() {
    let input = [
        vec![ScalarValue::integer(2), ScalarValue::bigint(i64::MAX)],
        vec![ScalarValue::integer(3), ScalarValue::bigint(1)],
    ];
    let numeric = Oid::NUMERIC.sql_type();
    let expressions = [
        AggregateExpr::Sum {
            slot: InputSlot(0),
            result_type: Oid::INT8.sql_type(),
        },
        AggregateExpr::Sum {
            slot: InputSlot(1),
            result_type: numeric.clone(),
        },
    ];
    let mut group = Group::new(&input[0], &[], &expressions).unwrap();
    for row in &input {
        group.accumulate(row, &expressions).unwrap();
    }
    let result = group.emit(&[], &expressions).unwrap();
    assert_eq!(result[0], ScalarValue::bigint(5));
    let sum = &result[1];
    assert!(sum.validate_type(&numeric).is_ok());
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
    let input = [value(17), value(21), value(42)];
    let group = Group::new(&input, &keys, &expressions).unwrap();
    drop(input);
    assert_eq!(
        group.emit(&keys, &expressions).unwrap(),
        [value(17), value(42), value(17)]
    );
}
