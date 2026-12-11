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
use crate::spill::{SortRow, Spill, SpillBudget};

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

fn sort<E: From<Error>>(rows: &mut [SortRow], keys: &[SortKey], check: Check<'_, E>) -> Result<(), E> {
    // A fallible heapsort keeps memory bounded and can abort between comparisons.
    let mut comparisons = 0usize;
    let mut greater = |left: &SortRow, right: &SortRow| -> Result<bool, E> {
        comparisons += 1;
        if comparisons.is_multiple_of(1024) {
            check()?;
        }
        Ok(compare(&left.values, &right.values, keys)?
            .then_with(|| left.ordinal.cmp(&right.ordinal))
            .is_gt())
    };
    fn sift<E>(
        rows: &mut [SortRow],
        mut root: usize,
        greater: &mut impl FnMut(&SortRow, &SortRow) -> Result<bool, E>,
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
    sorted: IntoIter<SortRow>,
    memory: Reservation<'a>,
    spill_budget: Option<&'a SpillBudget>,
    spill: Option<Spill<'a>>,
}

impl<'a, S: BatchSource> Sort<'a, S> {
    pub(super) fn new(
        input: S, keys: &'a [SortKey], check: Check<'a, S::Error>,
        memory: &'a MemoryBudget,
    ) -> Self {
        Self {
            input: Some(input), keys, check, sorted: Vec::new().into_iter(),
            memory: memory.reserve(), spill_budget: memory.spill.as_ref(), spill: None,
        }
    }
}

impl<S: BatchSource<Row = Row>> Sort<'_, S>
where
    S::Error: From<Error> + From<MemoryLimit>,
{
    fn retain(&mut self, rows: &mut Vec<SortRow>, mut row: SortRow) -> Result<(), S::Error> {
        let capacity = rows.capacity();
        let target = if rows.len() == capacity { capacity.saturating_mul(2).max(4) } else { capacity };
        let added_slots = (target - capacity).saturating_mul(size_of::<SortRow>());
        if let Some(spill) = &mut self.spill {
            row.spill(spill, self.keys)?;
        }
        if self.memory.grow(added_slots.saturating_add(row.retained_bytes())).is_err() {
            let budget = self.spill_budget.filter(|_| self.spill.is_none()).ok_or(MemoryLimit)?;
            if !row.can_spill(self.keys) && !rows.iter().any(|row| row.can_spill(self.keys)) {
                return Err(MemoryLimit.into());
            }
            let mut file = Spill::create(budget)?;
            for buffered in rows.iter_mut() {
                (self.check)()?;
                let before = buffered.retained_bytes();
                buffered.spill(&mut file, self.keys)?;
                let after = buffered.retained_bytes();
                if after < before {
                    self.memory.release(before - after);
                } else {
                    self.memory.grow(after - before)?;
                }
            }
            row.spill(&mut file, self.keys)?;
            self.memory.grow(added_slots.saturating_add(row.retained_bytes()))?;
            self.spill = Some(file);
        }
        if target > capacity {
            rows.try_reserve_exact(target - rows.len()).map_err(|_| MemoryLimit)?;
            self.memory.grow((rows.capacity() - target).saturating_mul(size_of::<SortRow>()))?;
        }
        rows.push(row);
        Ok(())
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
                for row in batch {
                    (self.check)()?;
                    let ordinal = rows.len();
                    self.retain(&mut rows, SortRow::new(row, ordinal))?;
                }
            }
            sort(&mut rows, self.keys, self.check)?;
            self.sorted = rows.into_iter();
        }
        (self.check)()?;
        let mut batch = Vec::new();
        for row in self.sorted.by_ref().take(max_rows.get()) {
            (self.check)()?;
            self.memory.release(row.retained_bytes());
            batch.push(row.restore(self.spill.as_mut())?);
        }
        if self.sorted.len() == 0 {
            self.sorted = Vec::new().into_iter();
            self.memory.resize(0)?;
            self.spill = None;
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

#[derive(Clone, Copy)]
enum AggregateState {
    Empty,
    Exact(i128),
    Double(f64),
}

struct Group {
    first: Row,
    states: Vec<AggregateState>,
}

impl Group {
    fn new(first: Row, expressions: &[AggregateExpr]) -> Result<Self, Error> {
        let mut states = vec![AggregateState::Empty; expressions.len()];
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
                            self.expressions.len().saturating_mul(std::mem::size_of::<AggregateState>()),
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
                    let row = self.expressions.iter().map(|expression| aggregate_value(expression, AggregateState::Empty, &[]))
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

fn accumulate_row(expressions: &[AggregateExpr], states: &mut [AggregateState], row: &Row) -> Result<(), Error> {
    for (expression, state) in expressions.iter().zip(states) {
        accumulate(expression, state, row)?;
    }
    Ok(())
}

fn accumulate(expression: &AggregateExpr, state: &mut AggregateState, row: &Row) -> Result<(), Error> {
    let number = match expression {
        AggregateExpr::GroupKey(_) => return Ok(()),
        AggregateExpr::CountAll => 1,
        AggregateExpr::Count(slot) => {
            if row.get(slot.0).ok_or(Error::InvalidRow)?.is_null() {
                return Ok(());
            }
            1
        }
        AggregateExpr::DoubleExtremum { slot, maximum } => {
            let value = match row.get(slot.0).ok_or(Error::InvalidRow)? {
                Value::Null => return Ok(()),
                Value::Float64(value) => *value,
                _ => return Err(Error::TypeMismatch),
            };
            let replace = match *state {
                AggregateState::Empty => true,
                AggregateState::Double(previous) => {
                    let order = row_data::ValueRef::Float64(value).compare(row_data::ValueRef::Float64(previous))?;
                    if *maximum { order.is_gt() } else { order.is_lt() }
                }
                _ => return Err(Error::InvalidRow),
            };
            if replace {
                *state = AggregateState::Double(value);
            }
            return Ok(());
        }
        AggregateExpr::Sum { slot, .. } => match row.get(slot.0).ok_or(Error::InvalidRow)? {
            Value::Null => return Ok(()),
            Value::Signed(value) => i128::from(*value),
            Value::Unsigned(value) => i128::from(*value),
            _ => return Err(Error::TypeMismatch),
        },
    };
    let previous = match *state {
        AggregateState::Empty => 0,
        AggregateState::Exact(value) => value,
        _ => return Err(Error::InvalidRow),
    };
    *state = AggregateState::Exact(previous.checked_add(number).ok_or(Error::IntegerDomainOutOfRange)?);
    Ok(())
}

fn aggregate_value(expression: &AggregateExpr, state: AggregateState, first: &[Value]) -> Result<Value, Error> {
    match expression {
        AggregateExpr::GroupKey(slot) => first.get(slot.0).cloned().ok_or(Error::InvalidRow),
        AggregateExpr::CountAll | AggregateExpr::Count(_) => {
            let count = match state {
                AggregateState::Empty => 0,
                AggregateState::Exact(value) => i64::try_from(value).map_err(|_| Error::IntegerDomainOutOfRange)?,
                _ => return Err(Error::InvalidRow),
            };
            Ok(Value::Signed(count))
        }
        AggregateExpr::Sum { ty, .. } => {
            let value = match state {
                AggregateState::Empty => return Ok(Value::Null),
                AggregateState::Exact(value) => value,
                _ => return Err(Error::InvalidRow),
            };
            let decimal = Decimal::parse_literal(value.to_string().as_bytes(), *ty).map_err(Error::Decimal)?;
            Ok(Value::Decimal(decimal.into()))
        }
        AggregateExpr::DoubleExtremum { .. } => match state {
            AggregateState::Empty => Ok(Value::Null),
            AggregateState::Double(value) => Ok(Value::Float64(value)),
            _ => Err(Error::InvalidRow),
        },
    }
}
