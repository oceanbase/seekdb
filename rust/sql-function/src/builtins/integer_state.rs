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

//! SQL-callable support routines for integer counts and averages.
use super::cast::text;
use crate::{FunctionCall, FunctionError as Error};
use sql_types::{
    postgres::{builtins::procedure::*, Array},
    Oid,
};
use values::{Decimal, ScalarValue};

fn integer(value: &ScalarValue) -> Result<i64, Error> {
    value.as_i64()?.ok_or(Error::InvalidRow)
}

pub(crate) fn integer_step(call: &FunctionCall<'_>) -> Result<ScalarValue, Error> {
    if matches!(call.info.description.function_oid, INT2_SUM | INT4_SUM) {
        let state = call.value(0)?;
        let Some(arg) = call.value(1)?.as_i64()? else { return Ok(state.clone()) };
        let sum = state.as_i64()?.unwrap_or_default().checked_add(arg)
            .ok_or(Error::IntegerDomainOutOfRange)?;
        return Ok(ScalarValue::bigint(sum));
    }
    let n = integer(call.value(0)?)?;
    let value = match call.info.description.function_oid {
        INT8INC | INT8INC_ANY => n.checked_add(1),
        INT8DEC | INT8DEC_ANY => n.checked_sub(1),
        _ => return Err(Error::InvalidRow),
    };
    Ok(ScalarValue::bigint(
        value.ok_or(Error::IntegerDomainOutOfRange)?,
    ))
}

fn read(raw: &str) -> Option<(Array, i64, i64)> {
    let state = Array::parse(raw, Oid::INT8_ARRAY)?;
    if state.dimensions.len() != 1 {
        return None;
    }
    let [Some(n), Some(sum)] = &state.elements[..] else {
        return None;
    };
    let (n, sum) = (n.parse().ok()?, sum.parse().ok()?);
    Some((state, n, sum))
}

pub(crate) fn integer_state(call: &FunctionCall<'_>) -> Result<ScalarValue, Error> {
    let decode = |i| {
        read(&call.text(i)?).ok_or_else(|| {
            Error::Function(Box::new(sql_error::Diagnostic::error(
                sql_error::SqlState::DATA_EXCEPTION,
                "expected 2-element int8 array",
            )))
        })
    };
    let (mut state, n, sum) = decode(0)?;
    let (n, sum) = match call.info.description.function_oid {
        INT8_AVG | INT2INT4_SUM if n == 0 => return Ok(ScalarValue::NULL),
        INT2INT4_SUM => return Ok(ScalarValue::bigint(sum)),
        INT8_AVG => {
            let result = Decimal::from_integer(i128::from(sum))
                .numeric_divide(&Decimal::from_integer(i128::from(n)))
                .map_err(Error::Decimal)?;
            return Ok(ScalarValue::decimal(result)?);
        }
        INT2_AVG_ACCUM | INT4_AVG_ACCUM => (
            n.wrapping_add(1),
            sum.wrapping_add(integer(call.value(1)?)?),
        ),
        INT2_AVG_ACCUM_INV | INT4_AVG_ACCUM_INV => (
            n.wrapping_sub(1),
            sum.wrapping_sub(integer(call.value(1)?)?),
        ),
        _ => return Err(Error::InvalidRow),
    };
    state.elements[0] = Some(n.to_string());
    state.elements[1] = Some(sum.to_string());
    Ok(text(state.to_string()))
}
