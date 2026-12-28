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
    postgres::{Date, DateValue, time::Time, timestamp},
};
use values::{Decimal, ScalarValue};

fn overflow(message: impl Into<String>) -> Error {
    Error::Function(Box::new(Diagnostic::error(
        SqlState::DATETIME_FIELD_OVERFLOW,
        message.into(),
    )))
}

fn date_fields(call: &FunctionCall<'_>) -> Result<Date, Error> {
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
    Date::from_calendar(y, month, day).ok_or_else(|| overflow("date out of range"))
}

pub(crate) fn make_date(call: &FunctionCall<'_>) -> Result<ScalarValue, Error> {
    Ok(ScalarValue::bigint(i64::from(date_fields(call)?.days())))
}

fn clock_fields(call: &FunctionCall<'_>, i: usize) -> Result<i64, Error> {
    let (hour, minute, second) = (
        call.int4(i)?,
        call.int4(i + 1)?,
        call.view(i + 2)?.to_double()?,
    );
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
    Ok(micros)
}

pub(crate) fn make_time(call: &FunctionCall<'_>) -> Result<ScalarValue, Error> {
    Ok(super::cast::text(
        Time {
            micros: clock_fields(call, 0)?,
            east: None,
        }
        .to_string(),
    ))
}

pub(crate) fn make_timestamp(call: &FunctionCall<'_>) -> Result<ScalarValue, Error> {
    let day = date_fields(call)?;
    let time = clock_fields(call, 3)?;
    let range = || overflow("timestamp out of range");
    let wall = i64::from(day.wire_days())
        .checked_mul(timestamp::DAY)
        .and_then(|midnight| midnight.checked_add(time))
        .ok_or_else(range)?;
    let seconds = timestamp::unix_seconds(wall);
    let east = if call.return_type().oid() == Oid::TIMESTAMP {
        0
    } else if call.arguments().len() == 7 {
        super::extended::time_zone::constructor_offset(&call.text(6)?, seconds, call.context().services.time_zone())?
    } else {
        call.context()
            .services
            .time_zone()
            .map(|tz| tz.offset_at_local(seconds))
            .transpose()?
            .unwrap_or(0)
    };
    wall.checked_sub(i64::from(east) * 1_000_000)
        .and_then(timestamp::finite)
        .map(ScalarValue::bigint)
        .ok_or_else(range)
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

// Canonicalize calendar and clock units once for truncation and extraction.
pub(super) fn unit(name: &str) -> Option<&'static str> {
    Some(match name {
        "year" | "years" | "y" | "yr" | "yrs" => "year",
        "mon" | "month" | "months" | "mons" => "month",
        "day" | "days" | "d" => "day",
        "quarter" | "qtr" => "quarter",
        "week" | "weeks" | "w" => "week",
        "decade" | "decades" | "dec" => "decade",
        "century" | "centuries" | "cent" => "century",
        "millennium" | "millennia" | "mil" => "millennium",
        "j" | "jd" | "julian" => "julian",
        "microsecond" | "microseconds" | "us" | "usec" | "usecs" => "microsecond",
        "millisecond" | "milliseconds" | "ms" | "msec" | "msecs" => "millisecond",
        "second" | "seconds" | "sec" | "secs" | "s" => "second",
        "minute" | "minutes" | "min" | "mins" | "m" => "minute",
        "hour" | "hours" | "hr" | "hrs" | "h" => "hour",
        "timezone" | "tz" => "timezone",
        "timezone_h" | "timezone_hour" | "tzh" => "timezone_hour",
        "timezone_m" | "timezone_minute" | "tzm" => "timezone_minute",
        "dow" => "dow",
        "isodow" => "isodow",
        "doy" => "doy",
        "isoyear" => "isoyear",
        "epoch" => "epoch",
        _ => return None,
    })
}

pub(super) fn unit_error(field: &str, ty: Oid, known: bool) -> Error {
    let (state, reason) = if known {
        (SqlState::FEATURE_NOT_SUPPORTED, "supported")
    } else {
        (SqlState::INVALID_PARAMETER_VALUE, "recognized")
    };
    Error::Function(Box::new(Diagnostic::error(
        state,
        format!(
            r#"unit "{field}" not {reason} for type {}"#,
            ty.display_name()
        ),
    )))
}

pub(super) fn scaled(n: i128, scale: u8, part: bool) -> Result<ScalarValue, Error> {
    if part {
        Ok(ScalarValue::double(n as f64 / 10f64.powi(i32::from(scale))))
    } else {
        let value = Decimal::from_signed_bytes(&n.to_be_bytes(), scale.into()).map_err(Error::Decimal)?;
        ScalarValue::decimal(value).map_err(Error::from)
    }
}

/// The fractional part of a Julian day uses numeric division. PostgreSQL
/// chooses groups of four decimal digits to retain 16 significant figures.
fn julian(day: Date, time: i64, part: bool) -> Result<ScalarValue, Error> {
    if part {
        return Ok(ScalarValue::double(
            f64::from(day.julian()) + time as f64 / timestamp::DAY as f64,
        ));
    }
    let mut leading = time;
    let mut weight = 0;
    while leading >= 10_000 {
        leading /= 10_000;
        weight += 1;
    }
    let divisor = i128::from(timestamp::DAY);
    let scale = 16 + 4 * (2 - weight + u8::from(leading <= timestamp::DAY / 100_000_000));
    let factor = 10i128.pow(u32::from(scale));
    let fraction = (i128::from(time) * factor + divisor / 2) / divisor;
    scaled(i128::from(day.julian()) * factor + fraction, scale, false)
}

pub(crate) fn extract_calendar(call: &FunctionCall<'_>) -> Result<ScalarValue, Error> {
    let raw = call.text(0)?.to_ascii_lowercase();
    let part = call.return_type().oid() == Oid::FLOAT8;
    let source = call.argument_type(1)?.oid();
    let ty = if part && source == Oid::DATE {
        Oid::TIMESTAMP
    } else {
        source
    };
    let field = unit(&raw).ok_or_else(|| unit_error(&raw, ty, false))?;
    if (ty == Oid::DATE
        && matches!(
            field,
            "hour" | "minute" | "second" | "millisecond" | "microsecond"
        ))
        || (ty != Oid::TIMESTAMPTZ && field.starts_with("timezone"))
    {
        return Err(unit_error(&raw, ty, true));
    }
    let mut time = 0;
    let mut east = 0;
    let date = if source == Oid::DATE {
        date(call, 1)?
    } else {
        let instant = call.value(1)?.as_i64()?.ok_or(Error::TypeMismatch)?;
        match instant {
            i64::MIN => DateValue::Past,
            i64::MAX => DateValue::Future,
            _ => {
                if field == "epoch" {
                    let unix = i128::from(instant) + i128::from(timestamp::UNIX_OFFSET);
                    if unix >= i128::from(i64::MAX) {
                        if part {
                            return Ok(ScalarValue::double(
                                (instant as f64 + timestamp::UNIX_OFFSET as f64) / 1e6,
                            ));
                        }
                        // The wide numeric division path rounds to four
                        // decimal places before rescaling the result to six.
                        return scaled((unix + 50) / 100 * 100, 6, false);
                    }
                    return scaled(unix, 6, part);
                }
                if source == Oid::TIMESTAMPTZ {
                    east = call
                        .context()
                        .services
                        .time_zone()
                        .map(|tz| tz.offset_at_utc(timestamp::unix_seconds(instant)))
                        .transpose()?
                        .unwrap_or(0);
                }
                let local = instant
                    .checked_add(i64::from(east) * 1_000_000)
                    .ok_or(Error::TemporalFieldOverflow)?;
                time = local.rem_euclid(timestamp::DAY);
                DateValue::Finite(timestamp::date(local).ok_or(Error::TemporalFieldOverflow)?)
            }
        }
    };
    let DateValue::Finite(day) = date else {
        if matches!(
            field,
            "month"
                | "day"
                | "quarter"
                | "week"
                | "dow"
                | "isodow"
                | "doy"
                | "microsecond"
                | "millisecond"
                | "second"
                | "minute"
                | "hour"
                | "timezone"
                | "timezone_hour"
                | "timezone_minute"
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
        "julian" if source != Oid::DATE => return julian(day, time, part),
        "julian" => day.julian(),
        "hour" => (time / 3_600_000_000) as i32,
        "minute" => (time / 60_000_000 % 60) as i32,
        "second" => return scaled(i128::from(time % 60_000_000), 6, part),
        "millisecond" => return scaled(i128::from(time % 60_000_000), 3, part),
        "microsecond" => (time % 60_000_000) as i32,
        "timezone" => east,
        "timezone_hour" => east / 3600,
        "timezone_minute" => east / 60 % 60,
        "epoch" => day.days(),
        _ => unreachable!(),
    };
    let n = i64::from(n) * if field == "epoch" { 86_400 } else { 1 };
    if part {
        return Ok(ScalarValue::double(n as f64));
    }
    ScalarValue::decimal(Decimal::from_integer(n.into())).map_err(Error::from)
}
