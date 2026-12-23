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

//! PostgreSQL calendar intervals shared by scalar evaluation and the wire codec.
use super::{text, Error, ScalarValue, ScalarValueView};
use pg_interval::Interval;
use sql_types::postgres::interval::Interval as Fields;

mod calendar;
pub(crate) use calendar::{extract_interval, interval_hash, truncate_interval};
mod output;
pub use output::format;

const POSITIVE: Interval = Interval {
    months: i32::MAX,
    days: i32::MAX,
    microseconds: i64::MAX,
};
const NEGATIVE: Interval = Interval {
    months: i32::MIN,
    days: i32::MIN,
    microseconds: i64::MIN,
};

pub fn infinity(span: &Interval) -> Option<&'static str> {
    match *span {
        POSITIVE => Some("infinity"),
        NEGATIVE => Some("-infinity"),
        _ => None,
    }
}

/// Read canonical values held in rows, including PostgreSQL's reserved endpoints.
pub fn parse(input: &str) -> Result<Interval, Error> {
    if input.eq_ignore_ascii_case("infinity") || input.eq_ignore_ascii_case("+infinity") {
        Ok(POSITIVE)
    } else if input.eq_ignore_ascii_case("-infinity") {
        Ok(NEGATIVE)
    } else if input == "0" {
        Ok(Interval::new(0, 0, 0))
    } else {
        let fields = Fields::from_storage(input).ok_or(Error::InvalidTemporal)?;
        Ok(Interval::new(fields.months, fields.days, fields.micros))
    }
}

pub fn render(span: Interval) -> String {
    Fields {
        months: span.months,
        days: span.days,
        micros: span.microseconds,
    }
    .to_string()
}

pub(crate) fn infinite_value(negative: bool) -> ScalarValue {
    text(render(if negative { NEGATIVE } else { POSITIVE }))
}

pub(crate) fn value_of(interval: Interval) -> ScalarValue {
    let mut rendered = render(interval);
    if rendered.contains('.') {
        rendered.truncate(rendered.trim_end_matches('0').trim_end_matches('.').len());
    }
    text(rendered)
}

pub(crate) fn scale(
    value: ScalarValueView<'_>,
    factor: f64,
    divide: bool,
) -> Result<ScalarValue, Error> {
    let bytes = value.as_bytes()?.ok_or(Error::TypeMismatch)?;
    let input = charset::decode_utf8(bytes).map_err(|_| Error::InvalidText)?;
    scale_span(parse(input)?, factor, divide)
}

pub(crate) fn scale_span(span: Interval, factor: f64, divide: bool) -> Result<ScalarValue, Error> {
    if divide && factor == 0.0 {
        return Err(Error::DivisionByZero);
    }
    if factor.is_nan() {
        return Err(overflow());
    }
    if infinity(&span).is_some() {
        if (divide && factor.is_infinite()) || (!divide && factor == 0.0) {
            return Err(overflow());
        }
        return Ok(infinite_value(
            (span.months < 0) != factor.is_sign_negative(),
        ));
    }
    if !divide && factor.is_infinite() {
        let days = i128::from(span.months) * 30 + i128::from(span.days);
        let micros = days * 86_400_000_000 + i128::from(span.microseconds);
        if micros == 0 {
            return Err(overflow());
        }
        let negative = (micros < 0) != factor.is_sign_negative();
        return Ok(infinite_value(negative));
    }
    let scale = |v: f64| if divide { v / factor } else { v * factor };
    let whole = |v: f64| {
        if (i32::MIN as f64..-(i32::MIN as f64)).contains(&v) {
            Ok(v as i32)
        } else {
            Err(overflow())
        }
    };
    let months = scale(f64::from(span.months));
    let days = scale(f64::from(span.days));
    let month_count = whole(months)?;
    let mut day_count = whole(days)?;

    // Preserve calendar units. Only fractional months become 30-day units,
    // and only fractional days become time. Round each carry at PG precision.
    let round = |v: f64| (v * 1_000_000.0).round_ties_even() / 1_000_000.0;
    let extra_days = round(months.fract() * 30.0);
    let seconds = round((days.fract() + extra_days.fract()) * 86_400.0);
    day_count = day_count
        .checked_add((seconds / 86_400.0) as i32)
        .and_then(|d| d.checked_add(extra_days as i32))
        .ok_or_else(overflow)?;
    let micros =
        (scale(span.microseconds as f64) + (seconds % 86_400.0) * 1_000_000.0).round_ties_even();
    if !(i64::MIN as f64..-(i64::MIN as f64)).contains(&micros) {
        return Err(overflow());
    }
    let result = Interval::new(month_count, day_count, micros as i64);
    if infinity(&result).is_some() {
        return Err(overflow());
    }
    Ok(value_of(result))
}

use crate::FunctionCall;
use sql_types::postgres::interval::DAY;

pub(crate) fn overflow() -> Error {
    Error::Function(Box::new(sql_error::Diagnostic::error(
        sql_error::SqlState::DATETIME_FIELD_OVERFLOW,
        "interval out of range",
    )))
}

fn fields(call: &FunctionCall<'_>, index: usize) -> Result<Fields, Error> {
    Fields::from_storage(&call.text(index)?).ok_or(Error::InvalidTemporal)
}

fn finite_result(months: i128, days: i128, micros: i128) -> Result<ScalarValue, Error> {
    let value = Fields {
        months: months.try_into().map_err(|_| overflow())?,
        days: days.try_into().map_err(|_| overflow())?,
        micros: micros.try_into().map_err(|_| overflow())?,
    };
    if matches!(value, Fields::NEGATIVE | Fields::POSITIVE) {
        return Err(overflow());
    }
    Ok(text(value.to_string()))
}

pub(crate) fn interval_cmp(call: &FunctionCall<'_>) -> Result<ScalarValue, Error> {
    Ok(ScalarValue::integer(
        fields(call, 0)?.key().cmp(&fields(call, 1)?.key()) as i32,
    ))
}

pub(crate) fn isfinite_interval(call: &FunctionCall<'_>) -> Result<ScalarValue, Error> {
    Ok(ScalarValue::boolean(!matches!(
        fields(call, 0)?,
        Fields::POSITIVE | Fields::NEGATIVE
    )))
}

fn add(a: Fields, b: Fields, sign: i128) -> Result<ScalarValue, Error> {
    let infinity_sign = |v| match v {
        Fields::NEGATIVE => -1,
        Fields::POSITIVE => 1,
        _ => 0,
    };
    let x = infinity_sign(a);
    let y = infinity_sign(b) * sign;
    if x != 0 || y != 0 {
        if x + y == 0 {
            return Err(overflow());
        }
        return Ok(infinite_value(x + y < 0));
    }
    finite_result(
        i128::from(a.months) + sign * i128::from(b.months),
        i128::from(a.days) + sign * i128::from(b.days),
        i128::from(a.micros) + sign * i128::from(b.micros),
    )
}

/// Percentiles use the same overflow and rounding semantics as a + (b - a) * f.
pub fn interpolate(a: &ScalarValue, b: &ScalarValue, fraction: f64) -> Result<ScalarValue, Error> {
    let decode = |v: &ScalarValue| {
        v.as_bytes().ok().flatten().and_then(|raw| charset::decode_utf8(raw).ok())
            .and_then(Fields::from_storage).ok_or(Error::InvalidTemporal)
    };
    let a = decode(a)?;
    let difference = add(decode(b)?, a, -1)?;
    let span = decode(&difference)?;
    let step = scale_span(Interval { months: span.months, days: span.days, microseconds: span.micros }, fraction, false)?;
    add(a, decode(&step)?, 1)
}

pub(crate) fn interval_pl(call: &FunctionCall<'_>) -> Result<ScalarValue, Error> {
    add(fields(call, 0)?, fields(call, 1)?, 1)
}

pub(crate) fn interval_mi(call: &FunctionCall<'_>) -> Result<ScalarValue, Error> {
    add(fields(call, 0)?, fields(call, 1)?, -1)
}

pub(crate) fn interval_um(call: &FunctionCall<'_>) -> Result<ScalarValue, Error> {
    add(Fields::default(), fields(call, 0)?, -1)
}

fn justify(call: &FunctionCall<'_>, days: bool, hours: bool) -> Result<ScalarValue, Error> {
    let value = fields(call, 0)?;
    if matches!(value, Fields::NEGATIVE | Fields::POSITIVE) {
        return Ok(text(value.to_string()));
    }
    let day = i128::from(DAY);
    let month = day * 30;
    let mut months = i128::from(value.months);
    let mut micros = i128::from(value.micros);
    let mut total = i128::from(value.days) * day;
    if hours {
        total += micros;
    }
    if days {
        total += months * month;
        months = total / month;
        total %= month;
    }
    if hours {
        micros = total % day;
    }
    finite_result(months, total / day, micros)
}

pub(crate) fn justify_interval(call: &FunctionCall<'_>) -> Result<ScalarValue, Error> {
    justify(call, true, true)
}
pub(crate) fn justify_hours(call: &FunctionCall<'_>) -> Result<ScalarValue, Error> {
    justify(call, false, true)
}
pub(crate) fn justify_days(call: &FunctionCall<'_>) -> Result<ScalarValue, Error> {
    justify(call, true, false)
}
