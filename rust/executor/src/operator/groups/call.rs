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

#[derive(Clone)]
pub(super) struct Accumulator(AggregateState);

impl Accumulator {
    pub(super) fn new(call: &AggregateCall) -> Self {
        Self(call.function().initial.clone())
    }

    #[inline]
    pub(super) fn advance(
        &mut self,
        call: &AggregateCall,
        row: &[ScalarValue],
        context: &FunctionContext<'_>,
        memory: &mut Reservation,
    ) -> Result<(), GroupError> {
        let mut inputs = call
            .inputs()
            .map(|slot| row.get(slot.0).ok_or(Error::MissingInput));
        let first = inputs.next().transpose()?;
        let second = inputs.next().transpose()?;
        let before = self.0.retained_bytes();
        let result = call
            .function()
            .advance_inputs(&mut self.0, first, second, context)
            .map_err(|error| GroupError::Scalar(error.into()))
            .and_then(|()| {
                let after = self.0.retained_bytes();
                if after > before {
                    memory.grow(after - before)?;
                } else {
                    memory.release(before - after);
                }
                Ok(())
            });
        if result.is_err() {
            // Discard any partially updated state and its original charge.
            self.0 = AggregateState::Empty;
            memory.release(before);
        }
        result
    }

    pub(super) fn finish(self, call: &AggregateCall) -> Result<ScalarValue, Error> {
        Ok(call.function().finish(self.0)?)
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
    fn floating_average_reserves_its_initial_state_once_per_group() {
        use super::super::{plain, AggregateExpr, Group, RowLayout};
        let average = AggregateCall::with_arguments(
            AggregateDefinition {
                transition: procedure::FLOAT8_ACCUM,
                transition_strict: true,
                final_function: procedure::FLOAT8_AVG,
                state_type: Oid::FLOAT8_ARRAY,
                result_type: Oid::FLOAT8,
                initial_value: Some("{0,0,0}".into()),
            },
            InputSlot(0),
            1,
        )
        .unwrap();
        let payload = average.function().initial.retained_bytes();
        let expressions = [AggregateExpr::Call(average)];
        let layout = RowLayout::new(vec![sql_types::ColumnDesc::new(Oid::FLOAT8.sql_type(), true)]);
        let base = Group::new(&[], &[], &expressions).unwrap().bytes();
        let run = |budget: &MemoryBudget| {
            physical_expr::with_test_context(|context| {
                plain::<GroupError>(
                    &expressions, &layout, &[], context, &|| Ok(()), budget,
                    |receive| {
                        receive(&[ScalarValue::NULL])?;
                        receive(&[ScalarValue::double(3.0)])?;
                        receive(&[ScalarValue::double(5.0)])
                    },
                )
            })
        };
        let short = MemoryBudget::new(base, None);
        assert!(matches!(run(&short), Err(GroupError::Memory(_))));
        assert!(short.reserve().grow(base).is_ok());
        let exact = MemoryBudget::new(base + payload, None);
        for _ in 0..2 {
            assert_eq!(run(&exact).ok(), Some(vec![ScalarValue::double(4.0)]));
        }
    }

    #[test]
    fn numeric_growth_failure_releases_the_previous_payload() {
        let average = AggregateCall::new(
            AggregateDefinition {
                transition: procedure::INT8_AVG_ACCUM,
                transition_strict: false,
                final_function: procedure::NUMERIC_POLY_AVG,
                state_type: Oid::INTERNAL,
                result_type: Oid::NUMERIC,
                initial_value: None,
            },
            Some(InputSlot(0)),
        )
        .unwrap();
        sql_function::with_standalone_context(|context| {
            let mut initial = average.function().initial.clone();
            let one = ScalarValue::bigint(1);
            average
                .function()
                .advance_inputs(&mut initial, Some(&one), None, &context)
                .unwrap();
            let limit = initial.retained_bytes();
            let budget = MemoryBudget::new(limit, None);
            let mut memory = budget.reserve();
            let mut accumulator = Accumulator::new(&average);
            assert!(accumulator.advance(&average, &[one], &context, &mut memory).is_ok());
            assert!(matches!(
                accumulator.advance(&average, &[ScalarValue::bigint(i64::MAX)], &context, &mut memory),
                Err(GroupError::Memory(_))
            ));
            assert!(budget.reserve().grow(limit).is_ok());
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
                let mut accumulator = Accumulator::new(&call);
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
            let mut accumulator = Accumulator::new(&call);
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

            let mut other = Accumulator::new(&call);
            assert!(matches!(
                other.advance(&call, &row[..2], &context, &mut memory),
                Err(GroupError::Scalar(Error::MissingInput))
            ));
        });
    }
}
