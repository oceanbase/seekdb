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
use sql_types::{
    Oid,
    postgres::{Date, DateValue, time::Time},
};
use values::{Decimal, ScalarValue};

fn overflow(message: impl Into<String>) -> Error {
    Error::Function(Box::new(Diagnostic::error(
        SqlState::DATETIME_FIELD_OVERFLOW,
        message.into(),
    )))
}

pub(crate) fn make_date(call: &FunctionCall<'_>) -> Result<ScalarValue, Error> {
    let (year, month, day) = (call.int4(0)?, call.int4(1)?, call.int4(2)?);
    let invalid = || {
        overflow(format!(
            "date field value out of range: {year}-{month:02}-{day:02}"
        ))
    };
    if year == 0 || year == i32::MIN {
        return Err(invalid());
    }
    let y = year + i32::from(year < 0);
    if Date::from_calendar(2000 + y.rem_euclid(400), month, day).is_none() {
        return Err(invalid());
    }
    let date = Date::from_calendar(y, month, day).ok_or_else(|| overflow("date out of range"))?;
    Ok(ScalarValue::bigint(i64::from(date.days())))
}

pub(crate) fn make_time(call: &FunctionCall<'_>) -> Result<ScalarValue, Error> {
    let (hour, minute, second) = (call.int4(0)?, call.int4(1)?, call.view(2)?.to_double()?);
    let invalid = || {
        overflow(format!(
            "time field value out of range: {hour:02}:{minute:02}:{second:02}"
        ))
    };
    if !(0..=24).contains(&hour) || !(0..60).contains(&minute) || !(0.0..=60.0).contains(&second) {
        return Err(invalid());
    }
    let micros = i64::from(hour * 3600 + minute * 60) * 1_000_000
        + (second * 1_000_000.0).round_ties_even() as i64;
    if micros > 86_400_000_000 {
        return Err(invalid());
    }
    Ok(super::cast::text(Time { micros, east: None }.to_string()))
}

fn date(call: &FunctionCall<'_>, index: usize) -> Result<DateValue, Error> {
    DateValue::from_days(call.int4(index)?).ok_or(Error::TemporalFieldOverflow)
}

pub(crate) fn date_isfinite(call: &FunctionCall<'_>) -> Result<ScalarValue, Error> {
    Ok(ScalarValue::boolean(matches!(
        date(call, 0)?,
        DateValue::Finite(_)
    )))
}

pub(crate) fn date_difference(call: &FunctionCall<'_>) -> Result<ScalarValue, Error> {
    match (date(call, 0)?, date(call, 1)?) {
        (DateValue::Finite(a), DateValue::Finite(b)) => {
            Ok(ScalarValue::bigint(i64::from(a.days() - b.days())))
        }
        _ => Err(overflow("cannot subtract infinite dates")),
    }
}

fn display_year(year: i32) -> i32 {
    year - i32::from(year <= 0)
}

pub(crate) fn extract_date(call: &FunctionCall<'_>) -> Result<ScalarValue, Error> {
    let field = call.text(0)?.to_ascii_lowercase();
    let part = call.return_type().oid() == Oid::FLOAT8;
    let date = date(call, 1)?;
    let finite = matches!(date, DateValue::Finite(_));
    let field = match field.as_str() {
        "year" | "years" | "y" | "yr" | "yrs" => "year",
        "mon" | "month" | "months" | "mons" => "month",
        "day" | "days" | "d" => "day",
        "quarter" | "qtr" => "quarter",
        "week" | "weeks" | "w" => "week",
        "decade" | "decades" | "dec" => "decade",
        "century" | "centuries" | "cent" => "century",
        "millennium" | "millennia" | "mil" => "millennium",
        "j" | "jd" | "julian" => "julian",
        f @ ("dow" | "isodow" | "doy" | "isoyear" | "epoch") => f,
        f => {
            let clock = matches!(
                f,
                "microsecond"
                    | "microseconds"
                    | "us"
                    | "usec"
                    | "usecs"
                    | "millisecond"
                    | "milliseconds"
                    | "ms"
                    | "msec"
                    | "msecs"
                    | "second"
                    | "seconds"
                    | "sec"
                    | "secs"
                    | "s"
                    | "minute"
                    | "minutes"
                    | "min"
                    | "mins"
                    | "m"
                    | "hour"
                    | "hours"
                    | "hr"
                    | "hrs"
                    | "h"
            );
            if part && clock {
                return Ok(if finite {
                    ScalarValue::double(0.)
                } else {
                    ScalarValue::NULL
                });
            }
            let known = clock
                || matches!(
                    f,
                    "timezone"
                        | "timezone_h"
                        | "timezone_hour"
                        | "timezone_m"
                        | "timezone_minute"
                        | "tz"
                        | "tzh"
                        | "tzm"
                );
            let (state, reason) = if known {
                (SqlState::FEATURE_NOT_SUPPORTED, "supported")
            } else {
                (SqlState::INVALID_PARAMETER_VALUE, "recognized")
            };
            let ty = if part {
                "timestamp without time zone"
            } else {
                "date"
            };
            return Err(Error::Function(Box::new(Diagnostic::error(
                state,
                format!(r#"unit "{field}" not {reason} for type {ty}"#),
            ))));
        }
    };
    let DateValue::Finite(day) = date else {
        if matches!(
            field,
            "month" | "day" | "quarter" | "week" | "dow" | "isodow" | "doy"
        ) {
            return Ok(ScalarValue::NULL);
        }
        let past = date == DateValue::Past;
        if part {
            return Ok(ScalarValue::double(if past {
                f64::NEG_INFINITY
            } else {
                f64::INFINITY
            }));
        }
        let n = Decimal::from_sql_text(if past { b"-Infinity" } else { b"Infinity" })
            .map_err(Error::Decimal)?;
        return ScalarValue::decimal(n).map_err(Error::from);
    };
    let (year, month, dom) = day.calendar();
    let n = match field {
        "year" => display_year(year),
        "month" => month,
        "day" => dom,
        "quarter" => (month - 1) / 3 + 1,
        "decade" => year.div_euclid(10),
        "century" => display_year((year - 1).div_euclid(100) + 1),
        "millennium" => display_year((year - 1).div_euclid(1000) + 1),
        "isoyear" => display_year(day.iso_week().0),
        "week" => day.iso_week().1,
        "dow" => (day.days() + 4).rem_euclid(7),
        "isodow" => (day.days() + 3).rem_euclid(7) + 1,
        "doy" => day.ordinal(),
        "julian" => day.julian(),
        "epoch" => day.days(),
        _ => unreachable!(),
    };
    let n = i64::from(n) * if field == "epoch" { 86_400 } else { 1 };
    if part {
        return Ok(ScalarValue::double(n as f64));
    }
    ScalarValue::decimal(Decimal::from_integer(n.into())).map_err(Error::from)
}
