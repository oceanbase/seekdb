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

pub fn statement_timestamp(
    services: &dyn crate::ExecutionServices,
    timestamp: i64,
    utc: bool,
    precision: sql_types::FractionalSecondsPrecision,
) -> Result<ScalarValue, Error> {
    let offset = if utc {
        0
    } else {
        services
            .time_zone()
            .map(|zone| zone.offset_at_utc(timestamp.div_euclid(1_000_000)))
            .transpose()?
            .unwrap_or(0)
    };
    let micros = timestamp
        .checked_add(i64::from(offset) * 1_000_000)
        .ok_or(Error::TemporalFieldOverflow)?;
    timestamp::from_unix(micros)
        .and_then(|n| timestamp::round(n, i32::from(precision.digits())))
        .map(ScalarValue::bigint)
        .ok_or(Error::TemporalFieldOverflow)
}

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

/// A series owns the zone snapshot and advances by one calendar step per
/// request. It can have an infinite bound, and an overflow during a later
/// step is an execution error rather than end of input.
pub fn timestamp_series(
    arguments: &[ScalarValue],
    mut zone: Option<Box<dyn TimestampTimeZone>>,
) -> Result<crate::SetRows, Error> {
    let [start, end, step, rest @ ..] = arguments else {
        return Err(Error::InvalidProgram);
    };
    let mut current = start.as_i64()?.ok_or(Error::TypeMismatch)?;
    let end = end.as_i64()?.ok_or(Error::TypeMismatch)?;
    let span = interval::parse(super::extended::stored_text(step)?)?;
    if let [name] = rest {
        zone = Some(Box::new(super::extended::time_zone::named_zone(
            super::extended::stored_text(name)?,
        )?));
    }
    let invalid = |message| {
        Error::Function(Box::new(Diagnostic::error(
            SqlState::INVALID_PARAMETER_VALUE,
            message,
        )))
    };
    if interval::infinity(&span).is_some() {
        return Err(invalid("step size cannot be infinite"));
    }
    let width = (i128::from(span.months) * 30 + i128::from(span.days)) * i128::from(timestamp::DAY)
        + i128::from(span.microseconds);
    if width == 0 {
        return Err(invalid("step size cannot equal zero"));
    }
    let step = step.clone();
    Ok(Box::new(std::iter::from_fn(move || {
        if (width > 0 && current > end) || (width < 0 && current < end) {
            return None;
        }
        let value = ScalarValue::bigint(current);
        let next = super::extended::shift_timestamp(&value, &step, false, zone.as_deref());
        Some(next.and_then(|n| {
            current = n.as_i64()?.ok_or(Error::TypeMismatch)?;
            Ok(crate::SetRow::Scalar(value))
        }))
    })))
}
