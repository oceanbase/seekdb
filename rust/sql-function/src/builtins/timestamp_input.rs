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

//! PostgreSQL timestamp input separates calendar interpretation, wall time,
//! and zone resolution. A plain timestamp validates the zone but keeps local
//! fields. A timestamp with time zone applies the selected offset once.
use crate::{ExecutionServices, FunctionError as Error};
use sql_error::{Diagnostic, SqlState};
use sql_types::{
    Oid, SqlType,
    postgres::{
        DateError, DateOrder, DateValue,
        time::{Time, TimeError, fixed_offset},
        timestamp,
    },
};
use values::{Temporal, TimestampTimeZone};

use super::extended::time_zone;

pub(super) enum Zone {
    Abbreviation(String),
    Fixed(i32),
    Region(jiff::tz::TimeZone),
}

fn failure(state: SqlState, message: String) -> Error {
    Error::Function(Box::new(Diagnostic::error(state, message)))
}

pub(super) fn zone(token: &str, raw: &str) -> Result<Option<Zone>, Error> {
    let displacement = || {
        failure(
            SqlState::INVALID_TIME_ZONE_DISPLACEMENT_VALUE,
            format!(r#"time zone displacement out of range: "{raw}""#),
        )
    };
    if token.eq_ignore_ascii_case("zulu") {
        return Ok(Some(Zone::Fixed(0)));
    }
    if token.bytes().all(|c| c.is_ascii_alphabetic())
        && (fixed_offset(token).is_ok() || time_zone::abbreviation_region(token).is_some())
    {
        return Ok(Some(Zone::Abbreviation(token.into())));
    }
    if token.contains('/')
        && token
            .as_bytes()
            .first()
            .is_some_and(u8::is_ascii_alphabetic)
    {
        let region = jiff::tz::TimeZone::get(token).map_err(|_| {
            failure(
                SqlState::INVALID_PARAMETER_VALUE,
                format!(
                    r#"time zone "{}" not recognized"#,
                    token.to_ascii_lowercase()
                ),
            )
        })?;
        return Ok(Some(Zone::Region(region)));
    }
    if let Some(sign) = token.find(['+', '-']).filter(|&p| {
        p >= 3
            && token[..p].bytes().all(|b| b.is_ascii_alphabetic())
            && token[p + 1..]
                .bytes()
                .all(|b| b.is_ascii_digit() || b == b':')
    }) {
        let east = fixed_offset(&token[sign..]).map_err(|_| displacement())?;
        return Ok(Some(Zone::Fixed(-east)));
    }
    match fixed_offset(token) {
        Ok(east) => Ok(Some(Zone::Fixed(east))),
        Err(TimeError::Range | TimeError::Displacement) => Err(displacement()),
        Err(_) => Ok(None),
    }
}

fn split_month(input: &str) -> Option<String> {
    let start = input.find(|c: char| c.is_ascii_alphabetic())?;
    let end = start + 3;
    if !input.is_ascii()
        || start == 0
        || end >= input.len()
        || !input[start..end].bytes().all(|b| b.is_ascii_alphabetic())
        || !input[..start]
            .bytes()
            .chain(input[end..].bytes())
            .all(|b| b.is_ascii_digit())
    {
        return None;
    }
    Some(format!(
        "{}-{}-{}",
        &input[..start],
        &input[start..end],
        &input[end..]
    ))
}

fn parse(
    raw: &str,
    target: Oid,
    order: DateOrder,
    default: Option<&dyn TimestampTimeZone>,
    services: Option<&dyn ExecutionServices>,
) -> Result<i64, Error> {
    // Parse separators permissively while reporting the complete input.
    let literal = super::cast::temporal_fields(raw);
    if let Some(value) = Temporal::parse_timestamp_infinity(literal.as_bytes()) {
        return Ok(value);
    }
    if literal.eq_ignore_ascii_case("epoch") {
        return Ok(-timestamp::UNIX_OFFSET);
    }
    let invalid = || super::clock::datetime_error(target, raw, Error::InvalidTemporal);
    let overflow = || super::clock::datetime_error(target, raw, Error::TemporalFieldOverflow);
    let range = || {
        failure(
            SqlState::DATETIME_FIELD_OVERFLOW,
            format!(r#"timestamp out of range: "{raw}""#),
        )
    };
    let mut fields = literal.split_ascii_whitespace().collect::<Vec<_>>();
    let era = fields
        .last()
        .copied()
        .filter(|s| s.eq_ignore_ascii_case("BC") || s.eq_ignore_ascii_case("AD"));
    if era.is_some() {
        fields.pop();
    }
    let daylight = fields.last().is_some_and(|word| word.eq_ignore_ascii_case("dst"));
    if daylight { fields.pop(); }
    let mut explicit = None;
    if fields.len() > 1 {
        explicit = zone(fields.last().unwrap(), raw)?;
        if explicit.is_some() {
            fields.pop();
        }
    }
    let wall = if fields.len() == 1
        && ["today", "tomorrow", "yesterday", "now"]
            .iter()
            .any(|s| fields[0].eq_ignore_ascii_case(s))
    {
        let services = services.ok_or(Error::MissingInput)?;
        if explicit.is_none() {
            return super::clock::relative_time(fields[0], target, services)?.ok_or_else(invalid);
        }
        super::clock::relative_time(fields[0], Oid::TIMESTAMP, services)?.ok_or_else(invalid)?
    } else {
        let meridiem = fields
            .last()
            .copied()
            .filter(|s| s.eq_ignore_ascii_case("am") || s.eq_ignore_ascii_case("pm"));
        if meridiem.is_some() {
            fields.pop();
        }
        let mut date = Vec::new();
        let mut time = None;
        for (i, mut field) in fields.iter().copied().enumerate() {
            if i == 0
                && matches!(
                    field.trim_end_matches(',').to_ascii_lowercase().as_str(),
                    "sun"
                        | "sunday"
                        | "mon"
                        | "monday"
                        | "tue"
                        | "tuesday"
                        | "wed"
                        | "wednesday"
                        | "thu"
                        | "thursday"
                        | "fri"
                        | "friday"
                        | "sat"
                        | "saturday"
                )
            {
                continue;
            }
            if time.is_some() {
                // Zone files may define names absent from the global abbreviation table.
                if let Some(tz) = zone(field, raw)?.or_else(|| {
                    (!date.is_empty() && field.bytes().all(|c| c.is_ascii_alphabetic()))
                        .then(|| Zone::Abbreviation(field.into()))
                }) {
                    if explicit.replace(tz).is_some() {
                        return Err(invalid());
                    }
                    continue;
                }
            }
            if field.eq_ignore_ascii_case("allballs") {
                if time.is_some() || explicit.replace(Zone::Fixed(0)).is_some() { return Err(invalid()); }
                time = Some(Time { micros: 0, east: None });
                continue;
            }
            if let Some(sign) = field
                .find('+')
                .or_else(|| field.starts_with(['J', 'j']).then(|| field.find('-')).flatten())
                .filter(|&sign| sign > 0 && !field[..sign].contains(':'))
            {
                let tz = zone(&field[sign..], raw)?.ok_or_else(invalid)?;
                if explicit.replace(tz).is_some() {
                    return Err(invalid());
                }
                field = &field[..sign];
            }
            if let Some(pos) = field.find(['T', 't']).filter(|&p| {
                p > 0
                    && field.as_bytes()[p - 1].is_ascii_digit()
                    && field.as_bytes().get(p + 1).is_some_and(u8::is_ascii_digit)
            }) {
                date.push(&field[..pos]);
                field = &field[pos + 1..];
            }
            let compact = !date.is_empty()
                && (date.len() >= 3
                    || date.len() == 1
                        && (date[0].contains(['-', '/', '.']) || date[0].len() >= 6));
            let digits = field.bytes().take_while(u8::is_ascii_digit).count();
            if field.contains(':') || (compact && matches!(digits, 4 | 6)) {
                if time.is_some() {
                    return Err(invalid());
                }
                if let Some(p) = field.find(['+', '-', 'z', 'Z']).filter(|&p| p > 0) {
                    if explicit.is_some() {
                        return Err(invalid());
                    }
                    explicit = Some(zone(&field[p..], raw)?.ok_or_else(invalid)?);
                    field = &field[..p];
                }
                let mut clock = field.to_owned();
                if let Some(s) = meridiem {
                    clock.push_str(s);
                }
                time = Some(Time::parse(&clock, None).map_err(|e| match e {
                    TimeError::Range => overflow(),
                    _ => invalid(),
                })?);
            } else {
                date.push(field);
            }
        }
        if meridiem.is_some() && time.is_none() {
            return Err(invalid());
        }
        let mut calendar = date.join(" ");
        if calendar.starts_with(['J', 'j']) {
            if let Some((day, fraction)) = calendar.split_once('.') {
                if time.is_some() || fraction.is_empty() || !fraction.bytes().all(|b| b.is_ascii_digit()) {
                    return Err(invalid());
                }
                let fraction = format!("0.{fraction}").parse::<f64>().map_err(|_| invalid())?;
                time = Some(Time {
                    micros: (fraction * timestamp::DAY as f64).round_ties_even() as i64,
                    east: None,
                });
                calendar.truncate(day.len());
            }
        }
        if let Some(expanded) = split_month(&calendar) {
            calendar = expanded;
        }
        if let Some(era) = era {
            calendar.push(' ');
            calendar.push_str(era);
        }
        if time.is_some() && calendar.eq_ignore_ascii_case("epoch") { return Err(invalid()); }
        let relative = if ["today", "tomorrow", "yesterday"].iter().any(|s| calendar.eq_ignore_ascii_case(s)) {
            let ctx = services.ok_or(Error::MissingInput)?;
            let days = super::clock::relative_time(&calendar, Oid::DATE, ctx)?.ok_or(Error::MissingInput)?;
            i32::try_from(days).ok().and_then(DateValue::from_days)
        } else {
            None
        };
        let day = relative.map_or_else(|| DateValue::parse_wall(&calendar, order), Ok).map_err(|error| match error {
            DateError::Syntax => invalid(),
            DateError::Range => range(),
            DateError::Field => overflow(),
            DateError::Displacement => failure(SqlState::INVALID_TIME_ZONE_DISPLACEMENT_VALUE,
                format!(r#"time zone displacement out of range: "{raw}""#)),
            DateError::Order => {
                let mut diagnostic = Diagnostic::error(
                    SqlState::DATETIME_FIELD_OVERFLOW,
                    format!(r#"date/time field value out of range: "{raw}""#),
                );
                diagnostic.hint =
                    Some(r#"Perhaps you need a different "DateStyle" setting."#.into());
                Error::Function(Box::new(diagnostic))
            }
        })?;
        let DateValue::Finite(day) = day else {
            return Err(invalid());
        };
        i64::from(day.wire_days())
            .checked_mul(timestamp::DAY)
            .and_then(|d| d.checked_add(time.map_or(0, |t| t.micros)))
            .ok_or_else(range)?
    };
    if daylight {
        let offset = match explicit {
            Some(Zone::Fixed(offset)) => offset,
            Some(Zone::Abbreviation(name)) => time_zone::ZoneTime::Local(timestamp::unix_seconds(wall))
                .abbreviation(&name, default.ok_or(Error::MissingInput)?).and_then(|abbr| match abbr {
                    sql_types::postgres::time::Abbreviation::Standard(east) => Some(east),
                    _ => None,
                }).ok_or_else(invalid)?,
            _ => return Err(invalid()),
        };
        explicit = Some(Zone::Fixed(offset + 3600));
    }
    resolve_zone(raw, wall, target, explicit, default)
}

pub(super) fn resolve_zone(
    raw: &str,
    wall: i64,
    target: Oid,
    explicit: Option<Zone>,
    default: Option<&dyn TimestampTimeZone>,
) -> Result<i64, Error> {
    let invalid = || super::clock::datetime_error(target, raw, Error::InvalidTemporal);
    let range = || failure(SqlState::DATETIME_FIELD_OVERFLOW, format!(r#"timestamp out of range: "{raw}""#));
    let seconds = timestamp::unix_seconds(wall);
    let east = match explicit {
        Some(Zone::Abbreviation(name)) => {
            // Validation without a session zone cannot reject a local abbreviation.
            let Some(tz) = default else { return Err(Error::MissingInput) };
            time_zone::ZoneTime::Local(seconds).abbreviation(&name, tz).ok_or_else(invalid)?.seconds()
        }
        _ if target == Oid::TIMESTAMP => 0,
        Some(Zone::Fixed(east)) => east,
        Some(Zone::Region(region)) => region.offset_at_local(seconds)?,
        None => default
            .map(|tz| tz.offset_at_local(seconds))
            .transpose()?
            .unwrap_or(0),
    };
    wall.checked_sub(if target == Oid::TIMESTAMPTZ {
        i64::from(east) * 1_000_000
    } else {
        0
    })
    .and_then(timestamp::finite)
    .ok_or_else(range)
}

pub(super) fn read(
    raw: &str,
    result: &SqlType,
    services: Option<&dyn ExecutionServices>,
) -> Result<i64, Error> {
    let order = services.map_or(DateOrder::Mdy, |ctx| ctx.date_order());
    let value = parse(raw, result.oid(), order, services.and_then(|s| s.time_zone()), services)?;
    super::clock::convert_calendar(value, result.oid(), result, None)
}

/// Parse a timestamp constant using the plan's session zone, before rendering it.
pub fn timestamp_constant(
    raw: &str, target: Oid, order: DateOrder, zone: &dyn TimestampTimeZone,
) -> Option<i64> {
    parse(super::cast::temporal_fields(raw), target, order, Some(zone), None).ok()
}

pub fn timestamp_literal(
    raw: &str,
    target: Oid,
    typmod: i32,
    order: DateOrder,
    style: sql_types::postgres::DateStyle,
    zone: &dyn TimestampTimeZone,
) -> Option<String> {
    let value = timestamp_constant(raw, target, order, zone)?;
    if let Some(label) = Temporal::timestamp_infinity(value) {
        return Some(label.into());
    }
    let value = timestamp::round(value, typmod)?;
    if target == Oid::TIMESTAMPTZ {
        let instant = timestamp::unix_seconds(value);
        let offset = zone.offset_at_utc(instant).ok()?;
        let label = zone.abbreviation_at_utc(instant).unwrap_or_default();
        style.timestamp(value, Some((offset, &label)))
    } else {
        style.timestamp(value, None)
    }
}

pub fn validate_timestamp(
    raw: &str,
    target: Oid,
    order: DateOrder,
    has_zone_history: bool,
) -> Result<(), Error> {
    // For fixed offsets no historical abbreviation can be resolved locally.
    // Use a zero displacement to validate the spelling without adjusting the
    // wall clock. Region lookups require the zone at evaluation time.
    let fixed = jiff::tz::TimeZone::UTC;
    let zone = (!has_zone_history).then_some(&fixed as &dyn TimestampTimeZone);
    match parse(raw, target, order, zone, None) {
        // The transaction clock is available only during evaluation.
        Ok(_) | Err(Error::MissingInput) => Ok(()),
        Err(e) => Err(e),
    }
}
