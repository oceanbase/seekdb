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
    let clock = Time::from_storage(&call.text(1)?, ty == Oid::TIME_WITH_TIME_ZONE)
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

fn zone_error(message: String) -> FunctionError {
    FunctionError::Function(Box::new(sql_error::Diagnostic::error(
        sql_error::SqlState::INVALID_PARAMETER_VALUE,
        message,
    )))
}

fn zone_offset(call: &FunctionCall<'_>) -> Result<i32, FunctionError> {
    use super::extended::interval;
    use jiff::tz::TimeZone;
    use sql_types::postgres::time::fixed_offset;
    if call.arguments().len() == 1 {
        return call.context().services.current_time_offset();
    }
    let raw = call.text(0)?;
    if call.argument_type(0)?.oid() == Oid::INTERVAL {
        let span = interval::parse(&raw)?;
        if let Some(infinite) = interval::infinity(&span) {
            return Err(zone_error(format!(
                "interval time zone \"{infinite}\" must be finite"
            )));
        }
        if span.months != 0 || span.days != 0 {
            return Err(zone_error(format!(
                "interval time zone \"{raw}\" must not include months or days"
            )));
        }
        let east = i32::try_from(span.microseconds / SECOND)
            .map_err(|_| FunctionError::TemporalFieldOverflow)?;
        east.checked_neg()
            .ok_or(FunctionError::TemporalFieldOverflow)?;
        return Ok(east);
    }
    let name = raw.trim();
    if let Ok(east) = fixed_offset(name) {
        // POSIX zone specifications count hours west of UTC.
        return Ok(if name.starts_with(['+', '-']) {
            -east
        } else {
            east
        });
    }
    let zone = TimeZone::get(name)
        .or_else(|_| TimeZone::posix(name))
        .map_err(|_| zone_error(format!("time zone \"{raw}\" not recognized")))?;
    call.context().services.transaction_zone_offset(&zone)
}

pub(crate) fn clock_zone(call: &FunctionCall<'_>) -> Result<ScalarValue, FunctionError> {
    let east = zone_offset(call)?;
    let original = Time::from_storage(&call.text(call.arguments().len() - 1)?, true)
        .map_err(|_| FunctionError::InvalidTemporal)?;
    let shifted = Time {
        micros: (original.utc_micros() + i64::from(east) * SECOND).rem_euclid(86400 * SECOND),
        east: Some(east),
    };
    call.text_result(&shifted.to_string())
}

/// Convert English month names and a clock with optional meridiem to
/// canonical input. GMT/UTC-prefixed offsets use the POSIX sign convention.
pub(super) fn english_timestamp(input: &str) -> Option<String> {
    let (wall, suffix) = input.trim().rsplit_once(char::is_whitespace)?;
    let (wall, offset) = if let Some(prefix) = suffix
        .get(..3)
        .filter(|s| s.eq_ignore_ascii_case("GMT") || s.eq_ignore_ascii_case("UTC"))
    {
        let zone = &suffix[prefix.len()..];
        let east = if zone.is_empty() {
            0
        } else if zone.starts_with(['+', '-']) {
            -sql_types::postgres::time::fixed_offset(zone).ok()?
        } else {
            return None;
        };
        (wall, Some(east))
    } else if suffix.eq_ignore_ascii_case("AM") || suffix.eq_ignore_ascii_case("PM") {
        (input.trim(), None)
    } else if let Ok(east) = sql_types::postgres::time::fixed_offset(suffix) {
        (wall, Some(east))
    } else {
        (input.trim(), None)
    };
    let fields = wall
        .replace(',', " ")
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    let formats = [
        "%A %B %d %Y %I:%M:%S%.f %p",
        "%B %d %Y %I:%M:%S%.f %p",
        "%A %B %d %Y %T%.f",
        "%B %d %Y %T%.f",
        "%a %b %d %T%.f %Y",
    ];
    let dt = formats
        .into_iter()
        .find_map(|f| jiff::civil::DateTime::strptime(f, &fields).ok())?;
    let mut iso = dt.strftime("%Y-%m-%d %T%.6f").to_string();
    if let Some(east) = offset {
        let offset = Time {
            micros: 0,
            east: Some(east),
        }
        .to_string();
        iso.push_str(&offset[8..]);
    }
    Some(iso)
}

pub(super) fn relative_time(
    raw: &str, target: Oid, services: &dyn crate::ExecutionServices,
) -> Result<Option<i64>, FunctionError> {
    const DAY: i64 = 86_400 * SECOND;
    let offset = if raw.eq_ignore_ascii_case("now") { None }
        else if raw.eq_ignore_ascii_case("today") { Some(0) }
        else if raw.eq_ignore_ascii_case("tomorrow") { Some(1) }
        else if raw.eq_ignore_ascii_case("yesterday") { Some(-1) }
        else { return Ok(None) };
    let Some(now) = services.transaction_micros() else { return Ok(None) };
    let local = now + i64::from(services.current_time_offset()?) * SECOND;
    let day = local.div_euclid(DAY) + offset.unwrap_or(0);
    if target == Oid::DATE { return Ok(Some(day)); }
    let wall = if offset.is_some() { day * DAY } else { local };
    if target == Oid::TIMESTAMP { return Ok(Some(wall)); }
    if offset.is_none() { return Ok(Some(now)); }
    let east = services.time_zone().map(|z| z.offset_at_local(wall.div_euclid(SECOND)))
        .transpose()?.unwrap_or(0);
    Ok(Some(wall - i64::from(east) * SECOND))
}

pub(super) fn datetime_error(ty: Oid, raw: &str, error: FunctionError) -> FunctionError {
    use sql_error::{Diagnostic, SqlState};
    let label = match ty {
        Oid::TIMESTAMPTZ => "timestamp with time zone",
        Oid::TIMESTAMP => "timestamp",
        Oid::DATE => "date",
        Oid::INTERVAL => "interval",
        _ => return error,
    };
    let diagnostic = match error {
        FunctionError::InvalidTemporal => Diagnostic::error(SqlState::INVALID_DATETIME_FORMAT,
            format!(r#"invalid input syntax for type {label}: "{raw}""#)),
        FunctionError::TemporalFieldOverflow => Diagnostic::error(SqlState::DATETIME_FIELD_OVERFLOW,
            format!(r#"date/time field value out of range: "{raw}""#)),
        _ => return error,
    };
    FunctionError::Function(Box::new(diagnostic))
}

pub(super) fn date_input(raw: &str, order: sql_types::postgres::DateOrder) -> Result<i64, FunctionError> {
    use sql_types::postgres::{DateError, DateValue};
    use sql_error::{Diagnostic, SqlState};
    let date = DateValue::parse(raw, order).map_err(|e| {
        let mut diagnostic = match e {
            DateError::Syntax => Diagnostic::error(SqlState::INVALID_DATETIME_FORMAT,
                format!(r#"invalid input syntax for type date: "{raw}""#)),
            DateError::Range => Diagnostic::error(SqlState::DATETIME_FIELD_OVERFLOW,
                format!(r#"date out of range: "{raw}""#)),
            DateError::Order | DateError::Field => Diagnostic::error(SqlState::DATETIME_FIELD_OVERFLOW,
                format!(r#"date/time field value out of range: "{raw}""#)),
        };
        if e == DateError::Order {
            diagnostic.hint = Some(r#"Perhaps you need a different "DateStyle" setting."#.into());
        }
        FunctionError::Function(Box::new(diagnostic))
    })?;
    Ok(i64::from(date.days()))
}

pub(super) fn geographic_zone(raw: &str) -> Result<Option<(&str, jiff::tz::TimeZone)>, FunctionError> {
    let Some((wall, name)) = raw.rsplit_once(char::is_whitespace) else { return Ok(None) };
    if !name.contains('/') || !name.as_bytes().first().is_some_and(u8::is_ascii_alphabetic) {
        return Ok(None);
    }
    let zone = jiff::tz::TimeZone::get(name).map_err(|_| {
        zone_error(format!(r#"time zone "{}" not recognized"#, name.to_ascii_lowercase()))
    })?;
    Ok(Some((wall.trim_end(), zone)))
}

/// Cast dates and timestamps without a round trip through the session's
/// display format. Only the transition between local and absolute time
/// applies a time zone.
pub(super) fn convert_calendar(
    raw: i64,
    source: Oid,
    result: &sql_types::SqlType,
    zone: Option<&dyn TimestampTimeZone>,
) -> Result<i64, FunctionError> {
    const DAY: i64 = 86_400 * SECOND;
    let target = result.oid();
    let range = FunctionError::TemporalFieldOverflow;
    let mut micros = match (source, raw) {
        (Oid::DATE, n) if n == i64::from(i32::MIN) => i64::MIN,
        (Oid::DATE, n) if n == i64::from(i32::MAX) => i64::MAX,
        (Oid::DATE, n) => n.checked_mul(DAY).ok_or(range)?,
        _ => raw,
    };
    if values::Temporal::timestamp_infinity(micros).is_some() {
        return Ok(if target != Oid::DATE {
            micros
        } else if micros < 0 {
            i64::from(i32::MIN)
        } else {
            i64::from(i32::MAX)
        });
    }
    if let Some(zone) = zone {
        let seconds = micros.div_euclid(SECOND);
        let adjustment = match (source == Oid::TIMESTAMPTZ, target == Oid::TIMESTAMPTZ) {
            (true, false) => zone.offset_at_utc(seconds)?,
            (false, true) => -zone.offset_at_local(seconds)?,
            _ => 0,
        };
        micros = micros.checked_add(i64::from(adjustment) * SECOND)
            .ok_or(FunctionError::TemporalFieldOverflow)?;
    }
    if target == Oid::DATE {
        let days = micros.div_euclid(DAY);
        sql_types::postgres::Date::from_days(days as i32).ok_or(FunctionError::TemporalFieldOverflow)?;
        return Ok(days);
    }
    if (0..6).contains(&result.typmod()) {
        let unit = 10_i128.pow(6 - result.typmod() as u32);
        let epoch = 10_957 * i128::from(DAY);
        let relative = i128::from(micros) - epoch;
        let rounded = (relative + relative.signum() * (unit / 2)) / unit * unit;
        micros = i64::try_from(rounded + epoch).map_err(|_| FunctionError::TemporalFieldOverflow)?;
    }
    sql_types::postgres::Date::from_days(micros.div_euclid(DAY) as i32)
        .filter(|_| values::Temporal::timestamp_infinity(micros).is_none())
        .ok_or(FunctionError::TemporalFieldOverflow)?;
    Ok(micros)
}
