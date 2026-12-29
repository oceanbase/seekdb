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

use super::{
    Date, DateStyle,
    time::{Abbreviation, Time, TimeError, fixed_offset},
};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum DateOrder {
    Mdy,
    Dmy,
    Ymd,
}

impl DateOrder {
    pub fn from_style(style: &str) -> Self {
        match style.split_once(", ").map(|(_, order)| order) {
            Some("DMY") => Self::Dmy,
            Some("YMD") => Self::Ymd,
            _ => Self::Mdy,
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum DateError {
    Syntax,
    Displacement,
    Field,
    Order,
    Range,
}

/// Keep infinities outside the calendar. Their PostgreSQL wire values are
/// also their internal sort keys, so epoch conversion applies only to dates.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Ord, PartialOrd)]
pub enum DateValue {
    Past,
    Finite(Date),
    Future,
}

impl DateValue {
    pub fn from_days(days: i32) -> Option<Self> {
        match days {
            i32::MIN => Some(Self::Past),
            i32::MAX => Some(Self::Future),
            _ => Date::from_days(days).map(Self::Finite),
        }
    }

    pub fn days(self) -> i32 {
        match self {
            Self::Past => i32::MIN,
            Self::Future => i32::MAX,
            Self::Finite(date) => date.days(),
        }
    }

    pub fn from_wire(days: i32) -> Option<Self> {
        match days {
            i32::MIN | i32::MAX => Self::from_days(days),
            _ => Date::from_days(days.checked_add(Date::WIRE_EPOCH)?).map(Self::Finite),
        }
    }

    pub fn wire_days(self) -> i32 {
        match self {
            Self::Finite(date) => date.wire_days(),
            other => other.days(),
        }
    }

    pub fn text(self, style: DateStyle) -> String {
        match self {
            Self::Past => "-infinity".into(),
            Self::Future => "infinity".into(),
            Self::Finite(date) => date.text(style),
        }
    }

    pub fn parse(raw: &str, order: DateOrder) -> Result<Self, DateError> {
        match Self::parse_wall(raw, order)? {
            Self::Finite(day) if day.julian() < 0 => Err(DateError::Range),
            other => Ok(other),
        }
    }

    pub fn parse_wall(raw: &str, order: DateOrder) -> Result<Self, DateError> {
        let lower = raw.trim().to_ascii_lowercase();
        match lower.as_str() {
            "-infinity" => return Ok(Self::Past),
            "infinity" | "+infinity" => return Ok(Self::Future),
            "epoch" => return Ok(Self::Finite(Date::from_days(0).unwrap())),
            _ => {}
        }
        let mut date = lower.as_str();
        if let Some(day) = date
            .strip_prefix('j')
            .filter(|s| s.starts_with(|c: char| c.is_ascii_digit()))
        {
            return Date::from_julian(number(day)?)
                .map(Self::Finite)
                .ok_or(DateError::Range);
        }
        let mut bc = date.ends_with("bc");
        let has_era = bc || date.ends_with("ad");
        if has_era {
            date = date[..date.len() - 2].trim_end();
        }
        if let Some(colon) = date.find(':') {
            let time_sep = date[..colon].rfind([' ', 't']);
            if let Some(i) = time_sep.filter(|&i| !date[i + 1..].starts_with(['+', '-'])) {
                Time::parse(&date[i + 1..], None).map_err(|e| match e {
                    TimeError::Range => DateError::Field,
                    TimeError::Displacement => DateError::Displacement,
                    _ => DateError::Syntax,
                })?;
                date = date[..i].trim_end();
            } else {
                date = strip_trailing_zone(date)?;
                if date.contains(':') {
                    return Err(DateError::Syntax);
                }
            }
        } else {
            date = strip_trailing_zone(date)?;
        }
        if !has_era && (date.ends_with("bc") || date.ends_with("ad")) {
            bc = date.ends_with("bc");
            date = date[..date.len() - 2].trim_end();
        }
        if date.bytes().all(|b| b.is_ascii_digit()) && date.len() >= 6 {
            let (year, rest) = date.split_at(date.len() - 4);
            return calendar(year, number(&rest[..2])?, number(&rest[2..])?, bc);
        }
        let mut parts = date
            .split(|c: char| c.is_ascii_whitespace() || matches!(c, '-' | '/' | '.' | ','))
            .filter(|s| !s.is_empty());
        if date.starts_with(['-', '+', '.']) {
            return Err(DateError::Syntax);
        }
        let a = parts.next().ok_or(DateError::Syntax)?;
        let b = parts.next().ok_or(DateError::Syntax)?;
        let c = parts.next();
        if c.is_none() && (a.len() >= 3 || order == DateOrder::Ymd) && b.len() == 3 {
            let y = year(a, bc)?;
            let day = number(b)?;
            if !(1..=366).contains(&day) {
                return Err(DateError::Syntax);
            }
            if day == 366 && !Date::leap(y) {
                return Err(DateError::Field);
            }
            let jan = Date::from_calendar(y, 1, 1).ok_or(DateError::Range)?;
            return Date::from_days(jan.days() + day - 1)
                .map(Self::Finite)
                .ok_or(DateError::Range);
        }
        let (Some(c), None) = (c, parts.next()) else { return Err(DateError::Syntax) };
        // A three-digit number following a year denotes the day of year.
        // It completes the date, so a third numeric date field is invalid.
        if (a.len() >= 3 || order == DateOrder::Ymd)
            && a.bytes().all(|ch| ch.is_ascii_digit()) && b.len() == 3
            && number(b).is_ok_and(|day| (1..=366).contains(&day))
        {
            return Err(DateError::Syntax);
        }
        let compact = !date.contains(char::is_whitespace);
        // In a delimited date the month name is recognized before either
        // number. A standalone word can instead displace an earlier month.
        if let Some(m) = month(a).or_else(|| month(b)) {
            let first = if month(a).is_some() { b } else { a };
            if !compact && order == DateOrder::Mdy && first == a && a.len() <= 2 && number(a)? > 31
            {
                return Err(DateError::Syntax);
            }
            return if first.len() >= 3 || (order == DateOrder::Ymd && c.len() <= 2) {
                calendar(first, m, number(c)?, bc)
            } else {
                calendar(c, m, number(first)?, bc)
            };
        }
        if let Some(m) = month(c) {
            if compact || (a.len() <= 2 && order != DateOrder::Ymd) {
                return Err(DateError::Syntax);
            }
            return calendar(a, m, number(b)?, bc);
        }
        match order {
            _ if a.len() >= 3 || order == DateOrder::Ymd => calendar(a, number(b)?, number(c)?, bc),
            DateOrder::Dmy => calendar(c, number(b)?, number(a)?, bc),
            _ => calendar(c, number(a)?, number(b)?, bc),
        }
    }
}

fn month(name: &str) -> Option<i32> {
    const MONTHS: [&str; 12] = [
        "january",
        "february",
        "march",
        "april",
        "may",
        "june",
        "july",
        "august",
        "september",
        "october",
        "november",
        "december",
    ];
    MONTHS
        .iter()
        .position(|&m| name == m || name == &m[..3] || (name == "sept" && m == "september"))
        .map(|i| i as i32 + 1)
}

fn number(input: &str) -> Result<i32, DateError> {
    if input.is_empty() || !input.bytes().all(|b| b.is_ascii_digit()) {
        return Err(DateError::Syntax);
    }
    input.parse().map_err(|_| DateError::Field)
}

fn year(input: &str, bc: bool) -> Result<i32, DateError> {
    let y = number(input)?;
    if bc && y > 0 {
        Ok(1 - y)
    } else if !bc && input.len() <= 2 {
        Ok(if y < 70 { 2000 + y } else { 1900 + y })
    } else if y == 0 {
        Err(DateError::Field)
    } else {
        Ok(y)
    }
}

fn calendar(y: &str, m: i32, d: i32, bc: bool) -> Result<DateValue, DateError> {
    let y = year(y, bc)?;
    if !(1..=12).contains(&m) || !(1..=31).contains(&d) {
        return Err(DateError::Order);
    }
    if Date::from_calendar(2000 + y.rem_euclid(400), m, d).is_none() {
        return Err(DateError::Field);
    }
    Date::wall_calendar(y, m, d)
        .map(DateValue::Finite)
        .ok_or(DateError::Range)
}

fn check_zone(zone: &str) -> Result<(), DateError> {
    fixed_offset(zone).map(|_| ()).map_err(|e| match e {
        TimeError::Displacement => DateError::Displacement,
        _ => DateError::Syntax,
    })
}

fn strip_trailing_zone(date: &str) -> Result<&str, DateError> {
    if let Some((prefix, tail)) = date.rsplit_once(|c: char| c.is_ascii_whitespace()) {
        let prefix = prefix.trim_end();
        if !prefix.is_empty() {
            if tail.starts_with(['+', '-']) {
                check_zone(tail)?;
                return Ok(prefix);
            }
            if Abbreviation::fixed(tail).is_some() {
                return Ok(prefix);
            }
        }
    }
    if let Some(plus) = date.rfind('+') {
        let prefix = date[..plus].trim_end();
        if !prefix.is_empty() {
            check_zone(&date[plus..])?;
            return Ok(prefix);
        }
    }
    Ok(date)
}
