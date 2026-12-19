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
        Interval::from_postgres(input).map_err(|_| Error::InvalidTemporal)
    }
}

pub fn render(span: Interval) -> String {
    infinity(&span).map_or_else(|| span.to_postgres(), str::to_owned)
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
    let input = std::str::from_utf8(bytes).map_err(|_| Error::InvalidText)?;
    let span = parse(input)?;
    if divide && factor == 0.0 {
        return Err(Error::DivisionByZero);
    }
    let overflow = || {
        Error::Function(Box::new(sql_error::Diagnostic::error(
            sql_error::SqlState::DATETIME_FIELD_OVERFLOW,
            "interval out of range",
        )))
    };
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
