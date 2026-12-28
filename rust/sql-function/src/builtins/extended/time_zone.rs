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

use sql_types::postgres::time::Abbreviation;
use super::Error;
use sql_types::postgres::timestamp;
use values::{ScalarValue, TimestampTimeZone};

pub fn time_zone_names(unix_micros: i64) -> Result<impl Iterator<Item = Vec<ScalarValue>>, Error> {
    let now =
        jiff::Timestamp::from_microsecond(unix_micros).map_err(|_| Error::TemporalFieldOverflow)?;
    let db = jiff::tz::db();
    Ok(db.available().filter_map(move |name| {
        let zone = db.get(name.as_str()).ok()?;
        let offset = zone.to_offset_info(now);
        Some(vec![
            super::super::cast::text(name.as_str().to_owned()),
            super::super::cast::text(offset.abbreviation().to_owned()),
            super::make_interval([0; 6], offset.offset().seconds().into())?,
            ScalarValue::boolean(offset.dst().is_dst()),
        ])
    }))
}

fn invalid_zone(message: String) -> Error {
    Error::Function(Box::new(sql_error::Diagnostic::error(
        sql_error::SqlState::INVALID_PARAMETER_VALUE,
        message,
    )))
}

pub(crate) fn abbreviation_region(name: &str) -> Option<&'static str> {
    match name.to_ascii_uppercase().as_str() {
        "MSK" => Some("Europe/Moscow"),
        "VET" => Some("America/Caracas"),
        _ => None,
    }
}

/// A local clock reading needs the zone's gap/fold policy. A timestamp
/// already in UTC must be looked up directly, without a second conversion.
#[derive(Clone, Copy)]
pub(crate) enum ZoneTime {
    Local(i64),
    Instant(i64),
}

impl ZoneTime {
    pub(crate) fn abbreviation(self, name: &str, session: &dyn TimestampTimeZone) -> Option<Abbreviation> {
        if !name.bytes().all(|c| c.is_ascii_alphabetic()) { return None; }
        let lookup = |zone: &dyn TimestampTimeZone| match self {
            Self::Local(wall) => zone.abbreviation_offset(name, wall),
            Self::Instant(at) => zone.abbreviation_offset_at_utc(name, at),
        };
        // DecodeTimezoneAbbrev checks the session before the default table.
        if let Some(east) = lookup(session) { return Some(east); }
        if let Some(region) = abbreviation_region(name) {
            let zone = jiff::tz::TimeZone::get(region).ok()?;
            // A dynamic abbreviation selects its own historical offset even
            // when the region observes a different designation at this time.
            let east = lookup(&zone).map(|abbr| abbr.seconds()).or_else(|| self.offset(&zone).ok())?;
            return Some(Abbreviation::Dynamic(east));
        }
        Abbreviation::fixed(name)
    }

    fn offset(self, zone: &dyn TimestampTimeZone) -> Result<i32, Error> {
        Ok(match self {
            Self::Local(wall) => zone.offset_at_local(wall)?,
            Self::Instant(at) => zone.offset_at_utc(at)?,
        })
    }

    fn resolve(self, name: &str, session: Option<&dyn TimestampTimeZone>) -> Result<i32, Error> {
        if name.bytes().all(|c| c.is_ascii_alphabetic()) {
            if let Some(east) = self.abbreviation(name, session.ok_or(Error::MissingInput)?) {
                return Ok(east.seconds());
            }
        }
        self.offset(&named_zone(name)?)
    }
}

pub fn named_zone(name: &str) -> Result<jiff::tz::TimeZone, Error> {
    use jiff::tz::{Offset, TimeZone};
    let invalid = || invalid_zone(format!(r#"time zone "{name}" not recognized"#));
    let region = abbreviation_region(name).unwrap_or(name);
    if !name.starts_with(['+', '-']) {
        if let Ok(east) = sql_types::postgres::time::fixed_offset(name) {
            return Offset::from_seconds(east)
                .map(TimeZone::fixed)
                .map_err(|_| invalid());
        }
    }
    if let Ok(zone) = TimeZone::get(region).or_else(|_| TimeZone::posix(region)) {
        return Ok(zone);
    }
    // A POSIX standard and daylight name without transition dates uses
    // the default US recurrence.
    let rest = name.trim_start_matches(|c: char| c.is_ascii_alphabetic());
    let dst = rest.trim_start_matches(|c: char| c.is_ascii_digit() || matches!(c, '+' | '-' | ':'));
    if rest.len() < name.len()
        && dst.len() >= 3
        && dst.len() < rest.len()
        && dst.bytes().all(|b| b.is_ascii_alphabetic())
    {
        return TimeZone::posix(&format!("{name},M3.2.0,M11.1.0")).map_err(|_| invalid());
    }
    Err(invalid())
}

pub(crate) fn constructor_offset(name: &str, seconds: i64, session: Option<&dyn TimestampTimeZone>) -> Result<i32, Error> {
    if name.starts_with(['+', '-']) {
        let mut input = name.strip_suffix(':').unwrap_or(name).to_owned();
        if input.len() == 4 && input[1..].bytes().all(|b| b.is_ascii_digit()) {
            input.insert(1, '0');
        }
        return sql_types::postgres::time::fixed_offset(&input)
            .map_err(|_| invalid_zone(format!(r#"numeric time zone "{name}" out of range"#)));
    }
    if name.starts_with(|c: char| c.is_ascii_digit()) {
        let mut d = sql_error::Diagnostic::error(
            sql_error::SqlState::INVALID_PARAMETER_VALUE,
            format!(r#"invalid input syntax for type numeric time zone: "{name}""#),
        );
        d.hint = Some(r#"Numeric time zones must have "-" or "+" as first character."#.into());
        return Err(Error::Function(Box::new(d)));
    }
    ZoneTime::Local(seconds).resolve(name, session)
}

pub(super) fn convert(
    name: &str,
    time: &ScalarValue,
    to_local: bool,
    session: Option<&dyn TimestampTimeZone>,
) -> Result<ScalarValue, Error> {
    let micros = time.as_i64()?.ok_or(Error::TypeMismatch)?;
    if values::Temporal::timestamp_infinity(micros).is_some() {
        return Ok(ScalarValue::bigint(micros));
    }
    let seconds = timestamp::unix_seconds(micros);
    let point = if to_local { ZoneTime::Instant(seconds) } else { ZoneTime::Local(seconds) };
    let offset = point.resolve(name, session)?;
    let delta = i64::from(offset) * 1_000_000;
    let shifted = if to_local {
        micros.checked_add(delta)
    } else {
        micros.checked_sub(delta)
    }
    .ok_or(Error::TemporalFieldOverflow)?;
    timestamp::finite(shifted).ok_or(Error::TemporalFieldOverflow)?;
    Ok(ScalarValue::bigint(shifted))
}

pub(crate) fn truncate(
    unit: &str,
    time: &ScalarValue,
    zone: Option<&dyn TimestampTimeZone>,
) -> Result<ScalarValue, Error> {
    const SECOND: i64 = 1_000_000;
    const DAY: i64 = 86_400 * SECOND;
    // Validate the unit before infinity propagation, as with finite inputs.
    let ty = if zone.is_some() {
        sql_types::Oid::TIMESTAMPTZ
    } else {
        sql_types::Oid::TIMESTAMP
    };
    let name = match crate::builtins::calendar::unit(&unit.to_ascii_lowercase()) {
        Some(
            "timezone" | "timezone_hour" | "timezone_minute" | "dow" | "doy" | "isodow" | "isoyear"
            | "julian",
        ) => return Err(crate::builtins::calendar::unit_error(unit, ty, true)),
        None | Some("epoch") => return Err(crate::builtins::calendar::unit_error(unit, ty, false)),
        Some(name) => name,
    };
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
        "microsecond" => (wall, false),
        "millisecond" => (floor(1_000)?, false),
        "second" => (floor(SECOND)?, false),
        "minute" => (floor(60 * SECOND)?, false),
        "hour" => (floor(3600 * SECOND)?, false),
        "day" => (floor(DAY)?, true),
        // 2000-01-01 was a Saturday, five days after the ISO week boundary.
        "week" => (
            floor(DAY)?
                .checked_sub((wall.div_euclid(DAY) + 5).rem_euclid(7) * DAY)
                .ok_or(Error::TemporalFieldOverflow)?,
            true,
        ),
        unit @ ("month" | "quarter" | "year" | "decade" | "century" | "millennium") => {
            use sql_types::postgres::Date;
            let day = timestamp::date(wall).ok_or(Error::TemporalFieldOverflow)?;
            let (y, m, _) = day.calendar();
            let (year, month) = match unit {
                "month" => (y, m),
                "quarter" => (y, 1 + (m - 1) / 3 * 3),
                "decade" => (y.div_euclid(10) * 10, 1),
                "century" => ((y - 1).div_euclid(100) * 100 + 1, 1),
                "millennium" => ((y - 1).div_euclid(1000) * 1000 + 1, 1),
                _ => (y, 1),
            };
            let first = Date::from_calendar(year, month, 1).ok_or(Error::TemporalFieldOverflow)?;
            (
                timestamp::midnight(first).ok_or(Error::TemporalFieldOverflow)?,
                true,
            )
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
    timestamp::finite(shifted).ok_or(Error::TemporalFieldOverflow)?;
    Ok(ScalarValue::bigint(shifted))
}
