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
    for (value, bound) in previous.iter().zip(keys) {
        let next = row.get(bound.key.slot.0).ok_or(Error::MissingInput)?;
        if let Some(order) = bound.simple_order(value, next)? {
            if !order.is_eq() { return Ok(false); }
            continue;
        }
        let declaration = bound.declaration;
        let next = next.view(declaration)?;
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

/// The private final column sorts false (right) before true (left).
/// Keep only the current SQL key across pulls, including when LIMIT
/// requests one row at a time. ALL repeats the first left row even
/// when earlier matches consume it. Equal JSONB values can differ in scale.
pub(super) fn set_op<E: From<Error> + From<MemoryLimit>>(
    child: &mut Pull<'_, E>,
    keys: &[SortKey],
    layout: &RowLayout,
    operator: sql_types::query::SetOperator,
    budget: &MemoryBudget,
    check: &dyn Fn() -> Result<(), E>,
    run: &mut Run<'_, E>,
) -> Result<(), E> {
    use sql_types::query::SetOperator;
    let bound = SortKey::bind_all(keys, layout)?;
    let mut previous: Option<Vec<ScalarValue>> = None;
    let mut memory = budget.reserve();
    let mut right = 0usize;
    let mut seen_left = false;
    run(&mut |max| loop {
        check()?;
        let Some(rows) = child(max)? else { return Ok(None) };
        let mut output = Vec::new();
        for mut row in rows {
            let left = row.pop().ok_or(Error::MissingInput)?.truth().map_err(Error::from)? == values::Truth::True;
            let same = match &previous {
                Some(key) => same_group(key, &row, &bound)?,
                None => false,
            };
            if !same {
                right = 0;
                seen_left = false;
            }
            if !same || (left && !seen_left) {
                memory.resize(row_bytes(&row))?;
                previous = Some(row);
            }
            if !left {
                right += 1;
                continue;
            }
            let keep = match operator {
                SetOperator::Intersect => !seen_left && right != 0,
                SetOperator::Except => !seen_left && right == 0,
                SetOperator::IntersectAll => right != 0,
                SetOperator::ExceptAll => right == 0,
                _ => return Err(Error::InvalidProgram.into()),
            };
            right = right.saturating_sub(1);
            seen_left = true;
            if keep {
                output.push(previous.as_ref().ok_or(Error::InvalidProgram)?.clone());
            }
        }
        if !output.is_empty() {
            return Ok(Some(output));
        }
    })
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

/// The default frame without ORDER BY contains the whole partition. Keep
/// just that partition and the unread tail of the last input batch. The
/// parent may request fewer rows than the frame (e.g. LIMIT 1).
pub(super) fn window_aggregates<E: From<Error> + From<MemoryLimit>>(
    child: &mut Pull<'_, E>,
    keys: &[SortKey],
    peers: &[SortKey],
    layout: &RowLayout,
    expressions: &[AggregateExpr],
    outputs: &[InputSlot],
    eval: physical_expr::EvalContext<'_>,
    check: &dyn Fn() -> Result<(), E>,
    budget: &MemoryBudget,
    mut storage: Option<&mut crate::operator::WindowStats>,
    run: &mut Run<'_, E>,
) -> Result<(), E> {
    let bound_keys = SortKey::bind_all(keys, layout)?;
    if expressions.len() != outputs.len() {
        return Err(Error::InvalidProgram.into());
    }
    // The default frame ends at the last peer of the current row. Keep
    // transition state across peer groups, resetting at partition boundaries.
    let bound_peers = SortKey::bind_all(peers, layout)?;
    let mut partition = None::<Vec<ScalarValue>>;
    let mut partition_memory = budget.reserve();
    let mut group = Group::new(&[], &[], expressions)?;
    let mut totals = Vec::new();
    let mut result_memory = budget.reserve();
    let mut state_memory = budget.reserve();
    let mut pending = Vec::<Vec<ScalarValue>>::new().into_iter();
    let mut ready = Vec::<Vec<ScalarValue>>::new().into_iter();
    // The input layout supplies the declarations on replay. Unsupported
    // payloads stay in memory under the existing statement reservation.
    let spill = budget.spill.as_ref().zip(budget.sort_target).filter(|_| {
        !layout.is_empty() && layout.columns().iter().all(|column| column.sql_type.accepts_signed(0))
    });
    let mut disk = None::<crate::operator::spill::SignedSpool>;
    let mut end = false;
    let mut memory = budget.reserve();
    let bytes = |row: &Vec<ScalarValue>| row_bytes(row).saturating_add(size_of::<Vec<ScalarValue>>());
    run(&mut |max| {
        if ready.len() == 0 && disk.is_none() {
            totals.clear();
            result_memory.resize(0)?;
            let mut rows = Vec::new();
            let mut buffered = 0;
            let mut key: Option<Vec<ScalarValue>> = None;
            let mut key_memory = budget.reserve();
            loop {
                if pending.len() == 0 {
                    if end {
                        break;
                    }
                    check()?;
                    let Some(batch) = child(max)? else {
                        end = true;
                        break;
                    };
                    for row in &batch {
                        memory.grow(bytes(row))?;
                    }
                    pending = batch.into_iter();
                    continue;
                }
                let row = &pending.as_slice()[0];
                let same_partition = match &partition {
                    Some(previous) => same_group(previous, row, &bound_keys)?,
                    None => false,
                };
                if let Some(previous) = &key {
                    if !same_partition || !same_group(previous, row, &bound_peers)? { break; }
                } else {
                    if !same_partition {
                        let values = group_keys(row, keys)?;
                        partition_memory.resize(row_bytes(&values))?;
                        partition = Some(values);
                        group = Group::new(&[], &[], expressions)?;
                        state_memory.resize(group.bytes())?;
                    }
                    let values = group_keys(row, peers)?;
                    key_memory.resize(row_bytes(&values))?;
                    key = Some(values);
                }
                group.accumulate::<E>(row, expressions, layout, eval, &mut state_memory)?;
                buffered += bytes(row);
                rows.push(pending.next().unwrap());
                if let Some((budget, _)) = spill.filter(|(_, target)| buffered > *target) {
                    if disk.is_none() {
                        disk = Some(crate::operator::spill::SignedSpool::new(budget, layout.len())?);
                    }
                    // Encoded spill records can be smaller than their in-memory rows.
                    if let Some(storage) = &mut storage {
                        storage.observe(buffered as u64, false);
                    }
                    disk.as_mut().unwrap().write(std::mem::take(&mut rows), check)?;
                    memory.release(buffered);
                    buffered = 0;
                }
            }
            if let Some(file) = &mut disk {
                if !rows.is_empty() {
                    file.write(std::mem::take(&mut rows), check)?;
                    memory.release(buffered);
                }
                if let Some(storage) = &mut storage {
                    storage.observe(file.bytes(), true);
                }
            } else if rows.is_empty() {
                return Ok(None);
            } else if let Some(storage) = &mut storage {
                storage.observe(buffered as u64, false);
            }
            totals = group.window_result(expressions, eval)?;
            result_memory.resize(row_bytes(&totals))?;
            ready = rows.into_iter();
        }
        check()?;
        let mut result = if let Some(file) = &mut disk {
            let result = file.read(max.get())?;
            if file.exhausted() {
                disk = None;
            }
            result
        } else {
            ready.by_ref().take(max.get()).inspect(|row| memory.release(bytes(row))).collect()
        };
        for row in &mut result {
            for (total, slot) in totals.iter().zip(outputs) {
                *row.get_mut(slot.0).ok_or(Error::MissingInput)? = total.clone();
            }
        }
        Ok(Some(result))
    })
}

mod window;
pub(super) use window::window_rows;

fn streaming_rows<E: From<Error> + From<MemoryLimit>>(
    child: &mut Pull<'_, E>,
    keys: &[SortKey],
    layout: &RowLayout,
    outputs: &[(InputSlot, physical_plan::WindowValue)],
    pass: &[physical_plan::WindowCondition],
    budget: &MemoryBudget,
    run: &mut Run<'_, E>,
) -> Result<(), E> {
    let mut state = StreamingRows::new(outputs.len(), budget)?;
    run(&mut |max| state.next(child, keys, layout, outputs, pass, max))
}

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
                AggregateExpr::Extremum { slot, maximum, .. } => {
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
                        *state = State::Call(call::Accumulator::default());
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
                    State::Empty => call::Accumulator::default(),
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
        let bytes = decimal_key(number);
        key.push(3);
        key.extend_from_slice(&bytes.len().to_ne_bytes());
        key.extend_from_slice(bytes.as_bytes());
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

/// The false-tagged build input is drained before the probe starts.
/// ALL consumes one matching count per probe row. DISTINCT variants also
/// remember keys already emitted, even when no build row existed.
pub(super) fn hash_set_op<E: From<Error> + From<MemoryLimit>>(
    child: &mut Pull<'_, E>,
    layout: &RowLayout,
    keys: &[SortKey],
    operator: sql_types::query::SetOperator,
    budget: &MemoryBudget,
    check: &dyn Fn() -> Result<(), E>,
    run: &mut Run<'_, E>,
) -> Result<(), E> {
    use sql_types::query::SetOperator;
    let mut retained = budget.reserve();
    if keys.iter().any(|k| layout.column(k.slot.0).is_some_and(|c|
        c.sql_type.record_fields().is_some() || c.sql_type.builtin() == Some(Oid::JSONB))) {
        // Record images and JSONB numeric scales remain visible in output.
        // Keep one left-side representative, even when ALL emits it repeatedly.
        let intersect = matches!(operator, SetOperator::Intersect | SetOperator::IntersectAll);
        let mut groups = tuple_hash::Table::new(budget);
        return run(&mut |max| loop {
            check()?;
            let Some(rows) = child(max)? else { return Ok(None) };
            let mut output = Vec::new();
            for mut row in rows {
                let probe = row.pop().ok_or(Error::MissingInput)?.truth().map_err(Error::from)? == values::Truth::True;
                let (count, representative) = groups.get_or_insert::<E>(&row, layout, keys, || Ok(((0usize, None), 0)))?;
                if probe != intersect && representative.is_none() {
                    retained.grow(row_bytes(&row))?;
                    *representative = Some(row);
                }
                if !probe {
                    *count += 1;
                    continue;
                }
                if probe_set_count(count, operator)? {
                    output.push(representative.as_ref().ok_or(Error::InvalidProgram)?.clone());
                }
            }
            if !output.is_empty() { return Ok(Some(output)); }
        });
    }
    let mut counts = std::collections::HashMap::<Vec<u8>, usize>::new();
    let mut key = Vec::new();
    run(&mut |max| loop {
        check()?;
        let Some(rows) = child(max)? else { return Ok(None) };
        let mut output = Vec::new();
        for mut row in rows {
            let left = row.pop().ok_or(Error::MissingInput)?.truth().map_err(Error::from)? == values::Truth::True;
            tuple_key(&mut key, keys, &row)?;
            let keep = if let Some(count) = counts.get_mut(&key) {
                if !left {
                    *count += 1;
                    continue;
                }
                probe_set_count(count, operator)?
            } else {
                if !left || operator == SetOperator::Except {
                    retained.grow(key.len() + 2 * size_of::<(Vec<u8>, usize)>())?;
                    counts.insert(key.clone(), 1);
                }
                left && matches!(operator, SetOperator::Except | SetOperator::ExceptAll)
            };
            if keep { output.push(row); }
        }
        if !output.is_empty() {
            return Ok(Some(output));
        }
    })
}

fn distinct_tuples<E: From<Error> + From<MemoryLimit>>(
    child: &mut Pull<'_, E>, layout: &RowLayout, keys: &[SortKey], exprs: &[AggregateExpr],
    check: &dyn Fn() -> Result<(), E>, budget: &MemoryBudget, run: &mut Run<'_, E>,
) -> Result<(), E> {
    let mut pending = None;
    run(&mut |max| {
        if pending.is_none() {
            let mut groups = tuple_hash::Table::new(budget);
            while let Some(batch) = child(max)? {
                for row in batch {
                    check()?;
                    groups.get_or_insert::<E>(&row, layout, keys, || {
                        let values=group_keys(&row,keys)?;
                        let bytes=row_bytes(&values);
                        Ok((values,bytes))
                    })?;
                }
            }
            pending = Some(groups.into_groups());
        }
        let mut out = Vec::new();
        for key in pending.as_mut().ok_or(Error::InvalidProgram)?.take(max.get()) {
            check()?;
            let group = Group { key, states: std::iter::repeat_with(State::default).take(exprs.len()).collect() };
            out.push(group.emit(keys, exprs)?);
        }
        Ok((!out.is_empty()).then_some(out))
    })
}

fn distinct_sets<E: From<Error> + From<MemoryLimit>>(
    child: &mut Pull<'_, E>,
    sets: &[physical_plan::GroupingSet],
    exprs: &[AggregateExpr],
    check: &dyn Fn() -> Result<(), E>,
    budget: &MemoryBudget,
    run: &mut Run<'_, E>,
) -> Result<(), E> {
    // Mixed aggregation emits the unkeyed groups before draining the
    // hash tables. Preserve the order (and multiplicity) within each part.
    let sets: Vec<_> = sets.iter().filter(|s| s.key_count == 0)
        .chain(sets.iter().filter(|s| s.key_count != 0)).collect();
    let mut groups: Vec<_> = sets.iter().map(|_| std::collections::HashMap::new()).collect();
    let mut retained = budget.reserve();
    let mut loaded = false;
    let mut set = 0;
    let mut pending = Vec::new();
    run(&mut |max| {
        if !loaded {
            while let Some(batch) = child(max)? {
                check()?;
                for row in batch {
                    for (map, set) in groups.iter_mut().zip(&sets) {
                        if set.key_count == 0 { continue; }
                        let value = row.get(set.order[0].slot.0).ok_or(Error::MissingInput)?;
                        if let std::collections::hash_map::Entry::Vacant(entry) =
                            map.entry(value.as_i64().map_err(Error::from)?)
                        {
                            retained.grow(4 * size_of::<(Option<i64>, ScalarValue)>())?;
                            entry.insert(value.clone());
                        }
                    }
                }
            }
            loaded = true;
        }
        let mut out = Vec::new();
        while set < sets.len() && out.len() < max.get() {
            check()?;
            if sets[set].key_count == 0 {
                // An empty grouping set has exactly one group, even on
                // empty input. No keys from another set can be forwarded.
                let group = Group {
                    key: Vec::new(),
                    states: std::iter::repeat_with(State::default).take(exprs.len()).collect(),
                };
                out.push(group.emit(&[], exprs)?);
                set += 1;
                continue;
            }
            let key = sets[set].order[0];
            if pending.is_empty() {
                pending.extend(std::mem::take(&mut groups[set]));
                // Independent grouping sets preserve their own order.
                pending.sort_unstable_by_key(|(v, _)| (v.is_none() == key.nulls_first,
                    if key.descending { *v } else { v.map(|n| !n) }));
            }
            while out.len() < max.get() {
                let Some((_, value)) = pending.pop() else { break };
                let group = Group {
                    key: vec![value],
                    states: std::iter::repeat_with(State::default).take(exprs.len()).collect(),
                };
                out.push(group.emit(&[key], exprs)?);
            }
            if pending.is_empty() { set += 1; }
        }
        Ok((!out.is_empty()).then_some(out))
    })
}

/// Project the input once, then sort those rows in place for each set.
/// The current set and cursor survive pulls so LIMIT can stop between groups.
pub(super) fn grouping_sets<E: From<Error> + From<MemoryLimit>>(
    child: &mut Pull<'_, E>,
    sets: &[physical_plan::GroupingSet],
    layout: &RowLayout,
    exprs: &[AggregateExpr],
    params: &[ScalarValue],
    eval: physical_expr::EvalContext<'_>,
    check: &dyn Fn() -> Result<(), E>,
    budget: &MemoryBudget,
    run: &mut Run<'_, E>,
) -> Result<(), E> {
    if physical_plan::hash_group_keys(sets, layout, exprs) {
        if let [set] = sets {
            return distinct_tuples(child, layout, &set.order, exprs, check, budget, run);
        }
        return distinct_sets(child, sets, exprs, check, budget, run);
    }
    use crate::operator::spill::SortRow;
    let mut rows = Vec::new();
    let mut retained = budget.reserve();
    let mut memory = budget.reserve();
    let mut loaded = false;
    let mut set = 0;
    let mut cursor = 0;
    let mut bound = Vec::new();
    run(&mut |max| {
        if !loaded {
            while let Some(batch) = child(max)? {
                check()?;
                for row in batch {
                    let row = SortRow::new(row, rows.len(), false)?;
                    retained.grow(row.retained_bytes().saturating_add(size_of::<SortRow>()))?;
                    rows.push(row);
                }
            }
            loaded = true;
        }
        let mut out = Vec::new();
        while set < sets.len() && out.len() < max.get() {
            check()?;
            let spec = &sets[set];
            let keys = &spec.order[..spec.key_count];
            if cursor == 0 {
                bound = SortKey::bind_all(&spec.order, layout)?;
                if !bound.is_empty() {
                    crate::operator::sort::sort(&mut rows, &bound, check)?;
                }
            }
            // Only the empty grouping set produces a group on empty input.
            if !rows.is_empty() || keys.is_empty() {
                let first = rows.get(cursor).map(SortRow::values).transpose()?.unwrap_or_default();
                let mut group = Group::new(first, keys, exprs)?;
                memory.resize(group.bytes())?;
                while let Some(row) = rows.get(cursor) {
                    if cursor.is_multiple_of(1024) { check()?; }
                    let values = row.values()?;
                    if !same_group(&group.key, values, &bound[..keys.len()])? { break; }
                    group.accumulate::<E>(values, exprs, layout, eval, &mut memory)?;
                    cursor += 1;
                }
                out.push(group.finish(&mut memory, params, eval, keys, exprs, layout, check)?);
                memory.resize(0)?;
            }
            if cursor == rows.len() {
                set += 1;
                cursor = 0;
            }
        }
        Ok((!out.is_empty()).then_some(out))
    })
}

/// Unordered grouped aggregates retain one transition state per key.
/// Input order within each bucket is unchanged.
pub(super) fn hash_aggregate<E: From<Error> + From<MemoryLimit>>(
    child: &mut Pull<'_, E>,
    sets: &[physical_plan::GroupingSet],
    keys: &[SortKey],
    layout: &RowLayout,
    exprs: &[AggregateExpr],
    params: &[ScalarValue],
    eval: physical_expr::EvalContext<'_>,
    check: &dyn Fn() -> Result<(), E>,
    budget: &MemoryBudget,
    run: &mut Run<'_, E>,
) -> Result<(), E> {
    let mut pending = None;
    let mut payload = budget.reserve();
    run(&mut |max| {
        if pending.is_none() {
            // Every occurrence owns its states, even for duplicate grouping
            // sets. Empty sets need a total before the first input row.
            let mut tables = Vec::new();
            let mut totals = Vec::new();
            if sets.is_empty() {
                tables.push((keys, tuple_hash::Table::new(budget)));
            }
            for set in sets {
                if set.key_count == 0 {
                    let group = Group::new(&[], &[], exprs)?;
                    payload.grow(group.bytes())?;
                    totals.push(group);
                } else {
                    tables.push((&set.order[..set.key_count], tuple_hash::Table::new(budget)));
                }
            }
            payload.grow(size_of_val(tables.as_slice()) + size_of_val(totals.as_slice()))?;
            while let Some(batch) = child(max)? {
                for row in batch {
                    check()?;
                    for (keys, groups) in &mut tables {
                        let group = groups.get_or_insert::<E>(&row, layout, keys, || {
                            let group = Group::new(&row, keys, exprs)?;
                            let bytes = group.bytes();
                            Ok((group, bytes))
                        })?;
                        group.accumulate::<E>(&row, exprs, layout, eval, &mut payload)?;
                    }
                    for group in &mut totals {
                        group.accumulate::<E>(&row, exprs, layout, eval, &mut payload)?;
                    }
                }
            }
            let keyed = tables.into_iter().flat_map(|(keys, groups)| {
                groups.into_groups().map(move |group| (keys, group))
            });
            pending = Some(totals.into_iter().map(|group| (&[][..], group)).chain(keyed));
        }
        let mut out = Vec::new();
        for (keys, group) in pending.as_mut().ok_or(Error::InvalidProgram)?.take(max.get()) {
            check()?;
            out.push(group.finish(&mut payload, params, eval, keys, exprs, layout, check)?);
        }
        Ok((!out.is_empty()).then_some(out))
    })
}

/// A scalar aggregate consumes its entire input before yielding its only
/// result. The producer can reuse the same contiguous slots after each pull.
pub(super) fn aggregate_flat<E: From<Error> + From<MemoryLimit>>(
    mut pull: impl FnMut(&mut Vec<ScalarValue>) -> Result<Option<std::num::NonZeroUsize>, E>,
    layout: &RowLayout,
    exprs: &[AggregateExpr],
    params: &[ScalarValue],
    eval: physical_expr::EvalContext<'_>,
    check: &dyn Fn() -> Result<(), E>,
    budget: &MemoryBudget,
) -> Result<Vec<ScalarValue>, E> {
    let mut memory = budget.reserve();
    let mut group = Group::new(&[], &[], exprs)?;
    let mut scratch = budget.reserve();
    let mut slots = Vec::new();
    let mut first = true;
    loop {
        check()?;
        let Some(count) = pull(&mut slots)? else { break };
        if layout.is_empty() || count.get().checked_mul(layout.len()) != Some(slots.len()) {
            return Err(Error::InvalidRow.into());
        }
        if first {
            memory.resize(group.bytes())?;
            first = false;
        }
        for row in slots.chunks_exact(layout.len()) {
            group.accumulate::<E>(row, exprs, layout, eval, &mut memory)?;
        }
        scratch.recycle(&mut slots)?;
    }
    drop(slots);
    drop(scratch);
    group.finish(&mut memory, params, eval, &[], exprs, layout, check)
}

pub(super) fn aggregate<E: From<Error> + From<MemoryLimit>>(
    child: &mut Pull<'_, E>,
    keys: &[SortKey],
    layout: &RowLayout,
    exprs: &[AggregateExpr],
    params: &[ScalarValue],
    eval: physical_expr::EvalContext<'_>,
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
                        states: std::iter::repeat_with(State::default).take(exprs.len()).collect(),
                    });
                }
                if let Some(last) = group.take() {
                    out.push(last.finish(&mut memory, params, eval, keys, exprs, layout, check)?);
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
                if let Some(old) = group.take() {
                    out.push(old.finish(&mut memory, params, eval, keys, exprs, layout, check)?);
                }
                memory.resize(new.bytes())?;
                group = Some(new);
            }
            group.as_mut().unwrap().accumulate::<E>(&row, exprs,layout,eval,&mut memory)?;
        }
        Ok((!out.is_empty()).then_some(out))
    })
}
