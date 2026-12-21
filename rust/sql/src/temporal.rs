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

use binding::{TemporalConversionError, TemporalConverter, TemporalKind, TemporalValue};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum DateOrder {
    Mdy,
    Dmy,
    Ymd,
}

impl DateOrder {
    pub(super) fn from_style(style: &str) -> Self {
        match style.split_once(", ").map(|(_, order)| order) {
            Some("DMY") => Self::Dmy,
            Some("YMD") => Self::Ymd,
            _ => Self::Mdy,
        }
    }

    pub(super) fn converter(self) -> &'static dyn TemporalConverter {
        match self {
            Self::Dmy => &Self::Dmy,
            Self::Mdy => &Self::Mdy,
            Self::Ymd => &Self::Ymd,
        }
    }

    fn parse_date_part(self, text: &str) -> Result<Option<chrono::NaiveDate>, TemporalConversionError> {
        let sep = text.find(['-', '/', '.']).ok_or(TemporalConversionError::Invalid)?;
        let mut parts = text.split(['-', '/', '.']);
        let (Some(a), Some(b), Some(c), None) = (parts.next(), parts.next(), parts.next(), parts.next()) else {
            return Err(TemporalConversionError::Invalid);
        };
        if [a, b, c].iter().any(|p| p.is_empty() || !p.bytes().all(|ch| ch.is_ascii_digit())) {
            return Err(TemporalConversionError::Invalid);
        }
        let (y, m, d) = match (sep, self) {
            (4, _) | (_, Self::Ymd) => (a, b, c),
            (_, Self::Mdy) => (c, a, b),
            (_, Self::Dmy) => (c, b, a),
        };
        if y.len() != 4 || !(1..=2).contains(&m.len()) || !(1..=2).contains(&d.len()) {
            return Err(TemporalConversionError::Invalid);
        }
        let year = y.parse::<i32>().map_err(|_| TemporalConversionError::Invalid)?;
        let month = m.parse::<u32>().map_err(|_| TemporalConversionError::Invalid)?;
        let day = d.parse::<u32>().map_err(|_| TemporalConversionError::Invalid)?;
        if year <= 0 {
            return Ok(None);
        }
        Ok(chrono::NaiveDate::from_ymd_opt(year, month, day))
    }
}

fn parse_clock_part(clock: &str) -> Result<Option<(i64, i16)>, TemporalConversionError> {
    let mut parts = clock.split(':');
    let (Some(h), Some(m), Some(tail), None) = (parts.next(), parts.next(), parts.next(), parts.next()) else {
        return Err(TemporalConversionError::Invalid);
    };
    let (s, frac) = match tail.split_once('.') {
        Some((s, f)) => {
            if f.is_empty() || !f.bytes().all(|b| b.is_ascii_digit()) {
                return Err(TemporalConversionError::Invalid);
            }
            (s, f)
        }
        None => (tail, ""),
    };
    if ![h, m, s].iter().all(|p| (1..=2).contains(&p.len()) && p.bytes().all(|b| b.is_ascii_digit())) {
        return Err(TemporalConversionError::Invalid);
    }
    let hour = h.parse::<u32>().map_err(|_| TemporalConversionError::Invalid)?;
    let minute = m.parse::<u32>().map_err(|_| TemporalConversionError::Invalid)?;
    let second = s.parse::<u32>().map_err(|_| TemporalConversionError::Invalid)?;
    if (hour == 24 && (minute != 0 || second != 0 || frac.bytes().any(|b| b != b'0')))
        || hour > 24
        || minute >= 60
        || second >= 60
    {
        return Ok(None);
    }
    let head = &frac[..frac.len().min(6)];
    let mut micros = if head.is_empty() {
        0i64
    } else {
        head.parse::<i64>().map_err(|_| TemporalConversionError::Invalid)?
            * 10_i64.pow(6 - head.len() as u32)
    };
    if frac.as_bytes().get(6).is_some_and(|&d| d >= b'5') {
        micros += 1;
    }
    let total = (i64::from(hour) * 3600 + i64::from(minute) * 60 + i64::from(second))
        * 1_000_000
        + micros;
    Ok(Some((total, frac.len().min(6) as i16)))
}

impl TemporalConverter for DateOrder {
    fn convert(
        &self,
        kind: TemporalKind,
        text: &[u8],
    ) -> Result<TemporalValue, TemporalConversionError> {
        let text = std::str::from_utf8(text)
            .map_err(|_| TemporalConversionError::Invalid)?
            .trim_ascii();
        if text.eq_ignore_ascii_case("epoch") {
            return Ok(TemporalValue::Valid { value: 0, scale: 0 });
        }
        let mut tokens = text.split_ascii_whitespace();
        let Some(date_str) = tokens.next() else {
            return Err(TemporalConversionError::Invalid);
        };
        let clock = tokens.next();
        if tokens.next().is_some() {
            return Err(TemporalConversionError::Invalid);
        }
        let Some(date) = self.parse_date_part(date_str)? else {
            return Ok(TemporalValue::Invalid);
        };
        let days = date
            .signed_duration_since(chrono::DateTime::UNIX_EPOCH.date_naive())
            .num_days();
        let (value, scale) = match (kind, clock) {
            (TemporalKind::Date, None) => (days, 0),
            (TemporalKind::DateTime, None) => (
                days.checked_mul(86_400_000_000)
                    .ok_or(TemporalConversionError::Invalid)?,
                0,
            ),
            (TemporalKind::DateTime, Some(clock)) => {
                let Some((clock_micros, scale)) = parse_clock_part(clock)? else {
                    return Ok(TemporalValue::Invalid);
                };
                let value = days
                    .checked_mul(86_400_000_000)
                    .and_then(|d| d.checked_add(clock_micros))
                    .ok_or(TemporalConversionError::Invalid)?;
                (value, scale)
            }
            _ => return Err(TemporalConversionError::Invalid),
        };
        Ok(TemporalValue::Valid { value, scale })
    }
}

pub(super) struct StatementClock {
    zone: chrono_tz::Tz,
}

impl StatementClock {
    pub(super) fn new(zone: chrono_tz::Tz) -> Self {
        Self { zone }
    }
}

impl values::TimestampTimeZone for StatementClock {
    fn offset_at_utc(&self, seconds: i64) -> Result<i32, values::Error> {
        use chrono::Offset;
        let time = chrono::DateTime::from_timestamp(seconds, 0).ok_or(values::Error::InvalidTemporal)?;
        Ok(time
            .with_timezone(&self.zone)
            .offset()
            .fix()
            .local_minus_utc())
    }

    fn offset_at_local(&self, seconds: i64) -> Result<i32, values::Error> {
        use chrono::{Offset, TimeZone};
        let local = chrono::DateTime::from_timestamp(seconds, 0)
            .ok_or(values::Error::InvalidTemporal)?
            .naive_utc();
        let offset = self
            .zone
            .offset_from_local_datetime(&local)
            .latest()
            .ok_or(values::Error::UnexpectedTimeZoneTransition)?;
        Ok(offset.fix().local_minus_utc())
    }
}
