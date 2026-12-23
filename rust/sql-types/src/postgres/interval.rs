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

//! Separate calendar units from elapsed time. Only comparisons treat a month
//! as thirty days and a day as twenty-four hours.
use std::fmt;

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct Interval {
    pub months: i32,
    pub days: i32,
    pub micros: i64,
}

pub const DAY: i64 = 86_400_000_000;

impl Interval {
    pub const POSITIVE: Self = Self {
        months: i32::MAX,
        days: i32::MAX,
        micros: i64::MAX,
    };
    pub const NEGATIVE: Self = Self {
        months: i32::MIN,
        days: i32::MIN,
        micros: i64::MIN,
    };

    pub fn key(self) -> i128 {
        let days = i128::from(self.months) * 30 + i128::from(self.days);
        days * i128::from(DAY) + i128::from(self.micros)
    }

    /// Read the canonical storage text without passing through floating point.
    pub fn from_storage(text: &str) -> Option<Self> {
        match text {
            "infinity" => return Some(Self::POSITIVE),
            "-infinity" => return Some(Self::NEGATIVE),
            "" => return None,
            _ => {}
        }
        let mut result = Self::default();
        let mut fields = text.split_ascii_whitespace();
        while let Some(n) = fields.next() {
            if n.contains(':') {
                if fields.next().is_some() {
                    return None;
                }
                let neg = n.starts_with('-');
                let mut clock = n.strip_prefix(['+', '-']).unwrap_or(n).split(':');
                let hours = clock.next()?.parse::<u32>().ok()?;
                let mins = clock.next()?.parse::<u8>().ok()?;
                let sec = clock.next()?;
                let (secs, fraction) = sec.split_once('.').unwrap_or((sec, ""));
                let secs = secs.parse::<u8>().ok()?;
                if clock.next().is_some() || mins >= 60 || secs >= 60 || fraction.len() > 6 {
                    return None;
                }
                let mut micros =
                    (i128::from(hours) * 3600 + i128::from(mins) * 60 + i128::from(secs))
                        * 1_000_000;
                if !fraction.is_empty() {
                    micros += i128::from(fraction.parse::<u32>().ok()?)
                        * 10_i128.pow(6 - fraction.len() as u32);
                }
                result.micros = i64::try_from(if neg { -micros } else { micros }).ok()?;
                break;
            }
            let value = n.parse::<i32>().ok()?;
            match fields.next()? {
                "year" | "years" => result.months = value.checked_mul(12)?,
                "mon" | "mons" => result.months = result.months.checked_add(value)?,
                "day" | "days" => result.days = value,
                _ => return None,
            }
        }
        Some(result)
    }
}

impl fmt::Display for Interval {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match *self {
            Self::POSITIVE => return f.write_str("infinity"),
            Self::NEGATIVE => return f.write_str("-infinity"),
            _ => {}
        }
        let mut seen = false;
        let mut negative = false;
        for (n, unit) in [
            (self.months / 12, "year"),
            (self.months % 12, "mon"),
            (self.days, "day"),
        ] {
            if n == 0 {
                continue;
            }
            if seen {
                f.write_str(" ")?;
            }
            if negative && n > 0 {
                f.write_str("+")?;
            }
            write!(f, "{n} {unit}")?;
            if n != 1 {
                f.write_str("s")?;
            }
            seen = true;
            negative = n < 0;
        }
        if self.micros != 0 || !seen {
            if seen {
                f.write_str(" ")?;
            }
            if self.micros < 0 {
                f.write_str("-")?;
            } else if negative {
                f.write_str("+")?;
            }
            let micros = self.micros.unsigned_abs();
            let seconds = micros / 1_000_000;
            write!(
                f,
                "{:02}:{:02}:{:02}",
                seconds / 3600,
                seconds / 60 % 60,
                seconds % 60
            )?;
            let fraction = micros % 1_000_000;
            if fraction != 0 {
                f.write_str(format!(".{fraction:06}").trim_end_matches('0'))?;
            }
        }
        Ok(())
    }
}

/// The high half of an interval typmod is PostgreSQL's field mask.
/// The low half holds fractional precision, or 0xffff when unspecified.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(i32)]
pub enum Range {
    Year = 4,
    Month = 2,
    YearMonth = 6,
    Day = 8,
    Hour = 1024,
    Minute = 2048,
    Second = 4096,
    DayHour = 1032,
    DayMinute = 3080,
    DaySecond = 7176,
    HourMinute = 3072,
    HourSecond = 7168,
    MinuteSecond = 6144,
    Full = 32767,
}

impl Range {
    pub fn typmod(self, precision: Option<i32>) -> Option<i32> {
        if let Some(n) = precision {
            if !(0..=6).contains(&n) || self as i32 & 4096 == 0 {
                return None;
            }
        }
        Some(((self as i32) << 16) | precision.unwrap_or(0xffff))
    }

    pub fn decode(modifier: i32) -> Option<(Self, Option<i32>)> {
        use Range::*;
        if modifier == -1 {
            return Some((Full, None));
        }
        let range = [
            Year,
            Month,
            YearMonth,
            Day,
            Hour,
            Minute,
            Second,
            DayHour,
            DayMinute,
            DaySecond,
            HourMinute,
            HourSecond,
            MinuteSecond,
            Full,
        ]
        .into_iter()
        .find(|&r| r as i32 == modifier >> 16)?;
        let precision = match modifier & 0xffff {
            65535 => None,
            n => Some(n),
        };
        range.typmod(precision)?;
        Some((range, precision))
    }

    pub fn declaration(modifier: i32) -> Option<String> {
        use Range::*;
        let (range, precision) = Self::decode(modifier)?;
        let suffix = match range {
            Year => " year",
            Month => " month",
            YearMonth => " year to month",
            Day => " day",
            Hour => " hour",
            Minute => " minute",
            Second => " second",
            DayHour => " day to hour",
            DayMinute => " day to minute",
            DaySecond => " day to second",
            HourMinute => " hour to minute",
            HourSecond => " hour to second",
            MinuteSecond => " minute to second",
            Full => "",
        };
        let scale = precision.map_or_else(String::new, |n| format!("({n})"));
        Some(format!("interval{suffix}{scale}"))
    }
}
