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

use crate::{FunctionCall, FunctionError};
use sql_types::{
    postgres::time::{Time, TimeError},
    Oid,
};
use values::{Decimal, ScalarValue, TimestampTimeZone};

const SECOND: i64 = 1_000_000;

/// A date can disambiguate an offset in a geographic zone, but does not
/// survive the conversion to a clock value.
pub(super) fn parse(input: &str, default_east: Option<i32>) -> Result<Time, TimeError> {
    let input = input.trim();
    let Some((date, tail)) = input
        .split_once(char::is_whitespace)
        .filter(|(s, _)| s.contains('-') && !s.contains(':'))
    else {
        return Time::parse(input, default_east);
    };
    let date = date
        .parse::<jiff::civil::Date>()
        .map_err(|_| TimeError::Syntax)?;
    let tail = tail.trim();
    match Time::parse(tail, default_east) {
        Err(TimeError::Syntax) => {}
        result => return result,
    }
    let (wall, name) = tail
        .rsplit_once(char::is_whitespace)
        .ok_or(TimeError::Syntax)?;
    let zone = jiff::tz::TimeZone::get(name).map_err(|_| TimeError::Syntax)?;
    let mut clock = Time::parse(wall, default_east)?;
    let midnight = date
        .at(0, 0, 0, 0)
        .to_zoned(jiff::tz::TimeZone::UTC)
        .map_err(|_| TimeError::Range)?
        .timestamp()
        .as_second();
    let east = zone
        .offset_at_local(midnight + clock.micros / SECOND)
        .map_err(|_| TimeError::Range)?;
    clock.east = default_east.map(|_| east);
    Ok(clock)
}

pub(crate) fn extract_clock(call: &FunctionCall<'_>) -> Result<ScalarValue, FunctionError> {
    let ty = call.argument_type(1)?.oid();
    let field = call.text(0)?.to_ascii_lowercase();
    let clock = Time::parse(
        &call.text(1)?,
        (ty == Oid::TIME_WITH_TIME_ZONE).then_some(0),
    )
    .map_err(|_| FunctionError::InvalidTemporal)?;
    let east = i64::from(clock.east.unwrap_or(0));
    let seconds = clock.micros % (60 * SECOND);
    let (coefficient, scale) = match field.as_str() {
        "microsecond" | "microseconds" | "usec" | "usecs" | "us" => (seconds, 0),
        "millisecond" | "milliseconds" | "msec" | "msecs" | "ms" => (seconds, 3),
        "second" | "seconds" | "sec" | "secs" | "s" => (seconds, 6),
        "minute" | "minutes" | "min" | "mins" | "m" => (clock.micros / (60 * SECOND) % 60, 0),
        "hour" | "hours" | "hr" | "hrs" | "h" => (clock.micros / (3600 * SECOND), 0),
        "epoch" => (clock.utc_micros(), 6),
        "timezone" | "tz" if clock.east.is_some() => (east, 0),
        "timezone_hour" | "tzh" if clock.east.is_some() => (east / 3600, 0),
        "timezone_minute" | "tzm" if clock.east.is_some() => (east / 60 % 60, 0),
        _ => {
            let known = matches!(
                field.as_str(),
                "day"
                    | "days"
                    | "d"
                    | "month"
                    | "months"
                    | "mon"
                    | "mons"
                    | "year"
                    | "years"
                    | "y"
                    | "week"
                    | "weeks"
                    | "quarter"
                    | "decade"
                    | "century"
                    | "millennium"
                    | "dow"
                    | "doy"
                    | "isodow"
                    | "isoyear"
                    | "julian"
                    | "timezone"
                    | "timezone_hour"
                    | "timezone_minute"
                    | "tz"
                    | "tzh"
                    | "tzm"
            );
            let reason = if known { "supported" } else { "recognized" };
            return Err(FunctionError::Function(Box::new(
                sql_error::Diagnostic::error(
                    if known {
                        sql_error::SqlState::FEATURE_NOT_SUPPORTED
                    } else {
                        sql_error::SqlState::INVALID_PARAMETER_VALUE
                    },
                    format!(
                        r#"unit "{field}" not {reason} for type {}"#,
                        ty.display_name()
                    ),
                ),
            )));
        }
    };
    if call.return_type().oid() == Oid::FLOAT8 {
        return Ok(ScalarValue::double(
            coefficient as f64 / 10f64.powi(i32::from(scale)),
        ));
    }
    let value = Decimal::from_signed_bytes(&coefficient.to_be_bytes(), scale)
        .map_err(FunctionError::Decimal)?;
    ScalarValue::decimal(value).map_err(FunctionError::from)
}
