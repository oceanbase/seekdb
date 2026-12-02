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

use sql_types::{FractionalSecondsPrecision, TemporalType};
use std::cmp::Ordering;

use crate::Error;

/// MySQL dates may contain zero components or an out-of-calendar day.
#[derive(Clone, Copy, Debug, Default, Eq, Ord, PartialEq, PartialOrd)]
pub struct CalendarDate {
    pub year: u16,
    pub month: u8,
    pub day: u8,
}

#[derive(Clone, Copy, Debug, Default, Eq, Ord, PartialEq, PartialOrd)]
pub struct CalendarDateTime {
    pub date: CalendarDate,
    pub hour: u8,
    pub minute: u8,
    pub second: u8,
    pub microsecond: u32,
}

/// Epoch offsets are relative to 1970-01-01. An absent offset denotes the
/// SQL zero date or timestamp, which sorts before calendar dates.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Temporal {
    Date(Option<i32>),
    DateTime(Option<i64>),
    CalendarDate(CalendarDate),
    CalendarDateTime(CalendarDateTime),
    Timestamp(Option<i64>),
    Time(i64),
    Year(u16),
}

#[derive(Clone, Copy, Debug)]
pub enum FractionalSecondsMode {
    Round,
    Truncate,
}

const MIN_DATETIME_MICROSECONDS: i64 = -62_167_132_800_000_000;
const MAX_DATETIME_MICROSECONDS: i64 = 253_402_300_799_999_999;
const MICROS_PER_DAY: i64 = 86_400_000_000;

impl Temporal {
    /// Date-time and timestamp offsets are in microseconds. Timestamp offsets
    /// are UTC. A TIME value is a signed duration in microseconds.
    pub fn compare(self, right: Self) -> Option<Ordering> {
        Some(match (self, right) {
            (Self::Date(left), Self::Date(right)) => left.cmp(&right),
            (Self::DateTime(left), Self::DateTime(right))
            | (Self::Timestamp(left), Self::Timestamp(right)) => left.cmp(&right),
            (Self::CalendarDate(left), Self::CalendarDate(right)) => left.cmp(&right),
            (Self::CalendarDateTime(left), Self::CalendarDateTime(right)) => left.cmp(&right),
            (Self::Time(left), Self::Time(right)) => left.cmp(&right),
            (Self::Year(left), Self::Year(right)) => left.cmp(&right),
            _ => return None,
        })
    }

    pub(crate) fn assign(
        self,
        target: TemporalType,
        mode: FractionalSecondsMode,
    ) -> Result<Option<Self>, Error> {
        let value = match (self, target) {
            (Self::Date(_) | Self::CalendarDate(_), TemporalType::Date)
            | (Self::Year(_), TemporalType::Year) => Some(self),
            (Self::Date(days), TemporalType::DateTime(_)) => {
                let midnight = days
                    .map(|days| i64::from(days).checked_mul(MICROS_PER_DAY).ok_or(Error::TypeMismatch))
                    .transpose()?;
                Some(Self::DateTime(midnight))
            }
            (Self::CalendarDate(date), TemporalType::DateTime(_)) => {
                Some(Self::CalendarDateTime(CalendarDateTime { date, ..CalendarDateTime::default() }))
            }
            (Self::DateTime(value), TemporalType::Date) => Some(Self::Date(
                value.map(|value| i32::try_from(value.div_euclid(MICROS_PER_DAY)))
                    .transpose().map_err(|_| Error::TypeMismatch)?,
            )),
            (Self::CalendarDateTime(value), TemporalType::Date) => Some(Self::CalendarDate(value.date)),
            (Self::Date(_) | Self::CalendarDate(_), TemporalType::Time(_)) => Some(Self::Time(0)),
            (Self::DateTime(value), TemporalType::Time(precision)) => {
                let clock = value.map_or(0, |value| value.rem_euclid(MICROS_PER_DAY));
                Some(Self::Time(mode.adjust(clock, precision)?))
            }
            (Self::CalendarDateTime(value), TemporalType::Time(precision)) => {
                Some(Self::Time(mode.adjust(value.microseconds_since_midnight(), precision)?))
            }
            (Self::DateTime(value), TemporalType::DateTime(precision)) => {
                adjust_epoch(value, precision, mode, Self::DateTime)?
            }
            (Self::Timestamp(value), TemporalType::Timestamp(precision)) => {
                adjust_epoch(value, precision, mode, Self::Timestamp)?
            }
            (Self::CalendarDateTime(value), TemporalType::DateTime(precision)) => {
                value.adjust(precision, mode)?.map(Self::CalendarDateTime)
            }
            (Self::Time(value), TemporalType::Time(precision)) => {
                Some(Self::Time(mode.adjust(value, precision)?))
            }
            _ => return Err(Error::TypeMismatch),
        };
        Ok(value)
    }
}

impl FractionalSecondsMode {
    fn adjust(self, value: i64, precision: FractionalSecondsPrecision) -> Result<i64, Error> {
        let unit = 10_i64.pow(u32::from(FractionalSecondsPrecision::MAX - precision.digits()));
        let adjustment = match self {
            Self::Truncate => -(value % unit),
            Self::Round => {
                let remainder = value.rem_euclid(unit);
                if remainder < unit - remainder { -remainder } else { unit - remainder }
            }
        };
        value.checked_add(adjustment).ok_or(Error::TypeMismatch)
    }
}

fn adjust_epoch(
    value: Option<i64>,
    precision: FractionalSecondsPrecision,
    mode: FractionalSecondsMode,
    temporal: impl FnOnce(Option<i64>) -> Temporal,
) -> Result<Option<Temporal>, Error> {
    let Some(value) = value else {
        return Ok(Some(temporal(None)));
    };
    let adjusted = mode.adjust(value, precision)?;
    Ok((MIN_DATETIME_MICROSECONDS..=MAX_DATETIME_MICROSECONDS)
        .contains(&adjusted)
        .then(|| temporal(Some(adjusted))))
}

impl CalendarDateTime {
    fn microseconds_since_midnight(self) -> i64 {
        let seconds = i64::from(self.hour) * 3600 + i64::from(self.minute) * 60
            + i64::from(self.second);
        seconds * 1_000_000 + i64::from(self.microsecond)
    }

    fn adjust(
        mut self,
        precision: FractionalSecondsPrecision,
        mode: FractionalSecondsMode,
    ) -> Result<Option<Self>, Error> {
        if self.date.year > 9999 {
            return Ok(None);
        }
        const SECOND: i64 = 1_000_000;
        const DAY_SECONDS: i64 = 86_400;
        let adjusted = mode.adjust(self.microseconds_since_midnight(), precision)?;
        let seconds = adjusted / SECOND;
        if seconds >= DAY_SECONDS {
            self.date = self.date.next_day();
        }
        self.hour = (seconds / 3600 % 24) as u8;
        self.minute = (seconds / 60 % 60) as u8;
        self.second = (seconds % 60) as u8;
        self.microsecond = (adjusted % SECOND) as u32;
        Ok((self.date.year <= 9999).then_some(self))
    }
}

impl CalendarDate {
    fn next_day(self) -> Self {
        let days = match self.month {
            0 => 0,
            2 if self.year != 0 && self.year.is_multiple_of(4)
                && (!self.year.is_multiple_of(100) || self.year.is_multiple_of(400)) => 29,
            2 => 28,
            4 | 6 | 9 | 11 => 30,
            _ => 31,
        };
        if self.day < days {
            Self { day: self.day + 1, ..self }
        } else if self.month < 12 {
            Self { month: self.month + 1, day: 1, ..self }
        } else {
            Self { year: self.year + 1, month: 1, day: 1 }
        }
    }
}
