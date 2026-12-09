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

use physical_plan::{AggregateExpr, SortKey};
use row_data::{NullOrder, Value, ValueRef};
use scalar::{Decimal, Error, InputSlot};

use crate::{BatchSource, MemoryLimit, memory::{MemoryBudget, Reservation, row_bytes}};

type Row = Vec<Value>;
type Check<'a, E> = &'a dyn Fn() -> Result<(), E>;

fn compare(left: &Row, right: &Row, keys: &[SortKey]) -> Result<Ordering, Error> {
    for key in keys {
        let left = left.get(key.slot.0).ok_or(Error::InvalidRow)?.as_ref();
        let right = right.get(key.slot.0).ok_or(Error::InvalidRow)?.as_ref();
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

pub(super) struct Sort<'a, S: BatchSource> {
    input: Option<S>,
    keys: &'a [SortKey],
    check: Check<'a, S::Error>,
    sorted: IntoIter<Row>,
    memory: Reservation<'a>,
}

impl<'a, S: BatchSource> Sort<'a, S> {
    pub(super) fn new(input: S, keys: &'a [SortKey], check: Check<'a, S::Error>, memory: &'a MemoryBudget) -> Self {
        Self { input: Some(input), keys, check, sorted: Vec::new().into_iter(), memory: memory.reserve() }
    }
}

impl<S: BatchSource<Row = Row>> BatchSource for Sort<'_, S>
where
    S::Error: From<Error> + From<MemoryLimit>,
{
    type Row = Row;
    type Error = S::Error;

    fn next_batch(&mut self, max_rows: NonZeroUsize) -> Result<Option<Vec<Row>>, S::Error> {
        if let Some(mut input) = self.input.take() {
            let mut rows = Vec::new();
            while let Some(batch) = input.next_batch(max_rows)? {
                (self.check)()?;
                let required = rows.len().checked_add(batch.len()).ok_or(MemoryLimit)?;
                let capacity = rows.capacity();
                if required > capacity {
                    let target = required.max(capacity.saturating_mul(2)).max(4);
                    self.memory.grow((target - capacity).saturating_mul(std::mem::size_of::<Row>()))?;
                    rows.try_reserve_exact(target - rows.len()).map_err(|_| MemoryLimit)?;
                    self.memory.grow((rows.capacity() - target).saturating_mul(std::mem::size_of::<Row>()))?;
                }
                self.memory.grow(batch.iter().map(row_bytes).fold(0, usize::saturating_add))?;
                rows.extend(batch);
            }
            sort(&mut rows, self.keys, self.check)?;
            self.sorted = rows.into_iter();
        }
        (self.check)()?;
        let batch: Vec<_> = self.sorted.by_ref().take(max_rows.get()).collect();
        if self.sorted.len() == 0 {
            self.sorted = Vec::new().into_iter();
            self.memory.resize(0)?;
        } else {
            for row in &batch {
                self.memory.release(row_bytes(row));
            }
        }
        Ok((!batch.is_empty()).then_some(batch))
    }
}

pub(super) struct Distinct<'a, S> {
    input: S,
    keys: &'a [SortKey],
    previous: Option<Row>,
    memory: Reservation<'a>,
}

impl<'a, S> Distinct<'a, S> {
    pub(super) fn new(input: S, keys: &'a [SortKey], memory: &'a MemoryBudget) -> Self {
        Self { input, keys, previous: None, memory: memory.reserve() }
    }
}

impl<S: BatchSource<Row = Row>> BatchSource for Distinct<'_, S>
where
    S::Error: From<Error> + From<MemoryLimit>,
{
    type Row = Row;
    type Error = S::Error;

    fn next_batch(&mut self, max_rows: NonZeroUsize) -> Result<Option<Vec<Row>>, S::Error> {
        while let Some(batch) = self.input.next_batch(max_rows)? {
            let mut output = Vec::new();
            for row in batch {
                if let Some(previous) = &self.previous {
                    if compare(previous, &row, self.keys)? == Ordering::Equal {
                        continue;
                    }
                }
                self.memory.resize(row_bytes(&row))?;
                self.previous = Some(row.clone());
                output.push(row);
            }
            if !output.is_empty() {
                return Ok(Some(output));
            }
        }
        self.previous = None;
        self.memory.resize(0)?;
        Ok(None)
    }
}

pub(super) struct Aggregate<'a, S: BatchSource> {
    input: Option<S>,
    keys: &'a [SortKey],
    expressions: &'a [AggregateExpr],
    check: Check<'a, S::Error>,
    pending: IntoIter<Row>,
    current: Option<Group>,
    memory: Reservation<'a>,
}

pub(super) struct RowNumber<'a, S> {
    input: S,
    partition: &'a [SortKey],
    output: InputSlot,
    previous: Option<Row>,
    number: u64,
    memory: Reservation<'a>,
}

impl<'a, S> RowNumber<'a, S> {
    pub(super) fn new(input: S, partition: &'a [SortKey], output: InputSlot, memory: &'a MemoryBudget) -> Self {
        Self { input, partition, output, previous: None, number: 0, memory: memory.reserve() }
    }
}

impl<S: BatchSource<Row = Row>> BatchSource for RowNumber<'_, S> where S::Error: From<Error> + From<MemoryLimit> {
    type Row = Row;
    type Error = S::Error;

    fn next_batch(&mut self, max_rows: NonZeroUsize) -> Result<Option<Vec<Row>>, S::Error> {
        let Some(mut rows) = self.input.next_batch(max_rows)? else {
            self.previous = None;
            self.memory.resize(0)?;
            return Ok(None);
        };
        for row in &mut rows {
            if !self.partition.is_empty() {
                let same_partition = match &self.previous {
                    Some(previous) => compare(previous, row, self.partition)? == Ordering::Equal,
                    None => false,
                };
                if !same_partition {
                    self.memory.resize(row_bytes(row))?;
                    self.previous = Some(row.clone());
                    self.number = 0;
                }
            }
            self.number = self.number.checked_add(1).ok_or(Error::IntegerDomainOutOfRange)?;
            *row.get_mut(self.output.0).ok_or(Error::InvalidRow)? = Value::Unsigned(self.number);
        }
        Ok(Some(rows))
    }
}

impl<'a, S: BatchSource> Aggregate<'a, S> {
    pub(super) fn new(
        input: S, keys: &'a [SortKey], expressions: &'a [AggregateExpr], check: Check<'a, S::Error>, memory: &'a MemoryBudget,
    ) -> Self {
        Self { input: Some(input), keys, expressions, check, pending: Vec::new().into_iter(), current: None, memory: memory.reserve() }
    }
}

struct Group {
    first: Row,
    states: Vec<Option<i128>>,
}

impl Group {
    fn new(first: Row, expressions: &[AggregateExpr]) -> Result<Self, Error> {
        let mut states = vec![None; expressions.len()];
        accumulate_row(expressions, &mut states, &first)?;
        Ok(Self { first, states })
    }

    fn finish(self, expressions: &[AggregateExpr]) -> Result<Row, Error> {
        expressions.iter().zip(self.states)
            .map(|(expression, state)| aggregate_value(expression, state, &self.first)).collect()
    }
}

impl<S: BatchSource<Row = Row>> BatchSource for Aggregate<'_, S>
where
    S::Error: From<Error> + From<MemoryLimit>,
{
    type Row = Row;
    type Error = S::Error;

    fn next_batch(&mut self, max_rows: NonZeroUsize) -> Result<Option<Vec<Row>>, S::Error> {
        let Some(input) = self.input.as_mut() else {
            return Ok(None);
        };
        let mut output = Vec::new();
        while output.len() < max_rows.get() {
            if let Some(row) = self.pending.next() {
                match self.current.as_mut() {
                    Some(group) if compare(&group.first, &row, self.keys)? == Ordering::Equal => {
                        accumulate_row(self.expressions, &mut group.states, &row)?;
                    }
                    _ => {
                        self.memory.resize(row_bytes(&row).saturating_add(
                            self.expressions.len().saturating_mul(std::mem::size_of::<Option<i128>>()),
                        ))?;
                        if let Some(group) = self.current.replace(Group::new(row, self.expressions)?) {
                            output.push(group.finish(self.expressions)?);
                        }
                    }
                }
            } else if let Some(batch) = input.next_batch(max_rows)? {
                (self.check)()?;
                self.pending = batch.into_iter();
            } else {
                self.input = None;
                if let Some(group) = self.current.take() {
                    output.push(group.finish(self.expressions)?);
                } else if self.keys.is_empty() {
                    let row = self.expressions.iter().map(|expression| aggregate_value(expression, None, &[]))
                        .collect::<Result<_, Error>>()?;
                    output.push(row);
                }
                self.memory.resize(0)?;
                break;
            }
        }
        Ok((!output.is_empty()).then_some(output))
    }
}

fn accumulate_row(expressions: &[AggregateExpr], states: &mut [Option<i128>], row: &Row) -> Result<(), Error> {
    for (expression, state) in expressions.iter().zip(states) {
        accumulate(expression, state, row)?;
    }
    Ok(())
}

fn accumulate(expression: &AggregateExpr, state: &mut Option<i128>, row: &Row) -> Result<(), Error> {
    let number = match expression {
        AggregateExpr::GroupKey(_) => return Ok(()),
        AggregateExpr::CountAll => 1,
        AggregateExpr::Count(slot) => {
            if row.get(slot.0).ok_or(Error::InvalidRow)?.is_null() {
                return Ok(());
            }
            1
        }
        AggregateExpr::Sum { slot, .. } => match row.get(slot.0).ok_or(Error::InvalidRow)? {
            Value::Null => return Ok(()),
            Value::Signed(value) => i128::from(*value),
            Value::Unsigned(value) => i128::from(*value),
            _ => return Err(Error::TypeMismatch),
        },
    };
    *state = Some(state.unwrap_or_default().checked_add(number).ok_or(Error::IntegerDomainOutOfRange)?);
    Ok(())
}

fn aggregate_value(expression: &AggregateExpr, state: Option<i128>, first: &[Value]) -> Result<Value, Error> {
    match expression {
        AggregateExpr::GroupKey(slot) => first.get(slot.0).cloned().ok_or(Error::InvalidRow),
        AggregateExpr::CountAll | AggregateExpr::Count(_) => {
            let count = i64::try_from(state.unwrap_or_default()).map_err(|_| Error::IntegerDomainOutOfRange)?;
            Ok(Value::Signed(count))
        }
        AggregateExpr::Sum { ty, .. } => {
            let Some(value) = state else { return Ok(Value::Null) };
            let decimal = Decimal::parse_literal(value.to_string().as_bytes(), *ty).map_err(Error::Decimal)?;
            Ok(Value::Decimal(decimal.into()))
        }
    }
}
