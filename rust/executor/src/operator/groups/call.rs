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

//! Each group owns the transition state of its built-in aggregate calls.

use super::{Error, GroupError, ScalarValue};
use crate::operator::memory::Reservation;
use physical_plan::AggregateCall;
use sql_function::{AggregateState, FunctionContext};

#[derive(Clone, Default)]
pub(super) struct Accumulator(Option<AggregateState>);

impl Accumulator {
    pub(super) fn advance(
        &mut self,
        call: &AggregateCall,
        row: &[ScalarValue],
        context: &FunctionContext<'_>,
        memory: &mut Reservation,
    ) -> Result<(), GroupError> {
        // A heap-backed initial value belongs to the plan. Only a state
        // saved by an earlier advance has charged this group.
        let (previous, charged) = match self.0.take() {
            Some(state) => {
                let bytes = state.retained_bytes();
                (state, bytes)
            }
            None => (call.function().initial.clone(), 0),
        };
        let mut inputs = call
            .inputs()
            .map(|slot| row.get(slot.0).ok_or(Error::MissingInput));
        let first = inputs.next().transpose()?;
        let second = inputs.next().transpose()?;
        let next = call
            .function()
            .advance_inputs(previous, first, second, Some(context))
            .map_err(Error::from)?;
        let retained = next.retained_bytes();
        if retained > charged {
            memory.grow(retained - charged)?;
        } else {
            memory.release(charged - retained);
        }
        self.0 = Some(next);
        Ok(())
    }

    pub(super) fn finish(self, call: &AggregateCall) -> Result<ScalarValue, Error> {
        let state = self.0.unwrap_or_else(|| call.function().initial.clone());
        Ok(call.function().finish(state)?)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::operator::MemoryBudget;
    use physical_expr::InputSlot;
    use sql_types::postgres::{builtins::procedure, routines::AggregateDefinition};
    use sql_types::Oid;

    fn count(transition: Oid, seed: i64, arity: usize) -> AggregateCall {
        AggregateCall::with_arguments(
            AggregateDefinition {
                transition,
                transition_strict: true,
                final_function: Oid::INVALID,
                state_type: Oid::INT8,
                result_type: Oid::INT8,
                initial_value: Some(seed.to_string()),
            },
            InputSlot(1),
            arity,
        )
        .unwrap()
    }

    #[test]
    fn average_charges_its_heap_state_once_per_group() {
        let call = AggregateCall::new(
            AggregateDefinition {
                transition: procedure::FLOAT8_ACCUM,
                transition_strict: true,
                final_function: procedure::FLOAT8_AVG,
                state_type: Oid::FLOAT8_ARRAY,
                result_type: Oid::FLOAT8,
                initial_value: Some("{0,0,0}".into()),
            },
            Some(InputSlot(0)),
        )
        .unwrap();
        let budget = MemoryBudget::new(call.function().initial.retained_bytes(), None);
        sql_function::with_standalone_context(|context| {
            let mut memory = budget.reserve();
            let mut first = Accumulator::default();
            for value in [2.0, 4.0] {
                let row = [ScalarValue::double(value)];
                assert!(first.advance(&call, &row, &context, &mut memory).is_ok());
            }
            let mut second = Accumulator::default();
            assert!(matches!(
                second.advance(&call, &[ScalarValue::double(1.0)], &context, &mut memory),
                Err(GroupError::Memory(_))
            ));
            assert_eq!(first.finish(&call).unwrap(), ScalarValue::double(3.0));
        });
    }

    #[test]
    fn count_checks_overflow_on_each_row() {
        let mut memory = MemoryBudget::new(usize::MAX, None).reserve();
        for (transition, seed) in [
            (procedure::INT8INC, i64::MAX),
            (procedure::INT8DEC, i64::MIN),
        ] {
            let call = count(transition, seed, 0);
            sql_function::with_standalone_context(|context| {
                let mut accumulator = Accumulator::default();
                assert!(matches!(
                    accumulator.advance(&call, &[], &context, &mut memory),
                    Err(GroupError::Scalar(Error::IntegerDomainOutOfRange))
                ));
            });
        }
    }

    #[test]
    fn paired_count_distinguishes_null_from_a_missing_input() {
        let call = count(procedure::INT8INC_FLOAT8_FLOAT8, 0, 2);
        let mut memory = MemoryBudget::new(usize::MAX, None).reserve();
        let mut row = [
            ScalarValue::NULL,
            ScalarValue::double(1.0),
            ScalarValue::NULL,
        ];
        sql_function::with_standalone_context(|context| {
            let mut accumulator = Accumulator::default();
            assert!(accumulator
                .advance(&call, &row, &context, &mut memory)
                .is_ok());
            assert_eq!(
                accumulator.clone().finish(&call).unwrap(),
                ScalarValue::bigint(0)
            );
            row[2] = ScalarValue::double(2.0);
            assert!(accumulator
                .advance(&call, &row, &context, &mut memory)
                .is_ok());
            assert_eq!(accumulator.finish(&call).unwrap(), ScalarValue::bigint(1));

            let mut other = Accumulator::default();
            assert!(matches!(
                other.advance(&call, &row[..2], &context, &mut memory),
                Err(GroupError::Scalar(Error::MissingInput))
            ));
        });
    }
}
