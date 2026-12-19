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

use super::Error;
use sql_types::postgres::timestamp;
use values::{ScalarValue, TimestampTimeZone};

pub(super) fn convert(
    zone: &ScalarValue,
    time: &ScalarValue,
    to_local: bool,
) -> Result<ScalarValue, Error> {
    use values::TimestampTimeZone;

    let name = std::str::from_utf8(zone.as_bytes()?.ok_or(Error::TypeMismatch)?)
        .map_err(|_| Error::InvalidText)?;
    let zone = jiff::tz::TimeZone::get(name).map_err(|_| {
        Error::Function(Box::new(sql_error::Diagnostic::error(
            sql_error::SqlState::INVALID_PARAMETER_VALUE,
            format!("time zone \"{name}\" not recognized"),
        )))
    })?;
    let micros = time.as_i64()?.ok_or(Error::TypeMismatch)?;
    if values::Temporal::timestamp_infinity(micros).is_some() {
        return Ok(ScalarValue::bigint(micros));
    }
    let seconds = timestamp::unix_seconds(micros);
    let offset = if to_local {
        zone.offset_at_utc(seconds)
    } else {
        zone.offset_at_local(seconds)
    }.map_err(|_| Error::TemporalFieldOverflow)?;
    let delta = i64::from(offset) * 1_000_000;
    let shifted = if to_local { micros.checked_add(delta) } else { micros.checked_sub(delta) }
        .ok_or(Error::TemporalFieldOverflow)?;
    timestamp::finite(shifted)
        .ok_or(Error::TemporalFieldOverflow)?;
    Ok(ScalarValue::bigint(shifted))
}

pub(crate) fn truncate(
    unit: &ScalarValue,
    time: &ScalarValue,
    zone: Option<&dyn TimestampTimeZone>,
) -> Result<ScalarValue, Error> {
    const SECOND: i64 = 1_000_000;
    const DAY: i64 = 86_400 * SECOND;
    let unit = std::str::from_utf8(unit.as_bytes()?.ok_or(Error::TypeMismatch)?)
        .map_err(|_| Error::InvalidText)?;
    // Validate the unit before infinity propagation, as with finite inputs.
    let lower = unit.to_ascii_lowercase();
    let name = lower.as_str();
    if !matches!(name, "microsecond" | "microseconds" | "us" | "millisecond" | "milliseconds" | "ms"
        | "second" | "seconds" | "sec" | "minute" | "minutes" | "min" | "hour" | "hours" | "hr"
        | "day" | "days" | "week" | "weeks" | "month" | "months" | "quarter" | "quarters" | "year" | "years"
        | "decade" | "decades" | "century" | "centuries" | "millennium" | "millennia") {
        let ty = if zone.is_some() { "timestamp with time zone" } else { "timestamp without time zone" };
        let (state, reason) = if matches!(name,"timezone"|"timezone_hour"|"timezone_minute"|"dow"|"doy"|"isodow"|"isoyear"|"julian") {
            (sql_error::SqlState::FEATURE_NOT_SUPPORTED, "supported")
        } else {
            (sql_error::SqlState::INVALID_PARAMETER_VALUE, "recognized")
        };
        return Err(Error::Function(Box::new(sql_error::Diagnostic::error(
            state, format!(r#"unit "{unit}" not {reason} for type {ty}"#),
        ))));
    }
    let micros = time.as_i64()?.ok_or(Error::TypeMismatch)?;
    if values::Temporal::timestamp_infinity(micros).is_some() {
        return Ok(ScalarValue::bigint(micros));
    }
    let offset = zone
        .map(|z| z.offset_at_utc(timestamp::unix_seconds(micros)))
        .transpose()?
        .unwrap_or(0);
    let wall = micros
        .checked_add(i64::from(offset) * SECOND)
        .ok_or(Error::TemporalFieldOverflow)?;
    let floor = |width| {
        wall.checked_sub(wall.rem_euclid(width))
            .ok_or(Error::TemporalFieldOverflow)
    };
    let (truncated, calendar) = match name {
        "microsecond" | "microseconds" | "us" => (wall, false),
        "millisecond" | "milliseconds" | "ms" => (floor(1_000)?, false),
        "second" | "seconds" | "sec" => (floor(SECOND)?, false),
        "minute" | "minutes" | "min" => (floor(60 * SECOND)?, false),
        "hour" | "hours" | "hr" => (floor(3600 * SECOND)?, false),
        "day" | "days" => (floor(DAY)?, true),
        // 2000-01-01 was a Saturday, five days after the ISO week boundary.
        "week" | "weeks" => (
            floor(DAY)?
                .checked_sub((wall.div_euclid(DAY) + 5).rem_euclid(7) * DAY)
                .ok_or(Error::TemporalFieldOverflow)?,
            true,
        ),
        unit @ ("month" | "months" | "quarter" | "quarters" | "year" | "years"
              | "decade" | "decades" | "century" | "centuries" | "millennium" | "millennia") => {
            use sql_types::postgres::Date;
            let day = timestamp::date(wall).ok_or(Error::TemporalFieldOverflow)?;
            let (y, m, _) = day.calendar();
            let (year, month) = match unit {
                "month" | "months" => (y, m),
                "quarter" | "quarters" => (y, 1 + (m - 1) / 3 * 3),
                "decade" | "decades" => (y.div_euclid(10) * 10, 1),
                "century" | "centuries" => ((y - 1).div_euclid(100) * 100 + 1, 1),
                "millennium" | "millennia" => ((y - 1).div_euclid(1000) * 1000 + 1, 1),
                _ => (y, 1),
            };
            let first = Date::from_calendar(year, month, 1).ok_or(Error::TemporalFieldOverflow)?;
            (timestamp::midnight(first).ok_or(Error::TemporalFieldOverflow)?, true)
        }
        _ => unreachable!(),
    };
    // Keep the original side of a DST fold for sub-day units. A calendar
    // boundary may have a different offset from the input instant.
    let offset = if calendar {
        zone.map(|z| z.offset_at_local(timestamp::unix_seconds(truncated)))
            .transpose()?
            .unwrap_or(0)
    } else {
        offset
    };
    let shifted = truncated
        .checked_sub(i64::from(offset) * SECOND)
        .ok_or(Error::TemporalFieldOverflow)?;
    timestamp::finite(shifted)
        .ok_or(Error::TemporalFieldOverflow)?;
    Ok(ScalarValue::bigint(shifted))
}
