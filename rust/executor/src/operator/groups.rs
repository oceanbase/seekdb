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
mod tuple_hash;
mod partial;
mod ordered_set;
pub(super) mod run_condition;

use sql_types::{Oid, RowLayout};
use crate::operator::query::{Pull, Run};
use crate::operator::memory::{row_bytes, MemoryBudget};
use physical_plan::{AggregateExpr, BoundSortKey, SortKey};
use crate::operator::MemoryLimit;
use values::{Decimal, NullOrder, ScalarValue};
use physical_expr::{Error, InputSlot};
use std::cmp::Ordering;

/// Attach the live descriptor to named record keys once per execution.
/// This comparison layout is private to the operator. The output still
/// carries the original named type, including its catalog identity.
pub(super) fn comparison_layout<'a, 'k>(
    layout: &'a RowLayout,
    keys: impl IntoIterator<Item = &'k SortKey>,
    eval: physical_expr::EvalContext<'_>,
) -> Result<std::borrow::Cow<'a, RowLayout>, Error> {
    let mut columns = None;
    for key in keys {
        let ty = &layout.column(key.slot.0).ok_or(Error::MissingInput)?.sql_type;
        if ty.is_composite() {
            let fields = eval.functions.services.composite_types(ty.oid())?;
            let descriptor = sql_types::SqlType::anonymous_record(
                fields.into_iter().map(|field| (String::new(), field)).collect(),
            ).ok_or(Error::TypeMismatch)?;
            columns.get_or_insert_with(|| layout.columns().to_vec())[key.slot.0].sql_type = descriptor;
        }
    }
    Ok(match columns {
        Some(columns) => std::borrow::Cow::Owned(RowLayout::new(columns)),
        None => std::borrow::Cow::Borrowed(layout),
    })
}

pub(super) fn same_group(
    previous: &[ScalarValue],
    row: &[ScalarValue],
    keys: &[BoundSortKey<'_>],
) -> Result<bool, Error> {
    for (value, &BoundSortKey { key, declaration }) in previous.iter().zip(keys) {
        let slot = key.slot.0;
        let next = row.get(slot).ok_or(Error::MissingInput)?.view(declaration)?;
        if physical_expr::compare_for_ordering(value.view(declaration)?, next, NullOrder::First)? != Ordering::Equal {
            return Ok(false);
        }
    }
    Ok(true)
}

pub(super) fn group_keys(row: &[ScalarValue], keys: &[SortKey]) -> Result<Vec<ScalarValue>, Error> {
    keys.iter()
        .map(|key| row.get(key.slot.0).cloned().ok_or(Error::MissingInput))
        .collect()
}

mod stream;
pub(super) use stream::GroupStream;

pub(super) fn distinct<E: From<Error> + From<MemoryLimit>>(
    child: &mut Pull<'_, E>,
    keys: &[SortKey],
    layout: &RowLayout,
    budget: &MemoryBudget,
    run: &mut Run<'_, E>,
) -> Result<(), E> {
    let mut state = Distinct::new(budget);
    run(&mut |max| state.next(child, keys, layout, max))
}

pub(super) struct Distinct {
    previous: Option<Vec<ScalarValue>>,
    memory: crate::Reservation,
}

impl Distinct {
    pub(super) fn new(budget: &MemoryBudget) -> Self {
        Self { previous: None, memory: budget.reserve() }
    }

    pub(super) fn next<E: From<Error> + From<MemoryLimit>>(
        &mut self,
        child: &mut Pull<'_, E>,
        keys: &[SortKey],
        layout: &RowLayout,
        max: std::num::NonZeroUsize,
    ) -> crate::operator::query::Batch<E> {
        let bound_keys = SortKey::bind_all(keys, layout)?;
        loop {
            let Some(rows) = child(max)? else {
                return Ok(None);
            };
            let mut keep = Vec::new();
            for row in rows {
                if let Some(prior) = &self.previous {
                    if same_group(prior, &row, &bound_keys)? {
                        continue;
                    }
                }
                let key = group_keys(&row, keys)?;
                self.memory.resize(row_bytes(&key))?;
                self.previous = Some(key);
                keep.push(row);
            }
            if !keep.is_empty() {
                return Ok(Some(keep));
            }
        }
    }
}

mod window;
pub(super) use window::WindowStream;

// Kept across successive pulls, including suspended cursor fetches.
pub(super) struct StreamingRows {
    number: i64,
    stopped: bool,
    prior: Vec<ScalarValue>,
    retained: crate::operator::Reservation,
    previous: Option<Vec<ScalarValue>>,
    memory: crate::operator::Reservation,
}

impl StreamingRows {
    pub(super) fn new(width: usize, budget: &MemoryBudget) -> Result<Self, MemoryLimit> {
        let prior = vec![ScalarValue::NULL; width];
        let mut retained = budget.reserve();
        retained.resize(row_bytes(&prior))?;
        Ok(Self { number: 0, stopped: false, prior, retained, previous: None, memory: budget.reserve() })
    }

    pub(super) fn next<E: From<Error> + From<MemoryLimit>>(
        &mut self,
        child: &mut Pull<'_, E>,
        keys: &[SortKey],
        layout: &RowLayout,
        outputs: &[(InputSlot, physical_plan::WindowValue)],
        pass: &[physical_plan::WindowCondition],
        max: std::num::NonZeroUsize,
    ) -> crate::operator::query::Batch<E> {
        use physical_plan::WindowValue;
        let bound_keys = SortKey::bind_all(keys, layout)?;
        let Self { number, stopped, prior, retained, previous, memory } = self;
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
                *previous = Some(key);
                *number = 0;
                *stopped = false;
                prior.fill(ScalarValue::NULL);
            }
            if *stopped {
                for c in pass {
                    *row.get_mut(c.slot.0).ok_or(Error::MissingInput)? = ScalarValue::NULL;
                }
                continue;
            }
            *number = number
                .checked_add(1)
                .ok_or(Error::IntegerDomainOutOfRange)?;
            for ((output, operation), previous_value) in outputs.iter().zip(prior.iter_mut()) {
                let value = match operation {
                    WindowValue::RowNumber => ScalarValue::bigint(*number),
                    WindowValue::Lag(source) => {
                        let current = row.get(source.0).ok_or(Error::MissingInput)?;
                        std::mem::replace(previous_value, current.clone())
                    }
                    _ => return Err(Error::InvalidProgram.into()),
                };
                *row.get_mut(output.0).ok_or(Error::MissingInput)? = value;
            }
            *stopped = !run_condition::accepts(row, pass)?;
            retained.resize(row_bytes(prior))?;
        }
        Ok(Some(rows))
    }
}

mod call;
mod transition;
mod array;
mod json;

#[derive(Default)]
enum State {
    Call(call::Accumulator),
    User(transition::Accumulator),
    Ordered(transition::Ordered),
    #[default]
    Empty,
    Number(i128),
    DistinctCount { last: ScalarValue, count: i64 },
    Value(ScalarValue),
    NumericSum(ScalarValue),
    Array { array: array::ArrayState, last: Option<ScalarValue> },
    Json { data: Box<json::Accumulator>, last: Option<ScalarValue> },
    Text(Vec<u8>),
}

// Group and window state only depend on scalar evaluation and memory.
// The calling operator handles the reader and its cancellation callback.
enum GroupError {
    Scalar(Error),
    Memory(MemoryLimit),
}

impl From<Error> for GroupError {
    fn from(error: Error) -> Self { Self::Scalar(error) }
}

impl From<MemoryLimit> for GroupError {
    fn from(limit: MemoryLimit) -> Self { Self::Memory(limit) }
}

impl GroupError {
    fn into_operator<E: From<Error> + From<MemoryLimit>>(self) -> E {
        match self {
            Self::Scalar(error) => error.into(),
            Self::Memory(limit) => limit.into(),
        }
    }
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
            states: std::iter::repeat_with(State::default).take(expressions.len()).collect(),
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
        eval: physical_expr::EvalContext<'_>,
        memory: &mut crate::operator::memory::Reservation,
    ) -> Result<(), E> {
        self.advance_except(row, expressions, layout, eval, memory, &[])
            .map_err(GroupError::into_operator)
    }

    fn advance_except(
        &mut self,
        row: &[ScalarValue],
        expressions: &[AggregateExpr],
        layout: &RowLayout,
        eval: physical_expr::EvalContext<'_>,
        memory: &mut crate::operator::memory::Reservation,
        retained: &[bool],
    ) -> Result<(), GroupError> {
        for (index,(expr, state)) in expressions.iter().zip(&mut self.states).enumerate() {
            if retained.get(index) == Some(&true) {continue;}
            let value = match expr {
                AggregateExpr::SharedFinal { .. } => continue,
                AggregateExpr::OrderedSet(call) => {
                    if let Some(test) = call.filter {
                        if row.get(test.0).ok_or(Error::InvalidRow)?.truth().map_err(Error::from)? != values::Truth::True {
                            continue;
                        }
                    }
                    let tuple = row.get(call.start.0..call.start.0 + call.order.len()).ok_or(Error::InvalidRow)?;
                    if !call.kind.hypothetical() && tuple[0].is_null() { continue; }
                    if matches!(state, State::Empty) { *state = State::Ordered(transition::Ordered::default()); }
                    let State::Ordered(buffer) = state else { return Err(Error::InvalidProgram.into()) };
                    buffer.store(tuple, memory)?;
                    continue;
                }
                AggregateExpr::Ordered {start, filter, layout, ..} => {
                    if let Some(test) = filter {
                        if row.get(test.0).ok_or(Error::InvalidRow)?.truth().map_err(Error::from)? != values::Truth::True {
                            continue;
                        }
                    }
                    if matches!(state, State::Empty) {
                        *state = State::Ordered(transition::Ordered::default());
                    }
                    let State::Ordered(buffer) = state else {return Err(Error::InvalidProgram.into())};
                    let tuple = row.get(start.0..start.0 + layout.len()).ok_or(Error::InvalidRow)?;
                    buffer.store(tuple, memory)?;
                    continue;
                }
                AggregateExpr::User { program, slot, filter, order, presorted, distinct } => {
                    if !order.is_empty() && !presorted {
                        if matches!(state, State::Empty) {
                            *state = State::Ordered(transition::Ordered::default());
                        }
                        let State::Ordered(buffer) = state else {return Err(Error::InvalidProgram.into())};
                        buffer.push(program, row, *slot, *filter, order, memory)?;
                        continue;
                    }
                    let mut acc = match std::mem::take(state) {
                        State::Empty => transition::Accumulator::new(program),
                        State::User(acc) => {memory.release(acc.bytes()); acc}
                        _ => return Err(Error::InvalidProgram.into()),
                    };
                    if *presorted && *distinct {
                        acc.advance_distinct(program, row, *slot, *filter, order, layout, eval)?;
                    } else {
                        acc.advance(program,row,*slot,*filter,eval)?;
                    }
                    memory.grow(acc.bytes())?;
                    *state = State::User(acc);
                    continue;
                }
                AggregateExpr::Dependent(slot) => {
                    if matches!(state, State::Empty) {
                        let value = row.get(slot.0).ok_or(Error::MissingInput)?;
                        memory.grow(value.retained_payload_bytes())?;
                        *state = State::Value(value.clone());
                    }
                    continue;
                }
                AggregateExpr::Extremum{slot,maximum}=>{
                    let value=row.get(slot.0).ok_or(Error::InvalidRow)?;
                    if value.is_null(){continue;}
                    if let State::Value(prev)=state {
                        let ty=&layout.column(slot.0).ok_or(Error::InvalidRow)?.sql_type;
                        let order = physical_expr::compare_for_ordering(value.view(ty).map_err(Error::from)?,
                            prev.view(ty).map_err(Error::from)?, values::NullOrder::Last)?;
                        if !(if *maximum {order.is_gt()}else{order.is_lt()}) {continue;}
                        memory.release(prev.retained_payload_bytes());
                    }
                    memory.grow(value.retained_payload_bytes())?;
                    *state=State::Value(value.clone());continue;
                }
                AggregateExpr::JsonAgg { slot, filter, distinct, .. }
                | AggregateExpr::ArrayAgg { slot, filter, distinct, .. } => {
                    if let Some(test) = filter {
                        let accepted = row.get(test.0).ok_or(Error::InvalidRow)?.truth().map_err(Error::from)?;
                        if accepted != values::Truth::True { continue; }
                    }
                    let value = row.get(slot.0).ok_or(Error::InvalidRow)?;
                    let ty = &layout.column(slot.0).ok_or(Error::InvalidRow)?.sql_type;
                    if matches!(state, State::Empty) {
                        *state = match expr {
                            AggregateExpr::JsonAgg { .. } => State::Json { data: Box::default(), last: None },
                            _ => State::Array { array: Default::default(), last: None },
                        };
                    }
                    if *distinct && !matches!(expr, AggregateExpr::ArrayAgg {order,..} if !order.is_empty()) {
                        if let (AggregateExpr::JsonAgg { key: Some(key), .. }, State::Json { data, last }) = (expr, &mut *state) {
                            let current = row.get(key.0).ok_or(Error::InvalidRow)?;
                            let ty = &layout.column(key.0).ok_or(Error::InvalidRow)?.sql_type;
                            if let Some(previous) = data.last_key.as_ref() {
                                if physical_expr::compare_for_ordering(current.view(ty).map_err(Error::from)?,
                                    previous.view(ty).map_err(Error::from)?, NullOrder::Last)? != Ordering::Equal {
                                    if let Some(v) = last.take() { memory.release(v.retained_payload_bytes()); }
                                }
                                memory.release(previous.retained_payload_bytes());
                            }
                            memory.grow(current.retained_payload_bytes())?;
                            data.last_key = Some(current.clone());
                        }
                        // Compare in the original SQL type, before converting SQL
                        // NULL and a JSON null into the same JSON representation.
                        let last = match state {
                            State::Array { last, .. } | State::Json { last, .. } => last,
                            _ => return Err(Error::InvalidProgram.into()),
                        };
                        if let Some(previous) = last {
                            let order = physical_expr::compare_for_ordering(
                                value.view(ty).map_err(Error::from)?,
                                previous.view(ty).map_err(Error::from)?,
                                NullOrder::Last,
                            )?;
                            if order == Ordering::Equal { continue; }
                            memory.release(previous.retained_payload_bytes());
                        }
                        memory.grow(value.retained_payload_bytes())?;
                        *last = Some(value.clone());
                    }
                    if let State::Json { data, .. } = state {
                        data.push(expr, row, layout, eval, memory)?;
                        continue;
                    }
                    let State::Array { array, .. } = state else { return Err(Error::InvalidProgram.into()) };
                    let AggregateExpr::ArrayAgg { element, order, .. } = expr else { return Err(Error::InvalidProgram.into()) };
                    let item = (!value.is_null()).then(|| physical_expr::array_item_text(value, *element)).transpose()?;
                    array.push(item, row, order, memory)?;
                    continue;
                }
                AggregateExpr::PartialString { .. } | AggregateExpr::PartialArray { .. }
                | AggregateExpr::CombineString(_) | AggregateExpr::CombineArray { .. } => {
                    partial::advance(expr, state, row, memory)?;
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
                AggregateExpr::GroupKey(_) | AggregateExpr::Grouping(_) => continue,
                AggregateExpr::CountDistinct(slot) => {
                    let value = row.get(slot.0).ok_or(Error::MissingInput)?;
                    if value.is_null() { continue; }
                    let previous = match state {
                        State::Empty => 0,
                        State::DistinctCount { last, count } => {
                            let ty = &layout.column(slot.0).ok_or(Error::InvalidRow)?.sql_type;
                            let order = physical_expr::compare_for_ordering(
                                value.view(ty).map_err(Error::from)?,
                                last.view(ty).map_err(Error::from)?,
                                NullOrder::Last,
                            )?;
                            if order == Ordering::Equal { continue; }
                            memory.release(last.retained_payload_bytes());
                            *count
                        }
                        _ => return Err(Error::InvalidProgram.into()),
                    };
                    memory.grow(value.retained_payload_bytes())?;
                    *state = State::DistinctCount {
                        last: value.clone(),
                        count: previous.checked_add(1).ok_or(Error::IntegerDomainOutOfRange)?,
                    };
                    continue;
                }
                AggregateExpr::Call(call) => {
                    if matches!(state, State::Empty) {
                        *state = State::Call(call::Accumulator::new(call));
                    }
                    let State::Call(accumulator) = state else { return Err(Error::InvalidProgram.into()) };
                    accumulator.advance(call, row, &eval.functions, memory)?;
                    continue;
                }
                AggregateExpr::CountAll => 1,
                AggregateExpr::Count(slot) => {
                    if row.get(slot.0).ok_or(Error::MissingInput)?.is_null() {
                        continue;
                    }
                    1
                }
                AggregateExpr::NumericSum(slot) => {
                    let input = row.get(slot.0).ok_or(Error::MissingInput)?;
                    let Some(value) = input.as_decimal().map_err(Error::from)? else {
                        continue;
                    };
                    let next = match state {
                        State::Empty => input.clone(),
                        State::NumericSum(prior) => {
                            let sum = prior.as_decimal().map_err(Error::from)?.ok_or(Error::InvalidProgram)?;
                            let next = sum.add(value, &Oid::NUMERIC.sql_type()).map_err(Error::Decimal)?;
                            memory.release(prior.retained_payload_bytes());
                            ScalarValue::decimal(next).map_err(Error::from)?
                        }
                        _ => return Err(Error::InvalidProgram.into()),
                    };
                    memory.grow(next.retained_payload_bytes())?;
                    *state = State::NumericSum(next);
                    continue;
                }
                AggregateExpr::Sum { slot, .. } => {
                    let Some(value) = row.get(slot.0).ok_or(Error::MissingInput)?.as_i64().map_err(Error::from)? else {
                        continue;
                    };
                    i128::from(value)
                }
            };
            let sum=match *state {State::Empty=>0,State::Number(n)=>n,_=>return Err(Error::InvalidProgram.into())};
            *state=State::Number(sum.checked_add(value).ok_or(Error::IntegerDomainOutOfRange)?);
        }
        Ok(())
    }

    fn finish<E: From<Error> + From<MemoryLimit>>(
        mut self,
        memory: &mut crate::operator::memory::Reservation,
        params: &[ScalarValue],
        eval: physical_expr::EvalContext<'_>,
        keys: &[SortKey],
        expressions: &[AggregateExpr],
        layout: &RowLayout,
        check: &dyn Fn() -> Result<(), E>,
    ) -> Result<Vec<ScalarValue>, E> {
        for (expr, state) in expressions.iter().zip(&mut self.states) {
            if let AggregateExpr::OrderedSet(call) = expr {
                let data = match std::mem::take(state) {
                    State::Empty => transition::Ordered::default(),
                    State::Ordered(data) => data,
                    _ => return Err(Error::InvalidProgram.into()),
                };
                let direct_inputs = call.group_slots.iter()
                    .map(|&slot| group_value(keys, &self.key, slot))
                    .collect::<Result<Vec<_>, _>>()?;
                *state = State::Value(ordered_set::finish(
                    call, data, &direct_inputs, layout, params, eval, memory, check,
                )?);
            }
            if let (AggregateExpr::ArrayAgg { order, distinct, .. }, State::Array { array, .. }) = (expr, &mut *state) {
                array.sort(order, *distinct, layout, check)?;
            }
            if let AggregateExpr::Ordered {call, start, keys, distinct, presorted, layout: tuple, ..} = expr {
                if let State::Ordered(buffer) = state {
                    let calls = std::slice::from_ref(call.as_ref());
                    let mut group = Group::new(&[], &[], calls)?;
                    buffer.visit(*start, keys, *distinct, *presorted, layout, memory, check, |values, memory| {
                        group.accumulate(values, calls, tuple, eval, memory)
                    })?;
                    *state = group.states.pop().ok_or(Error::InvalidProgram)?;
                }
            }
            if let AggregateExpr::User { program, slot, order, distinct, .. } = expr {
                if let State::Ordered(buffer) = state {
                    *state = State::User(buffer.run(program, *slot, order, *distinct, layout, eval, memory, check)?);
                }
            }
        }
        Ok(self.emit_with_context(keys, expressions,Some(eval))?)
    }

    /// Read the cumulative frame without consuming its transition values.
    fn window_result(&self, expressions: &[AggregateExpr], eval: physical_expr::EvalContext<'_>) -> Result<Vec<ScalarValue>, Error> {
        expressions.iter().zip(&self.states).map(|(expr, state)| match state {
            State::User(state) => {
                let AggregateExpr::User {program,..} = expr else {return Err(Error::InvalidProgram)};
                state.finish(program,eval)
            }
            State::Empty if matches!(expr,AggregateExpr::User{..}) => {
                let AggregateExpr::User {program,..} = expr else {return Err(Error::InvalidProgram)};
                transition::Accumulator::new(program).finish(program,eval)
            }
            State::Call(accumulator) => {
                let AggregateExpr::Call(call) = expr else { return Err(Error::InvalidProgram); };
                accumulator.clone().finish(call)
            }
            State::Json { data, .. } => data.finish(expr),
            State::Array { array, .. } => {
                let AggregateExpr::ArrayAgg { element, .. } = expr else { return Err(Error::InvalidProgram) };
                physical_expr::collect_array(array.items.clone(), *element)
            }
            State::Text(bytes) => Ok(ScalarValue::binary(bytes.clone().into())),
            State::NumericSum(value) | State::Value(value) => Ok(value.clone()),
            State::Number(n) => number_result(expr, Some(*n)),
            State::Empty if matches!(expr, AggregateExpr::Count(_) | AggregateExpr::CountAll) =>
                Ok(ScalarValue::bigint(0)),
            State::Empty => Ok(ScalarValue::NULL),
            _ => Err(Error::InvalidProgram),
        }).collect()
    }

    fn emit(self, keys: &[SortKey], expressions: &[AggregateExpr]) -> Result<Vec<ScalarValue>, Error> {
        self.emit_with_context(keys,expressions,None)
    }

    fn emit_with_context(mut self, keys: &[SortKey], expressions:&[AggregateExpr], eval:Option<physical_expr::EvalContext<'_>>)->Result<Vec<ScalarValue>,Error> {
        let mut row = Vec::with_capacity(expressions.len());
        for (index, expr) in expressions.iter().enumerate() {
            let expr = match expr {
                AggregateExpr::Ordered {call, ..} => call.as_ref(),
                other => other,
            };
            let user = match expr {
                AggregateExpr::User { program, .. } => Some((index, program)),
                AggregateExpr::SharedFinal { source, program } if *source < index => Some((*source, program)),
                _ => None,
            };
            if let Some((source, program)) = user {
                let eval = eval.ok_or(Error::InvalidProgram)?;
                let value = match self.states.get(source) {
                    Some(State::User(acc)) => acc.finish(program, eval)?,
                    Some(State::Empty) => transition::Accumulator::new(program).finish(program, eval)?,
                    _ => return Err(Error::InvalidProgram),
                };
                row.push(value);
                continue;
            }
            let state = std::mem::take(self.states.get_mut(index).ok_or(Error::InvalidProgram)?);
            if let AggregateExpr::Call(call) = expr {
                let accumulator = match state {
                    State::Empty => call::Accumulator::new(call),
                    State::Call(accumulator) => accumulator,
                    _ => return Err(Error::InvalidProgram),
                };
                row.push(accumulator.finish(call)?);
                continue;
            }
            let state=match state {
                State::Call(_) | State::User(_) | State::Ordered(_) => return Err(Error::InvalidProgram),
                State::DistinctCount { count, .. } => Some(i128::from(count)),
                State::Number(n)=>Some(n),State::Empty=>None,
                State::Value(value) | State::NumericSum(value) => { row.push(value); continue; },
                State::Json { data, .. } => {
                    row.push(data.finish(expr)?);
                    continue;
                }
                State::Array { array, .. } => {
                    let (AggregateExpr::ArrayAgg { element, .. } | AggregateExpr::CombineArray { element, .. }) = expr
                        else { return Err(Error::InvalidProgram) };
                    row.push(physical_expr::collect_array(array.items, *element)?);
                    continue;
                }
                State::Text(bytes)=>{row.push(ScalarValue::binary(bytes.into()));continue;},
            };
            let value = match expr {
                AggregateExpr::Call(_) | AggregateExpr::OrderedSet(_) | AggregateExpr::SharedFinal {..} | AggregateExpr::User {..} => return Err(Error::InvalidProgram),
                AggregateExpr::PartialString { .. } | AggregateExpr::PartialArray { .. }
                | AggregateExpr::CombineString(_) | AggregateExpr::CombineArray { .. }
                | AggregateExpr::NumericSum(_) | AggregateExpr::JsonAgg { .. }|AggregateExpr::ArrayAgg{..}|AggregateExpr::StringAgg{..}|AggregateExpr::Extremum{..}=>ScalarValue::NULL,
                AggregateExpr::Dependent(_) => return Err(Error::InvalidProgram),
                AggregateExpr::GroupKey(input) => group_value(keys, &self.key, *input)?,
                AggregateExpr::Grouping(inputs) => {
                    // Omitted keys set a bit even if the input value itself was NULL.
                    let mask = inputs.iter().fold(0i64, |bits, input| {
                        (bits << 1) | i64::from(!keys.iter().any(|key| key.slot == *input))
                    });
                    ScalarValue::bigint(mask)
                }
                _ => number_result(expr, state)?,
            };
            row.push(value);
        }
        Ok(row)
    }
}

// A grouping set stores only its active keys, in comparison order. Both
// output expressions and ordered-set direct arguments see NULL for omitted keys.
fn group_value(keys: &[SortKey], values: &[ScalarValue], input: physical_expr::InputSlot) -> Result<ScalarValue, Error> {
    match keys.iter().position(|key| key.slot == input) {
        Some(index) => values.get(index).cloned().ok_or(Error::InvalidRow),
        None => Ok(ScalarValue::NULL),
    }
}

fn number_result(expr: &AggregateExpr, state: Option<i128>) -> Result<ScalarValue, Error> {
    Ok(match expr {
        AggregateExpr::CountAll | AggregateExpr::Count(_) | AggregateExpr::CountDistinct(_) => ScalarValue::bigint(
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
        _ => return Err(Error::InvalidProgram),
    })
}

// Equality ignores display scale. Retain scale on the tuple itself for
// output, including for the first representative of a distinct key.
fn decimal_key(value: &Decimal) -> String {
    if value.is_zero() {
        return "0".to_owned();
    }
    let mut text = value.to_sql_text();
    if text.contains('.') {
        text.truncate(text.trim_end_matches('0').trim_end_matches('.').len());
    }
    text
}

fn append_decimal_key(key: &mut Vec<u8>, value: &Decimal) {
    // Keep the exponent separate. Rendering a small coefficient at a
    // high scale would retain thousands of padding zeros per group.
    if !value.is_finite() {
        key.push(0);
        key.extend_from_slice(value.to_sql_text().as_bytes());
    } else if value.is_zero() {
        key.push(1);
    } else {
        key.push(2);
        let digits = value.coefficient().to_str_radix(10);
        let significant = digits.trim_end_matches('0');
        let scale = i32::from(value.scale()) - (digits.len() - significant.len()) as i32;
        key.extend_from_slice(&scale.to_ne_bytes());
        key.extend_from_slice(significant.as_bytes());
    }
    key.push(0);
}

/// Each component is self-delimiting. NULL belongs to one group and is
/// distinct from both an empty string and a zero integer.
fn tuple_key(key: &mut Vec<u8>, keys: &[SortKey], row: &[ScalarValue]) -> Result<(), Error> {
    key.clear();
    for field in keys {
        let value = row.get(field.slot.0).ok_or(Error::MissingInput)?;
        append_field_key(key, value)?;
    }
    Ok(())
}

pub(super) fn append_field_key(key: &mut Vec<u8>, value: &ScalarValue) -> Result<(), Error> {
    if value.is_null() {
        key.push(0);
    } else if let Ok(Some(n)) = value.as_i64() {
        key.push(1);
        key.extend_from_slice(&n.to_ne_bytes());
    } else if let Ok(Some(number)) = value.as_decimal() {
        key.push(3);
        append_decimal_key(key, number);
    } else if let Ok(Some(number)) = value.as_float() {
        key.push(4);
        key.extend_from_slice(&values::float_key(number).to_ne_bytes());
    } else if let Some(member) = value.enum_member() {
        key.push(5);
        key.extend_from_slice(&i64::from(member).to_ne_bytes());
    } else {
        let bytes = value.as_bytes().map_err(Error::from)?.ok_or(Error::InvalidRow)?;
        key.push(2);
        key.extend_from_slice(&bytes.len().to_ne_bytes());
        key.extend_from_slice(bytes);
    }
    Ok(())
}

// Probe one key after the build side has been drained. DISTINCT needs
// a consumed marker even for an EXCEPT key absent from the build side.
fn probe_set_count(count: &mut usize, operator: sql_types::query::SetOperator) -> Result<bool, Error> {
    use sql_types::query::SetOperator;
    Ok(match operator {
        SetOperator::Intersect => std::mem::take(count) != 0,
        SetOperator::Except => std::mem::replace(count, 1) == 0,
        SetOperator::IntersectAll | SetOperator::ExceptAll => {
            let matched = *count != 0;
            *count = count.saturating_sub(1);
            matched == (operator == SetOperator::IntersectAll)
        }
        _ => return Err(Error::InvalidProgram),
    })
}
