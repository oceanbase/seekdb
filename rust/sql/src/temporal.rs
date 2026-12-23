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

pub(crate) use sql_types::postgres::DateOrder;

struct LiteralConverter(DateOrder, bool);

pub(super) fn converter(order: DateOrder, history: bool) -> &'static dyn TemporalConverter {
    let variants = match order {
        DateOrder::Dmy => &[LiteralConverter(DateOrder::Dmy, false), LiteralConverter(DateOrder::Dmy, true)],
        DateOrder::Mdy => &[LiteralConverter(DateOrder::Mdy, false), LiteralConverter(DateOrder::Mdy, true)],
        DateOrder::Ymd => &[LiteralConverter(DateOrder::Ymd, false), LiteralConverter(DateOrder::Ymd, true)],
    };
    &variants[usize::from(history)]
}

impl LiteralConverter {
    fn date(&self, text: &str) -> Option<chrono::NaiveDate> {
        let format = match (text.find(['-', '/', '.'])?, self.0) {
            (4, _) | (_, DateOrder::Ymd) => "%Y-%m-%d",
            (_, DateOrder::Mdy) => "%m-%d-%Y",
            (_, DateOrder::Dmy) => "%d-%m-%Y",
        };
        chrono::NaiveDate::parse_from_str(&text.replace(['/', '.'], "-"), format).ok()
    }
}

impl TemporalConverter for LiteralConverter {
    fn has_zone_history(&self) -> bool { self.1 }

    fn date_order(&self) -> DateOrder {
        self.0
    }

    fn convert(
        &self,
        kind: TemporalKind,
        text: &[u8],
    ) -> Result<TemporalValue, TemporalConversionError> {
        if kind == TemporalKind::DateTime {
            if let Some(value) = values::Temporal::parse_timestamp_infinity(text) {
                return Ok(TemporalValue::Valid { value, scale: 0 });
            }
        }
        let text = std::str::from_utf8(text).map_err(|_| TemporalConversionError::Invalid)?;
        if text.trim().eq_ignore_ascii_case("epoch") {
            let value = if kind == TemporalKind::DateTime { -sql_types::postgres::timestamp::UNIX_OFFSET } else { 0 };
            return Ok(TemporalValue::Valid { value, scale: 0 });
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
            (TemporalKind::DateTime, clock) => {
                let clock = clock.unwrap_or("00:00:00");
                let time = chrono::NaiveTime::parse_from_str(clock, "%H:%M:%S%.f")
                    .map_err(|_| TemporalConversionError::Invalid)?;
                let digits = clock
                    .split_once('.')
                    .map_or(0, |(_, fraction)| fraction.len().min(6));
                (
                    date.and_time(time).and_utc().timestamp_micros() - sql_types::postgres::timestamp::UNIX_OFFSET,
                    digits as i16,
                )
            }
            _ => return Err(TemporalConversionError::Invalid),
        };
        Ok(TemporalValue::Valid { value, scale })
    }
}

/// A statement keeps its setting even if the session is subsequently changed.
#[derive(Clone)]
pub struct StatementClock(pub(super) variables::TimeZone);

impl StatementClock {
    pub const UTC: Self = Self(variables::TimeZone::Utc);
}

impl values::TimestampTimeZone for StatementClock {
    fn abbreviation_at_utc(&self, seconds: i64) -> Option<String> {
        match &self.0 {
            variables::TimeZone::Named { zone, .. } => zone.abbreviation_at_utc(seconds),
            _ => self.0.wall_clock_zone(seconds).map(|(_, label)| label),
        }
    }

    fn offset_at_utc(&self, seconds: i64) -> Result<i32, values::Error> {
        match &self.0 {
            variables::TimeZone::Named { zone, .. } => zone.offset_at_utc(seconds),
            variables::TimeZone::Fixed { east, .. } => Ok(*east),
            variables::TimeZone::Utc | variables::TimeZone::Gmt => Ok(0),
        }
    }

    fn offset_at_local(&self, seconds: i64) -> Result<i32, values::Error> {
        match &self.0 {
            variables::TimeZone::Named { zone, .. } => zone.offset_at_local(seconds),
            _ => self.offset_at_utc(seconds),
        }
    }
}
