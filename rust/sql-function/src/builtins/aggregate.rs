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

//! Aggregate support procedures and window kernels have their own protocols.
//! In particular, an internal transition state is not a SQL argument.

use crate::{FunctionError, FunctionManager, FunctionRegistry};
use sql_types::{
    postgres::{builtins::procedure, routines::AggregateDefinition},
    Oid,
};
use values::{Decimal, ScalarValue};

#[derive(Clone, Copy, Debug, Default)]
pub struct AggregateState(Option<i128>);

pub(crate) type Transition =
    fn(AggregateState, Option<&ScalarValue>) -> Result<AggregateState, FunctionError>;
pub(crate) type Finalize = fn(AggregateState) -> Result<ScalarValue, FunctionError>;
pub(crate) type Window = fn(i64) -> Result<ScalarValue, FunctionError>;

/// The window operator manages partitions and supplies the one-based position.
#[derive(Clone, Copy)]
pub struct WindowInfo(Window);

impl WindowInfo {
    pub fn invoke(self, position: i64) -> Result<ScalarValue, FunctionError> {
        (self.0)(position)
    }
}

#[derive(Debug)]
pub struct AggregateInfo {
    pub initial: AggregateState,
    strict: bool,
    transition: Transition,
    finalize: Finalize,
}

impl FunctionManager {
    pub fn prepare_window(oid: Oid) -> Option<WindowInfo> {
        FunctionRegistry::window(oid).map(WindowInfo)
    }

    pub fn prepare_aggregate(
        definition: AggregateDefinition,
        has_input: bool,
    ) -> Option<AggregateInfo> {
        let signature = procedure::signature(definition.transition)?;
        let state = definition.state_type;
        if signature.args.first() != Some(&state)
            || signature.args.len() != 1 + usize::from(has_input)
            || signature.result != state
            || signature.null_behavior.is_strict() != definition.transition_strict
            || (definition.transition_strict && definition.initial_value.is_none()
                && definition.transition != procedure::INT4PL)
        {
            return None;
        }
        // pg_aggregate stores the seed in the transition type's text format.
        let initial = match definition.initial_value {
            None => None,
            Some(text) if state == Oid::INT8 => Some(i128::from(text.parse::<i64>().ok()?)),
            Some(_) => return None,
        };
        let finalize = if definition.final_function == Oid::INVALID {
            if state != definition.result_type { return None; }
            match state {
                Oid::INT4 => int4_result as Finalize,
                Oid::INT8 => int8_result as Finalize,
                _ => return None,
            }
        } else {
            let signature = procedure::signature(definition.final_function)?;
            if signature.args != [state] || signature.result != definition.result_type {
                return None;
            }
            FunctionRegistry::final_function(definition.final_function)?
        };
        Some(AggregateInfo {
            initial: AggregateState(initial),
            strict: definition.transition_strict,
            transition: match definition.transition {
                procedure::INT4PL => int4_add,
                oid => FunctionRegistry::transition(oid)?,
            },
            finalize,
        })
    }
}

impl AggregateInfo {
    pub fn advance(
        &self,
        state: AggregateState,
        value: Option<&ScalarValue>,
    ) -> Result<AggregateState, FunctionError> {
        if self.strict && value.is_some_and(ScalarValue::is_null) {
            return Ok(state);
        }
        (self.transition)(state, value)
    }

    pub fn finish(&self, state: AggregateState) -> Result<ScalarValue, FunctionError> {
        (self.finalize)(state)
    }
}

pub(crate) fn increment_rows(
    state: AggregateState,
    _: Option<&ScalarValue>,
) -> Result<AggregateState, FunctionError> {
    change_count(state, 1)
}

pub(crate) fn decrement_rows(
    state: AggregateState,
    _: Option<&ScalarValue>,
) -> Result<AggregateState, FunctionError> {
    change_count(state, -1)
}

pub(crate) use decrement_rows as decrement_non_null;
pub(crate) use increment_rows as increment_non_null;

fn change_count(state: AggregateState, delta: i128) -> Result<AggregateState, FunctionError> {
    let value = state.0.ok_or(FunctionError::InvalidRow)? + delta;
    i64::try_from(value).map_err(|_| FunctionError::IntegerDomainOutOfRange)?;
    Ok(AggregateState(Some(value)))
}

pub(crate) fn integer_sum(
    state: AggregateState,
    input: Option<&ScalarValue>,
) -> Result<AggregateState, FunctionError> {
    let Some(value) = input.ok_or(FunctionError::MissingInput)?.as_i64()? else {
        return Ok(state);
    };
    let sum = state
        .0
        .unwrap_or_default()
        .checked_add(i128::from(value))
        .ok_or(FunctionError::IntegerDomainOutOfRange)?;
    Ok(AggregateState(Some(sum)))
}

pub(crate) use integer_sum as bigint_sum;

// A strict transition without an initial value copies the first
// non-null input. Check the state width after each subsequent addition.
fn int4_add(state: AggregateState, input: Option<&ScalarValue>) -> Result<AggregateState, FunctionError> {
    let next = integer_sum(state, input)?;
    int4_result(next)?;
    Ok(next)
}

fn int4_result(state: AggregateState) -> Result<ScalarValue, FunctionError> {
    match state.0 {
        None => Ok(ScalarValue::NULL),
        Some(n) => Ok(ScalarValue::integer(
            i32::try_from(n).map_err(|_| FunctionError::IntegerDomainOutOfRange)?,
        )),
    }
}

fn int8_result(state: AggregateState) -> Result<ScalarValue, FunctionError> {
    match state.0 {
        None => Ok(ScalarValue::NULL),
        Some(value) => Ok(ScalarValue::bigint(
            i64::try_from(value).map_err(|_| FunctionError::IntegerDomainOutOfRange)?,
        )),
    }
}

pub(crate) fn numeric_poly_sum(state: AggregateState) -> Result<ScalarValue, FunctionError> {
    let Some(value) = state.0 else {
        return Ok(ScalarValue::NULL);
    };
    let result = Oid::NUMERIC.sql_type();
    let value = Decimal::from_integer(value)
        .cast(&result)
        .map_err(FunctionError::Decimal)?;
    Ok(ScalarValue::decimal_with_type(&result, value)?)
}

pub(crate) fn row_number(position: i64) -> Result<ScalarValue, FunctionError> {
    Ok(ScalarValue::bigint(position))
}
