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

//! Keep the local clock and explicit offset until a conversion requires
//! the session time zone. Only the stable _tz functions may consult it.
use super::*;
use sql_types::postgres::{
    time::{fixed_offset, Time},
    timestamp, Date, DateStyle, DateValue,
};
use std::cmp::Ordering;
const SECOND: i64 = 1_000_000;

#[derive(Clone, Copy)]
pub(super) struct Temporal {
    date: Option<DateValue>,
    time: Option<i64>,
    offset: Option<i32>,
}

fn zone_required(cx: &Execution<'_>, from: &str, to: &str) -> Result<()> {
    if cx.tz {
        return Ok(());
    }
    let mut d = Diagnostic::error(
        SqlState::FEATURE_NOT_SUPPORTED,
        format!("cannot convert value from {from} to {to} without time zone usage"),
    );
    d.hint = Some("Use *_tz() function for time zone support.".into());
    Err(Error::Function(Box::new(d)))
}

fn iso(text: &str) -> Option<Temporal> {
    let mut text = text;
    let mut date = None;
    let first = text.find(['T', ' ']).unwrap_or(text.len());
    if text[..first]
        .split_once('-')
        .is_some_and(|(y, _)| y.bytes().all(|b| b.is_ascii_digit()))
    {
        let (year, md) = text[..first].split_once('-')?;
        let (month, day) = md.split_once('-')?;
        date = Some(DateValue::Finite(Date::from_calendar(
            year.parse().ok()?,
            month.parse().ok()?,
            day.parse().ok()?,
        )?));
        if first == text.len() {
            return Some(Temporal {
                date,
                time: None,
                offset: None,
            });
        }
        text = &text[first + 1..];
    }
    let n = text
        .find(|c: char| !c.is_ascii_digit() && !matches!(c, ':' | '.'))
        .unwrap_or(text.len());
    let (clock, zone) = text.split_at(n);
    if clock.matches(':').count() != 2
        || clock
            .split_once('.')
            .is_some_and(|(_, s)| !(1..=6).contains(&s.len()))
    {
        return None;
    }
    let time = Time::parse_wall(clock).ok()?.micros;
    if time >= timestamp::DAY {
        return None;
    }
    let offset = if zone.is_empty() {
        None
    } else {
        Some(fixed_offset(zone.trim_start()).ok()?)
    };
    Some(Temporal {
        date,
        time: Some(time),
        offset,
    })
}

impl Temporal {
    pub(super) fn from_sql(value: &ScalarValue, ty: Oid) -> Result<Self> {
        if matches!(ty, Oid::TIME | Oid::TIME_WITH_TIME_ZONE) {
            let raw = charset::decode_utf8(value.as_bytes()?.ok_or(Error::InvalidTemporal)?)
                .map_err(|_| Error::InvalidTemporal)?;
            let clock = Time::from_storage(raw, ty == Oid::TIME_WITH_TIME_ZONE)
                .map_err(|_| Error::InvalidTemporal)?;
            return Ok(Self {
                date: None,
                time: Some(clock.micros),
                offset: clock.east,
            });
        }
        let instant = value.as_i64()?.ok_or(Error::InvalidTemporal)?;
        if ty == Oid::DATE {
            let date = i32::try_from(instant)
                .ok()
                .and_then(DateValue::from_days)
                .ok_or(Error::TemporalFieldOverflow)?;
            return Ok(Self {
                date: Some(date),
                time: None,
                offset: None,
            });
        }
        if matches!(instant, i64::MIN | i64::MAX) {
            return Ok(Self {
                date: Some(if instant < 0 {
                    DateValue::Past
                } else {
                    DateValue::Future
                }),
                time: Some(0),
                offset: (ty == Oid::TIMESTAMPTZ).then_some(0),
            });
        }
        // A PASSING timestamptz is an absolute instant. Its JSON rendering
        // uses UTC. SQL casts apply the session zone at the result boundary.
        Ok(Self {
            date: Some(DateValue::Finite(
                timestamp::date(instant).ok_or(Error::TemporalFieldOverflow)?,
            )),
            time: Some(instant.rem_euclid(timestamp::DAY)),
            offset: (ty == Oid::TIMESTAMPTZ).then_some(0),
        })
    }

    pub(super) fn sql_datum(self) -> Result<(Oid, ScalarValue)> {
        let Some(micros) = self.time else {
            let date = self.date.ok_or(Error::InvalidTemporal)?;
            return Ok((Oid::DATE, ScalarValue::bigint(i64::from(date.days()))));
        };
        let Some(date) = self.date else {
            let ty = if self.offset.is_some() {
                Oid::TIME_WITH_TIME_ZONE
            } else {
                Oid::TIME
            };
            let time = Time {
                micros,
                east: self.offset,
            };
            return Ok((ty, crate::builtins::cast::text(time.to_string())));
        };
        let ty = if self.offset.is_some() {
            Oid::TIMESTAMPTZ
        } else {
            Oid::TIMESTAMP
        };
        let instant = match date {
            DateValue::Past => i64::MIN,
            DateValue::Future => i64::MAX,
            DateValue::Finite(_) => i64::try_from(
                self.wall() - i128::from(self.offset.unwrap_or(0)) * i128::from(SECOND),
            )
            .map_err(|_| Error::TemporalFieldOverflow)?,
        };
        Ok((ty, ScalarValue::bigint(instant)))
    }

    pub(super) fn name(&self) -> &'static str {
        match (self.date, self.time, self.offset) {
            (_, None, _) => "date",
            (None, _, None) => "time without time zone",
            (None, _, _) => "time with time zone",
            (_, _, None) => "timestamp without time zone",
            _ => "timestamp with time zone",
        }
    }
    pub(super) fn render(self) -> String {
        if let Some(value @ (DateValue::Past | DateValue::Future)) = self.date {
            return value.text(DateStyle::Iso);
        }
        let mut text = self
            .date
            .map_or_else(String::new, |d| d.text(DateStyle::Iso));
        if let Some(micros) = self.time {
            if self.date.is_some() {
                text.push('T')
            }
            text.push_str(
                &Time {
                    micros,
                    east: self.offset,
                }
                .to_string(),
            );
            if self.offset.is_some_and(|z| z % 3600 == 0) {
                text.push_str(":00")
            }
        }
        text
    }
    fn wall(self) -> i128 {
        i128::from(self.date.map_or(0, DateValue::wire_days)) * i128::from(timestamp::DAY)
            + i128::from(self.time.unwrap_or(0))
    }
    fn offset_at_local(self, cx: &Execution<'_>) -> Result<i32> {
        if let (Some(_), Some(zone)) = (self.date, cx.context.services.time_zone()) {
            let wall = i64::try_from(self.wall()).map_err(|_| Error::TemporalFieldOverflow)?;
            Ok(zone.offset_at_local(timestamp::unix_seconds(wall))?)
        } else {
            cx.context.services.current_time_offset()
        }
    }
    fn update(&mut self, wall: i64) -> Result<()> {
        if self.date.is_some() {
            self.date = Some(DateValue::Finite(
                timestamp::date(wall).ok_or(Error::TemporalFieldOverflow)?,
            ))
        }
        self.time = Some(wall.rem_euclid(timestamp::DAY));
        Ok(())
    }
    fn localize(&mut self, cx: &Execution<'_>) -> Result<()> {
        let Some(offset) = self.offset else {
            return Ok(());
        };
        let instant = i64::try_from(self.wall() - i128::from(offset) * i128::from(SECOND))
            .map_err(|_| Error::TemporalFieldOverflow)?;
        let east = if let Some(zone) = cx.context.services.time_zone() {
            zone.offset_at_utc(timestamp::unix_seconds(instant))?
        } else {
            cx.context.services.current_time_offset()?
        };
        self.update(
            instant
                .checked_add(i64::from(east) * SECOND)
                .ok_or(Error::TemporalFieldOverflow)?,
        )?;
        self.offset = Some(east);
        Ok(())
    }
    pub(super) fn compare(self, other: Self, cx: &Execution<'_>) -> Result<Option<Ordering>> {
        if self.date.is_some() != other.date.is_some() {
            return Ok(None);
        }
        if matches!(self.date, Some(DateValue::Past | DateValue::Future))
            || matches!(other.date, Some(DateValue::Past | DateValue::Future))
        {
            return Ok(Some(self.date.cmp(&other.date)));
        }
        let instant = |value: Self| -> Result<_> {
            let east = match value.offset {
                Some(east) => east,
                None if self.offset.is_some() || other.offset.is_some() => {
                    let (from, to) = match (value.date, value.time) {
                        (None, _) => ("time", "timetz"),
                        (_, None) => ("date", "timestamptz"),
                        _ => ("timestamp", "timestamptz"),
                    };
                    zone_required(cx, from, to)?;
                    value.offset_at_local(cx)?
                }
                None => 0,
            };
            Ok((
                value.wall() - i128::from(east) * i128::from(SECOND),
                if value.date.is_none() { -east } else { 0 },
            ))
        };
        Ok(Some(instant(self)?.cmp(&instant(other)?)))
    }
}

pub(super) fn parse(raw: &str, name: &str, args: &[&str], cx: &Execution<'_>) -> Result<Temporal> {
    let invalid = || {
        let mut d = Diagnostic::error(
            SqlState::INVALID_ARGUMENT_FOR_SQL_JSON_DATETIME_FUNCTION,
            format!(r#"{name} format is not recognized: "{raw}""#),
        );
        if name == "datetime" {
            d.hint =
                Some("Use a datetime template argument to specify the input data format.".into());
        }
        Error::Function(Box::new(d))
    };
    if name == "datetime" {
        if let Some(mask) = args.first() {
            let (date, time, offset) =
                super::super::date_mask::json_datetime(raw, mask).map_err(|e| {
                    if e == Error::InvalidTemporal {
                        invalid()
                    } else {
                        e
                    }
                })?;
            return Ok(Temporal {
                date: date.map(DateValue::Finite),
                time,
                offset,
            });
        }
    }
    let mut v = iso(raw).ok_or_else(invalid)?;
    let dated = v.date.is_some();
    match name {
        "datetime" => {}
        "date" | "timestamp" | "timestamp_tz" if !dated => return Err(invalid()),
        "time" | "time_tz" if v.time.is_none() => return Err(invalid()),
        "date" | "time" | "timestamp" => {
            if v.offset.is_some() {
                zone_required(cx, if dated { "timestamptz" } else { "timetz" }, name)?;
                if dated {
                    v.localize(cx)?
                }
                v.offset = None;
            }
            match name {
                "date" => v.time = None,
                "time" => v.date = None,
                _ => {
                    v.time.get_or_insert(0);
                }
            }
        }
        "timestamp_tz" if v.offset.is_none() => {
            zone_required(
                cx,
                if v.time.is_some() {
                    "timestamp"
                } else {
                    "date"
                },
                "timestamptz",
            )?;
            v.offset = Some(v.offset_at_local(cx)?);
            v.time.get_or_insert(0);
        }
        "time_tz" if dated => {
            if v.offset.is_none() {
                return Err(invalid());
            }
            v.localize(cx)?;
            v.date = None;
        }
        "time_tz" if v.offset.is_none() => {
            zone_required(cx, "time", "timetz")?;
            v.offset = Some(v.offset_at_local(cx)?);
        }
        _ => {}
    }
    if let Some(precision) = args.first() {
        let p = precision.parse::<i32>().map_err(|_| {
            fail(SqlState::INVALID_ARGUMENT_FOR_SQL_JSON_DATETIME_FUNCTION,
                format!("time precision of jsonpath item method .{name}() is out of range for type integer"))
        })?;
        if p > 6 {
            let ty = if name.starts_with("timestamp") {
                "TIMESTAMP"
            } else {
                "TIME"
            };
            let zone = if name.ends_with("_tz") {
                " WITH TIME ZONE"
            } else {
                ""
            };
            cx.context.services.warning(
                SqlState::INVALID_PARAMETER_VALUE,
                format!("{ty}({p}){zone} precision reduced to maximum allowed, 6"),
            );
        }
        let wall = i64::try_from(v.wall()).map_err(|_| invalid())?;
        v.update(timestamp::round(wall, p).ok_or_else(invalid)?)?;
    }
    Ok(v)
}
