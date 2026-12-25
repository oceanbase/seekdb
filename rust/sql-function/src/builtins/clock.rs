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
use super::extended::time_zone::ZoneTime;
use sql_types::postgres::timestamp;
use sql_types::{
    postgres::time::{Time, TimeError},
    Oid,
};
use values::{Decimal, ScalarValue, TimestampTimeZone};

const SECOND: i64 = 1_000_000;

/// A date can disambiguate an offset in a geographic zone, but does not
/// survive the conversion to a clock value.
pub(super) fn parse(input: &str, default_east: Option<i32>, services: Option<&dyn crate::ExecutionServices>) -> Result<Time, TimeError> {
    let input = input.trim();
    let (date, tail) = match input.split_once(char::is_whitespace) {
        Some((day, tail)) if day.as_bytes().first().is_some_and(u8::is_ascii_digit)
            && day.matches('-').count() == 2 || day.starts_with(['J', 'j']) => {
            let date = sql_types::postgres::DateValue::parse_wall(day, sql_types::postgres::DateOrder::Ymd)
                .map_err(|_| TimeError::Syntax)?;
            let sql_types::postgres::DateValue::Finite(date) = date else { return Err(TimeError::Range) };
            (Some(date), tail.trim())
        }
        _ => (None, input),
    };
    // Abbreviations may touch the time (12:00CST). As for AT TIME ZONE,
    // resolve an undated abbreviation at transaction start in the session zone.
    let wall = tail.trim_end_matches(|c: char| c.is_ascii_alphabetic());
    let name = &tail[wall.len()..];
    if !name.is_empty() && wall.ends_with(|c: char| c.is_ascii_digit() || c.is_ascii_whitespace())
        && !name.eq_ignore_ascii_case("am") && !name.eq_ignore_ascii_case("pm")
    {
        let mut clock = Time::parse_wall(wall.trim())?;
        let at = match date {
            Some(day) => Some(ZoneTime::Local(i64::from(day.days()) * 86_400 + clock.micros / SECOND)),
            None => services.and_then(|s| s.transaction_micros()).map(|t| ZoneTime::Instant(t.div_euclid(SECOND))),
        };
        if let (Some(at), Some(zone)) = (at, services.and_then(|s| s.time_zone())) {
            if let Some(offset) = at.abbreviation(name, zone) {
                clock.east = default_east.map(|_| offset.seconds());
                return Ok(clock);
            }
        }
    }
    match Time::parse(tail, default_east) {
        Err(TimeError::Syntax) => {}
        result => return result,
    }
    let (wall, name) = tail.rsplit_once(char::is_whitespace).unwrap_or(("", tail));
    if !name.as_bytes().first().is_some_and(u8::is_ascii_alphabetic) {
        return Err(TimeError::Syntax);
    }
    let zone = jiff::tz::TimeZone::get(name).map_err(|_| {
        if name.contains(['/', '-']) {
            TimeError::UnknownZone(name.to_ascii_lowercase())
        } else {
            TimeError::Syntax
        }
    })?;
    // The trailing zone already supplied this field. Do not silently
    // overwrite a displacement or abbreviation parsed in the clock.
    let mut clock = Time::parse_wall(wall.trim())?;
    // A regional offset is a property of a local date and time.
    let midnight = i64::from(date.ok_or(TimeError::Syntax)?.days()) * 86_400;
    let east = zone.offset_at_local(midnight + clock.micros / SECOND).map_err(|_| TimeError::Range)?;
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
    let services = call.context().services;
    if let (Some(zone), Some(now)) = (services.time_zone(), services.transaction_micros()) {
        if let Some(east) = ZoneTime::Instant(now.div_euclid(SECOND)).abbreviation(name, zone) {
            return Ok(east.seconds());
        }
    }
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

pub(super) fn is_now(raw: &str) -> bool {
    raw.eq_ignore_ascii_case("now")
}

pub(super) fn relative_time(
    raw: &str, target: Oid, services: &dyn crate::ExecutionServices,
) -> Result<Option<i64>, FunctionError> {
    const DAY: i64 = 86_400 * SECOND;
    let offset = if is_now(raw) { None }
        else if raw.eq_ignore_ascii_case("today") { Some(0) }
        else if raw.eq_ignore_ascii_case("tomorrow") { Some(1) }
        else if raw.eq_ignore_ascii_case("yesterday") { Some(-1) }
        else { return Ok(None) };
    let clock_only = matches!(target, Oid::TIME | Oid::TIME_WITH_TIME_ZONE);
    if clock_only && offset.is_some() { return Ok(None); }
    let now = services.transaction_micros().ok_or(FunctionError::MissingInput)?;
    let local = now + i64::from(services.current_time_offset()?) * SECOND;
    if clock_only { return Ok(Some(local.rem_euclid(DAY))); }
    let day = local.div_euclid(DAY) + offset.unwrap_or(0);
    if target == Oid::DATE { return Ok(Some(day)); }
    let wall = if offset.is_some() { day * DAY } else { local };
    if target == Oid::TIMESTAMP { return Ok(timestamp::from_unix(wall)); }
    if offset.is_none() { return Ok(timestamp::from_unix(now)); }
    let east = services.time_zone().map(|z| z.offset_at_local(wall.div_euclid(SECOND)))
        .transpose()?.unwrap_or(0);
    Ok(timestamp::from_unix(wall - i64::from(east) * SECOND))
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
            DateError::Displacement => Diagnostic::error(SqlState::INVALID_TIME_ZONE_DISPLACEMENT_VALUE,
                format!(r#"time zone displacement out of range: "{raw}""#)),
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

/// Cast dates and timestamps without a round trip through the session's
/// display format. Only the transition between local and absolute time
/// applies a time zone.
pub(super) fn convert_calendar(
    raw: i64,
    source: Oid,
    result: &sql_types::SqlType,
    zone: Option<&dyn TimestampTimeZone>,
) -> Result<i64, FunctionError> {
    let target = result.oid();
    let range = || {
        if source == Oid::DATE {
            FunctionError::Function(Box::new(sql_error::Diagnostic::error(
                sql_error::SqlState::DATETIME_FIELD_OVERFLOW, "date out of range for timestamp",
            )))
        } else {
            FunctionError::TemporalFieldOverflow
        }
    };
    let mut micros = match (source, raw) {
        (Oid::DATE, n) if n == i64::from(i32::MIN) => i64::MIN,
        (Oid::DATE, n) if n == i64::from(i32::MAX) => i64::MAX,
        (Oid::DATE, n) => sql_types::postgres::Date::from_days(n as i32)
            .and_then(timestamp::midnight).ok_or_else(range)?,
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
        let seconds = timestamp::unix_seconds(micros);
        let adjustment = match (source == Oid::TIMESTAMPTZ, target == Oid::TIMESTAMPTZ) {
            (true, false) => zone.offset_at_utc(seconds)?,
            (false, true) => -zone.offset_at_local(seconds)?,
            _ => 0,
        };
        micros = micros.checked_add(i64::from(adjustment) * SECOND)
            .ok_or_else(range)?;
    }
    if target == Oid::DATE {
        let date = timestamp::date(micros).filter(|day| day.julian() >= 0)
            .ok_or_else(range)?;
        return Ok(i64::from(date.days()));
    }
    timestamp::round(micros, result.typmod()).ok_or_else(range)
}

pub(super) fn finite_clock_shift(raw: &str, error: &'static str) -> Result<i64, FunctionError> {
    use super::extended::interval;
    let span = interval::parse(raw)?;
    if interval::infinity(&span).is_some() {
        return Err(FunctionError::Function(Box::new(sql_error::Diagnostic::error(
            sql_error::SqlState::DATETIME_FIELD_OVERFLOW, error,
        ))));
    }
    Ok(span.microseconds % timestamp::DAY)
}

pub(super) fn from_interval(raw: &str) -> Result<Time, FunctionError> {
    let delta = finite_clock_shift(raw, "cannot convert infinite interval to time")?;
    Ok(Time { micros: delta.rem_euclid(timestamp::DAY), east: None })
}

pub(super) fn clock_at(call: &FunctionCall<'_>, i: usize) -> Result<Time, FunctionError> {
    let zoned = call.argument_type(i)?.oid() == Oid::TIME_WITH_TIME_ZONE;
    Time::from_storage(&call.text(i)?, zoned).map_err(|_| FunctionError::InvalidTemporal)
}

pub(crate) fn clock_difference(call: &FunctionCall<'_>) -> Result<ScalarValue, FunctionError> {
    let delta = clock_at(call, 0)?.micros - clock_at(call, 1)?.micros;
    Ok(super::extended::interval::value_of(pg_interval::Interval::new(0, 0, delta)))
}

fn shift_clock(call: &FunctionCall<'_>, subtract: bool) -> Result<ScalarValue, FunctionError> {
    let i = usize::from(call.argument_type(0)?.oid() == Oid::INTERVAL);
    let mut clock = clock_at(call, i)?;
    let error = if subtract { "cannot subtract infinite interval from time" }
        else { "cannot add infinite interval to time" };
    let micros = finite_clock_shift(&call.text(1 - i)?, error)?;
    clock.micros = (clock.micros + if subtract { -micros } else { micros }).rem_euclid(timestamp::DAY);
    call.text_result(&clock.to_string())
}

pub(crate) fn clock_add(call: &FunctionCall<'_>) -> Result<ScalarValue, FunctionError> {
    shift_clock(call, false)
}

pub(crate) fn clock_subtract(call: &FunctionCall<'_>) -> Result<ScalarValue, FunctionError> {
    shift_clock(call, true)
}

pub(crate) fn interval_zone(call: &FunctionCall<'_>) -> Result<ScalarValue, FunctionError> {
    let n = call.value(1)?.as_i64()?.ok_or(FunctionError::TypeMismatch)?;
    if values::Temporal::timestamp_infinity(n).is_some() {
        return Ok(ScalarValue::bigint(n));
    }
    let east = i64::from(zone_offset(call)?) * SECOND;
    let delta = if call.return_type().oid() == Oid::TIMESTAMP { east } else { -east };
    n.checked_add(delta).and_then(timestamp::finite).map(ScalarValue::bigint)
        .ok_or(FunctionError::TemporalFieldOverflow)
}
