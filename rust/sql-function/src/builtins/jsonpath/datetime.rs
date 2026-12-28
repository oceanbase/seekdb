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
use sql_types::postgres::time::Time;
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
            let bc = result.ends_with(" BC");
            if self.date.is_some() {
                if bc {
                    result.truncate(result.len() - 3);
                }
                result.push('T');
            }
            result.push_str(&Time { micros, east: self.east }.to_string());
            if self.east.is_some_and(|east| east % 3600 == 0) {
                result.push_str(":00");
            }
            if bc {
                result.push_str(" BC");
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
    // A clock can round to 24:00. A timestamp instead carries to the next
    // day, rounding the UTC instant before restoring the supplied offset.
    fn adjust(&mut self, precision: i32) -> Result<()> {
        let Some(micros) = self.time else { return Ok(()) };
        if self.date.is_none() {
            let mut time = Time { micros, east: self.east };
            time.round_to(precision);
            self.time = Some(time.micros);
            return Ok(());
        }
        let offset = i64::from(self.east.unwrap_or(0)) * SECOND;
        let wall = i64::try_from(self.wall() - i128::from(offset)).ok()
            .and_then(timestamp::finite)
            .and_then(|t| timestamp::adjust_precision(t, precision))
            .and_then(|t| t.checked_add(offset))
            .ok_or_else(|| report(SqlState::DATETIME_FIELD_OVERFLOW,
                if self.east.is_some() { "timestamptz out of range" } else { "timestamp out of range" }))?;
        self.set_time(wall)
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

// Select the shape of one of PG's default templates. All field parsing,
// time-zone lookup and validation go through the explicit template path.
fn implicit_mask(raw: &str) -> &'static str {
    let Some((head, rest)) = raw.split_once(':') else { return "YYYY-MM-DD" };
    let seconds = rest.split_once(':').map_or("", |(_, s)| s);
    let tail = seconds.trim_start_matches(|c: char| c.is_ascii_digit());
    let fraction = tail.strip_prefix('.');
    let zone = fraction.map_or(tail, |s| s.trim_start_matches(|c: char| c.is_ascii_digit()));
    let masks = if head.contains('T') {
        [r#"YYYY-MM-DD"T"HH24:MI:SS"#, r#"YYYY-MM-DD"T"HH24:MI:SSTZ"#,
         r#"YYYY-MM-DD"T"HH24:MI:SS.US"#, r#"YYYY-MM-DD"T"HH24:MI:SS.USTZ"#]
    } else if head.contains(' ') {
        ["YYYY-MM-DD HH24:MI:SS", "YYYY-MM-DD HH24:MI:SSTZ",
         "YYYY-MM-DD HH24:MI:SS.US", "YYYY-MM-DD HH24:MI:SS.USTZ"]
    } else {
        ["HH24:MI:SS", "HH24:MI:SSTZ", "HH24:MI:SS.US", "HH24:MI:SS.USTZ"]
    };
    masks[2 * usize::from(fraction.is_some()) + usize::from(!zone.is_empty())]
}

fn from_mask(raw: &str, mask: &str, cx: &Context<'_>) -> Result<Value> {
    let (date, clock, precision) = super::super::date_mask::parse_datetime(raw, mask, cx.services)?;
    let mut value = Value {
        date,
        time: clock.as_ref().map(|t| t.micros),
        east: clock.and_then(|t| t.east),
    };
    value.adjust(precision)?;
    Ok(value)
}

pub(super) fn parse(raw: &str, name: &str, args: &[Expr], cx: &Context<'_>) -> Result<Value> {
    let explicit = match args {
        [Expr::String(mask)] => Some(mask.as_str()),
        _ => None,
    };
    cx.control.check()?;
    let parsed = from_mask(raw, explicit.unwrap_or_else(|| implicit_mask(raw)), cx);
    cx.control.check()?;
    if explicit.is_some() {
        return parsed;
    }
    // PG reports a failed default-format search as 22031, before casting.
    let input = parsed.map_err(|e| if soft(&e) { unknown(raw, name) } else { e })?;
    let mut value = input.cast(cx, raw, name)?;
    if input.time.is_none() && value.time.is_some() {
        value.adjust(6).map_err(|_| report(SqlState::DATETIME_FIELD_OVERFLOW,
            "date out of range for timestamp"))?;
    }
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
        value.adjust(p)?;
    }
    Ok(value)
}
