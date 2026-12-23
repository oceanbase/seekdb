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

use std::borrow::Cow;
use std::fmt;

/// Fixed offsets are east-positive. Named settings retain the zone rules
/// across statements and transaction-local changes.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum TimeZone {
    Utc,
    Gmt,
    Fixed { east: i32, name: Cow<'static, str> },
    Named { zone: jiff::tz::TimeZone, name: String },
}

impl TimeZone {
    pub(crate) const DEFAULT: Self = Self::Fixed {
        east: 8 * 3600,
        name: Cow::Borrowed("-08:00"),
    };

    /// Numeric offsets have no zone abbreviation in PostgreSQL wall clock output.
    pub fn wall_clock_zone(&self, unix_seconds: i64) -> Option<(i32, String)> {
        match self {
            Self::Utc => Some((0, "UTC".into())),
            Self::Gmt => Some((0, "GMT".into())),
            Self::Fixed { east, name } => {
                let label = name
                    .strip_prefix('<')
                    .and_then(|s| s.split_once('>'))
                    .map_or("", |(label, _)| label);
                Some((*east, label.into()))
            }
            Self::Named { zone, .. } => {
                let info = zone.to_offset_info(jiff::Timestamp::from_second(unix_seconds).ok()?);
                Some((info.offset().seconds(), info.abbreviation().into()))
            }
        }
    }

    pub(crate) fn parse(text: &str) -> Option<Self> {
        if text.eq_ignore_ascii_case("UTC") {
            return Some(Self::Utc);
        }
        if text.eq_ignore_ascii_case("GMT") {
            return Some(Self::Gmt);
        }
        if let Some(fixed) = Self::fixed(text) {
            return Some(fixed);
        }
        // Region names have priority over POSIX strings. Preserve a rule
        // string for SHOW and reload because it has no IANA identifier.
        let zone = jiff::tz::TimeZone::get(text)
            .or_else(|_| jiff::tz::TimeZone::posix(text)).ok()?;
        let name = zone.iana_name().unwrap_or(text).to_owned();
        Some(Self::Named { zone, name })
    }

    // PostgreSQL treats a number as hours east, while a clock string
    // follows POSIX (hours west). Preserve a reloadable name for SHOW,
    // set_config and ALTER SYSTEM.
    fn fixed(text: &str) -> Option<Self> {
        if let Ok(hours) = text.parse::<f64>() {
            if !hours.is_finite() || hours.abs() >= 168.0 {
                return None;
            }
            let east = (hours * 3600.).trunc() as i32;
            if east % 60 != 0 {
                return None;
            }
            let (sign, reverse) = if east < 0 { ('-', '+') } else { ('+', '-') };
            let mut clock = format!("{:02}", east.abs() / 3600);
            if east % 3600 != 0 {
                clock.push_str(&format!(":{:02}", east.abs() / 60 % 60));
            }
            return Some(Self::Fixed {
                east,
                name: format!("<{sign}{clock}>{reverse}{clock}").into(),
            });
        }
        let (label, offset) = match text.strip_prefix('<') {
            Some(s) => {
                let (label, offset) = s.split_once('>')?;
                if label.is_empty() || label.contains('\0') {
                    return None;
                }
                (Some(label), offset)
            }
            None => (None, text),
        };
        let mut parts = offset.strip_prefix(['+', '-']).unwrap_or(offset).split(':');
        let hours = digits(parts.next()?)?;
        let minutes = match parts.next() {
            Some(n) => digits(n)?,
            None if label.is_some() => 0,
            None => return None,
        };
        let seconds = parts.next().map_or(Some(0), digits)?;
        if hours >= 168 || minutes >= 60 || !matches!(seconds, 0 | 60) || parts.next().is_some() {
            return None;
        }
        let sign = if offset.starts_with('-') { 1 } else { -1 };
        Some(Self::Fixed {
            east: sign * (hours * 3600 + minutes * 60 + seconds),
            name: text.to_owned().into(),
        })
    }

    /// Drivers such as psycopg use ParameterStatus to decode binary timestamptz.
    /// A bare "+08:00" is not a zoneinfo key and would make them fall back to UTC.
    pub(crate) fn parameter_status(&self) -> String {
        if let Self::Fixed { east, name } = self {
            // A custom POSIX abbreviation carries information that an
            // equivalent Etc/GMT offset alone would discard.
            if name.strip_prefix('<').and_then(|s| s.split_once('>'))
                .is_some_and(|(label, _)| !label.bytes().all(|b| b.is_ascii_digit() || matches!(b, b'+' | b'-' | b':')))
            {
                return name.to_string();
            }
            let seconds = *east;
            if seconds == 0 {
                return "UTC".into();
            }
            if seconds % 3600 == 0 && (-12 * 3600..=14 * 3600).contains(&seconds) {
                return format!("Etc/GMT{:+}", -seconds / 3600);
            }
        }
        self.to_string()
    }
}

fn digits(text: &str) -> Option<i32> {
    if text.len() > 3 || !text.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    text.parse().ok()
}

impl fmt::Display for TimeZone {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Utc => f.write_str("UTC"),
            Self::Gmt => f.write_str("GMT"),
            Self::Fixed { name, .. } => f.write_str(name),
            Self::Named { name, .. } => f.write_str(name),
        }
    }
}
