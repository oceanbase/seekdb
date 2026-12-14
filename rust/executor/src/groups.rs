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

//! Ordered grouping and window operators compare bound slots in the incoming batch.
use crate::execute::{Pull, Run};
use crate::memory::{row_bytes, MemoryBudget};
use crate::plan::{AggregateExpr, SortKey};
use crate::MemoryLimit;
use values::{ColumnarBatch, ColumnarBatchWriter, NullOrder, ScalarValueView, ScalarValue};
use scalar::{Decimal, Error, InputSlot};
use std::cmp::Ordering;

fn same_group(
    previous: &[ScalarValue],
    batch: &ColumnarBatch,
    row: usize,
    keys: &[SortKey],
) -> Result<bool, Error> {
    for (value, key) in previous.iter().zip(keys) {
        let next = batch.column(key.slot.0)?.get(row)?;
        if value.view().compare_for_ordering(next, NullOrder::First)? != Ordering::Equal {
            return Ok(false);
        }
    }
    Ok(true)
}

fn group_keys(batch: &ColumnarBatch, row: usize, keys: &[SortKey]) -> Result<Vec<ScalarValue>, Error> {
    keys.iter()
        .map(|k| Ok(batch.column(k.slot.0)?.get_value(row)?))
        .collect()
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
        let Some(batch) = child(max)? else {
            return Ok(None);
        };
        let mut keep = Vec::new();
        for row in 0..batch.row_count() {
            if let Some(prior) = &previous {
                if same_group(prior, &batch, row, keys)? {
                    continue;
                }
            }
            let key = group_keys(&batch, row, keys)?;
            memory.resize(row_bytes(&key))?;
            previous = Some(key);
            keep.push(row);
        }
        if keep.len() == batch.row_count() {
            return Ok(Some(batch));
        }
        if !keep.is_empty() {
            return Ok(Some(batch.select(keep).map_err(Error::from)?));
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
        let Some(batch) = child(max)? else {
            return Ok(None);
        };
        let mut out = ColumnarBatchWriter::new(batch.row_count(), batch.column_count());
        for slot in 0..batch.column_count() {
            if slot != output.0 {
                out.forward(slot, &batch, slot).map_err(Error::from)?;
            }
        }
        let column = out.column(output.0).map_err(Error::from)?;
        for row in 0..batch.row_count() {
            if !keys.is_empty()
                && !previous
                    .as_deref()
                    .map(|p| same_group(p, &batch, row, keys))
                    .transpose()?
                    .unwrap_or(false)
            {
                let key = group_keys(&batch, row, keys)?;
                memory.resize(row_bytes(&key))?;
                previous = Some(key);
                number = 0;
            }
            number = number
                .checked_add(1)
                .ok_or(Error::IntegerDomainOutOfRange)?;
            column
                .set(row, ScalarValue::unsigned(number))
                .map_err(Error::from)?;
        }
        Ok(Some(out.finish().map_err(Error::from)?))
    })
}

struct Group {
    key: Vec<ScalarValue>,
    // Only GROUP BY outputs and accumulator states survive an input batch.
    output_keys: Vec<ScalarValue>,
    states: Vec<Option<i128>>,
}

impl Group {
    fn new(
        batch: &ColumnarBatch,
        row: usize,
        keys: &[SortKey],
        expressions: &[AggregateExpr],
    ) -> Result<Self, Error> {
        let key = group_keys(batch, row, keys)?;
        let output_keys = expressions
            .iter()
            .filter_map(|expr| match expr {
                AggregateExpr::GroupKey(slot) => {
                    Some(batch.column(slot.0).and_then(|c| c.get_value(row)))
                }
                _ => None,
            })
            .collect::<Result<_, _>>()?;
        Ok(Self {
            key,
            output_keys,
            states: vec![None; expressions.len()],
        })
    }

    fn bytes(&self) -> usize {
        row_bytes(&self.key)
            .saturating_add(row_bytes(&self.output_keys))
            .saturating_add(
                self.states
                    .capacity()
                    .saturating_mul(size_of::<Option<i128>>()),
            )
    }

    fn accumulate(
        &mut self,
        batch: &ColumnarBatch,
        row: usize,
        expressions: &[AggregateExpr],
    ) -> Result<(), Error> {
        for (expr, state) in expressions.iter().zip(&mut self.states) {
            let value = match expr {
                AggregateExpr::GroupKey(_) => continue,
                AggregateExpr::CountAll => 1,
                AggregateExpr::Count(slot) => match batch.column(slot.0)?.get(row)? {
                    ScalarValueView::Null(_) => continue,
                    _ => 1,
                },
                AggregateExpr::Sum { slot, .. } => match batch.column(slot.0)?.get(row)? {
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
        out: &mut ColumnarBatchWriter,
        row: usize,
        expressions: &[AggregateExpr],
    ) -> Result<(), Error> {
        let mut keys = self.output_keys.into_iter();
        for (slot, (expr, state)) in expressions.iter().zip(self.states).enumerate() {
            let value = match expr {
                AggregateExpr::GroupKey(_) => keys.next().ok_or(Error::InvalidRow)?,
                AggregateExpr::CountAll | AggregateExpr::Count(_) => ScalarValue::bigint(
                    i64::try_from(state.unwrap_or_default())
                        .map_err(|_| Error::IntegerDomainOutOfRange)?,
                ),
                AggregateExpr::Sum {
                    result_decimal_type,
                    ..
                } => match state {
                    Some(n) => ScalarValue::decimal_with_type(
                        result_decimal_type,
                        Decimal::parse_literal(n.to_string().as_bytes(), result_decimal_type)
                            .map_err(Error::Decimal)?,
                    )?,
                    None => ScalarValue::null(result_decimal_type.clone()),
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
    let mut pending = ColumnarBatch::empty_columns(0);
    let mut next = 0;
    let mut group: Option<Group> = None;
    let mut end = false;
    let mut memory = budget.reserve();
    run(&mut |max| {
        if end {
            return Ok(None);
        }
        let mut out = ColumnarBatchWriter::new(max.get(), exprs.len());
        let mut count = 0;
        while count < max.get() {
            if next == pending.row_count() {
                check()?;
                if let Some(batch) = child(max)? {
                    pending = batch;
                    next = 0;
                    continue;
                }
                end = true;
                if group.is_none() && keys.is_empty() {
                    group = Some(Group {
                        key: Vec::new(),
                        output_keys: Vec::new(),
                        states: vec![None; exprs.len()],
                    });
                }
                if let Some(last) = group.take() {
                    last.emit(&mut out, count, exprs)?;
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
                    old.emit(&mut out, count, exprs)?;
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
