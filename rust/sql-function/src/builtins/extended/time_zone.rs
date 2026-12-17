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
use values::{ScalarValue, TimestampTimeZone};

pub(super) fn convert(
    zone: &ScalarValue,
    time: &ScalarValue,
    to_local: bool,
) -> Result<ScalarValue, Error> {
    use jiff::{tz::TimeZone, Timestamp};

    // Only an explicit AT TIME ZONE needs regional rules. The session
    // clock uses a fixed offset even when zoneinfo is unavailable.
    let name = std::str::from_utf8(zone.as_bytes()?.ok_or(Error::TypeMismatch)?)
        .map_err(|_| Error::InvalidText)?;
    let zone = TimeZone::get(name).map_err(|_| {
        Error::Function(Box::new(sql_error::Diagnostic::error(
            sql_error::SqlState::INVALID_PARAMETER_VALUE,
            format!("time zone \"{name}\" not recognized"),
        )))
    })?;
    let micros = time.as_i64()?.ok_or(Error::TypeMismatch)?;
    if values::Temporal::timestamp_infinity(micros).is_some() {
        return Ok(ScalarValue::bigint(micros));
    }
    let instant = Timestamp::from_microsecond(micros).map_err(|_| Error::TemporalFieldOverflow)?;
    let shifted = if to_local {
        micros
            .checked_add(i64::from(zone.to_offset(instant).seconds()) * 1_000_000)
            .ok_or(Error::TemporalFieldOverflow)?
    } else {
        // A timestamp without time zone encodes wall fields on the UTC
        // timeline. PostgreSQL picks the later instant for both DST gaps
        // (pre-transition offset) and folds (post-transition offset).
        zone.to_ambiguous_timestamp(TimeZone::UTC.to_datetime(instant))
            .later()
            .map_err(|_| Error::TemporalFieldOverflow)?
            .as_microsecond()
    };
    values::CalendarDateTime::from_epoch(Some(shifted)).ok_or(Error::TemporalFieldOverflow)?;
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
    let micros = time.as_i64()?.ok_or(Error::TypeMismatch)?;
    if values::Temporal::timestamp_infinity(micros).is_some() {
        return Ok(ScalarValue::bigint(micros));
    }
    let offset = zone
        .map(|z| z.offset_at_utc(micros.div_euclid(SECOND)))
        .transpose()?
        .unwrap_or(0);
    let wall = micros
        .checked_add(i64::from(offset) * SECOND)
        .ok_or(Error::TemporalFieldOverflow)?;
    let floor = |width| {
        wall.checked_sub(wall.rem_euclid(width))
            .ok_or(Error::TemporalFieldOverflow)
    };
    let (truncated, calendar) = match unit.to_ascii_lowercase().as_str() {
        "microsecond" | "microseconds" | "us" => (wall, false),
        "millisecond" | "milliseconds" | "ms" => (floor(1_000)?, false),
        "second" | "seconds" | "sec" => (floor(SECOND)?, false),
        "minute" | "minutes" | "min" => (floor(60 * SECOND)?, false),
        "hour" | "hours" | "hr" => (floor(3600 * SECOND)?, false),
        "day" | "days" => (floor(DAY)?, true),
        // 1970-01-01 was a Thursday, three days after the ISO week boundary.
        "week" | "weeks" => (
            floor(DAY)?
                .checked_sub((wall.div_euclid(DAY) + 3).rem_euclid(7) * DAY)
                .ok_or(Error::TemporalFieldOverflow)?,
            true,
        ),
        unit @ ("month" | "months" | "quarter" | "quarters" | "year" | "years") => {
            let mut first = values::CalendarDateTime::from_epoch(Some(floor(DAY)?))
                .ok_or(Error::TemporalFieldOverflow)?;
            first.date.day = 1;
            first.date.month = match unit {
                "year" | "years" => 1,
                "quarter" | "quarters" => 1 + (first.date.month - 1) / 3 * 3,
                _ => first.date.month,
            };
            (first.to_epoch()?.ok_or(Error::TemporalFieldOverflow)?, true)
        }
        _ => {
            return Err(Error::Function(Box::new(sql_error::Diagnostic::error(
                sql_error::SqlState::INVALID_PARAMETER_VALUE,
                format!("unit \"{unit}\" not recognized for date_trunc"),
            ))))
        }
    };
    // Keep the original side of a DST fold for sub-day units. A calendar
    // boundary may have a different offset from the input instant.
    let offset = if calendar {
        zone.map(|z| z.offset_at_local(truncated.div_euclid(SECOND)))
            .transpose()?
            .unwrap_or(0)
    } else {
        offset
    };
    let shifted = truncated
        .checked_sub(i64::from(offset) * SECOND)
        .ok_or(Error::TemporalFieldOverflow)?;
    values::CalendarDateTime::from_epoch(Some(shifted)).ok_or(Error::TemporalFieldOverflow)?;
    Ok(ScalarValue::bigint(shifted))
}
