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

use crate::{FunctionCall, FunctionError as Error};
use sql_error::{Diagnostic, SqlState};
use sql_types::Oid;
use values::{Decimal, ScalarValue};

fn invalid(message: impl Into<String>) -> Error {
    Error::Function(Box::new(Diagnostic::error(
        SqlState::INVALID_PARAMETER_VALUE,
        message.into(),
    )))
}

pub(crate) fn setseed(call: &FunctionCall<'_>) -> Result<ScalarValue, Error> {
    let seed = call.view(0)?.to_double()?;
    if !(-1.0..=1.0).contains(&seed) {
        return Err(invalid(format!(
            "setseed parameter {seed} is out of allowed range [-1,1]"
        )));
    }
    call.context().session.random().set_seed(seed);
    Ok(ScalarValue::binary(Default::default()))
}

pub(crate) fn random_normal(call: &FunctionCall<'_>) -> Result<ScalarValue, Error> {
    let mean = call.view(0)?.to_double()?;
    let stddev = call.view(1)?.to_double()?;
    Ok(ScalarValue::double(
        stddev * call.context().session.random().normal() + mean,
    ))
}

fn decimal_bound<'a>(value: &'a ScalarValue, side: &str) -> Result<&'a Decimal, Error> {
    let n = value.as_decimal()?.ok_or(Error::TypeMismatch)?;
    if !n.is_finite() {
        let kind = if n.is_nan() { "NaN" } else { "infinity" };
        return Err(invalid(format!("{side} bound cannot be {kind}")));
    }
    Ok(n)
}

pub(crate) fn random(call: &FunctionCall<'_>) -> Result<ScalarValue, Error> {
    let session = call.context().session;
    let ty = call.return_type().oid();
    if ty == Oid::FLOAT8 {
        return Ok(ScalarValue::double(session.random().uniform()));
    }
    if ty == Oid::NUMERIC {
        let lower = decimal_bound(call.value(0)?, "lower")?;
        let upper = decimal_bound(call.value(1)?, "upper")?;
        let mut stream = session.random();
        let n = lower
            .random_between(upper, |limit| stream.offset(limit))
            .ok_or(Error::InvalidRandomBounds)?;
        return Ok(ScalarValue::decimal(n)?);
    }
    let integer = |i| call.value(i)?.as_i64()?.ok_or(Error::TypeMismatch);
    let (lower, upper) = (integer(0)?, integer(1)?);
    let infinite = |value: i64| match ty {
        Oid::DATE => value == i64::from(i32::MIN) || value == i64::from(i32::MAX),
        Oid::TIMESTAMP | Oid::TIMESTAMPTZ => matches!(value, i64::MIN | i64::MAX),
        _ => false,
    };
    if infinite(lower) || infinite(upper) {
        return Err(invalid("lower and upper bounds must be finite"));
    }
    if lower > upper {
        return Err(Error::InvalidRandomBounds);
    }
    let draw = session.random().offset(upper.abs_diff(lower));
    Ok(ScalarValue::bigint(lower.wrapping_add_unsigned(draw)))
}
