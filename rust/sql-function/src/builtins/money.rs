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

use super::cast::range_error;
use crate::{FunctionCall, FunctionError};
use sql_types::postgres::{builtins::procedure::*, Money};
use values::ScalarValue;

pub(crate) fn cash_words(call: &FunctionCall<'_>) -> Result<ScalarValue, FunctionError> {
    let cents = call.value(0)?.as_i64()?.ok_or(FunctionError::TypeMismatch)?;
    call.text_result(&Money(cents).words())
}

pub(crate) fn cash(call: &FunctionCall<'_>) -> Result<ScalarValue, FunctionError> {
    let oid = call.info.description.function_oid;
    let reversed = matches!(
        oid,
        INT2_MUL_CASH | INT4_MUL_CASH | INT8_MUL_CASH | FLT4_MUL_CASH | FLT8_MUL_CASH
    );
    let integer = |index| call.value(index)?.as_i64()?.ok_or(FunctionError::TypeMismatch);
    let left = integer(usize::from(reversed))?;
    let other = usize::from(!reversed);
    let nonzero = |n| {
        if n == 0 {
            Err(FunctionError::DivisionByZero)
        } else {
            Ok(n)
        }
    };
    let result = match oid {
        CASH_PL => left.checked_add(integer(other)?),
        CASH_MI => left.checked_sub(integer(other)?),
        CASHLARGER => Some(left.max(integer(other)?)),
        CASHSMALLER => Some(left.min(integer(other)?)),
        CASH_MUL_INT2 | CASH_MUL_INT4 | CASH_MUL_INT8 | INT2_MUL_CASH | INT4_MUL_CASH | INT8_MUL_CASH => {
            left.checked_mul(integer(other)?)
        }
        CASH_DIV_INT2 | CASH_DIV_INT4 | CASH_DIV_INT8 => left.checked_div(nonzero(integer(other)?)?),
        CASH_DIV_CASH => {
            return Ok(ScalarValue::double(
                left as f64 / nonzero(integer(other)?)? as f64,
            ))
        }
        CASH_MUL_FLT4 | CASH_MUL_FLT8 | FLT4_MUL_CASH | FLT8_MUL_CASH | CASH_DIV_FLT4 | CASH_DIV_FLT8 => {
            let rhs = call
                .value(other)?
                .as_float()?
                .ok_or(FunctionError::TypeMismatch)?;
            let amount = if matches!(oid, CASH_DIV_FLT4 | CASH_DIV_FLT8) {
                if rhs == 0.0 {
                    return Err(FunctionError::DivisionByZero);
                }
                left as f64 / rhs
            } else {
                left as f64 * rhs
            }
            .round_ties_even();
            // 2^63 is exactly representable in float8, while i64::MAX is not.
            let lower = i64::MIN as f64;
            (lower..-lower).contains(&amount).then_some(amount as i64)
        }
        _ => return Err(FunctionError::InvalidProgram),
    };
    result
        .map(ScalarValue::bigint)
        .ok_or_else(|| range_error("money"))
}
