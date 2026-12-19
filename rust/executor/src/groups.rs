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
use std::cmp::Ordering;
use std::num::NonZeroUsize;

use scalar::{Error, InputSlot};
use sql_function::WindowInfo;
use sql_types::RowLayout;
use values::{NullOrder, ScalarValue};

use crate::memory::{row_bytes, MemoryBudget, Reservation};
use crate::plan::{AggregateExpr, BoundSortKey, SortKey};
use crate::state::{OperatorState, OuterBindings, RowBatch, State as InputState};
use crate::{ExecContext, MemoryLimit, ReadInterruption};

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

// DISTINCT and ROW_NUMBER only retain the last key across batch boundaries.
struct PreviousGroup<'a> {
    bound_keys: Vec<BoundSortKey<'a>>,
    previous: Option<Vec<ScalarValue>>,
    memory: Reservation<'a>,
}

impl<'a> PreviousGroup<'a> {
    fn new(keys: &[SortKey], layout: &'a RowLayout, budget: &'a MemoryBudget) -> Result<Self, Error> {
        Ok(Self {
            bound_keys: SortKey::bind_all(keys, layout)?,
            previous: None,
            memory: budget.reserve(),
        })
    }

    fn starts_group<E: From<Error> + From<MemoryLimit>>(&mut self, row: &[ScalarValue]) -> Result<bool, E> {
        if let Some(previous) = &self.previous {
            if same_group(previous, row, &self.bound_keys)? {
                return Ok(false);
            }
        }
        let key = self.previous.get_or_insert_with(|| Vec::with_capacity(self.bound_keys.len()));
        key.clear();
        for bound in &self.bound_keys {
            key.push(row.get(bound.key.slot.0).ok_or(Error::MissingInput)?.clone());
        }
        self.memory.resize(row_bytes(key))?;
        Ok(true)
    }

    fn clear(&mut self) -> Result<(), MemoryLimit> {
        self.previous = None;
        self.memory.resize(0)
    }
}

pub(super) struct DistinctState<'a, E> {
    input: InputState<'a, E>,
    group: PreviousGroup<'a>,
}

impl<'a, E: From<Error>> DistinctState<'a, E> {
    pub(super) fn new(
        input: InputState<'a, E>,
        keys: &[SortKey],
        layout: &'a RowLayout,
        budget: &'a MemoryBudget,
    ) -> Result<Self, E> {
        Ok(Self { input, group: PreviousGroup::new(keys, layout, budget)? })
    }
}

impl<E: From<Error> + From<MemoryLimit>> OperatorState<E> for DistinctState<'_, E> {
    fn next_batch(&mut self, output: &mut RowBatch, outer: OuterBindings<'_>) -> Result<(), E> {
        loop {
            self.input.next_batch(output, outer)?;
            if output.is_empty() {
                self.group.clear()?;
                return Ok(());
            }
            let rows = output.rows_mut();
            let mut kept = 0;
            for index in 0..rows.len() {
                if self.group.starts_group::<E>(&rows[index])? {
                    rows.swap(kept, index);
                    kept += 1;
                }
            }
            output.truncate(kept);
            if kept > 0 {
                return Ok(());
            }
        }
    }

    fn rescan(&mut self) -> Result<(), E> {
        self.group.clear()?;
        self.input.rescan()
    }
}

pub(super) struct RowNumberState<'a, E> {
    input: InputState<'a, E>,
    partition: PreviousGroup<'a>,
    output: InputSlot,
    function: WindowInfo,
    number: i64,
}

impl<'a, E: From<Error>> RowNumberState<'a, E> {
    pub(super) fn new(
        input: InputState<'a, E>,
        partition: &[SortKey],
        layout: &'a RowLayout,
        output: InputSlot,
        function: WindowInfo,
        budget: &'a MemoryBudget,
    ) -> Result<Self, E> {
        Ok(Self {
            input,
            partition: PreviousGroup::new(partition, layout, budget)?,
            output,
            function,
            number: 0,
        })
    }
}

impl<E: From<Error> + From<MemoryLimit>> OperatorState<E> for RowNumberState<'_, E> {
    fn next_batch(&mut self, output: &mut RowBatch, outer: OuterBindings<'_>) -> Result<(), E> {
        self.input.next_batch(output, outer)?;
        if output.is_empty() {
            self.partition.clear()?;
        }
        for row in output.rows_mut() {
            if !self.partition.bound_keys.is_empty() && self.partition.starts_group::<E>(row)? {
                self.number = 0;
            }
            self.number = self.number
                .checked_add(1)
                .ok_or(Error::IntegerDomainOutOfRange)?;
            *row.get_mut(self.output.0).ok_or(Error::MissingInput)? =
                self.function.invoke(self.number).map_err(Error::from)?;
        }
        Ok(())
    }

    fn rescan(&mut self) -> Result<(), E> {
        self.partition.clear()?;
        self.number = 0;
        self.input.rescan()
    }
}

mod array;

#[derive(Default)]
enum State {
    #[default]
    Empty,
    Call(sql_function::AggregateState),
    Extremum(ScalarValue),
    Array(array::ArrayState),
    Text(Vec<u8>),
}

struct Group {
    key: Vec<ScalarValue>,
    states: Vec<State>,
}

impl Group {
    fn new(row: &[ScalarValue], keys: &[SortKey], expressions: &[AggregateExpr]) -> Result<Self, Error> {
        let key = group_keys(row, keys)?;
        Ok(Self {
            key,
            states: expressions.iter().map(|expr| match expr {
                AggregateExpr::Call(call) => State::Call(call.initial()),
                _ => State::Empty,
            }).collect(),
        })
    }

    fn bytes(&self) -> usize {
        row_bytes(&self.key).saturating_add(
            self.states
                .capacity()
                .saturating_mul(size_of::<State>()),
        )
    }

    fn accumulate<E: From<Error> + From<MemoryLimit>>(
        &mut self,
        row: &[ScalarValue],
        expressions: &[AggregateExpr],
        layout: &RowLayout,
        memory: &mut Reservation<'_>,
    ) -> Result<(), E> {
        for (expr, state) in expressions.iter().zip(&mut self.states) {
            match expr {
                AggregateExpr::Extremum{slot,maximum}=>{
                    let value=row.get(slot.0).ok_or(Error::InvalidRow)?;
                    if value.is_null(){continue;}
                    if let State::Extremum(prev)=state {
                        let ty=&layout.column(slot.0).ok_or(Error::InvalidRow)?.sql_type;
                        let order=value.view(ty).and_then(|v|v.compare(prev.view(ty)?)).map_err(Error::from)?;
                        if !(if *maximum {order.is_gt()}else{order.is_lt()}) {continue;}
                        memory.release(prev.retained_payload_bytes());
                    }
                    memory.grow(value.retained_payload_bytes())?;
                    *state=State::Extremum(value.clone());continue;
                }
                AggregateExpr::ArrayAgg { slot, element, order } => {
                    let value = row.get(slot.0).ok_or(Error::InvalidRow)?;
                    let item = (!value.is_null()).then(|| scalar::postgres_text(value, *element)).transpose()?;
                    if matches!(state, State::Empty) {
                        *state = State::Array(array::ArrayState::default());
                    }
                    let State::Array(array) = state else { return Err(Error::InvalidProgram.into()) };
                    array.push::<E>(item, row, order, memory)?;
                    continue;
                }
                AggregateExpr::StringAgg{slot,delimiter}=>{
                    let Some(bytes)=row.get(slot.0).ok_or(Error::InvalidRow)?.as_bytes().map_err(Error::from)? else{continue};
                    memory.grow(bytes.len())?;
                    match state {
                      State::Empty=>*state=State::Text(bytes.to_vec()),
                      State::Text(dst)=>{
                        if let Some(separator)=row.get(delimiter.0).ok_or(Error::InvalidRow)?.as_bytes().map_err(Error::from)? {memory.grow(separator.len())?;dst.extend_from_slice(separator);}
                        dst.extend_from_slice(bytes);
                      }
                      _=>return Err(Error::InvalidProgram.into()),
                    }continue;
                }
                AggregateExpr::GroupKey(_) => continue,
                AggregateExpr::Call(call) => {
                    let State::Call(current) = state else { return Err(Error::InvalidProgram.into()) };
                    *current = call.advance(*current, row)?;
                }
            }
        }
        Ok(())
    }

    fn finish<E: From<Error>>(
        mut self,
        keys: &[SortKey],
        expressions: &[AggregateExpr],
        layout: &RowLayout,
        check: &dyn Fn() -> Result<(), E>,
    ) -> Result<Vec<ScalarValue>, E> {
        for (expr, state) in expressions.iter().zip(&mut self.states) {
            if let (AggregateExpr::ArrayAgg { order, .. }, State::Array(array)) = (expr, state) {
                array.sort(order, layout, check)?;
            }
        }
        Ok(self.emit(keys, expressions)?)
    }

    fn emit(self, keys: &[SortKey], expressions: &[AggregateExpr]) -> Result<Vec<ScalarValue>, Error> {
        let mut row = Vec::with_capacity(expressions.len());
        for (expr, state) in expressions.iter().zip(self.states) {
            let state=match state {
                State::Call(current)=>Some(current),State::Empty=>None,
                State::Extremum(value)=>{row.push(value);continue;},
                State::Array(array) => { row.push(scalar::text_array(array.items)); continue; }
                State::Text(bytes)=>{row.push(ScalarValue::binary(bytes.into()));continue;},
            };
            let value = match expr {
                AggregateExpr::ArrayAgg{..}|AggregateExpr::StringAgg{..}|AggregateExpr::Extremum{..}=>ScalarValue::NULL,
                // Reuse the comparison key, including repeated or reordered projections.
                AggregateExpr::GroupKey(input) => {
                    let index = keys
                        .iter()
                        .position(|key| key.slot == *input)
                        .ok_or(Error::InvalidRow)?;
                    self.key[index].clone()
                }
                AggregateExpr::Call(call) => call.finish(state.ok_or(Error::InvalidProgram)?)?,
            };
            row.push(value);
        }
        Ok(row)
    }
}

pub(super) struct AggregateState<'a, E> {
    input: InputState<'a, E>,
    keys: &'a [SortKey],
    bound_keys: Vec<BoundSortKey<'a>>,
    layout: &'a RowLayout,
    expressions: &'a [AggregateExpr],
    control: ExecContext<'a>,
    memory: Reservation<'a>,
    pending: RowBatch,
    position: usize,
    group: Option<Group>,
    end: bool,
}

impl<'a, E: From<Error> + From<MemoryLimit> + From<ReadInterruption>> AggregateState<'a, E> {
    pub(super) fn new(
        input: InputState<'a, E>,
        keys: &'a [SortKey],
        layout: &'a RowLayout,
        expressions: &'a [AggregateExpr],
        control: ExecContext<'a>,
        budget: &'a MemoryBudget,
    ) -> Result<Self, E> {
        Ok(Self {
            input,
            keys,
            bound_keys: SortKey::bind_all(keys, layout)?,
            layout,
            expressions,
            control,
            memory: budget.reserve(),
            pending: RowBatch::new(NonZeroUsize::MIN),
            position: 0,
            group: None,
            end: false,
        })
    }

    fn finish_group(&mut self, output: &mut RowBatch) -> Result<(), E> {
        if let Some(group) = self.group.take() {
            output.push(group.finish(self.keys, self.expressions, self.layout, &|| {
                self.control.check().map_err(E::from)
            })?);
            self.memory.resize(0)?;
        }
        Ok(())
    }
}

impl<E: From<Error> + From<MemoryLimit> + From<ReadInterruption>> OperatorState<E> for AggregateState<'_, E> {
    fn next_batch(&mut self, output: &mut RowBatch, outer: OuterBindings<'_>) -> Result<(), E> {
        while !self.end && output.len() < output.required_rows().get() {
            if self.position == self.pending.len() {
                self.control.check()?;
                self.pending.set_required_rows(output.required_rows());
                self.input.next_batch(&mut self.pending, outer)?;
                self.position = 0;
                if self.pending.is_empty() {
                    self.end = true;
                    // A global aggregate produces its initial result even on empty input.
                    if self.group.is_none() && self.keys.is_empty() {
                        self.group = Some(Group::new(&[], self.keys, self.expressions)?);
                    }
                    return self.finish_group(output);
                }
            }
            let row = std::mem::take(&mut self.pending.rows_mut()[self.position]);
            self.position += 1;
            let same = match &self.group {
                Some(group) => same_group(&group.key, &row, &self.bound_keys)?,
                None => false,
            };
            if !same {
                let next = Group::new(&row, self.keys, self.expressions)?;
                self.finish_group(output)?;
                self.memory.resize(next.bytes())?;
                self.group = Some(next);
            }
            // The first row of the next group is already consumed even if output is full.
            self.group.as_mut().unwrap().accumulate::<E>(
                &row, self.expressions, self.layout, &mut self.memory,
            )?;
        }
        Ok(())
    }

    fn rescan(&mut self) -> Result<(), E> {
        self.pending.truncate(0);
        self.position = 0;
        self.group = None;
        self.end = false;
        self.memory.resize(0)?;
        self.input.rescan()
    }
}

#[test]
fn integer_sum_uses_the_bound_integer_or_numeric_result() {
    let input = [
        vec![ScalarValue::integer(2), ScalarValue::bigint(i64::MAX)],
        vec![ScalarValue::integer(3), ScalarValue::bigint(1)],
    ];
    use crate::plan::AggregateCall;
    use sql_types::Oid;
    let numeric = Oid::NUMERIC.sql_type();
    let call = |slot, transition| {
        AggregateExpr::Call(AggregateCall::fixture(transition, Some(InputSlot(slot)), None).unwrap())
    };
    let expressions = [
        call(0, sql_types::postgres::builtins::procedure::INT4_SUM),
        call(1, sql_types::postgres::builtins::procedure::INT8_AVG_ACCUM),
    ];
    let layout = RowLayout::new(vec![
        sql_types::ColumnDesc::new(Oid::INT4.sql_type(), false),
        sql_types::ColumnDesc::new(Oid::INT8.sql_type(), false),
    ]);
    let budget = MemoryBudget::new(usize::MAX, None);
    let mut memory = budget.reserve();
    let mut all_null = Group::new(&[], &[], &expressions).unwrap();
    all_null
        .accumulate::<error::Error>(&[ScalarValue::NULL, ScalarValue::NULL], &expressions, &layout, &mut memory)
        .unwrap();
    assert_eq!(
        all_null.emit(&[], &expressions).unwrap(),
        [ScalarValue::NULL, ScalarValue::NULL]
    );
    let mut group = Group::new(&input[0], &[], &expressions).unwrap();
    for row in &input {
        group.accumulate::<error::Error>(row, &expressions, &layout, &mut memory).unwrap();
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
fn each_group_applies_its_own_seed_and_skips_null_inputs() {
    use crate::plan::AggregateCall;
    use sql_types::postgres::builtins::procedure::*;

    let slot = Some(InputSlot(0));
    let call = |transition, input| {
        AggregateExpr::Call(AggregateCall::fixture(transition, input, Some(10)).unwrap())
    };
    let expressions = [
        call(INT8INC, None),
        call(INT8INC_ANY, slot),
        call(INT8DEC, None),
        call(INT8DEC_ANY, slot),
        call(INT4_SUM, slot),
    ];
    let mut group = Group::new(&[], &[], &expressions).unwrap();
    let layout = RowLayout::new(vec![sql_types::ColumnDesc::new(sql_types::Oid::INT4.sql_type(), true)]);
    let budget = MemoryBudget::new(usize::MAX, None);
    let mut memory = budget.reserve();
    group.accumulate::<error::Error>(&[ScalarValue::NULL], &expressions, &layout, &mut memory).unwrap();
    group
        .accumulate::<error::Error>(&[ScalarValue::integer(3)], &expressions, &layout, &mut memory)
        .unwrap();
    assert_eq!(
        group.emit(&[], &expressions).unwrap(),
        [12, 11, 8, 9, 13].map(ScalarValue::bigint)
    );
    let empty = Group::new(&[], &[], &expressions).unwrap();
    assert_eq!(
        empty.emit(&[], &expressions).unwrap(),
        vec![ScalarValue::bigint(10); 5]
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
