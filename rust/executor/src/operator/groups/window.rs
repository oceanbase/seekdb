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

//! Positional windows share one sorted partition. Evaluate output slots only
//! when pulled, so a LIMIT does not evaluate later rows' offsets.
use super::{
    group_keys, row_bytes, same_group, Error, GroupError, InputSlot, MemoryBudget, MemoryLimit, Pull,
    RowLayout, Run, ScalarValue, SortKey,
};
use crate::operator::memory::Reservation;
use physical_plan::{BoundSortKey, WindowInput, WindowValue};
use sql_error::{Diagnostic, SqlState};

mod frame;
use physical_plan::WindowFrame;
use frame::Selection;
type Row = Vec<ScalarValue>;

#[derive(Default)]
struct Position {
    row: usize,
    peer_start: usize,
    peer_end: usize,
    dense_rank: usize,
}

fn positive(n: i64, state: SqlState, message: &'static str) -> Result<usize, Error> {
    if n <= 0 {
        return Err(Error::Function(Box::new(Diagnostic::error(state, message))));
    }
    Ok(n as usize)
}

// Store one sorted list of non-null positions per distinct value column.
// The lists belong to the current partition, independently of the frame.
#[derive(Default)]
struct NonNulls(Vec<(InputSlot, Vec<usize>)>);

impl NonNulls {
    fn register(&mut self, op: &WindowValue) {
        let value = match op {
            WindowValue::First(v)
            | WindowValue::Last(v)
            | WindowValue::Nth(v, _)
            | WindowValue::Offset { value: v, .. } => v,
            _ => return,
        };
        if let WindowInput::Column {
            slot,
            ignore_nulls: true,
        } = value
        {
            if self.0.iter().all(|(key, _)| key != slot) {
                self.0.push((*slot, Vec::new()));
            }
        }
    }

    fn rebuild(
        &mut self, rows: &[Row], eval: physical_expr::EvalContext<'_>, memory: &mut Reservation,
    ) -> Result<(), GroupError> {
        memory.resize(0)?;
        for (slot, positions) in &mut self.0 {
            positions.clear();
            for (index, row) in rows.iter().enumerate() {
                eval.check_iteration(index)?;
                if !row.get(slot.0).ok_or(Error::MissingInput)?.is_null() {
                    memory.grow(size_of::<usize>())?;
                    positions.push(index);
                }
            }
        }
        Ok(())
    }

    fn positions(&self, input: &WindowInput) -> Result<Option<&[usize]>, Error> {
        let WindowInput::Column {
            slot,
            ignore_nulls: true,
        } = input
        else {
            return Ok(None);
        };
        self.0
            .iter()
            .find(|(key, _)| key == slot)
            .map(|(_, indices)| Some(indices.as_slice()))
            .ok_or(Error::MissingInput)
    }
}

trait WindowInputExt {
    fn read(&self, row: &Row, eval: physical_expr::EvalContext<'_>) -> Result<ScalarValue, Error>;
    fn scan(
        &self,
        rows: &[Row],
        indices: impl Iterator<Item = usize>,
        n: usize,
        eval: physical_expr::EvalContext<'_>,
    ) -> Result<Option<ScalarValue>, Error>;
    fn scans_nulls(&self) -> bool;
}

impl WindowInputExt for WindowInput {
    fn read(&self, row: &Row, eval: physical_expr::EvalContext<'_>) -> Result<ScalarValue, Error> {
        match self {
            Self::Column { slot, .. } => row.get(slot.0).cloned().ok_or(Error::MissingInput),
            Self::Deferred { expression, .. } => expression.evaluate_with_values(row, &[], eval),
        }
    }

    fn scan(
        &self,
        rows: &[Row],
        indices: impl Iterator<Item = usize>,
        mut n: usize,
        eval: physical_expr::EvalContext<'_>,
    ) -> Result<Option<ScalarValue>, Error> {
        for (step, index) in indices.enumerate() {
            eval.check_iteration(step)?;
            let value = self.read(&rows[index], eval)?;
            if !value.is_null() {
                if n == 0 {
                    return Ok(Some(value));
                }
                n -= 1;
            }
        }
        Ok(None)
    }

    fn scans_nulls(&self) -> bool {
        matches!(
            self,
            Self::Deferred {
                ignore_nulls: true,
                ..
            }
        )
    }
}

impl Position {
    fn start_peer_group(
        &mut self, rows: &[Row], peers: &[SortKey], bound: &[BoundSortKey<'_>], memory: &mut Reservation,
    ) -> Result<(), GroupError> {
        self.peer_start = self.row;
        self.dense_rank += 1;
        let key = group_keys(&rows[self.row], peers)?;
        memory.resize(row_bytes(&key))?;
        self.peer_end += 1;
        while self.peer_end < rows.len() && same_group(&key, &rows[self.peer_end], bound)? {
            self.peer_end += 1;
        }
        memory.resize(0)?;
        Ok(())
    }

    fn evaluate(
        &self,
        rows: &[Row],
        selected: &Selection,
        operation: &WindowValue,
        eval: physical_expr::EvalContext<'_>,
        non_nulls: &NonNulls,
    ) -> Result<ScalarValue, Error> {
        let i = self.row;
        let get = |row: usize, slot: InputSlot| {
            rows.get(row)
                .and_then(|row| row.get(slot.0))
                .cloned()
                .ok_or(Error::MissingInput)
        };
        let frame_value = |input: &WindowInput, mut n: usize, last: bool| {
            if input.scans_nulls() {
                let candidates = selected.0.iter().cloned().flatten();
                let value = if last {
                    input.scan(rows, candidates.rev(), n, eval)?
                } else {
                    input.scan(rows, candidates, n, eval)?
                };
                return Ok(value.unwrap_or(ScalarValue::NULL));
            }
            let row = if let Some(indices) = non_nulls.positions(input)? {
                let mut target = None;
                for range in &selected.0 {
                    let start = indices.partition_point(|r| *r < range.start);
                    let end = indices.partition_point(|r| *r < range.end);
                    if start < end && last {
                        target = Some(indices[end - 1]);
                    } else if n < end - start {
                        target = Some(indices[start + n]);
                        break;
                    } else {
                        n -= end - start;
                    }
                }
                target
            } else if last {
                selected.last()
            } else {
                selected.nth(n)
            };
            row.map(|r| input.read(&rows[r], eval))
                .transpose()
                .map(|v| v.unwrap_or(ScalarValue::NULL))
        };
        Ok(match operation {
            WindowValue::RowNumber => ScalarValue::bigint(i as i64 + 1),
            WindowValue::Rank => ScalarValue::bigint(self.peer_start as i64 + 1),
            WindowValue::DenseRank => ScalarValue::bigint(self.dense_rank as i64),
            WindowValue::PercentRank => ScalarValue::double(if rows.len() <= 1 {
                0.0
            } else {
                self.peer_start as f64 / (rows.len() - 1) as f64
            }),
            WindowValue::CumeDist => ScalarValue::double(self.peer_end as f64 / rows.len() as f64),
            WindowValue::Ntile(slot) => {
                let Some(n) = get(0, *slot)?.as_i64()? else {
                    return Ok(ScalarValue::NULL);
                };
                let buckets = positive(
                    n,
                    SqlState::INVALID_ARGUMENT_FOR_NTILE,
                    "argument of ntile must be greater than zero",
                )?;
                let size = rows.len() / buckets;
                let extra = rows.len() % buckets;
                let boundary = extra * (size + 1);
                // Leading buckets receive one extra row. When there are more
                // buckets than rows all rows are in this first region.
                let bucket = if i < boundary {
                    i / (size + 1)
                } else {
                    extra + (i - boundary) / size
                };
                ScalarValue::integer((bucket + 1) as i32)
            }
            WindowValue::First(input) => frame_value(input, 0, false)?,
            WindowValue::Last(input) => frame_value(input, 0, true)?,
            WindowValue::Nth(slot, nth) => {
                let Some(n) = get(i, *nth)?.as_i64()? else {
                    return Ok(ScalarValue::NULL);
                };
                let n = positive(
                    n,
                    SqlState::INVALID_ARGUMENT_FOR_NTH_VALUE,
                    "argument of nth_value must be greater than zero",
                )?;
                frame_value(slot, n - 1, false)?
            }
            WindowValue::Lag(slot) => {
                if i == 0 {
                    ScalarValue::NULL
                } else {
                    get(i - 1, *slot)?
                }
            }
            WindowValue::Offset {
                value,
                offset,
                default,
                lead,
            } => {
                let step = match offset {
                    None => 1,
                    Some(slot) => {
                        let Some(n) = get(i, *slot)?.as_i64()? else {
                            return Ok(ScalarValue::NULL);
                        };
                        n
                    }
                };
                let delta = if *lead { step } else { -step };
                let missing = || match default {
                    Some(input) => input.read(&rows[i], eval),
                    None => Ok(ScalarValue::NULL),
                };
                if delta != 0 && value.scans_nulls() {
                    let n = delta.unsigned_abs() as usize - 1;
                    let result = if delta > 0 {
                        value.scan(rows, i + 1..rows.len(), n, eval)?
                    } else {
                        value.scan(rows, (0..i).rev(), n, eval)?
                    };
                    return result.map_or_else(missing, Ok);
                }
                let target = if delta == 0 {
                    Some(i)
                } else if let Some(indices) = non_nulls.positions(value)? {
                    let pos = if delta > 0 {
                        Some(indices.partition_point(|r| *r <= i) + delta as usize - 1)
                    } else {
                        indices
                            .partition_point(|r| *r < i)
                            .checked_sub(delta.unsigned_abs() as usize)
                    };
                    pos.and_then(|pos| indices.get(pos).copied())
                } else {
                    i.checked_add_signed(delta as isize)
                        .filter(|row| *row < rows.len())
                };
                if let Some(target) = target {
                    value.read(&rows[target], eval)?
                } else {
                    missing()?
                }
            }
        })
    }
}

pub(crate) fn window_rows<E: From<Error> + From<MemoryLimit>>(
    child: &mut Pull<'_, E>,
    keys: &[SortKey],
    peers: &[SortKey],
    layout: &RowLayout,
    outputs: &[(InputSlot, WindowValue)],
    frame: Option<&WindowFrame>,
    conditions: &physical_plan::WindowConditions,
    eval: physical_expr::EvalContext<'_>,
    check: &dyn Fn() -> Result<(), E>,
    budget: &MemoryBudget,
    mut storage: Option<&mut crate::operator::WindowStats>,
    run: &mut Run<'_, E>,
) -> Result<(), E> {
    let pass = if conditions.pass_through {
        conditions.stop.as_slice()
    } else {
        &[]
    };
    if frame.is_none()
        && outputs
            .iter()
            .all(|(_, op)| matches!(op, WindowValue::RowNumber | WindowValue::Lag(_)))
    {
        return super::streaming_rows(child, keys, layout, outputs, pass, budget, run);
    }
    let bound_keys = SortKey::bind_all(keys, layout)?;
    let bound_peers = SortKey::bind_all(peers, layout)?;
    let mut rows = Vec::<Row>::new();
    let mut pending = Vec::<Row>::new().into_iter();
    let mut position = Position::default();
    let mut stopped = false;
    let mut end = false;
    let mut memory = budget.reserve();
    let mut key_memory = budget.reserve();
    let mut non_nulls = NonNulls::default();
    for (_, op) in outputs {
        non_nulls.register(op);
    }
    let mut index_memory = budget.reserve();
    let mut groups = Vec::new();
    let mut group_memory = budget.reserve();
    let mut aggregate = None::<(Selection, super::Group)>;
    let mut state_memory = budget.reserve();
    let bytes = |row: &Row| row_bytes(row).saturating_add(size_of::<Row>());
    run(&mut |max| {
        if position.row == rows.len() {
            for row in rows.drain(..) {
                memory.release(bytes(&row));
            }
            position = Position::default();
            stopped = false;
            aggregate = None;
            state_memory.resize(0)?;
            groups.clear();
            let mut partition = None::<Row>;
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
                if let Some(ref key) = partition {
                    if !same_group(key, row, &bound_keys)? {
                        break;
                    }
                } else {
                    let key = group_keys(row, keys)?;
                    key_memory.resize(row_bytes(&key))?;
                    partition = Some(key);
                }
                rows.push(pending.next().unwrap());
            }
            key_memory.resize(0)?;
            if let Some(storage) = &mut storage {
                // The unread tail may already contain other partitions.
                storage.observe(rows.iter().map(bytes).sum::<usize>() as u64, false);
            }
            non_nulls.rebuild(&rows, eval, &mut index_memory).map_err(GroupError::into_operator::<E>)?;
        }
        if rows.is_empty() {
            return Ok(None);
        }
        if position.row == 0 && frame.is_some_and(|f| f.unit == sql_types::query::FrameUnit::Groups)
        {
            let mut start = 0;
            while start < rows.len() {
                check()?;
                groups.push(start);
                let key = group_keys(&rows[start], peers)?;
                start += 1;
                while start < rows.len() && same_group(&key, &rows[start], &bound_peers)? {
                    start += 1;
                }
            }
            groups.push(rows.len());
            group_memory.resize(groups.capacity() * size_of::<usize>())?;
        }
        check()?;
        let count = max.get().min(rows.len() - position.row);
        let mut batch = Vec::with_capacity(count);
        for _ in 0..count {
            if stopped {
                let mut row = rows[position.row].clone();
                for c in pass {
                    *row.get_mut(c.slot.0).ok_or(Error::MissingInput)? = ScalarValue::NULL;
                }
                batch.push(row);
                position.row += 1;
                continue;
            }
            if position.row == position.peer_end {
                position.start_peer_group(&rows, peers, &bound_peers, &mut key_memory)
                    .map_err(GroupError::into_operator::<E>)?;
            }
            let mut row = rows[position.row].clone();
            let selected = if let Some(frame) = frame {
                position.select(frame, &rows, peers, &groups, layout, eval)?
            } else {
                Selection::prefix(position.peer_end)
            };
            if let Some(frame) = frame.filter(|f| !f.expressions.is_empty()) {
                // Reuse the transition state for identical peers and for
                // growing frames. A moving start or exclusion may remove rows.
                let mut append = selected.clone();
                let mut retained = Vec::new();
                let mut overlap_end = 0;
                let mut group = match aggregate.take() {
                    Some((previous, group)) if previous == selected => {
                        append = Selection::prefix(0);
                        group
                    }
                    Some((previous, group))
                        if previous.0[0].start == selected.0[0].start
                            && previous.0[0].end <= selected.0[0].end
                            && previous.0[1..]
                                .iter()
                                .chain(&selected.0[1..])
                                .all(|r| r.is_empty()) =>
                    {
                        append.0[0].start = previous.0[0].end;
                        group
                    }
                    Some((previous,old)) if previous.0[0].start < selected.0[0].start
                        && selected.0[0].start < previous.0[0].end
                        && previous.0[0].end <= selected.0[0].end
                        && previous.0[1..].iter().chain(&selected.0[1..]).all(|r|r.is_empty())
                        && frame.expressions.iter().any(|e|matches!(e,physical_plan::AggregateExpr::User{program,..} if program.inverse.is_some())) =>
                    {
                        // The surviving prefix has already been accumulated by
                        // each successful inverse. Other states replay it.
                        let mut group = super::Group::new(&[],&[],&frame.expressions)?;
                        retained.resize(frame.expressions.len(),false);
                        overlap_end = previous.0[0].end;
                        let mut bytes = group.bytes();
                        for (i,(expr,state)) in frame.expressions.iter().zip(old.states).enumerate() {
                            let physical_plan::AggregateExpr::User{program,slot,filter,..}=expr else {continue};
                            let super::State::User(mut acc) = state else {continue};
                            if program.inverse.is_none() {continue;}
                            let mut reuse=true;
                            for index in previous.0[0].start..selected.0[0].start {
                                if index.is_multiple_of(1024) {check()?;}
                                let before=acc.bytes();
                                if !acc.remove(program,&rows[index],*slot,*filter,eval)? {
                                    reuse=false;
                                    break;
                                }
                                state_memory.release(before);
                                state_memory.grow(acc.bytes())?;
                            }
                            if reuse {
                                bytes=bytes.saturating_add(acc.bytes());
                                group.states[i]=super::State::User(acc);
                                retained[i]=true;
                            }
                        }
                        state_memory.resize(bytes)?;
                        if retained.iter().all(|&keep|keep) {append.0[0].start=overlap_end;}
                        group
                    }
                    _ => {
                        // Reused groups still own their variable-length
                        // payloads. Reset the reservation only on replacement.
                        let group = super::Group::new(&[], &[], &frame.expressions)?;
                        state_memory.resize(group.bytes())?;
                        group
                    }
                };
                for index in append.0.into_iter().flatten() {
                    if index.is_multiple_of(1024) {
                        check()?;
                    }
                    group.advance_except(
                        &rows[index],
                        &frame.expressions,
                        layout,
                        &eval,
                        &mut state_memory,
                        if index < overlap_end { &retained } else { &[] },
                    ).map_err(GroupError::into_operator::<E>)?;
                }
                let values = group.window_result(&frame.expressions, eval)?;
                for (slot, value) in frame.outputs.iter().zip(values) {
                    *row.get_mut(slot.0).ok_or(Error::MissingInput)? = value;
                }
                aggregate = Some((selected.clone(), group));
            }
            for (slot, op) in outputs {
                *row.get_mut(slot.0).ok_or(Error::MissingInput)? =
                    position.evaluate(&rows, &selected, op, eval, &non_nulls)?;
            }
            stopped = !super::run_condition::accepts(&row, pass)?;
            position.row += 1;
            batch.push(row);
        }
        Ok(Some(batch))
    })
}
