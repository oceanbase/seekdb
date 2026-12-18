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

use chrono::FixedOffset;
use std::fmt;

/// Fixed offsets are east-positive. Named settings retain the zone rules
/// across statements and transaction-local changes.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum TimeZone {
    Utc,
    Gmt,
    Fixed(FixedOffset),
    Named(jiff::tz::TimeZone),
}

impl TimeZone {
    pub(crate) const DEFAULT: Self = Self::Fixed(FixedOffset::east_opt(8 * 3600).unwrap());

    /// Numeric offsets have no zone abbreviation in PostgreSQL wall clock output.
    pub fn wall_clock_zone(&self, unix_seconds: i64) -> Option<(FixedOffset, String)> {
        match self {
            Self::Utc => Some((FixedOffset::east_opt(0)?, "UTC".into())),
            Self::Gmt => Some((FixedOffset::east_opt(0)?, "GMT".into())),
            Self::Fixed(offset) => Some((*offset, String::new())),
            Self::Named(zone) => {
                let info = zone.to_offset_info(jiff::Timestamp::from_second(unix_seconds).ok()?);
                Some((FixedOffset::east_opt(info.offset().seconds())?, info.abbreviation().into()))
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
        if let Some(offset) = Self::fixed(text) {
            return Some(Self::Fixed(offset));
        }
        let zone = jiff::tz::TimeZone::get(text).ok()?;
        zone.iana_name()?;
        Some(Self::Named(zone))
    }

    fn fixed(text: &str) -> Option<FixedOffset> {
        // Accept the fixed names sent to zoneinfo-based PostgreSQL clients.
        // Etc/GMT signs follow POSIX, the reverse of a numeric SQL offset.
        let (text, etc) = match text.split_at_checked("Etc/GMT".len()) {
            Some((prefix, rest)) if prefix.eq_ignore_ascii_case("Etc/GMT") => (rest, true),
            _ => (text, false),
        };
        let (sign, clock) = match text.as_bytes().first()? {
            b'+' => (1, &text[1..]),
            b'-' => (-1, &text[1..]),
            _ => return None,
        };
        let minutes = if etc {
            -sign * digits(clock)? * 60
        } else {
            let (hours, minutes) = clock.split_once(':')?;
            let minutes = digits(minutes)?;
            if minutes >= 60 {
                return None;
            }
            sign * (digits(hours)? * 60 + minutes)
        };
        if !(-(12 * 60 + 59)..=13 * 60).contains(&minutes) {
            return None;
        }
        FixedOffset::east_opt(minutes * 60)
    }

    /// Drivers such as psycopg use ParameterStatus to decode binary timestamptz.
    /// A bare "+08:00" is not a zoneinfo key and would make them fall back to UTC.
    pub(crate) fn parameter_status(&self) -> String {
        if let Self::Fixed(offset) = self {
            let seconds = offset.local_minus_utc();
            if seconds == 0 {
                return "UTC".into();
            }
            if seconds % 3600 == 0 {
                return format!("Etc/GMT{:+}", -seconds / 3600);
            }
        }
        self.to_string()
    }
}

fn digits(text: &str) -> Option<i32> {
    if text.len() > 2 || !text.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    text.parse().ok()
}

impl fmt::Display for TimeZone {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Utc => f.write_str("UTC"),
            Self::Gmt => f.write_str("GMT"),
            Self::Fixed(offset) => offset.fmt(f),
            Self::Named(zone) => f.write_str(zone.iana_name().ok_or(fmt::Error)?),
        }
    }
}
