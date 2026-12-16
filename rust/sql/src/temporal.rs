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

    fn date(self, text: &str) -> Option<chrono::NaiveDate> {
        let format = match (text.find(['-', '/', '.'])?, self) {
            (4, _) | (_, Self::Ymd) => "%Y-%m-%d",
            (_, Self::Mdy) => "%m-%d-%Y",
            (_, Self::Dmy) => "%d-%m-%Y",
        };
        chrono::NaiveDate::parse_from_str(&text.replace(['/', '.'], "-"), format).ok()
    }
}

impl TemporalConverter for DateOrder {
    fn convert(
        &self,
        kind: TemporalKind,
        text: &[u8],
    ) -> Result<TemporalValue, TemporalConversionError> {
        let text = std::str::from_utf8(text).map_err(|_| TemporalConversionError::Invalid)?;
        if text.trim().eq_ignore_ascii_case("epoch") {
            return Ok(TemporalValue::Valid { value: 0, scale: 0 });
        }
        let (date, clock) = text
            .split_once(' ')
            .map_or((text, None), |(date, time)| (date, Some(time)));
        let Some(date) = self.date(date) else {
            return Ok(TemporalValue::Invalid);
        };
        let (value, scale) = match (kind, clock) {
            (TemporalKind::Date, None) => (
                date.signed_duration_since(chrono::DateTime::UNIX_EPOCH.date_naive())
                    .num_days(),
                0,
            ),
            (TemporalKind::DateTime, Some(clock)) => {
                let time = chrono::NaiveTime::parse_from_str(clock, "%H:%M:%S%.f")
                    .map_err(|_| TemporalConversionError::Invalid)?;
                let digits = clock
                    .split_once('.')
                    .map_or(0, |(_, fraction)| fraction.len().min(6));
                (
                    date.and_time(time).and_utc().timestamp_micros(),
                    digits as i16,
                )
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

impl row_data::TimestampTimeZone for StatementClock {
    fn offset_at_utc(&self, seconds: i64) -> Result<i32, row_data::Error> {
        use chrono::Offset;
        let time =
            chrono::DateTime::from_timestamp(seconds, 0).ok_or(row_data::Error::InvalidTemporal)?;
        Ok(time
            .with_timezone(&self.zone)
            .offset()
            .fix()
            .local_minus_utc())
    }

    fn offset_at_local(&self, seconds: i64) -> Result<i32, row_data::Error> {
        use chrono::{Offset, TimeZone};
        let local = chrono::DateTime::from_timestamp(seconds, 0)
            .ok_or(row_data::Error::InvalidTemporal)?
            .naive_utc();
        let offset = self
            .zone
            .offset_from_local_datetime(&local)
            .latest()
            .ok_or(row_data::Error::UnexpectedTimeZoneTransition)?;
        Ok(offset.fix().local_minus_utc())
    }
}
