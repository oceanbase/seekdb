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

//! PostgreSQL temporal output templates. Literal text uses the original
//! mask; only the field lookup is ASCII case-insensitive.
use super::{
    date_mask::{DAYS, MONTHS},
    extended::interval,
};
use crate::{FunctionCall, FunctionError as Error};
use sql_error::{Diagnostic, SqlState};
use sql_types::{
    Oid,
    postgres::{Date, timestamp},
};
use values::{ScalarValue, Temporal};

const ROMAN: [&str; 12] = [
    "I", "II", "III", "IV", "V", "VI", "VII", "VIII", "IX", "X", "XI", "XII",
];

struct Fields {
    date: Option<Date>,
    year: i32,
    month: i32,
    day: i32,
    micros: i64,
    east: i32,
    zone: String,
}

impl Fields {
    fn read(call: &FunctionCall<'_>) -> Result<Option<Self>, Error> {
        let ty = call.argument_type(0)?.oid();
        if ty == Oid::INTERVAL {
            let span = interval::parse(&call.text(0)?)?;
            if interval::infinity(&span).is_some() {
                return Ok(None);
            }
            return Ok(Some(Self {
                date: None,
                year: span.months / 12,
                month: span.months % 12,
                day: span.days,
                micros: span.microseconds,
                east: 0,
                zone: String::new(),
            }));
        }
        let instant = call.value(0)?.as_i64()?.ok_or(Error::TypeMismatch)?;
        if Temporal::timestamp_infinity(instant).is_some() {
            return Ok(None);
        }
        let tz = call
            .context()
            .services
            .time_zone()
            .filter(|_| ty == Oid::TIMESTAMPTZ);
        let seconds = timestamp::unix_seconds(instant);
        let east = tz
            .map(|tz| tz.offset_at_utc(seconds))
            .transpose()?
            .unwrap_or(0);
        let zone = tz
            .and_then(|tz| tz.abbreviation_at_utc(seconds))
            .unwrap_or_default();
        let local = instant
            .checked_add(i64::from(east) * 1_000_000)
            .ok_or(Error::TemporalFieldOverflow)?;
        let date = timestamp::date(local).ok_or(Error::TemporalFieldOverflow)?;
        let (year, month, day) = date.calendar();
        Ok(Some(Self {
            date: Some(date),
            year,
            month,
            day,
            micros: local.rem_euclid(timestamp::DAY),
            east,
            zone,
        }))
    }

    fn calendar(&self) -> Result<Date, Error> {
        self.date.ok_or_else(|| {
            let mut d = Diagnostic::error(
                SqlState::INVALID_DATETIME_FORMAT,
                "invalid format specification for an interval value",
            );
            d.hint = Some("Intervals are not tied to specific calendar dates.".into());
            Error::Function(Box::new(d))
        })
    }

    fn field(&self, code: &str, mask: &str, fill: bool) -> Result<String, Error> {
        let year = if self.date.is_some() && self.year <= 0 {
            1 - self.year
        } else {
            self.year
        };
        let seconds = self.micros / 1_000_000;
        let hours = seconds / 3600;
        let fraction = self.micros % 1_000_000;
        let weekday = |d: Date| (d.days() + 4).rem_euclid(7);
        let number = |n: i64, width: usize| {
            let width = if fill { 0 } else { width + usize::from(n < 0) };
            format!("{n:0width$}")
        };
        let label = |value: &str, width: usize| {
            let width = if fill { 0 } else { width };
            let text = format!("{value:<width$}");
            if mask.as_bytes()[0].is_ascii_lowercase() {
                text.to_ascii_lowercase()
            } else if mask.bytes().all(|b| !b.is_ascii_lowercase()) {
                text.to_ascii_uppercase()
            } else {
                text
            }
        };
        let sign = if self.east < 0 { '-' } else { '+' };
        let offset = self.east.abs();
        Ok(match code {
            "Y,YYY" => format!("{},{:03}", year / 1000, year.abs() % 1000),
            "YYYY" | "YYY" | "YY" | "Y" | "IYYY" | "IYY" | "IY" | "I" => {
                let y = if code.starts_with('I') {
                    let y = self.calendar()?.iso_week().0;
                    if y <= 0 { 1 - y } else { y }
                } else {
                    year
                };
                let y = if code.len() == 4 {
                    y
                } else {
                    y % 10i32.pow(code.len() as u32)
                };
                number(i64::from(y), code.len())
            }
            "CC" => number(
                i64::from(if self.date.is_none() {
                    year / 100
                } else if self.year <= 0 {
                    -(year + 99) / 100
                } else {
                    (year + 99) / 100
                }),
                2,
            ),
            "Q" => number(i64::from((self.month - 1) / 3 + 1), 1),
            "MM" => number(i64::from(self.month), 2),
            "MONTH" | "MON" => {
                let name = MONTHS[(self.calendar()?.calendar().1 - 1) as usize];
                if code == "MON" {
                    label(&name[..3], 3)
                } else {
                    label(name, 9)
                }
            }
            "DAY" | "DY" => {
                let name = DAYS[weekday(self.calendar()?) as usize];
                if code == "DY" {
                    label(&name[..3], 3)
                } else {
                    label(name, 9)
                }
            }
            "RM" => {
                let month = if self.month == 0 && self.year > 0 {
                    12
                } else if self.month == 0 && self.year < 0 {
                    1
                } else if self.month < 0 {
                    13 + self.month
                } else {
                    self.month
                };
                if month == 0 {
                    String::new()
                } else {
                    label(ROMAN[(month - 1) as usize], 4)
                }
            }
            "DD" => number(i64::from(self.day), 2),
            "D" => number(i64::from(weekday(self.calendar()?) + 1), 1),
            "DDD" => number(i64::from(self.calendar()?.ordinal()), 3),
            "W" => number(i64::from((self.day - 1) / 7 + 1), 1),
            "WW" => number(i64::from((self.calendar()?.ordinal() - 1) / 7 + 1), 2),
            "IW" => number(i64::from(self.calendar()?.iso_week().1), 2),
            "ID" | "IDDD" => {
                let date = self.calendar()?;
                let dow = (date.days() + 3).rem_euclid(7) + 1;
                if code == "ID" {
                    dow.to_string()
                } else {
                    number(i64::from((date.iso_week().1 - 1) * 7 + dow), 3)
                }
            }
            "J" => self.calendar()?.julian().to_string(),
            "HH" | "HH12" => number(if hours % 12 == 0 { 12 } else { hours % 12 }, 2),
            "HH24" => number(hours, 2),
            "MI" => number(seconds / 60 % 60, 2),
            "SS" => number(seconds % 60, 2),
            "SSSS" | "SSSSS" => seconds.to_string(),
            "MS" | "US" | "FF1" | "FF2" | "FF3" | "FF4" | "FF5" | "FF6" => {
                let width = match code {
                    "MS" => 3,
                    "US" => 6,
                    _ => code.as_bytes()[2] - b'0',
                };
                number(
                    fraction / 10i64.pow(u32::from(6 - width)),
                    usize::from(width),
                )
            }
            "AM" | "PM" | "A.M." | "P.M." => {
                let pm = hours.rem_euclid(24) >= 12;
                let mark = match (pm, code.len()) {
                    (true, 2) => "PM",
                    (false, 2) => "AM",
                    (true, _) => "P.M.",
                    _ => "A.M.",
                };
                label(mark, 0)
            }
            "AD" | "BC" | "A.D." | "B.C." => {
                self.calendar()?;
                let mark = match (self.year > 0, code.len()) {
                    (true, 2) => "AD",
                    (false, 2) => "BC",
                    (true, _) => "A.D.",
                    _ => "B.C.",
                };
                label(mark, 0)
            }
            "TZ" => label(&self.zone, 0),
            "TZH" => format!("{sign}{:02}", offset / 3600),
            "TZM" => format!("{:02}", offset / 60 % 60),
            "OF" => {
                let mut text = format!("{sign}{}", number(i64::from(offset / 3600), 2));
                if offset % 3600 != 0 {
                    text.push_str(&format!(":{:02}", offset / 60 % 60));
                }
                text
            }
            _ => unreachable!(),
        })
    }
}

fn token(mask: &str) -> Option<&'static str> {
    [
        "Y,YYY", "SSSSS", "SSSS", "A.M.", "P.M.", "A.D.", "B.C.", "TZH", "TZM", "TZ", "OF", "RM",
        "AM", "PM", "MS", "US", "FF1", "FF2", "FF3", "FF4", "FF5", "FF6",
    ]
    .into_iter()
    .find(|code| mask.starts_with(code))
    .or_else(|| super::date_mask::token(mask))
}

fn ordinal(text: &str) -> &'static str {
    if text.ends_with("11") || text.ends_with("12") || text.ends_with("13") {
        return "th";
    }
    match text.as_bytes().last() {
        Some(b'1') => "st",
        Some(b'2') => "nd",
        Some(b'3') => "rd",
        _ => "th",
    }
}

pub(crate) fn format_temporal(call: &FunctionCall<'_>) -> Result<ScalarValue, Error> {
    let Some(fields) = Fields::read(call)? else {
        return Ok(ScalarValue::NULL);
    };
    let mask = call.text(1)?;
    let upper = mask.to_ascii_uppercase();
    let mut result = String::new();
    let mut quoted = false;
    let mut fill = false;
    let mut i = 0;
    while i < mask.len() {
        let tail = &mask[i..];
        if tail.starts_with('"') {
            quoted = !quoted;
            i += 1;
            continue;
        }
        if tail.starts_with("\\\"") || (quoted && tail.starts_with('\\') && tail.len() > 1) {
            let ch = tail[1..].chars().next().unwrap();
            result.push(ch);
            i += 1 + ch.len_utf8();
            continue;
        }
        let Some(code) = token(&upper[i..]).filter(|_| !quoted) else {
            let ch = tail.chars().next().unwrap();
            result.push(ch);
            i += ch.len_utf8();
            fill = false;
            continue;
        };
        i += code.len();
        if code == "FM" {
            fill = true;
            continue;
        }
        if code == "FX" {
            continue;
        }
        let text = fields.field(code, &tail[..code.len()], fill)?;
        result.push_str(&text);
        fill = false;
        if upper[i..].starts_with("TH") && text.ends_with(|c: char| c.is_ascii_digit()) {
            let suffix = ordinal(&text);
            if mask.as_bytes()[i] == b'T' {
                result.push_str(&suffix.to_ascii_uppercase());
            } else {
                result.push_str(suffix);
            }
            i += 2;
        }
    }
    call.text_result(&result)
}
