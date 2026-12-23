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

//! Install aggregate support functions once when building the execution plan.
//! Each group owns an independent copy of the initial transition state.

use scalar::{Error, InputSlot};
use sql_function::{AggregateInfo, AggregateState, FunctionManager};
use sql_types::postgres::routines::AggregateDefinition;
use values::ScalarValue;

#[derive(Clone, Debug)]
pub struct AggregateCall {
    input: Option<InputSlot>,
    second: Option<InputSlot>,
    function: AggregateInfo,
}

impl AggregateCall {
    pub fn new(definition: AggregateDefinition, input: Option<InputSlot>) -> Option<Self> {
        Self::with_arguments(definition, input.unwrap_or(InputSlot(0)), usize::from(input.is_some()))
    }

    pub fn range(definition:&AggregateDefinition, input:InputSlot, ty:&sql_types::SqlType)->Option<Self>{
        Some(Self {input:Some(input),second:None,function:FunctionManager::prepare_range_aggregate(definition,ty)?})
    }

    pub fn with_arguments(definition: AggregateDefinition, start: InputSlot, arity: usize) -> Option<Self> {
        Some(Self {
            input: (arity > 0).then_some(start),
            second: (arity == 2).then(|| InputSlot(start.0 + 1)),
            function: FunctionManager::prepare_aggregate_inputs(definition, arity)?,
        })
    }

    pub fn partition_calls(&self, state: InputSlot) -> Option<(Self, Self)> {
        Some(self.split(state, self.function.split_moments(self.second.is_some())?))
    }

    /// Only an argument-free count can be moved across a join without
    /// evaluating an expression on the matching pair.
    pub fn is_row_count(&self) -> bool {
        self.input.is_none() && matches!(self.function.initial, AggregateState::Integer(0))
            && self.function.split_exact().is_some()
    }

    pub fn row_count_calls(&self, state: InputSlot) -> Option<(Self, Self)> {
        if self.input.is_some() { return None; }
        self.parallel_calls(state)
    }

    pub fn parallel_calls(&self, state: InputSlot) -> Option<(Self, Self)> {
        Some(self.split(state, self.function.split_exact()?))
    }

    fn split(&self, state: InputSlot, (partial, combine): (AggregateInfo, AggregateInfo)) -> (Self, Self) {
        (
            Self { input: self.input, second: self.second, function: partial },
            Self { input: Some(state), second: None, function: combine },
        )
    }

    pub fn inputs(&self) -> impl Iterator<Item = InputSlot> {
        self.input.into_iter().chain(self.second)
    }

    pub fn unary_input(&self) -> Option<InputSlot> {
        self.input.filter(|_| self.second.is_none())
    }

    pub fn is_partial(&self) -> bool { self.function.is_partial() }
    pub fn is_combine(&self) -> bool { self.function.is_combine() }

    pub(crate) fn initial(&self) -> AggregateState {
        self.function.initial.clone()
    }

    pub(crate) fn advance(
        &self,
        state: AggregateState,
        row: &[ScalarValue],
        context: &sql_function::FunctionContext<'_>,
    ) -> Result<AggregateState, Error> {
        let input = self
            .input
            .map(|slot| row.get(slot.0).ok_or(Error::MissingInput))
            .transpose()?;
        let second = self.second.map(|slot| row.get(slot.0).ok_or(Error::MissingInput)).transpose()?;
        Ok(self.function.advance_inputs(state, input, second, Some(context))?)
    }

    pub(crate) fn finish(&self, state: AggregateState) -> Result<ScalarValue, Error> {
        Ok(self.function.finish(state)?)
    }

    #[cfg(test)]
    pub(crate) fn fixture(
        transition: sql_types::Oid,
        input: Option<InputSlot>,
        initial_value: Option<i64>,
    ) -> Option<Self> {
        use sql_types::{postgres::builtins::procedure, Oid};
        let signature = procedure::signature(transition)?;
        let internal = signature.result == Oid::INTERNAL;
        Self::new(
            AggregateDefinition {
                transition,
                transition_strict: signature.null_behavior.is_strict(),
                state_type: signature.result,
                final_function: if internal {
                    procedure::NUMERIC_POLY_SUM
                } else {
                    Oid::INVALID
                },
                result_type: if internal { Oid::NUMERIC } else { Oid::INT8 },
                initial_value: initial_value.map(|seed| seed.to_string()),
            },
            input,
        )
    }
}

#[test]
fn aggregate_call_requires_compatible_input_and_seed() {
    use sql_types::postgres::builtins::procedure::*;
    let slot = Some(InputSlot(0));
    for rows in [INT8INC, INT8DEC] {
        assert!(AggregateCall::fixture(rows, slot, Some(0)).is_none());
        assert!(AggregateCall::fixture(rows, None, None).is_none());
    }
    for values in [INT8INC_ANY, INT8DEC_ANY] {
        assert!(AggregateCall::fixture(values, None, Some(0)).is_none());
        assert!(AggregateCall::fixture(values, slot, None).is_none());
    }
    assert!(AggregateCall::fixture(INT4_SUM, None, None).is_none());
    assert!(AggregateCall::fixture(INT8_AVG_ACCUM, None, None).is_none());
    assert!(AggregateCall::fixture(INT8_AVG_ACCUM, slot, Some(0)).is_none());
}

#[test]
fn count_checks_overflow_on_each_row() {
    use sql_types::postgres::builtins::procedure::{INT8DEC, INT8INC};
    for (transition, seed) in [(INT8INC, i64::MAX), (INT8DEC, i64::MIN)] {
        let call = AggregateCall::fixture(transition, None, Some(seed)).unwrap();
        assert!(matches!(
            sql_function::with_standalone_context(|ctx| call.advance(call.initial(), &[], &ctx)),
            Err(Error::IntegerDomainOutOfRange)
        ));
    }
}
