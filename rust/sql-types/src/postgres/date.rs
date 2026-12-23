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

//! Proleptic Gregorian dates. Storage counts days from 1970, independently
//! of PostgreSQL's wire epoch and Julian day numbering.
use super::DateStyle;

#[derive(Clone, Copy, Debug, Eq, PartialEq, Ord, PartialOrd)]
pub struct Date(i32);

impl Date {
    const JULIAN_EPOCH: i32 = 2_440_588;
    const JULIAN_END: i32 = 2_147_483_494;
    pub(super) const WIRE_EPOCH: i32 = 10_957;

    pub fn from_days(days: i32) -> Option<Self> {
        (-Self::JULIAN_EPOCH..Self::JULIAN_END - Self::JULIAN_EPOCH)
            .contains(&days)
            .then_some(Self(days))
    }

    // The first UTC instant can be the previous calendar day to the
    // west of Greenwich. Validate the absolute instant after conversion.
    pub(super) fn wall_day(days: i32) -> Option<Self> {
        if days == -Self::JULIAN_EPOCH - 1 {
            Some(Self(days))
        } else {
            Self::from_days(days)
        }
    }

    pub fn from_julian(day: i32) -> Option<Self> {
        Self::from_days(day.checked_sub(Self::JULIAN_EPOCH)?)
    }

    pub fn days(self) -> i32 {
        self.0
    }

    pub fn wire_days(self) -> i32 {
        self.0 - Self::WIRE_EPOCH
    }

    pub fn leap(year: i32) -> bool {
        year % 4 == 0 && (year % 100 != 0 || year % 400 == 0)
    }

    /// Astronomical year zero is 1 BC. Move Jan and Feb to the end of
    /// the previous year so leap days terminate a 400-year cycle.
    pub fn from_calendar(year: i32, month: i32, day: i32) -> Option<Self> {
        Self::wall_calendar(year, month, day).filter(|d| d.julian() >= 0)
    }

    pub(super) fn wall_calendar(year: i32, month: i32, day: i32) -> Option<Self> {
        let last = match month {
            2 => 28 + i32::from(Self::leap(year)),
            4 | 6 | 9 | 11 => 30,
            1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
            _ => return None,
        };
        if !(1..=last).contains(&day) {
            return None;
        }
        let y = i64::from(year) - i64::from(month <= 2);
        let m = (month + 9) % 12;
        let days = 365 * y + y.div_euclid(4) - y.div_euclid(100)
            + y.div_euclid(400)
            + i64::from((153 * m + 2) / 5 + day - 1)
            - 719_468;
        Self::wall_day(days.try_into().ok()?)
    }

    /// Add calendar months and clamp to the last valid day of the target month.
    pub fn add_months(self, months: i64) -> Option<Self> {
        let (year, month, day) = self.calendar();
        let index = (i64::from(year) * 12 + i64::from(month) - 1).checked_add(months)?;
        let year = i32::try_from(index.div_euclid(12)).ok()?;
        let month = index.rem_euclid(12) as i32 + 1;
        (day.min(28)..=day).rev().find_map(|d| Self::from_calendar(year, month, d))
    }

    pub fn calendar(self) -> (i32, i32, i32) {
        let days = self.0 + 719_468;
        let cycle = days.div_euclid(146_097);
        let d = days.rem_euclid(146_097);
        let year = (d - d / 1460 + d / 36_524 - d / 146_096) / 365;
        let ordinal = d - (365 * year + year / 4 - year / 100);
        let march_month = (5 * ordinal + 2) / 153;
        let day = ordinal - (153 * march_month + 2) / 5 + 1;
        let month = (march_month + 2) % 12 + 1;
        (400 * cycle + year + i32::from(month <= 2), month, day)
    }

    pub fn julian(self) -> i32 {
        self.0 + Self::JULIAN_EPOCH
    }

    pub fn ordinal(self) -> i32 {
        let (year, month, day) = self.calendar();
        let prior = [0, 31, 59, 90, 120, 151, 181, 212, 243, 273, 304, 334];
        prior[(month - 1) as usize] + day + i32::from(month > 2 && Self::leap(year))
    }

    /// The Thursday of an ISO week identifies its year. Work in ordinal
    /// days so an adjacent year need not itself fit in the storage range.
    pub fn iso_week(self) -> (i32, i32) {
        let year = self.calendar().0;
        let thursday = self.ordinal() + 3 - (self.0 + 3).rem_euclid(7);
        let length = |y| 365 + i32::from(Self::leap(y));
        if thursday < 1 {
            (year - 1, (thursday + length(year - 1) - 1) / 7 + 1)
        } else if thursday > length(year) {
            (year + 1, 1)
        } else {
            (year, (thursday - 1) / 7 + 1)
        }
    }

    pub fn text(self, style: DateStyle) -> String {
        let (year, month, day) = self.calendar();
        let display = if year <= 0 { 1 - year } else { year };
        let mut text = style.format(format!("{display:04}-{month:02}-{day:02}"));
        if year <= 0 {
            text.push_str(" BC");
        }
        text
    }
}

impl DateStyle {
    /// A zone abbreviation describes the instant, including historical
    /// local mean time. ISO instead prints the exact numerical offset.
    pub fn timestamp(self, micros: i64, zone: Option<(i32, &str)>) -> Option<String> {
        use std::fmt::Write;
        const DAY: i64 = 86_400_000_000;
        let local = micros.checked_add(i64::from(zone.map_or(0, |z| z.0)) * 1_000_000)?;
        let date = super::timestamp::date(local)?;
        let (year, month, day) = date.calendar();
        let display = if year <= 0 { 1 - year } else { year };
        let time = super::time::Time { micros: local.rem_euclid(DAY), east: None };
        let mut text = if let Self::Numeric { separator: '-', day_first } = self {
            let weekday = ["Sun", "Mon", "Tue", "Wed", "Thu", "Fri", "Sat"]
                [(date.days() + 4).rem_euclid(7) as usize];
            let name = ["Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec"]
                [(month - 1) as usize];
            if day_first {
                format!("{weekday} {day:02} {name} {time} {display:04}")
            } else {
                format!("{weekday} {name} {day:02} {time} {display:04}")
            }
        } else {
            let ymd = self.format(format!("{display:04}-{month:02}-{day:02}"));
            format!("{ymd} {time}")
        };
        if let Some((east, name)) = zone {
            if matches!(self, Self::Iso) {
                let seconds = east.unsigned_abs();
                text.push(if east < 0 { '-' } else { '+' });
                write!(text, "{:02}", seconds / 3600).ok()?;
                if seconds % 3600 != 0 {
                    write!(text, ":{:02}", seconds / 60 % 60).ok()?;
                }
                if seconds % 60 != 0 {
                    write!(text, ":{:02}", seconds % 60).ok()?;
                }
            } else {
                text.push(' ');
                text.push_str(name);
            }
        }
        if year <= 0 { text.push_str(" BC"); }
        Some(text)
    }
}
