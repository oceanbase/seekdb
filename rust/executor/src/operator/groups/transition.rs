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

//! Per-group state for a catalog transition program. An empty state and a
//! NULL returned by a strict function have different first-input behavior.
use super::{Error, InputSlot, ScalarValue, Source};
use physical_plan::Transition;
use physical_expr::{ColumnEvaluation, EvalContext};

pub(super) struct Accumulator {
    value: ScalarValue,
    count: usize,
    previous: Option<SortRow>,
}

impl Accumulator {
    pub(super) fn new(program: &Transition) -> Self {
        Self {
            value: program.initial.clone(),
            count: 0,
            previous: None,
        }
    }

    pub(super) fn bytes(&self) -> usize {
        self.value.retained_payload_bytes()
            .saturating_add(self.previous.as_ref().map_or(0, SortRow::retained_bytes))
    }

    /// The input sort already groups duplicate arguments. Keep one accepted
    /// tuple and advance immediately alongside the unsorted transitions.
    pub(super) fn advance_distinct(
        &mut self,
        program: &Transition,
        source: Source<'_>,
        slot: InputSlot,
        filter: Option<InputSlot>,
        order: &[SortKey],
        layout: &RowLayout,
        eval: EvalContext<'_>,
    ) -> Result<(), Error> {
        if !Self::accepts(program, source, slot, filter)? {
            return Ok(());
        }
        let next = SortRow::new(source.retain_keys(order)?, 0);
        if let Some(previous) = &self.previous {
            let mut keys = SortKey::bind_all(order, layout)?;
            for (index, key) in keys.iter_mut().enumerate() {
                key.key.slot = InputSlot(index);
            }
            if crate::operator::sort::compare(previous, &next, &keys)?.is_eq() {
                return Ok(());
            }
        }
        self.previous = Some(next);
        self.step(program, source, slot, eval)
    }

    fn accepts(
        program: &Transition,
        source: Source<'_>,
        slot: InputSlot,
        filter: Option<InputSlot>,
    ) -> Result<bool, Error> {
        if !source.passes(filter)? { return Ok(false); }
        if program.strict {
            for argument in 0..program.arity {
                if source.is_null(InputSlot(slot.0 + argument))? { return Ok(false); }
            }
        }
        Ok(true)
    }

    // Slot zero is the state. Read each argument from its original position
    // only when evaluation of the transition actually reaches that input.
    fn evaluate(
        &self,
        program: &Transition,
        source: Source<'_>,
        slot: InputSlot,
        expression: &physical_expr::PhysicalExpr,
        eval: EvalContext<'_>,
    ) -> Result<ScalarValue, Error> {
        let read = |argument: InputSlot, _: &sql_types::SqlType| {
            match argument.0 {
                0 => Ok(self.value.clone()),
                index if index <= program.arity =>
                    Ok(source.value(InputSlot(slot.0 + index - 1))?.into_owned()),
                _ => Err(Error::MissingInput),
            }
        };
        let evaluation = ColumnEvaluation::borrowed(&read, &[], eval);
        evaluation.value(expression)
    }

    pub(super) fn advance(
        &mut self,
        program: &Transition,
        source: Source<'_>,
        slot: InputSlot,
        filter: Option<InputSlot>,
        eval: EvalContext<'_>,
    ) -> Result<(), Error> {
        if !Self::accepts(program, source, slot, filter)? {
            return Ok(());
        }
        self.step(program, source, slot, eval)
    }

    fn step(
        &mut self,
        program: &Transition,
        source: Source<'_>,
        slot: InputSlot,
        eval: EvalContext<'_>,
    ) -> Result<(), Error> {
        if program.strict && self.value.is_null() {
            if self.count > 0 {
                return Ok(());
            }
            if program.arity == 0 { return Err(Error::InvalidProgram); }
            self.value = source.value(slot)?.into_owned();
        } else {
            self.value = self.evaluate(program, source, slot, &program.step, eval)?;
            if self.value.is_null() && program.inverse.is_some() {
                return Err(Error::Function(Box::new(sql_error::Diagnostic::error(
                    sql_error::SqlState::NULL_VALUE_NOT_ALLOWED,
                    "moving-aggregate transition function must not return null",
                ))));
            }
        }
        self.count += 1;
        Ok(())
    }

    /// False requests a restart of this state alone. Removing its last
    /// participating tuple always restores the initial state without a call.
    pub(super) fn remove(
        &mut self,
        program: &Transition,
        source: Source<'_>,
        slot: InputSlot,
        filter: Option<InputSlot>,
        eval: EvalContext<'_>,
    ) -> Result<bool, Error> {
        if !Self::accepts(program, source, slot, filter)? {
            return Ok(true);
        }
        if self.count == 1 {
            *self = Self::new(program);
            return Ok(true);
        }
        let Some(inverse) = &program.inverse else {
            return Ok(false);
        };
        if self.count == 0 {
            return Err(Error::InvalidProgram);
        }
        let next = self.evaluate(program, source, slot, inverse, eval)?;
        if next.is_null() {
            return Ok(false);
        }
        self.value = next;
        self.count -= 1;
        Ok(true)
    }

    pub(super) fn finish(
        &self,
        program: &Transition,
        eval: EvalContext<'_>,
    ) -> Result<ScalarValue, Error> {
        match &program.finish {
            None => Ok(self.value.clone()),
            Some(finish) => {
                ColumnEvaluation::values(std::slice::from_ref(&self.value), &[], eval).value(finish)
            }
        }
    }
}

use super::{GroupError, MemoryLimit, RowLayout, SortKey};
use crate::operator::memory::Reservation;
use crate::operator::spill::SortRow;

/// Store just the argument tuple and any extra ORDER BY expressions.
/// Ordering belongs to the call, so unrelated aggregates can share a group.
#[derive(Default)]
pub(super) struct Ordered {
    pub(super) rows: Vec<SortRow>,
}

impl Ordered {
    pub(super) fn push(
        &mut self,
        program: &Transition,
        source: Source<'_>,
        slot: InputSlot,
        filter: Option<InputSlot>,
        order: &[SortKey],
        memory: &mut Reservation,
    ) -> Result<(), GroupError> {
        if !Accumulator::accepts(program, source, slot, filter)? {
            return Ok(());
        }
        let end = order
            .iter()
            .map(|key| key.slot.0 + 1)
            .fold(slot.0 + program.arity, usize::max);
        self.store(source.retain(slot, end - slot.0)?, memory)
    }

    pub(super) fn store(
        &mut self,
        tuple: Vec<ScalarValue>,
        memory: &mut Reservation,
    ) -> Result<(), GroupError> {
        let entry = SortRow::new(tuple, self.rows.len());
        memory.grow(entry.retained_bytes())?;
        super::array::reserve(&mut self.rows, memory)?;
        self.rows.push(entry);
        Ok(())
    }

    pub(super) fn run<E: From<Error> + From<MemoryLimit>>(
        &mut self,
        program: &Transition,
        slot: InputSlot,
        order: &[SortKey],
        distinct: bool,
        layout: &RowLayout,
        eval: EvalContext<'_>,
        memory: &mut Reservation,
        check: &dyn Fn() -> Result<(), E>,
    ) -> Result<Accumulator, E> {
        let mut acc = Accumulator::new(program);
        memory.grow(acc.bytes())?;
        self.visit(
            slot,
            order,
            distinct,
            false,
            layout,
            memory,
            check,
            |values, memory| {
                memory.release(acc.bytes());
                acc.advance(program, Source::Stored(values), InputSlot(0), None, eval)?;
                memory.grow(acc.bytes())?;
                Ok(())
            },
        )?;
        Ok(acc)
    }

    pub(super) fn visit<E: From<Error> + From<MemoryLimit>>(
        &mut self,
        slot: InputSlot,
        order: &[SortKey],
        distinct: bool,
        presorted: bool,
        layout: &RowLayout,
        memory: &mut Reservation,
        check: &dyn Fn() -> Result<(), E>,
        mut advance: impl FnMut(&[ScalarValue], &mut Reservation) -> Result<(), E>,
    ) -> Result<(), E> {
        let mut keys = SortKey::bind_all(order, layout)?;
        for key in &mut keys {
            key.key.slot.0 = key
                .key
                .slot
                .0
                .checked_sub(slot.0)
                .ok_or(Error::InvalidProgram)?;
        }
        if !presorted {
            crate::operator::sort::sort(&mut self.rows, &keys, check)?;
        }
        let mut retained = self.rows.capacity().saturating_mul(size_of::<SortRow>());
        for (i, row) in self.rows.iter().enumerate() {
            if i.is_multiple_of(1024) {
                check()?;
            }
            retained = retained.saturating_add(row.retained_bytes());
            let values = row.values()?;
            if distinct
                && i > 0
                && crate::operator::sort::compare(&self.rows[i - 1], row, &keys)?.is_eq()
            {
                continue;
            }
            advance(values, memory)?;
        }
        memory.release(retained);
        Ok(())
    }
}
