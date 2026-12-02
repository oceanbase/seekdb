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

use crate::{Error, OverflowPolicy};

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

#[derive(Clone, Copy, Debug)]
pub enum DateRepresentation {
    Epoch,
    Calendar,
}

/// Offset lookup in the SQL session's time zone. Local lookup selects the
/// offset for ambiguous times and rejects gaps according to session policy.
pub trait TimestampTimeZone {
    fn offset_at_utc(&self, seconds: i64) -> Result<i32, Error>;
    fn offset_at_local(&self, seconds: i64) -> Result<i32, Error>;
}

/// Inputs borrowed for a scalar evaluation. The statement timestamp is UTC in microseconds.
#[derive(Clone, Copy, Default)]
pub struct TemporalContext<'a> {
    pub time_zone: Option<&'a dyn TimestampTimeZone>,
    pub statement_timestamp: Option<i64>,
}

const MIN_DATETIME_MICROSECONDS: i64 = -62_167_132_800_000_000;
const MAX_DATETIME_MICROSECONDS: i64 = 253_402_300_799_999_999;
const MICROS_PER_DAY: i64 = 86_400_000_000;
const MICROS_PER_SECOND: i64 = 1_000_000;
const DAYS_BEFORE_EPOCH: i64 = 719_527;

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

    pub(crate) fn compare_in_choice(
        self,
        right: Self,
        zone: Option<&dyn TimestampTimeZone>,
    ) -> Result<Ordering, Error> {
        // Two distinct UTC instants can have the same local time after a clock change.
        if let Some(ordering) = self.compare(right) {
            return Ok(ordering);
        }
        let dates = match (self, right) {
            (Self::CalendarDate(_) | Self::CalendarDateTime(_), _)
            | (_, Self::CalendarDate(_) | Self::CalendarDateTime(_)) => DateRepresentation::Calendar,
            _ => DateRepresentation::Epoch,
        };
        let precision = FractionalSecondsPrecision::new(u64::from(FractionalSecondsPrecision::MAX))
            .expect("maximum fractional precision is valid");
        let as_datetime = |value: Self| {
            value.assign(
                TemporalType::DateTime(precision),
                FractionalSecondsMode::Round,
                dates,
                TemporalContext { time_zone: zone, ..TemporalContext::default() },
                OverflowPolicy::Error,
            )?.ok_or(Error::InvalidTemporal)
        };
        as_datetime(self)?.compare(as_datetime(right)?).ok_or(Error::TypeMismatch)
    }

    pub(crate) fn assign(
        self,
        target: TemporalType,
        mode: FractionalSecondsMode,
        dates: DateRepresentation,
        context: TemporalContext<'_>,
        overflow: OverflowPolicy,
    ) -> Result<Option<Self>, Error> {
        let zone = context.time_zone;
        let value = match (self, target) {
            (Self::Date(_) | Self::CalendarDate(_), TemporalType::Date)
            | (Self::Year(_), TemporalType::Year) => Some(self),
            (Self::Date(days), TemporalType::DateTime(_) | TemporalType::Timestamp(_)) => {
                let midnight = days
                    .map(|days| i64::from(days).checked_mul(MICROS_PER_DAY).ok_or(Error::TypeMismatch))
                    .transpose()?;
                if let TemporalType::Timestamp(precision) = target {
                    local_to_timestamp(midnight, precision, mode, zone, false)?
                } else {
                    Some(Self::DateTime(midnight))
                }
            }
            (Self::CalendarDate(date), TemporalType::DateTime(_) | TemporalType::Timestamp(_)) => {
                let midnight = Self::CalendarDateTime(CalendarDateTime { date, ..CalendarDateTime::default() });
                if matches!(target, TemporalType::Timestamp(_)) {
                    return midnight.assign(target, mode, dates, context, overflow);
                }
                Some(midnight)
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
            (Self::Timestamp(value), TemporalType::Date | TemporalType::DateTime(_) | TemporalType::Time(_)) => {
                let local = value.map(|value| shift_by_zone(value, zone, true)).transpose()?;
                let value = match (dates, target) {
                    (DateRepresentation::Calendar, TemporalType::Date | TemporalType::DateTime(_)) => {
                        let Some(local) = CalendarDateTime::from_epoch(local) else {
                            return Ok(None);
                        };
                        Self::CalendarDateTime(local)
                    }
                    _ => Self::DateTime(local),
                };
                return value.assign(target, mode, dates, context, overflow);
            }
            (Self::DateTime(value), TemporalType::Timestamp(precision)) => {
                local_to_timestamp(value, precision, mode, zone, false)?
            }
            (Self::CalendarDateTime(value), TemporalType::Timestamp(precision)) => {
                let lenient = matches!(overflow, OverflowPolicy::Clamp);
                let local = match value.to_epoch() {
                    Err(Error::InvalidTemporal) if lenient => None,
                    result => result?,
                };
                local_to_timestamp(local, precision, mode, zone, lenient)?
            }
            (Self::CalendarDateTime(value), TemporalType::DateTime(precision)) => {
                value.adjust(precision, mode)?.map(Self::CalendarDateTime)
            }
            (Self::Time(duration), TemporalType::Date | TemporalType::DateTime(_) | TemporalType::Timestamp(_)) => {
                let local = local_datetime_from_time(duration, context)?;
                if let TemporalType::Timestamp(precision) = target {
                    let utc = shift_by_zone(local, zone, false).map_err(|error| match error {
                        Error::InvalidTemporal => Error::UnexpectedTimeZoneTransition,
                        error => error,
                    })?;
                    return adjust_epoch(Some(utc), precision, mode, Self::Timestamp);
                }
                let value = match dates {
                    DateRepresentation::Epoch => Self::DateTime(Some(local)),
                    DateRepresentation::Calendar => {
                        let Some(date) = CalendarDateTime::from_epoch(Some(local)) else {
                            return Ok(None);
                        };
                        Self::CalendarDateTime(date)
                    }
                };
                return value.assign(target, mode, dates, context, overflow);
            }
            (Self::Time(value), TemporalType::Time(precision)) => {
                Some(Self::Time(mode.adjust(value, precision)?))
            }
            _ => return Err(Error::TypeMismatch),
        };
        Ok(value)
    }
}

fn local_datetime_from_time(duration: i64, context: TemporalContext<'_>) -> Result<i64, Error> {
    let now = context.statement_timestamp.ok_or(Error::InvalidProgram)?;
    let local = shift_by_zone(now, context.time_zone, true)?;
    let days = local / MICROS_PER_DAY;
    // The SQL TIME cast uses truncating division, then subtracts a day for a negative quotient.
    let base_day = if days < 0 { days - 1 } else { days };
    base_day.checked_mul(MICROS_PER_DAY)
        .and_then(|midnight| midnight.checked_add(duration))
        .ok_or(Error::InvalidTemporal)
}

fn shift_by_zone(
    value: i64,
    zone: Option<&dyn TimestampTimeZone>,
    to_local: bool,
) -> Result<i64, Error> {
    let Some(zone) = zone else {
        return Ok(value);
    };
    let seconds = value / MICROS_PER_SECOND;
    let offset = if to_local { zone.offset_at_utc(seconds)? } else { zone.offset_at_local(seconds)? };
    let offset = i64::from(offset) * MICROS_PER_SECOND;
    let shifted = if to_local { value.checked_add(offset) } else { value.checked_sub(offset) };
    shifted.ok_or(Error::InvalidTemporal)
}

fn local_to_timestamp(
    value: Option<i64>,
    precision: FractionalSecondsPrecision,
    mode: FractionalSecondsMode,
    zone: Option<&dyn TimestampTimeZone>,
    keep_local_on_gap: bool,
) -> Result<Option<Temporal>, Error> {
    let utc = match value.map(|value| shift_by_zone(value, zone, false)).transpose() {
        Err(Error::InvalidTemporal) if keep_local_on_gap => value,
        result => result?,
    };
    adjust_epoch(utc, precision, mode, Temporal::Timestamp)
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
    fn from_epoch(epoch: Option<i64>) -> Option<Self> {
        let Some(epoch) = epoch else {
            return Some(Self::default());
        };
        if !(MIN_DATETIME_MICROSECONDS..=MAX_DATETIME_MICROSECONDS).contains(&epoch) {
            return None;
        }
        let clock = epoch.rem_euclid(MICROS_PER_DAY);
        let seconds = clock / MICROS_PER_SECOND;
        Some(Self {
            date: CalendarDate::from_days(epoch.div_euclid(MICROS_PER_DAY)),
            hour: (seconds / 3600) as u8,
            minute: (seconds / 60 % 60) as u8,
            second: (seconds % 60) as u8,
            microsecond: (clock % MICROS_PER_SECOND) as u32,
        })
    }

    fn to_epoch(self) -> Result<Option<i64>, Error> {
        if self == Self::default() {
            return Ok(None);
        }
        if self.hour > 23 || self.minute > 59 || self.second > 59
            || i64::from(self.microsecond) >= MICROS_PER_SECOND
        {
            return Err(Error::InvalidTemporal);
        }
        Ok(Some(self.date.to_days()? * MICROS_PER_DAY + self.microseconds_since_midnight()))
    }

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
    fn year_start(year: i64) -> i64 {
        let previous = year - 1;
        year * 365 + previous / 4 - previous / 100 + previous / 400 - DAYS_BEFORE_EPOCH
    }

    fn from_days(days: i64) -> Self {
        let mut year = ((days + DAYS_BEFORE_EPOCH) * 400) / 146_097;
        if days >= Self::year_start(year + 1) {
            year += 1;
        }
        let mut date = Self { year: year as u16, month: 1, day: 1 };
        let mut day_of_year = days - Self::year_start(year);
        while day_of_year >= i64::from(date.days_in_month()) {
            day_of_year -= i64::from(date.days_in_month());
            date.month += 1;
        }
        date.day = (day_of_year + 1) as u8;
        date
    }

    fn to_days(self) -> Result<i64, Error> {
        if self.year > 9999 || !(1..=12).contains(&self.month)
            || self.day == 0 || self.day > self.days_in_month()
        {
            return Err(Error::InvalidTemporal);
        }
        let previous_months = (1..self.month)
            .map(|month| i64::from(Self { month, ..self }.days_in_month()))
            .sum::<i64>();
        Ok(Self::year_start(i64::from(self.year)) + previous_months + i64::from(self.day) - 1)
    }

    fn days_in_month(self) -> u8 {
        match self.month {
            0 => 0,
            2 if self.year != 0 && self.year.is_multiple_of(4)
                && (!self.year.is_multiple_of(100) || self.year.is_multiple_of(400)) => 29,
            2 => 28,
            4 | 6 | 9 | 11 => 30,
            _ => 31,
        }
    }

    fn next_day(self) -> Self {
        if self.day < self.days_in_month() {
            Self { day: self.day + 1, ..self }
        } else if self.month < 12 {
            Self { month: self.month + 1, day: 1, ..self }
        } else {
            Self { year: self.year + 1, month: 1, day: 1 }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn epoch_and_calendar_preserve_boundary_days_and_leap_days() {
        for (epoch, year, month, day, hour, minute, second, microsecond) in [
            (MIN_DATETIME_MICROSECONDS, 0, 1, 1, 0, 0, 0, 0),
            (-1, 1969, 12, 31, 23, 59, 59, 999_999),
            (0, 1970, 1, 1, 0, 0, 0, 0),
            (951_782_400_000_000, 2000, 2, 29, 0, 0, 0, 0),
            (MAX_DATETIME_MICROSECONDS, 9999, 12, 31, 23, 59, 59, 999_999),
        ] {
            let calendar = CalendarDateTime {
                date: CalendarDate { year, month, day },
                hour, minute, second, microsecond,
            };
            assert_eq!(CalendarDateTime::from_epoch(Some(epoch)), Some(calendar));
            assert_eq!(calendar.to_epoch(), Ok(Some(epoch)));
        }
        assert_eq!(CalendarDateTime::from_epoch(None), Some(CalendarDateTime::default()));
        assert_eq!(CalendarDateTime::default().to_epoch(), Ok(None));
    }
}
