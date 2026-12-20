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
use super::{Error, InputSlot, ScalarValue};
use crate::plan::Transition;
use scalar::EvalContext;

pub(super) struct Accumulator {
    value: ScalarValue,
    count: usize,
}

impl Accumulator {
    pub(super) fn new(program: &Transition) -> Self {
        Self {
            value: program.initial.clone(),
            count: 0,
        }
    }

    pub(super) fn bytes(&self) -> usize {
        self.value.retained_payload_bytes()
    }

    fn input<'a>(
        program: &Transition,
        row: &'a [ScalarValue],
        slot: InputSlot,
        filter: Option<InputSlot>,
    ) -> Result<Option<&'a [ScalarValue]>, Error> {
        if let Some(filter) = filter {
            if row.get(filter.0).ok_or(Error::InvalidRow)?.truth()? != scalar::Truth::True {
                return Ok(None);
            }
        }
        let args = row
            .get(slot.0..)
            .and_then(|tail| tail.get(..program.arity))
            .ok_or(Error::InvalidRow)?;
        Ok((!program.strict || !args.iter().any(ScalarValue::is_null)).then_some(args))
    }

    fn arguments(&self, inputs: &[ScalarValue]) -> Vec<ScalarValue> {
        let mut args = Vec::with_capacity(inputs.len() + 1);
        args.push(self.value.clone());
        args.extend_from_slice(inputs);
        args
    }

    pub(super) fn advance(
        &mut self,
        program: &Transition,
        row: &[ScalarValue],
        slot: InputSlot,
        filter: Option<InputSlot>,
        eval: EvalContext<'_>,
    ) -> Result<(), Error> {
        let Some(value) = Self::input(program, row, slot, filter)? else {
            return Ok(());
        };
        if program.strict && self.value.is_null() {
            if self.count > 0 {
                return Ok(());
            }
            self.value = value.first().ok_or(Error::InvalidProgram)?.clone();
        } else {
            self.value = program
                .step
                .evaluate_with_context(&self.arguments(value), eval)?;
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
        row: &[ScalarValue],
        slot: InputSlot,
        filter: Option<InputSlot>,
        eval: EvalContext<'_>,
    ) -> Result<bool, Error> {
        let Some(value) = Self::input(program, row, slot, filter)? else {
            return Ok(true);
        };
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
        let next = inverse.evaluate_with_context(&self.arguments(value), eval)?;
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
            Some(f) => f.evaluate_with_context(std::slice::from_ref(&self.value), eval),
        }
    }
}
