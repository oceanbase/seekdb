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
use sql_types::postgres::routines::AggregateDefinition;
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
    /// Signature checks belong to the catalog. Here we also check the actual
    /// state representation: different internal states all have OID 2281.
    pub fn resolve(
        definition: &AggregateDefinition,
        input: Option<InputSlot>,
        result: Oid,
    ) -> Option<Self> {
        let state = definition.state_type;
        let initial = definition.initial_value.map(i128::from);
        let transition: Transition = match (definition.transition_function, state, input) {
            // int8inc / int8inc_any and their inverse functions are strict.
            (Oid(1219), Oid::INT8, None) | (Oid(2804), Oid::INT8, Some(_)) if initial.is_some() => {
                increment
            }
            (Oid(3546), Oid::INT8, None) | (Oid(3547), Oid::INT8, Some(_)) if initial.is_some() => {
                decrement
            }
            (Oid(1840 | 1841), Oid::INT8, Some(_)) => integer_sum,
            (Oid(2746), Oid::INTERNAL, Some(_)) if initial.is_none() => integer_sum,
            _ => return None,
        };
        let finalize: Finalize = match (state, definition.final_function, result) {
            (Oid::INT8, Oid::INVALID, Oid::INT8) => int8_result,
            (Oid::INTERNAL, Oid(3388), Oid::NUMERIC) => numeric_poly_sum,
            _ => return None,
        };
        Some(Self {
            input,
            initial,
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
fn incompatible_internal_states_fail_during_planning() {
    let mut definition = AggregateDefinition {
        state_type: Oid::INTERNAL,
        transition_function: Oid(2746),
        final_function: Oid(3388),
        initial_value: None,
    };
    let slot = Some(InputSlot(0));
    assert!(AggregateCall::resolve(&definition, slot, Oid::NUMERIC).is_some());
    // numeric_sum and numeric_poly_sum have the same SQL signature, but the
    // former cannot finalize int8_avg_accum's internal state.
    definition.final_function = Oid(3178);
    assert!(AggregateCall::resolve(&definition, slot, Oid::NUMERIC).is_none());
}
