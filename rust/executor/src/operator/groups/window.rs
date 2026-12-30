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
    group_keys, row_bytes, same_group, Error, GroupError, InputSlot, MemoryBudget, MemoryLimit,
    Pull, RowLayout, ScalarValue, SortKey,
};
use crate::operator::memory::Reservation;
use physical_plan::{BoundSortKey, WindowInput, WindowValue};
use sql_error::{Diagnostic, SqlState};

mod frame;
use frame::Selection;
use physical_plan::WindowFrame;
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
        &mut self,
        rows: &[Row],
        eval: physical_expr::EvalContext<'_>,
        memory: &mut Reservation,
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
    fn read(
        &self,
        row: &Row,
        params: &[ScalarValue],
        eval: physical_expr::EvalContext<'_>,
    ) -> Result<ScalarValue, Error>;
    fn scan(
        &self,
        rows: &[Row],
        indices: impl Iterator<Item = usize>,
        n: usize,
        params: &[ScalarValue],
        eval: physical_expr::EvalContext<'_>,
    ) -> Result<Option<ScalarValue>, Error>;
    fn scans_nulls(&self) -> bool;
}

impl WindowInputExt for WindowInput {
    fn read(
        &self,
        row: &Row,
        params: &[ScalarValue],
        eval: physical_expr::EvalContext<'_>,
    ) -> Result<ScalarValue, Error> {
        match self {
            Self::Column { slot, .. } => row.get(slot.0).cloned().ok_or(Error::MissingInput),
            Self::Deferred { expression, .. } => expression.evaluate_with_values(row, params, eval),
        }
    }

    fn scan(
        &self,
        rows: &[Row],
        indices: impl Iterator<Item = usize>,
        mut n: usize,
        params: &[ScalarValue],
        eval: physical_expr::EvalContext<'_>,
    ) -> Result<Option<ScalarValue>, Error> {
        for (step, index) in indices.enumerate() {
            eval.check_iteration(step)?;
            let value = self.read(&rows[index], params, eval)?;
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
        &mut self,
        rows: &[Row],
        peers: &[SortKey],
        bound: &[BoundSortKey<'_>],
        memory: &mut Reservation,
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
        params: &[ScalarValue],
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
                    input.scan(rows, candidates.rev(), n, params, eval)?
                } else {
                    input.scan(rows, candidates, n, params, eval)?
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
            row.map(|r| input.read(&rows[r], params, eval))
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
                    Some(input) => input.read(&rows[i], params, eval),
                    None => Ok(ScalarValue::NULL),
                };
                if delta != 0 && value.scans_nulls() {
                    let n = delta.unsigned_abs() as usize - 1;
                    let result = if delta > 0 {
                        value.scan(rows, i + 1..rows.len(), n, params, eval)?
                    } else {
                        value.scan(rows, (0..i).rev(), n, params, eval)?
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
                    value.read(&rows[target], params, eval)?
                } else {
                    missing()?
                }
            }
        })
    }
}

use crate::operator::query::Batch;
use physical_plan::{AggregateExpr, OperatorKind};
use std::num::NonZeroUsize;

pub(in crate::operator) struct WindowStream {
    comparison: Option<RowLayout>,
    state: WindowState,
    conditions: super::run_condition::Conditions,
}
enum WindowState {
    Streaming(super::StreamingRows),
    Partition(Box<Partition>),
    Aggregates(Box<Aggregates>),
}

impl WindowStream {
    pub(in crate::operator) fn open<T, I, E: From<Error> + From<MemoryLimit>>(
        kind: &OperatorKind<T, I>,
        budget: &MemoryBudget,
        eval: physical_expr::EvalContext<'_>,
    ) -> Result<Self, E> {
        let (state, conditions, comparison) = match kind {
            OperatorKind::WindowRows {
                input_layout,
                partition,
                peers,
                conditions,
                outputs,
                frame,
                ..
            } => {
                let state = if frame.is_none()
                    && outputs
                        .iter()
                        .all(|(_, op)| matches!(op, WindowValue::RowNumber | WindowValue::Lag(_)))
                {
                    WindowState::Streaming(super::StreamingRows::new(outputs.len(), budget)?)
                } else {
                    WindowState::Partition(Box::new(Partition::new(outputs, budget)))
                };
                (
                    state,
                    super::run_condition::Conditions::new(partition, conditions, outputs, budget),
                    super::comparison_layout(input_layout, partition.iter().chain(peers), eval)?,
                )
            }
            OperatorKind::WindowAggregates {
                input,
                input_layout,
                partition,
                peers,
                conditions,
                expressions,
                ..
            } => {
                let ordered = crate::operator::projection::ordered_transition(input, expressions);
                let state = WindowState::Aggregates(Box::new(Aggregates::new(
                    expressions,
                    budget,
                    ordered,
                )?));
                (
                    state,
                    super::run_condition::Conditions::new(partition, conditions, &[], budget),
                    super::comparison_layout(input_layout, partition.iter().chain(peers), eval)?,
                )
            }
            _ => return Err(Error::InvalidProgram.into()),
        };
        let comparison = match comparison {
            std::borrow::Cow::Owned(layout) => Some(layout),
            std::borrow::Cow::Borrowed(_) => None,
        };
        Ok(Self {
            state,
            conditions,
            comparison,
        })
    }
    pub(in crate::operator) fn removed(&self) -> u64 {
        self.conditions.removed
    }
    pub(in crate::operator) fn write_aggregates<T, I, E: From<Error> + From<MemoryLimit>>(
        &mut self,
        kind: &OperatorKind<T, I>,
        child: &mut Pull<'_, E>,
        eval: physical_expr::EvalContext<'_>,
        budget: &MemoryBudget,
        check: &dyn Fn() -> Result<(), E>,
        max: NonZeroUsize,
        columns: &mut crate::operator::query::columnar::Columns<'_>,
    ) -> Result<(), E> {
        let OperatorKind::WindowAggregates {
            input_layout,
            partition,
            peers,
            conditions,
            expressions,
            outputs,
            ..
        } = kind
        else {
            return Err(Error::InvalidProgram.into());
        };
        let WindowState::Aggregates(rows) = &mut self.state else {
            return Err(Error::InvalidProgram.into());
        };
        let layout = self.comparison.as_ref().unwrap_or(input_layout);
        rows.write(
            child,
            partition,
            peers,
            layout,
            expressions,
            outputs,
            eval,
            check,
            budget,
            max,
            &mut self.conditions,
            conditions,
            columns,
        )
    }

    pub(in crate::operator) fn next<T, I, E: From<Error> + From<MemoryLimit>>(
        &mut self,
        kind: &OperatorKind<T, I>,
        child: &mut Pull<'_, E>,
        params: &[ScalarValue],
        eval: physical_expr::EvalContext<'_>,
        check: &dyn Fn() -> Result<(), E>,
        max: NonZeroUsize,
    ) -> Batch<E> {
        let Self {
            state,
            comparison,
            conditions: filter,
        } = self;
        match kind {
            OperatorKind::WindowRows {
                input_layout,
                partition,
                peers,
                conditions,
                outputs,
                frame,
                ..
            } => {
                let layout = comparison.as_ref().unwrap_or(input_layout);
                let pass = if conditions.pass_through {
                    conditions.stop.as_slice()
                } else {
                    &[]
                };
                filter.next(
                    &mut |request| match state {
                        WindowState::Streaming(rows) => {
                            rows.next(child, partition, layout, outputs, pass, request)
                        }
                        WindowState::Partition(rows) => rows.next(
                            child,
                            partition,
                            peers,
                            layout,
                            outputs,
                            frame.as_deref(),
                            pass,
                            params,
                            eval,
                            check,
                            request,
                        ),
                        _ => Err(Error::InvalidProgram.into()),
                    },
                    partition,
                    layout,
                    conditions,
                    max,
                )
            }
            _ => Err(Error::InvalidProgram.into()),
        }
    }
}

/// A default aggregate frame only needs the current peer group, its
/// transition values and the unread part of the input batch.
struct Aggregates {
    ordered: bool,
    partition: Option<Row>,
    partition_memory: Reservation,
    group: super::Group,
    totals: Row,
    result_memory: Reservation,
    state_memory: Reservation,
    pending: std::vec::IntoIter<Row>,
    ready: std::vec::IntoIter<Row>,
    end: bool,
    memory: Reservation,
}
impl Aggregates {
    fn new(
        expressions: &[AggregateExpr],
        budget: &MemoryBudget,
        ordered: bool,
    ) -> Result<Self, Error> {
        Ok(Self {
            ordered,
            partition: None,
            partition_memory: budget.reserve(),
            group: super::Group::new(&[], &[], expressions)?,
            totals: Vec::new(),
            result_memory: budget.reserve(),
            state_memory: budget.reserve(),
            pending: Default::default(),
            ready: Default::default(),
            end: false,
            memory: budget.reserve(),
        })
    }
    fn write<E: From<Error> + From<MemoryLimit>>(
        &mut self,
        child: &mut Pull<'_, E>,
        keys: &[SortKey],
        peers: &[SortKey],
        layout: &RowLayout,
        expressions: &[AggregateExpr],
        outputs: &[InputSlot],
        eval: physical_expr::EvalContext<'_>,
        check: &dyn Fn() -> Result<(), E>,
        budget: &MemoryBudget,
        max: NonZeroUsize,
        filter: &mut super::run_condition::Conditions,
        conditions: &physical_plan::WindowConditions,
        columns: &mut crate::operator::query::columnar::Columns<'_>,
    ) -> Result<(), E> {
        if expressions.len() != outputs.len() {
            return Err(Error::InvalidProgram.into());
        }
        let bound_keys = SortKey::bind_all(keys, layout)?;
        let bound_peers = SortKey::bind_all(peers, layout)?;
        let bytes = |row: &Row| row_bytes(row).saturating_add(size_of::<Row>());
        while !filter.finished(keys) {
            if self.ready.len() == 0 {
                self.totals.clear();
                self.result_memory.resize(0)?;
                let mut rows = Vec::new();
                let mut key: Option<Vec<ScalarValue>> = None;
                let mut key_memory = budget.reserve();
                loop {
                    if self.pending.len() == 0 {
                        if self.end {
                            break;
                        }
                        check()?;
                        // Finish session-dependent transitions before advancing
                        // their input, independently of the output batch size.
                        let request = if self.ordered {
                            NonZeroUsize::MIN
                        } else if conditions.pass_through || (keys.is_empty() && peers.is_empty()) {
                            // The single group consumes all input before its
                            // first result can be tested by the run condition.
                            max
                        } else {
                            filter.demand(max)
                        };
                        let Some(batch) = child(request)? else {
                            self.end = true;
                            break;
                        };
                        for row in &batch {
                            self.memory.grow(bytes(row))?;
                        }
                        self.pending = batch.into_iter();
                        continue;
                    }
                    let row = &self.pending.as_slice()[0];
                    let same_partition = match &self.partition {
                        Some(previous) => same_group(previous, row, &bound_keys)?,
                        None => false,
                    };
                    if let Some(previous) = &key {
                        if !same_partition || !same_group(previous, row, &bound_peers)? {
                            break;
                        }
                    } else {
                        if !same_partition {
                            let values = group_keys(row, keys)?;
                            self.partition_memory.resize(row_bytes(&values))?;
                            self.partition = Some(values);
                            self.group = super::Group::new(&[], &[], expressions)?;
                            self.state_memory.resize(self.group.bytes())?;
                        }
                        let values = group_keys(row, peers)?;
                        key_memory.resize(row_bytes(&values))?;
                        key = Some(values);
                    }
                    self.group.accumulate::<E>(
                        row,
                        expressions,
                        layout,
                        eval,
                        &mut self.state_memory,
                    )?;
                    rows.push(self.pending.next().unwrap());
                }
                if rows.is_empty() {
                    return Ok(());
                }
                self.totals = self.group.window_result(expressions, eval)?;
                self.result_memory.resize(row_bytes(&self.totals))?;
                self.ready = rows.into_iter();
            }
            check()?;
            // Do not expand the unread peers into a second batch. Each shared
            // total stays in this group until the last dependent row is written.
            let mut produced = false;
            let mut group = self.ready.by_ref().take(max.get());
            while let Some(mut row) = group.next() {
                let retained = bytes(&row);
                for (total, slot) in self.totals.iter().zip(outputs) {
                    *row.get_mut(slot.0).ok_or(Error::MissingInput)? = total.clone();
                }
                let more = if filter.keep::<E>(&row, &bound_keys, keys, conditions)? {
                    produced = true;
                    columns.append_group(&row, group.len() + 1)?
                } else {
                    !filter.finished(keys)
                };
                drop(row);
                self.memory.release(retained);
                if !more {
                    return Ok(());
                }
            }
            if produced {
                break;
            }
        }
        Ok(())
    }
}

/// Random-access frame operations retain just the current partition.
struct Partition {
    rows: Vec<Row>,
    pending: std::vec::IntoIter<Row>,
    position: Position,
    stopped: bool,
    end: bool,
    memory: Reservation,
    key_memory: Reservation,
    non_nulls: NonNulls,
    index_memory: Reservation,
    groups: Vec<usize>,
    group_memory: Reservation,
    aggregate: Option<(Selection, super::Group)>,
    state_memory: Reservation,
}
impl Partition {
    fn new(outputs: &[(InputSlot, WindowValue)], budget: &MemoryBudget) -> Self {
        let mut non_nulls = NonNulls::default();
        for (_, op) in outputs {
            non_nulls.register(op);
        }
        Self {
            rows: Vec::new(),
            pending: Default::default(),
            position: Default::default(),
            stopped: false,
            end: false,
            memory: budget.reserve(),
            key_memory: budget.reserve(),
            non_nulls,
            index_memory: budget.reserve(),
            groups: Vec::new(),
            group_memory: budget.reserve(),
            aggregate: None,
            state_memory: budget.reserve(),
        }
    }
    fn next<E: From<Error> + From<MemoryLimit>>(
        &mut self,
        child: &mut Pull<'_, E>,
        keys: &[SortKey],
        peers: &[SortKey],
        layout: &RowLayout,
        outputs: &[(InputSlot, WindowValue)],
        frame: Option<&WindowFrame>,
        pass: &[physical_plan::WindowCondition],
        params: &[ScalarValue],
        eval: physical_expr::EvalContext<'_>,
        check: &dyn Fn() -> Result<(), E>,
        max: NonZeroUsize,
    ) -> Batch<E> {
        let bound_keys = SortKey::bind_all(keys, layout)?;
        let bound_peers = SortKey::bind_all(peers, layout)?;
        let bytes = |row: &Row| row_bytes(row).saturating_add(size_of::<Row>());
        if self.position.row == self.rows.len() {
            for row in self.rows.drain(..) {
                self.memory.release(bytes(&row));
            }
            self.position = Position::default();
            self.stopped = false;
            self.aggregate = None;
            self.state_memory.resize(0)?;
            self.groups.clear();
            let mut partition = None::<Row>;
            loop {
                if self.pending.len() == 0 {
                    if self.end {
                        break;
                    }
                    check()?;
                    let Some(batch) = child(max)? else {
                        self.end = true;
                        break;
                    };
                    for row in &batch {
                        self.memory.grow(bytes(row))?;
                    }
                    self.pending = batch.into_iter();
                    continue;
                }
                let row = &self.pending.as_slice()[0];
                if let Some(ref key) = partition {
                    if !same_group(key, row, &bound_keys)? {
                        break;
                    }
                } else {
                    let key = group_keys(row, keys)?;
                    self.key_memory.resize(row_bytes(&key))?;
                    partition = Some(key);
                }
                self.rows.push(self.pending.next().unwrap());
            }
            self.key_memory.resize(0)?;
            self.non_nulls
                .rebuild(&self.rows, eval, &mut self.index_memory)
                .map_err(GroupError::into_operator::<E>)?;
        }
        if self.rows.is_empty() {
            return Ok(None);
        }
        if self.position.row == 0
            && frame.is_some_and(|f| f.unit == sql_types::query::FrameUnit::Groups)
        {
            let mut start = 0;
            while start < self.rows.len() {
                check()?;
                self.groups.push(start);
                let key = group_keys(&self.rows[start], peers)?;
                start += 1;
                while start < self.rows.len() && same_group(&key, &self.rows[start], &bound_peers)?
                {
                    start += 1;
                }
            }
            self.groups.push(self.rows.len());
            self.group_memory
                .resize(self.groups.capacity() * size_of::<usize>())?;
        }
        check()?;
        let count = max.get().min(self.rows.len() - self.position.row);
        let mut batch = Vec::with_capacity(count);
        let mut produced = 0usize;
        for _ in 0..count {
            // The partition owns the original payloads. Leave subsequent
            // rows in it until the consumer requests another batch.
            if produced >= crate::operator::query::columnar::SCAN_BYTES {
                break;
            }
            if self.stopped {
                let mut row = self.rows[self.position.row].clone();
                for c in pass {
                    *row.get_mut(c.slot.0).ok_or(Error::MissingInput)? = ScalarValue::NULL;
                }
                produced = produced.saturating_add(row_bytes(&row));
                batch.push(row);
                self.position.row += 1;
                continue;
            }
            if self.position.row == self.position.peer_end {
                self.position
                    .start_peer_group(&self.rows, peers, &bound_peers, &mut self.key_memory)
                    .map_err(GroupError::into_operator::<E>)?;
            }
            let mut row = self.rows[self.position.row].clone();
            let selected = if let Some(frame) = frame {
                self.position
                    .select(frame, &self.rows, peers, &self.groups, layout, eval)?
            } else {
                Selection::prefix(self.position.peer_end)
            };
            if let Some(frame) = frame.filter(|f| !f.expressions.is_empty()) {
                // Reuse the transition state for identical peers and for
                // growing frames. A moving start or exclusion may remove rows.
                let mut append = selected.clone();
                let mut retained = Vec::new();
                let mut overlap_end = 0;
                let mut group = match self.aggregate.take() {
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
                                if !acc.remove(program,&self.rows[index],*slot,*filter,eval)? {
                                    reuse=false;
                                    break;
                                }
                                self.state_memory.release(before);
                                self.state_memory.grow(acc.bytes())?;
                            }
                            if reuse {
                                bytes=bytes.saturating_add(acc.bytes());
                                group.states[i]=super::State::User(acc);
                                retained[i]=true;
                            }
                        }
                        self.state_memory.resize(bytes)?;
                        if retained.iter().all(|&keep|keep) {append.0[0].start=overlap_end;}
                        group
                    }
                    _ => {
                        // Reused groups still own their variable-length
                        // payloads. Reset the reservation only on replacement.
                        let group = super::Group::new(&[], &[], &frame.expressions)?;
                        self.state_memory.resize(group.bytes())?;
                        group
                    }
                };
                for index in append.0.into_iter().flatten() {
                    if index.is_multiple_of(1024) {
                        check()?;
                    }
                    group
                        .advance_except(
                            &self.rows[index],
                            &frame.expressions,
                            layout,
                            eval,
                            &mut self.state_memory,
                            if index < overlap_end { &retained } else { &[] },
                        )
                        .map_err(GroupError::into_operator::<E>)?;
                }
                let values = group.window_result(&frame.expressions, eval)?;
                for (slot, value) in frame.outputs.iter().zip(values) {
                    *row.get_mut(slot.0).ok_or(Error::MissingInput)? = value;
                }
                self.aggregate = Some((selected.clone(), group));
            }
            for (slot, op) in outputs {
                *row.get_mut(slot.0).ok_or(Error::MissingInput)? = self.position.evaluate(
                    &self.rows,
                    &selected,
                    op,
                    params,
                    eval,
                    &self.non_nulls,
                )?;
            }
            self.stopped = !super::run_condition::accepts(&row, pass)?;
            self.position.row += 1;
            produced = produced.saturating_add(row_bytes(&row));
            batch.push(row);
        }
        Ok(Some(batch))
    }
}
