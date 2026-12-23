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
use super::super::{date_mask, timestamp_input};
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
        SqlState::INVALID_DATETIME_FORMAT,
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
        use std::fmt::Write;
        let mut result = self
            .date
            .map_or_else(String::new, |d| d.text(DateStyle::Iso));
        if let Some(time) = self.time {
            if self.date.is_some() {
                result.push('T');
            }
            let sec = time / SECOND;
            let _ = write!(
                result,
                "{:02}:{:02}:{:02}",
                sec / 3600,
                sec / 60 % 60,
                sec % 60
            );
            if time % SECOND != 0 {
                result.push_str(format!(".{:06}", time % SECOND).trim_end_matches('0'));
            }
            if let Some(east) = self.east {
                let n = east.unsigned_abs();
                let _ = write!(
                    result,
                    "{}{:02}:{:02}",
                    if east < 0 { '-' } else { '+' },
                    n / 3600,
                    n / 60 % 60
                );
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

fn clock(hour: i32, minute: i32, second: i32, fraction: i32) -> Option<i64> {
    if !(0..=24).contains(&hour) || !(0..60).contains(&minute) || !(0..60).contains(&second) {
        return None;
    }
    let time = i64::from(hour * 3600 + minute * 60 + second) * SECOND + i64::from(fraction);
    (time <= timestamp::DAY).then_some(time)
}

fn displacement(hours: i32, minutes: i32, negative: bool) -> Option<i32> {
    if !(0..=15).contains(&hours) || !(0..60).contains(&minutes) {
        return None;
    }
    Some((hours * 3600 + minutes * 60) * if negative { -1 } else { 1 })
}

fn zone(raw: &str) -> Option<i32> {
    if raw == "Z" {
        return Some(0);
    }
    if let Some(body) = raw.strip_prefix(['+', '-']) {
        let (h, m) = body.split_once(':').unwrap_or((body, "0"));
        return displacement(h.parse().ok()?, m.parse().ok()?, raw.starts_with('-'));
    }
    match timestamp_input::zone(raw, raw).ok()?? {
        timestamp_input::Zone::Fixed(n) => Some(n),
        _ => None,
    }
}

fn iso(raw: &str) -> Option<Value> {
    let mut rest = raw;
    let mut date = None;
    if rest
        .find('-')
        .is_some_and(|i| rest[..i].bytes().all(|b| b.is_ascii_digit()))
    {
        let end = rest.find(['T', ' ']).unwrap_or(rest.len());
        let mut parts = rest[..end].split('-');
        date = Some(Date::from_calendar(
            parts.next()?.parse().ok()?,
            parts.next()?.parse().ok()?,
            parts.next()?.parse().ok()?,
        )?);
        if parts.next().is_some() {
            return None;
        }
        if end == rest.len() {
            return Some(Value {
                date,
                time: None,
                east: None,
            });
        }
        rest = rest[end + 1..].trim_start();
    }
    let end = rest
        .find(|ch: char| !ch.is_ascii_digit() && !matches!(ch, ':' | '.'))
        .unwrap_or(rest.len());
    let mut parts = rest[..end].split(':');
    let h = parts.next()?.parse().ok()?;
    let m = parts.next()?.parse().ok()?;
    let sec = parts.next()?;
    if parts.next().is_some() {
        return None;
    }
    let (s, fraction) = sec.split_once('.').unwrap_or((sec, ""));
    if fraction.len() > 6 {
        return None;
    }
    let us = format!("{fraction:0<6}").parse().ok()?;
    let time = Some(clock(h, m, s.parse().ok()?, us)?);
    let suffix = rest[end..].trim_start();
    let east = if suffix.is_empty() {
        None
    } else {
        Some(zone(suffix)?)
    };
    Some(Value { date, time, east })
}

fn template(mut raw: &str, mut format: &str) -> Result<Value> {
    let mut fields = [0; 8];
    let (mut has_date, mut has_time, mut has_zone, mut west) = (false, false, false, false);
    let short = || invalid("input string is too short for datetime format");
    while !format.is_empty() {
        if let Some(mask) = format.strip_prefix('"') {
            let (literal, tail) = mask.split_once('"').ok_or_else(short)?;
            for c in literal.chars() {
                raw = raw
                    .strip_prefix(c)
                    .ok_or_else(|| invalid(format!(r#"unmatched format character "{c}""#)))?;
            }
            format = tail;
            continue;
        }
        // Token names are case insensitive. Quoted literals remain exact.
        let token_prefix = format
            .chars()
            .take(5)
            .collect::<String>()
            .to_ascii_uppercase();
        let Some(token) = date_mask::token(&token_prefix) else {
            let c = format.chars().next().ok_or_else(short)?;
            if !matches!(c, ' ' | '-' | '.' | '/' | ':' | ',' | ';') {
                return Err(invalid(format!(
                    r#"invalid datetime format separator: "{c}""#
                )));
            }
            raw = raw.strip_prefix(c).ok_or_else(short)?;
            format = &format[c.len_utf8()..];
            continue;
        };
        let field = match token {
            "YYYY" => 0,
            "MM" => 1,
            "DD" => 2,
            "HH24" => 3,
            "MI" => 4,
            "SS" => 5,
            "TZH" => 6,
            "TZM" => 7,
            _ => {
                return Err(invalid(format!(
                    "unsupported datetime format field {token}"
                )))
            }
        };
        format = &format[token.len()..];
        if field == 6 {
            west = raw.starts_with('-');
            raw = raw.strip_prefix(['-', '+']).unwrap_or(raw);
        }
        let width = match field {
            0 => 4,
            6 if !raw.as_bytes().get(1).is_some_and(u8::is_ascii_digit) => 1,
            _ => 2,
        };
        let text = raw.get(..width).ok_or_else(short)?;
        fields[field] = text.parse::<i32>().map_err(|_| {
            let mut d = Diagnostic::error(
                SqlState::INVALID_DATETIME_FORMAT,
                format!(r#"invalid value "{text}" for "{token}""#),
            );
            d.detail = Some("Value must be an integer.".into());
            Error::Function(Box::new(d))
        })?;
        raw = &raw[width..];
        has_date |= field < 3;
        has_time |= (3..=5).contains(&field);
        has_zone |= field >= 6;
    }
    if !raw.is_empty() {
        return Err(invalid(
            "trailing characters remain in input string after datetime format",
        ));
    }
    let [year, mon, day, h, m, s, zh, zm] = fields;
    let date = if has_date {
        Some(Date::from_calendar(year, mon, day).ok_or_else(short)?)
    } else {
        None
    };
    let time = if has_time {
        Some(clock(h, m, s, 0).ok_or_else(short)?)
    } else {
        None
    };
    let east = if has_zone {
        Some(displacement(zh, zm, west).ok_or_else(short)?)
    } else {
        None
    };
    Ok(Value { date, time, east })
}

pub(super) fn parse(raw: &str, name: &str, args: &[Expr], cx: &Context<'_>) -> Result<Value> {
    let mut value = if let Some(Expr::String(mask)) = args.first() {
        template(raw, mask)?
    } else {
        iso(raw).ok_or_else(|| unknown(raw, name))?
    };
    value = value.cast(cx, raw, name)?;
    if let Some(Expr::Number(n)) = args.first() {
        let p=n.parse::<i32>().map_err(|_|report(SqlState::NUMERIC_VALUE_OUT_OF_RANGE,format!("time precision of jsonpath item method .{name}() is out of range for type integer")))?;
        if p > 6 {
            let kind = if value.date.is_some() {
                "TIMESTAMP"
            } else {
                "TIME"
            };
            let suffix = if value.east.is_some() {
                " WITH TIME ZONE"
            } else {
                ""
            };
            (cx.warn)(format!(
                "{kind}({p}){suffix} precision reduced to maximum allowed, 6"
            ));
        }
        let micros = value.wall().try_into().map_err(|_| unknown(raw, name))?;
        value.set_time(timestamp::round(micros, p).ok_or_else(|| unknown(raw, name))?)?;
    }
    Ok(value)
}
