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

use super::extended::interval;
use crate::{FunctionCall, FunctionError as Error};
use sql_error::{Diagnostic, SqlState};
use sql_types::{
    Oid,
    postgres::{Date, timestamp},
};
use values::{ScalarValue, Temporal, TimestampTimeZone};

fn overflow(message: &'static str) -> Error {
    Error::Function(Box::new(Diagnostic::error(
        SqlState::DATETIME_FIELD_OVERFLOW,
        message,
    )))
}

fn span_error() -> Error {
    overflow("interval out of range")
}

fn micros(call: &FunctionCall<'_>, n: usize) -> Result<i64, Error> {
    call.value(n)?.as_i64()?.ok_or(Error::TypeMismatch)
}

pub(crate) fn isfinite_timestamp(call: &FunctionCall<'_>) -> Result<ScalarValue, Error> {
    Ok(ScalarValue::boolean(
        timestamp::finite(micros(call, 0)?).is_some(),
    ))
}

pub(crate) fn date_bin(call: &FunctionCall<'_>) -> Result<ScalarValue, Error> {
    let source = micros(call, 1)?;
    if Temporal::timestamp_infinity(source).is_some() {
        return Ok(ScalarValue::bigint(source));
    }
    let origin =
        timestamp::finite(micros(call, 2)?).ok_or_else(|| overflow("origin out of range"))?;
    let span = interval::parse(&call.text(0)?)?;
    if interval::infinity(&span).is_some() {
        return Err(overflow(
            "timestamps cannot be binned into infinite intervals",
        ));
    }
    if span.months != 0 {
        return Err(Error::Function(Box::new(Diagnostic::error(
            SqlState::FEATURE_NOT_SUPPORTED,
            "timestamps cannot be binned into intervals containing months or years",
        ))));
    }
    let stride = i64::from(span.days)
        .checked_mul(timestamp::DAY)
        .and_then(|d| d.checked_add(span.microseconds))
        .ok_or_else(span_error)?;
    if stride <= 0 {
        return Err(overflow("stride must be greater than zero"));
    }
    let delta = source.checked_sub(origin).ok_or_else(span_error)?;
    // The Euclidean remainder selects the preceding boundary on either
    // side of the origin, preserving an exact negative multiple.
    source
        .checked_sub(delta.rem_euclid(stride))
        .and_then(timestamp::finite)
        .map(ScalarValue::bigint)
        .ok_or_else(|| overflow("timestamp out of range"))
}

fn infinite_difference(left: i64, right: i64) -> Result<Option<ScalarValue>, Error> {
    if Temporal::timestamp_infinity(left).is_none() && Temporal::timestamp_infinity(right).is_none()
    {
        return Ok(None);
    }
    if left == right {
        return Err(span_error());
    }
    Ok(Some(interval::infinite_value(left < right)))
}

pub(crate) fn timestamp_difference(call: &FunctionCall<'_>) -> Result<ScalarValue, Error> {
    let (left, right) = (micros(call, 0)?, micros(call, 1)?);
    if let Some(value) = infinite_difference(left, right)? {
        return Ok(value);
    }
    let diff = left.checked_sub(right).ok_or_else(span_error)?;
    Ok(interval::value_of(pg_interval::Interval::new(
        0,
        (diff / timestamp::DAY) as i32,
        diff % timestamp::DAY,
    )))
}

fn wall_time(value: i64, zone: Option<&dyn TimestampTimeZone>) -> Result<i64, Error> {
    let seconds = timestamp::unix_seconds(value);
    let east = zone
        .map(|tz| tz.offset_at_utc(seconds))
        .transpose()?
        .unwrap_or(0);
    value
        .checked_add(i64::from(east) * 1_000_000)
        .ok_or_else(span_error)
}

pub(crate) fn age(call: &FunctionCall<'_>) -> Result<ScalarValue, Error> {
    let ty = call.argument_type(0)?.oid();
    let zone = call
        .context()
        .services
        .time_zone()
        .filter(|_| ty == Oid::TIMESTAMPTZ);
    let (left, right) = if call.arguments().len() == 1 {
        let today = super::clock::relative_time("today", ty, call.context().services)?
            .ok_or(Error::MissingInput)?;
        (today, micros(call, 0)?)
    } else {
        (micros(call, 0)?, micros(call, 1)?)
    };
    if let Some(value) = infinite_difference(left, right)? {
        return Ok(value);
    }
    let sign = if left < right { -1 } else { 1 };
    let first = wall_time(left.min(right), zone)?;
    let last = wall_time(left.max(right), zone)?;
    let (y1, m1, d1) = timestamp::date(first).ok_or_else(span_error)?.calendar();
    let (y2, m2, d2) = timestamp::date(last).ok_or_else(span_error)?.calendar();
    let mut months = (y2 - y1) * 12 + m2 - m1;
    let time = last.rem_euclid(timestamp::DAY) - first.rem_euclid(timestamp::DAY);
    let mut days = d2 - d1 + time.div_euclid(timestamp::DAY) as i32;
    // Symbolic subtraction borrows from the earlier date's month.
    if days < 0 {
        months -= 1;
        days += match m1 {
            2 => 28 + i32::from(Date::leap(y1)),
            4 | 6 | 9 | 11 => 30,
            _ => 31,
        };
    }
    Ok(interval::value_of(pg_interval::Interval::new(
        months * sign,
        days * sign,
        time.rem_euclid(timestamp::DAY) * i64::from(sign),
    )))
}
