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

//! SQL/JSON datetime items retain their SQL type and original displacement.
//! Only casts across a time-zone boundary can consult the session zone.
use sql_types::postgres::time::{fixed_offset, Time};
use super::*;
use sql_types::postgres::{timestamp, Date, DateStyle};
use std::cmp::Ordering;

const SECOND: i64 = 1_000_000;

#[derive(Clone, Copy)]
pub(super) struct Value {
    date: Option<Date>,
    time: Option<i64>,
    east: Option<i32>,
}

fn invalid(message: impl Into<String>) -> Error {
    report(SqlState::INVALID_DATETIME_FORMAT, message)
}

fn unknown(raw: &str, name: &str) -> Error {
    let mut d = Diagnostic::error(
        SqlState::INVALID_ARGUMENT_FOR_SQL_JSON_DATETIME_FUNCTION,
        format!(r#"{name} format is not recognized: "{raw}""#),
    );
    if name == "datetime" {
        d.hint = Some("Use a datetime template argument to specify the input data format.".into());
    }
    Error::Function(Box::new(d))
}

fn require_zone(cx: &Context<'_>, source: &str, target: &str) -> Result<()> {
    if cx.tz {
        return Ok(());
    }
    let mut d = Diagnostic::error(
        SqlState::FEATURE_NOT_SUPPORTED,
        format!("cannot convert value from {source} to {target} without time zone usage"),
    );
    d.hint = Some("Use *_tz() function for time zone support.".into());
    Err(Error::Function(Box::new(d)))
}

impl Value {
    pub(super) fn utc(micros: i64) -> Result<Self> {
        Ok(Self {
            date: Some(timestamp::date(micros).ok_or_else(|| invalid("timestamp out of range"))?),
            time: Some(micros.rem_euclid(timestamp::DAY)),
            east: Some(0),
        })
    }

    pub(super) fn instant(self) -> Option<i64> {
        self.date?;
        self.time?;
        (self.wall() - i128::from(self.east?) * i128::from(SECOND)).try_into().ok()
    }
    pub(super) fn name(&self) -> &'static str {
        match (self.date, self.time, self.east) {
            (_, None, _) => "date",
            (None, _, None) => "time without time zone",
            (None, _, Some(_)) => "time with time zone",
            (_, _, None) => "timestamp without time zone",
            _ => "timestamp with time zone",
        }
    }
    pub(super) fn text(&self) -> String {
        let mut result = self.date.map_or_else(String::new, |d| d.text(DateStyle::Iso));
        if let Some(micros) = self.time {
            if self.date.is_some() {
                result.push('T');
            }
            result.push_str(&Time { micros, east: self.east }.to_string());
            if self.east.is_some_and(|east| east % 3600 == 0) {
                result.push_str(":00");
            }
        }
        result
    }
    fn wall(&self) -> i128 {
        i128::from(self.date.map_or(0, Date::wire_days)) * i128::from(timestamp::DAY)
            + i128::from(self.time.unwrap_or(0))
    }
    fn local_offset(&self, cx: &Context<'_>) -> Result<i32> {
        if let (Some(_), Some(zone)) = (self.date, cx.services.time_zone()) {
            let local = self
                .wall()
                .try_into()
                .map_err(|_| invalid("timestamp out of range"))?;
            Ok(zone.offset_at_local(timestamp::unix_seconds(local))?)
        } else {
            cx.services.current_time_offset()
        }
    }
    fn set_time(&mut self, wall: i64) -> Result<()> {
        if self.date.is_some() {
            self.date =
                Some(timestamp::date(wall).ok_or_else(|| invalid("timestamp out of range"))?);
        }
        self.time = Some(wall.rem_euclid(timestamp::DAY));
        Ok(())
    }
    fn to_local(mut self, cx: &Context<'_>) -> Result<Self> {
        let east = self.east.ok_or(Error::InvalidProgram)?;
        let instant = (self.wall() - i128::from(east) * i128::from(SECOND))
            .try_into()
            .map_err(|_| invalid("timestamp out of range"))?;
        let offset = if let Some(zone) = cx.services.time_zone() {
            zone.offset_at_utc(timestamp::unix_seconds(instant))?
        } else {
            cx.services.current_time_offset()?
        };
        self.set_time(
            instant
                .checked_add(i64::from(offset) * SECOND)
                .ok_or_else(|| invalid("timestamp out of range"))?,
        )?;
        self.east = Some(offset);
        Ok(self)
    }

    fn cast(mut self, cx: &Context<'_>, raw: &str, name: &str) -> Result<Self> {
        let zoned = self.east.is_some();
        let has_date = self.date.is_some();
        match name {
            "datetime" => {}
            "date" | "timestamp" | "timestamp_tz" if !has_date => return Err(unknown(raw, name)),
            "time" | "time_tz" if self.time.is_none() => return Err(unknown(raw, name)),
            "date" | "time" | "timestamp" => {
                if zoned {
                    require_zone(cx, if has_date { "timestamptz" } else { "timetz" }, name)?;
                    if has_date {
                        self = self.to_local(cx)?;
                    }
                    self.east = None;
                }
                if name == "date" {
                    self.time = None;
                }
                if name == "timestamp" {
                    self.time.get_or_insert(0);
                }
                if name == "time" {
                    self.date = None;
                }
            }
            "time_tz" => {
                if has_date {
                    if !zoned {
                        return Err(unknown(raw, name));
                    }
                    self = self.to_local(cx)?;
                    self.date = None;
                } else if !zoned {
                    require_zone(cx, "time", "timetz")?;
                    self.east = Some(self.local_offset(cx)?);
                }
            }
            "timestamp_tz" => {
                if !zoned {
                    require_zone(
                        cx,
                        if self.time.is_some() {
                            "timestamp"
                        } else {
                            "date"
                        },
                        "timestamptz",
                    )?;
                    self.time.get_or_insert(0);
                    self.east = Some(self.local_offset(cx)?);
                }
            }
            _ => return Err(Error::InvalidProgram),
        }
        Ok(self)
    }

    pub(super) fn compare(self, other: Self, cx: &Context<'_>) -> Result<Option<Ordering>> {
        if self.date.is_some() != other.date.is_some() {
            return Ok(None);
        }
        let adjust = |v: Self| -> Result<(i128, i32)> {
            let offset = if let Some(east) = v.east {
                east
            } else if self.east.is_some() || other.east.is_some() {
                let names = if v.date.is_none() {
                    ("time", "timetz")
                } else if v.time.is_none() {
                    ("date", "timestamptz")
                } else {
                    ("timestamp", "timestamptz")
                };
                require_zone(cx, names.0, names.1)?;
                v.local_offset(cx)?
            } else {
                0
            };
            Ok((
                v.wall() - i128::from(offset) * i128::from(SECOND),
                if v.date.is_none() { -offset } else { 0 },
            ))
        };
        Ok(Some(adjust(self)?.cmp(&adjust(other)?)))
    }
}

// DCH_TZ consumes an adjacent abbreviation or falls through to TZH[:TZM].
// Generic SQL time input also accepts HHMM and offset seconds.
fn displacement(suffix: &str) -> Option<i32> {
    let zone = suffix.trim_start();
    let Some(offset) = zone.strip_prefix(['+', '-']) else {
        return fixed_offset(suffix).ok();
    };
    let (h, m) = offset.split_once(':').unwrap_or((offset, "0"));
    let (h, m) = (h.parse::<u8>().ok()?, m.parse::<u8>().ok()?);
    if h > 15 || m > 59 {
        return None;
    }
    let sign = if zone.starts_with('-') { -1 } else { 1 };
    Some(sign * (i32::from(h) * 3600 + i32::from(m) * 60))
}

fn iso(raw: &str) -> Option<Value> {
    let (head, tail) = raw.split_at(raw.find(['T', ' ']).unwrap_or(raw.len()));
    let (date, rest) = if head.find('-').is_some_and(|i| head[..i].bytes().all(|b| b.is_ascii_digit())) {
        let (year, md) = head.split_once('-')?;
        let (month, day) = md.split_once('-')?;
        let date = Some(Date::from_calendar(year.parse().ok()?, month.parse().ok()?, day.parse().ok()?)?);
        if tail.is_empty() {
            return Some(Value { date, time: None, east: None });
        }
        (date, tail[1..].trim_start())
    } else {
        (None, raw)
    };
    let end = rest.find(|ch: char| !ch.is_ascii_digit() && !matches!(ch, ':' | '.')).unwrap_or(rest.len());
    let (clock, suffix) = rest.split_at(end);
    // The implicit HH24:MI:SS[.US][TZ] templates disallow 24:00 and leap seconds.
    let hms = if let Some((hms, fraction)) = clock.split_once('.') {
        if !(1..=6).contains(&fraction.len()) {
            return None;
        }
        hms
    } else {
        clock
    };
    if hms.matches(':').count() != 2 || hms.rsplit(':').next()?.parse::<u8>().ok()? > 59 {
        return None;
    }
    let east = if suffix.is_empty() { None } else { Some(displacement(suffix)?) };
    let micros = Time::parse(clock, None).ok()?.micros;
    (micros < timestamp::DAY).then_some(Value { date, time: Some(micros), east })
}

pub(super) fn parse(raw: &str, name: &str, args: &[Expr], cx: &Context<'_>) -> Result<Value> {
    let mut value = iso(raw).ok_or_else(|| unknown(raw, name))?;
    value = value.cast(cx, raw, name)?;
    if let Some(Expr::Number(n)) = args.first() {
        let p = n.parse::<i32>().map_err(|_| {
            report(
                SqlState::INVALID_ARGUMENT_FOR_SQL_JSON_DATETIME_FUNCTION,
                format!("time precision of jsonpath item method .{name}() is out of range for type integer"),
            )
        })?;
        if p > 6 {
            let kind = if value.date.is_some() { "TIMESTAMP" } else { "TIME" };
            let suffix = if value.east.is_some() { " WITH TIME ZONE" } else { "" };
            (cx.warn)(format!("{kind}({p}){suffix} precision reduced to maximum allowed, 6"));
        }
        let micros = value.wall().try_into().map_err(|_| unknown(raw, name))?;
        value.set_time(timestamp::round(micros, p).ok_or_else(|| unknown(raw, name))?)?;
    }
    Ok(value)
}
