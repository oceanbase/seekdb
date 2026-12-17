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

use scalar::{Decimal, Error, InputSlot};
use sql_types::postgres::routines::AggregateImplementation;
use sql_types::Oid;
use values::ScalarValue;

type State = Option<i128>;
type Transition = fn(State, Option<&ScalarValue>) -> Result<State, Error>;
type Finalize = fn(State) -> Result<ScalarValue, Error>;

#[derive(Debug)]
pub struct AggregateCall {
    input: Option<InputSlot>,
    initial: State,
    transition: Transition,
    finalize: Finalize,
}

impl AggregateCall {
    /// Planning has selected a compatible transition and final function.
    /// Check the input slot and seed before installing them for all groups.
    pub fn new(
        implementation: AggregateImplementation,
        input: Option<InputSlot>,
        initial: Option<i64>,
    ) -> Option<Self> {
        use AggregateImplementation::*;
        let (transition, finalize): (Transition, Finalize) = match (implementation, input, initial)
        {
            (IncrementRows, None, Some(_)) | (IncrementNonNull, Some(_), Some(_)) => {
                (increment, int8_result)
            }
            (DecrementRows, None, Some(_)) | (DecrementNonNull, Some(_), Some(_)) => {
                (decrement, int8_result)
            }
            (IntegerSum, Some(_), _) => (integer_sum, int8_result),
            (BigintSum, Some(_), None) => (integer_sum, numeric_poly_sum),
            _ => return None,
        };
        Some(Self {
            input,
            initial: initial.map(i128::from),
            transition,
            finalize,
        })
    }

    pub(crate) fn initial(&self) -> State {
        self.initial
    }

    pub(crate) fn advance(&self, state: State, row: &[ScalarValue]) -> Result<State, Error> {
        let input = self
            .input
            .map(|slot| row.get(slot.0).ok_or(Error::MissingInput))
            .transpose()?;
        (self.transition)(state, input)
    }

    pub(crate) fn finish(&self, state: State) -> Result<ScalarValue, Error> {
        (self.finalize)(state)
    }
}

fn increment(state: State, input: Option<&ScalarValue>) -> Result<State, Error> {
    change_count(state, input, 1)
}

fn decrement(state: State, input: Option<&ScalarValue>) -> Result<State, Error> {
    change_count(state, input, -1)
}

fn change_count(state: State, input: Option<&ScalarValue>, delta: i128) -> Result<State, Error> {
    if input.is_some_and(ScalarValue::is_null) {
        return Ok(state);
    }
    let value = state.ok_or(Error::InvalidRow)? + delta;
    i64::try_from(value).map_err(|_| Error::IntegerDomainOutOfRange)?;
    Ok(Some(value))
}

fn integer_sum(state: State, input: Option<&ScalarValue>) -> Result<State, Error> {
    let Some(value) = input.ok_or(Error::MissingInput)?.as_i64()? else {
        return Ok(state);
    };
    let sum = state
        .unwrap_or_default()
        .checked_add(i128::from(value))
        .ok_or(Error::IntegerDomainOutOfRange)?;
    Ok(Some(sum))
}

fn int8_result(state: State) -> Result<ScalarValue, Error> {
    match state {
        None => Ok(ScalarValue::NULL),
        Some(value) => Ok(ScalarValue::bigint(
            i64::try_from(value).map_err(|_| Error::IntegerDomainOutOfRange)?,
        )),
    }
}

fn numeric_poly_sum(state: State) -> Result<ScalarValue, Error> {
    let Some(value) = state else {
        return Ok(ScalarValue::NULL);
    };
    let result = Oid::NUMERIC.sql_type();
    let value = Decimal::from_integer(value)
        .cast(&result)
        .map_err(Error::Decimal)?;
    Ok(ScalarValue::decimal_with_type(&result, value)?)
}

#[test]
fn aggregate_call_requires_compatible_input_and_seed() {
    use AggregateImplementation::*;
    let slot = Some(InputSlot(0));
    for rows in [IncrementRows, DecrementRows] {
        assert!(AggregateCall::new(rows, slot, Some(0)).is_none());
        assert!(AggregateCall::new(rows, None, None).is_none());
    }
    for values in [IncrementNonNull, DecrementNonNull] {
        assert!(AggregateCall::new(values, None, Some(0)).is_none());
        assert!(AggregateCall::new(values, slot, None).is_none());
    }
    assert!(AggregateCall::new(IntegerSum, None, None).is_none());
    assert!(AggregateCall::new(BigintSum, None, None).is_none());
    assert!(AggregateCall::new(BigintSum, slot, Some(0)).is_none());
}

#[test]
fn count_checks_overflow_on_each_row() {
    use AggregateImplementation::{DecrementRows, IncrementRows};
    for (implementation, seed) in [(IncrementRows, i64::MAX), (DecrementRows, i64::MIN)] {
        let call = AggregateCall::new(implementation, None, Some(seed)).unwrap();
        assert!(matches!(
            call.advance(call.initial(), &[]),
            Err(Error::IntegerDomainOutOfRange)
        ));
    }
}
