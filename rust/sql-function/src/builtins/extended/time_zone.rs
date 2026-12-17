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

pub struct NamedTimeZone {
    zone: chrono_tz::Tz,
}

impl NamedTimeZone {
    pub fn new(zone: chrono_tz::Tz) -> Self {
        Self { zone }
    }
}

impl values::TimestampTimeZone for NamedTimeZone {
    fn offset_at_utc(&self, seconds: i64) -> Result<i32, values::Error> {
        use chrono::Offset;
        let time =
            chrono::DateTime::from_timestamp(seconds, 0).ok_or(values::Error::InvalidTemporal)?;
        Ok(time
            .with_timezone(&self.zone)
            .offset()
            .fix()
            .local_minus_utc())
    }

    fn offset_at_local(&self, seconds: i64) -> Result<i32, values::Error> {
        use chrono::{Offset, TimeZone};
        let local = chrono::DateTime::from_timestamp(seconds, 0)
            .ok_or(values::Error::InvalidTemporal)?
            .naive_utc();
        let offset = self
            .zone
            .offset_from_local_datetime(&local)
            .latest()
            .ok_or(values::Error::UnexpectedTimeZoneTransition)?;
        Ok(offset.fix().local_minus_utc())
    }
}

pub(super) fn convert(
    zone: &ScalarValue,
    time: &ScalarValue,
    to_local: bool,
) -> Result<ScalarValue, Error> {
    use chrono::Offset;
    let name = std::str::from_utf8(zone.as_bytes()?.ok_or(Error::TypeMismatch)?)
        .map_err(|_| Error::InvalidText)?;
    let zone = name
        .parse::<chrono_tz::Tz>()
        .ok()
        .or_else(|| {
            chrono_tz::TZ_VARIANTS
                .iter()
                .find(|z| z.name().eq_ignore_ascii_case(name))
                .copied()
        })
        .ok_or_else(|| {
            Error::Function(Box::new(sql_error::Diagnostic::error(
                sql_error::SqlState::INVALID_PARAMETER_VALUE,
                format!("time zone \"{name}\" not recognized"),
            )))
        })?;
    let clock = NamedTimeZone::new(zone);
    let micros = time.as_i64()?.ok_or(Error::TypeMismatch)?;
    if values::Temporal::timestamp_infinity(micros).is_some() {
        return Ok(ScalarValue::bigint(micros));
    }
    let seconds = micros.div_euclid(1_000_000);
    let offset = if to_local {
        clock.offset_at_utc(seconds)?
    } else {
        // PostgreSQL chooses the later instant on a fold and the offset
        // immediately before the transition for a nonexistent local time.
        let local = match clock.offset_at_local(seconds) {
            Err(values::Error::UnexpectedTimeZoneTransition) => {
                let wall = chrono::DateTime::from_timestamp(seconds, 0)
                    .ok_or(Error::TemporalFieldOverflow)?
                    .naive_utc();
                let (_, before) = chrono_tz::GapInfo::new(&wall, &zone)
                    .and_then(|gap| gap.begin)
                    .ok_or(Error::InvalidTemporal)?;
                before.fix().local_minus_utc()
            }
            offset => offset?,
        };
        -local
    };
    let shifted = micros
        .checked_add(i64::from(offset) * 1_000_000)
        .ok_or(Error::TemporalFieldOverflow)?;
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
