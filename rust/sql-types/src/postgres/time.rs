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

//! Clock input for TIME and TIMETZ. Unlike a timestamp, the clock has a
//! distinct end-of-day value, and a fixed offset survives round trips.
use std::fmt;

#[derive(Debug)]
pub struct Time {
    pub micros: i64,
    pub east: Option<i32>,
}

pub enum TimeError {
    Syntax,
    Range,
    Displacement,
    UnknownZone(String),
}

fn number(field: &str) -> Result<i64, TimeError> {
    if field.is_empty() || !field.bytes().all(|b| b.is_ascii_digit()) {
        return Err(TimeError::Syntax);
    }
    field.parse().map_err(|_| TimeError::Range)
}

pub fn fixed_offset(zone: &str) -> Result<i32, TimeError> {
    offset(zone, false)
}

/// PostgreSQL distinguishes fixed standard time, fixed daylight time,
/// and abbreviations whose meaning must be resolved at a date.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Abbreviation {
    Standard(i32),
    Daylight(i32),
    Dynamic(i32),
}

impl Abbreviation {
    pub fn seconds(self) -> i32 {
        match self {
            Self::Standard(east) | Self::Daylight(east) | Self::Dynamic(east) => east,
        }
    }

    pub fn fixed(name: &str) -> Option<Self> {
        use Abbreviation::{Daylight, Standard};
        const HOUR: i32 = 3600;
        Some(match name.to_ascii_uppercase().as_str() {
            "UTC" | "GMT" | "Z" | "WET" => Standard(0),
            "MET" | "CET" | "WAT" => Standard(HOUR),
            "BST" => Daylight(HOUR),
            "IST" | "EET" => Standard(2 * HOUR),
            "CEST" => Daylight(2 * HOUR),
            "EEST" => Daylight(3 * HOUR),
            "MSD" => Daylight(4 * HOUR),
            "MMT" => Standard(6 * HOUR + 30 * 60),
            "AMT" => Standard(-4 * HOUR),
            "EDT" => Daylight(-4 * HOUR),
            "EST" => Standard(-5 * HOUR),
            "CDT" => Daylight(-5 * HOUR),
            "CST" => Standard(-6 * HOUR),
            "MDT" => Daylight(-6 * HOUR),
            "MST" => Standard(-7 * HOUR),
            "PDT" => Daylight(-7 * HOUR),
            "PST" => Standard(-8 * HOUR),
            _ => return None,
        })
    }
}

fn offset(zone: &str, stored: bool) -> Result<i32, TimeError> {
    match zone {
        _ if zone.starts_with(['+', '-']) => {
            let sign = if zone.starts_with('-') { -1 } else { 1 };
            let parts = &zone[1..];
            let (hours, minutes, seconds) = match parts.split_once(':') {
                Some((h, rest)) => {
                    let (m, s) = rest.split_once(':').unwrap_or((rest, "0"));
                    (number(h)?, number(m)?, number(s)?)
                }
                None if !stored && parts.len() == 4 && parts.is_ascii() => {
                    (number(&parts[..2])?, number(&parts[2..])?, 0)
                }
                None => (number(parts)?, 0, 0),
            };
            if (!stored && hours > 15) || hours > i64::from(i32::MAX) / 3600 || minutes > 59 || seconds > 59 {
                return Err(TimeError::Displacement);
            }
            let magnitude = i32::try_from(hours * 3600 + minutes * 60 + seconds)
                .map_err(|_| TimeError::Displacement)?;
            Ok(sign * magnitude)
        }
        _ => Abbreviation::fixed(zone).map(Abbreviation::seconds).ok_or(TimeError::Syntax),
    }
}

impl Time {
    pub fn utc_micros(&self) -> i64 {
        self.micros - i64::from(self.east.unwrap_or(0)) * 1_000_000
    }

    // Compare on the unwrapped UTC timeline, then by seconds west of UTC.
    pub fn order_key(&self) -> (i64, i32) {
        (self.utc_micros(), -self.east.unwrap_or(0))
    }

    pub fn round_to(&mut self, precision: i32) {
        if (0..6).contains(&precision) {
            let unit = 10i64.pow((6 - precision) as u32);
            self.micros = (self.micros + unit / 2) / unit * unit;
        }
    }

    pub fn parse(input: &str, default_east: Option<i32>) -> Result<Self, TimeError> {
        let mut time = Self::parse_fields(input)?;
        time.east = default_east.map(|offset| time.east.unwrap_or(offset));
        Ok(time)
    }

    pub fn parse_wall(input: &str) -> Result<Self, TimeError> {
        let time = Self::parse_fields(input)?;
        if time.east.is_some() { return Err(TimeError::Syntax); }
        Ok(time)
    }

    fn parse_fields(input: &str) -> Result<Self, TimeError> {
        let input = input.trim();
        let input = input.strip_prefix(['T', 't']).unwrap_or(input);
        let digits = input.bytes().take_while(u8::is_ascii_digit).count();
        if matches!(digits, 4 | 6) && !input[digits..].starts_with(':') {
            let seconds = if digits == 4 { "00" } else { &input[4..6] };
            let expanded = format!("{}:{}:{seconds}{}", &input[..2], &input[2..4], &input[digits..]);
            return Self::decode(&expanded, false);
        }
        Self::decode(input, false)
    }

    // AT TIME ZONE accepts interval offsets outside the text input range.
    pub fn from_storage(input: &str, with_zone: bool) -> Result<Self, TimeError> {
        let mut time = Self::decode(input, true)?;
        time.east = with_zone.then(|| time.east.unwrap_or(0));
        Ok(time)
    }

    fn decode(input: &str, stored: bool) -> Result<Self, TimeError> {
        let input = input.trim();
        let end = input
            .find(|c: char| !c.is_ascii_digit() && c != ':' && c != '.')
            .unwrap_or(input.len());
        let mut fields = input[..end].split(':');
        let mut hour = number(fields.next().ok_or(TimeError::Syntax)?)?;
        let minute = number(fields.next().ok_or(TimeError::Syntax)?)?;
        let seconds = fields.next().unwrap_or("0");
        if fields.next().is_some() {
            return Err(TimeError::Syntax);
        }
        let (whole, fraction) = seconds.split_once('.').unwrap_or((seconds, ""));
        let second = number(whole)?;
        if !fraction.bytes().all(|b| b.is_ascii_digit()) {
            return Err(TimeError::Syntax);
        }
        let mut fraction = fraction.bytes().map(|b| i64::from(b - b'0'));
        let mut micros = (0..6).fold(0, |part, _| part * 10 + fraction.next().unwrap_or(0));
        let next = fraction.next().unwrap_or(0);
        if next > 5 || (next == 5 && (micros % 2 != 0 || fraction.any(|d| d != 0))) {
            micros += 1;
        }
        let mut zone = input[end..].trim();
        if let Some(period) = zone
            .get(..2)
            .filter(|_| !zone.as_bytes().get(2).is_some_and(u8::is_ascii_alphabetic))
            .filter(|s| s.eq_ignore_ascii_case("am") || s.eq_ignore_ascii_case("pm"))
        {
            if !(1..=12).contains(&hour) {
                return Err(TimeError::Range);
            }
            hour = hour % 12
                + if period.eq_ignore_ascii_case("pm") {
                    12
                } else {
                    0
                };
            zone = zone[2..].trim();
        }
        if hour > 24 || minute > 59 || second > 60 || (second == 60 && micros > 0) {
            return Err(TimeError::Range);
        }
        let micros = ((hour * 60 + minute) * 60 + second) * 1_000_000 + micros;
        if micros > 86_400_000_000 {
            return Err(TimeError::Range);
        }
        let explicit = (!zone.is_empty())
            .then(|| offset(zone, stored))
            .transpose()?;
        Ok(Self { micros, east: explicit })
    }
}

impl fmt::Display for Time {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let seconds = self.micros / 1_000_000;
        write!(
            f,
            "{:02}:{:02}:{:02}",
            seconds / 3600,
            seconds / 60 % 60,
            seconds % 60
        )?;
        let part = self.micros % 1_000_000;
        if part != 0 {
            write!(f, ".{}", format!("{part:06}").trim_end_matches('0'))?;
        }
        if let Some(east) = self.east {
            let minutes = east.unsigned_abs() / 60;
            write!(f, "{}{:02}", if east < 0 { '-' } else { '+' }, minutes / 60)?;
            if east % 3600 != 0 {
                write!(f, ":{:02}", minutes % 60)?;
            }
            if east % 60 != 0 {
                write!(f, ":{:02}", east.unsigned_abs() % 60)?;
            }
        }
        Ok(())
    }
}
