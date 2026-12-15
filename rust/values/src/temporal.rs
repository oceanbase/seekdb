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

use std::cmp::Ordering;

use types::LogicalType;

use crate::Error;

pub const UNIX_TO_PG_DAYS: i32 = 10_957;
pub const UNIX_TO_PG_MICROS: i64 = 946_684_800_000_000;
const MICROS_PER_DAY: i64 = 86_400_000_000;
const MICROS_PER_SECOND: i64 = 1_000_000;
const DATE_DAYS: std::ops::Range<i64> = -2_451_545..2_145_031_949;
const TIMESTAMP_MICROS: std::ops::Range<i64> = -211_813_488_000_000_000..9_223_371_331_200_000_000;

/// A checked SQL temporal value. Dates count days from 2000-01-01. Local
/// datetimes and UTC instants count microseconds from that same epoch.
/// TIME counts microseconds from midnight, including the 24:00 endpoint.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Temporal {
    encoding: Encoding,
    encoded: i64,
}

/// Offset lookup in the SQL session's time zone. Local lookup selects the
/// offset for ambiguous times and rejects gaps according to session policy.
/// Both callbacks receive whole Unix seconds, rounded towards minus infinity.
pub trait TimestampTimeZone {
    fn offset_at_utc(&self, seconds: i64) -> Result<i32, Error>;
    fn offset_at_local(&self, seconds: i64) -> Result<i32, Error>;
}

#[derive(Clone, Copy, Default)]
pub struct TemporalInputs<'a> {
    pub time_zone: Option<&'a dyn TimestampTimeZone>,
    pub statement_unix_micros: Option<i64>,
}

// Scalar payloads keep only the encoding. The SQL declaration additionally
// specifies the fractional precision at each use site.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum Encoding {
    Date,
    DateTime,
    Time,
    Timestamp,
    Year,
}

impl Encoding {
    pub(crate) fn of(declaration: &LogicalType) -> Result<Self, Error> {
        if declaration.is_date() {
            Ok(Self::Date)
        } else if declaration.is_datetime() {
            Ok(Self::DateTime)
        } else if declaration.is_timestamp() {
            Ok(Self::Timestamp)
        } else if declaration.is_time() {
            Ok(Self::Time)
        } else if declaration.is_year() {
            Ok(Self::Year)
        } else {
            Err(Error::TypeMismatch)
        }
    }
}

impl Temporal {
    pub fn is_timestamp(self) -> bool {
        self.encoding == Encoding::Timestamp
    }
    pub(crate) fn matches_type(self, declaration: &LogicalType) -> bool {
        Encoding::of(declaration) == Ok(self.encoding)
    }
    pub(crate) fn declaration(self, precision: u8) -> LogicalType {
        match self.encoding {
            Encoding::Year => LogicalType::YEAR,
            Encoding::Date => LogicalType::DATE,
            Encoding::DateTime => {
                LogicalType::datetime(precision.into()).expect("checked precision")
            }
            Encoding::Time => LogicalType::time(precision.into()).expect("checked precision"),
            Encoding::Timestamp => {
                LogicalType::timestamp(precision.into()).expect("checked precision")
            }
        }
    }
    pub(crate) const fn encoding(self) -> Encoding {
        self.encoding
    }
    pub const fn encoded(self) -> i64 {
        self.encoded
    }

    /// Already checked by the scalar constructor or the immutable vector.
    pub(crate) const fn validated(encoding: Encoding, encoded: i64) -> Self {
        Self { encoding, encoded }
    }

    pub fn finite(declaration: &LogicalType, encoded: i64) -> Result<Self, Error> {
        Self::finite_encoded(Encoding::of(declaration)?, encoded)
    }

    fn finite_encoded(encoding: Encoding, encoded: i64) -> Result<Self, Error> {
        let in_range = match encoding {
            Encoding::Date => DATE_DAYS.contains(&encoded),
            Encoding::DateTime | Encoding::Timestamp => TIMESTAMP_MICROS.contains(&encoded),
            Encoding::Time => (0..=MICROS_PER_DAY).contains(&encoded),
            Encoding::Year => u16::try_from(encoded).is_ok(),
        };
        in_range
            .then_some(Self { encoding, encoded })
            .ok_or(Error::TemporalOutOfRange)
    }

    pub fn date(days: i32) -> Result<Self, Error> {
        Self::finite_encoded(Encoding::Date, days.into())
    }
    pub fn datetime(micros: i64) -> Result<Self, Error> {
        Self::finite_encoded(Encoding::DateTime, micros)
    }
    pub fn timestamp(micros: i64) -> Result<Self, Error> {
        Self::finite_encoded(Encoding::Timestamp, micros)
    }
    pub fn time(micros: i64) -> Result<Self, Error> {
        Self::finite_encoded(Encoding::Time, micros)
    }
    pub fn year(year: u16) -> Self {
        Self::validated(Encoding::Year, year.into())
    }

    fn infinity_codes(encoding: Encoding) -> Option<(i64, i64)> {
        match encoding {
            Encoding::Date => Some((i32::MIN.into(), i32::MAX.into())),
            Encoding::DateTime | Encoding::Timestamp => Some((i64::MIN, i64::MAX)),
            _ => None,
        }
    }

    pub fn infinity(declaration: &LogicalType, negative: bool) -> Result<Self, Error> {
        let encoding = Encoding::of(declaration)?;
        let (low, high) = Self::infinity_codes(encoding).ok_or(Error::TemporalOutOfRange)?;
        Ok(Self::validated(encoding, if negative { low } else { high }))
    }

    pub fn is_infinite(self) -> bool {
        Self::infinity_codes(self.encoding)
            .is_some_and(|(lo, hi)| self.encoded == lo || self.encoded == hi)
    }

    /// Decode a known PG-epoch payload. Legacy Unix-epoch data must be
    /// converted at its source and must never pass through this entry point.
    pub fn from_pg_encoded(declaration: &LogicalType, encoded: i64) -> Result<Self, Error> {
        let encoding = Encoding::of(declaration)?;
        let candidate = Self::validated(encoding, encoded);
        if candidate.is_infinite() {
            Ok(candidate)
        } else {
            Self::finite_encoded(encoding, encoded)
        }
    }

    pub fn from_unix_micros(declaration: &LogicalType, micros: i64) -> Result<Self, Error> {
        let encoding = Encoding::of(declaration)?;
        if !matches!(encoding, Encoding::DateTime | Encoding::Timestamp) {
            return Err(Error::TypeMismatch);
        }
        Self::finite_encoded(
            encoding,
            micros
                .checked_sub(UNIX_TO_PG_MICROS)
                .ok_or(Error::TemporalOutOfRange)?,
        )
    }

    pub fn unix_micros(self) -> Result<i64, Error> {
        if !matches!(self.encoding, Encoding::DateTime | Encoding::Timestamp) {
            return Err(Error::TypeMismatch);
        }
        if self.is_infinite() {
            return Err(Error::TemporalOutOfRange);
        }
        self.encoded
            .checked_add(UNIX_TO_PG_MICROS)
            .ok_or(Error::TemporalOutOfRange)
    }

    pub(crate) fn check_precision(self, precision: u8) -> Result<(), Error> {
        let unit = precision_unit(precision)?;
        if !self.is_infinite()
            && matches!(
                self.encoding,
                Encoding::Time | Encoding::DateTime | Encoding::Timestamp
            )
            && self.encoded % unit != 0
        {
            return Err(Error::TemporalOutOfRange);
        }
        Ok(())
    }

    pub fn parse_canonical_literal(text: &[u8], declaration: &LogicalType) -> Result<Self, Error> {
        let target = Encoding::of(declaration)?;
        let precision = declaration.fractional_seconds_precision().unwrap_or(0);
        if text.eq_ignore_ascii_case(b"infinity") || text.eq_ignore_ascii_case(b"-infinity") {
            return Self::infinity(declaration, text.starts_with(b"-"));
        }
        let value = match target {
            Encoding::Date | Encoding::DateTime => {
                let (text, bc) =
                    if text.len() >= 3 && text[text.len() - 3..].eq_ignore_ascii_case(b" BC") {
                        (&text[..text.len() - 3], true)
                    } else {
                        (text, false)
                    };
                let (date, clock) = match text.iter().position(|b| matches!(b, b' ' | b'T')) {
                    Some(i) => (&text[..i], Some(&text[i + 1..])),
                    None => (text, None),
                };
                let days = parse_days(date, bc)?;
                if target == Encoding::Date {
                    if clock.is_some() {
                        return Err(Error::InvalidTemporal);
                    }
                    return Self::finite_encoded(target, days);
                }
                let time = clock.map(parse_clock).transpose()?.unwrap_or(0);
                days.checked_mul(MICROS_PER_DAY)
                    .and_then(|day| day.checked_add(time))
                    .ok_or(Error::TemporalOutOfRange)?
            }
            Encoding::Time => parse_clock(text)?,
            _ => return Err(Error::TypeMismatch),
        };
        Self::finite_encoded(target, value)?.rounded(precision)
    }

    pub fn compare(self, right: Self) -> Option<Ordering> {
        (self.encoding == right.encoding).then(|| self.encoded.cmp(&right.encoded))
    }

    fn rounded(self, precision: u8) -> Result<Self, Error> {
        let unit = precision_unit(precision)?;
        if self.is_infinite() || unit == 1 {
            return Ok(self);
        }
        // Round signed timestamps about the PG epoch. Do not round the
        // time of day independently for dates before the epoch.
        let value = i128::from(self.encoded);
        let unit = i128::from(unit);
        let result = (value + value.signum() * (unit / 2)) / unit * unit;
        Self::finite_encoded(
            self.encoding,
            i64::try_from(result).map_err(|_| Error::TemporalOutOfRange)?,
        )
    }

    pub fn assign(
        self,
        declaration: &LogicalType,
        context: TemporalInputs<'_>,
    ) -> Result<Option<Self>, Error> {
        let target = Encoding::of(declaration)?;
        let precision = declaration.fractional_seconds_precision().unwrap_or(0);
        if self.encoding == target {
            return match target {
                Encoding::Date | Encoding::Year => Ok(Some(self)),
                _ => self.rounded(precision).map(Some),
            };
        }
        if self.encoding == Encoding::Year || target == Encoding::Year {
            return Err(Error::TypeMismatch);
        }
        if self.is_infinite() {
            if target == Encoding::Time
                && matches!(self.encoding, Encoding::Timestamp | Encoding::DateTime)
            {
                return Ok(None);
            }
            return Self::infinity(declaration, self.encoded < 0).map(Some);
        }
        let zone = context.time_zone;
        let local = match self.encoding {
            Encoding::Date if target == Encoding::Time => return Err(Error::TypeMismatch),
            Encoding::Date => self
                .encoded
                .checked_mul(MICROS_PER_DAY)
                .ok_or(Error::TemporalOutOfRange)?,
            Encoding::DateTime => self.encoded,
            Encoding::Timestamp => shift_by_zone(self.encoded, zone, true)?,
            Encoding::Time => {
                let now = context
                    .statement_unix_micros
                    .ok_or(Error::MissingStatementTimestamp)?;
                let now = Self::from_unix_micros(&LogicalType::TIMESTAMP, now)?;
                let today = shift_by_zone(now.encoded, zone, true)?.div_euclid(MICROS_PER_DAY);
                today
                    .checked_mul(MICROS_PER_DAY)
                    .and_then(|v| v.checked_add(self.encoded))
                    .ok_or(Error::TemporalOutOfRange)?
            }
            Encoding::Year => return Err(Error::TypeMismatch),
        };
        let result = match target {
            Encoding::Date => Self::finite_encoded(target, local.div_euclid(MICROS_PER_DAY))?,
            Encoding::Time => Self::time(local.rem_euclid(MICROS_PER_DAY))?.rounded(precision)?,
            Encoding::DateTime => Self::datetime(local)?.rounded(precision)?,
            Encoding::Timestamp => {
                Self::timestamp(shift_by_zone(local, zone, false)?)?.rounded(precision)?
            }
            _ => return Err(Error::TypeMismatch),
        };
        Ok(Some(result))
    }
}

fn shift_by_zone(
    value: i64,
    zone: Option<&dyn TimestampTimeZone>,
    to_local: bool,
) -> Result<i64, Error> {
    let Some(zone) = zone else {
        return Ok(value);
    };
    // Convert after division so a finite high PG timestamp still fits in seconds.
    let seconds = value.div_euclid(MICROS_PER_SECOND) + UNIX_TO_PG_MICROS / MICROS_PER_SECOND;
    let offset = if to_local {
        zone.offset_at_utc(seconds)
    } else {
        zone.offset_at_local(seconds)
    }
    .map_err(|error| match error {
        Error::InvalidTemporal => Error::UnexpectedTimeZoneTransition,
        other => other,
    })?;
    let offset = i64::from(offset) * MICROS_PER_SECOND;
    if to_local {
        value.checked_add(offset)
    } else {
        value.checked_sub(offset)
    }
    .ok_or(Error::TemporalOutOfRange)
}

fn precision_unit(precision: u8) -> Result<i64, Error> {
    let shift = LogicalType::MAX_FRACTIONAL_SECONDS
        .checked_sub(precision)
        .ok_or(Error::TypeMismatch)?;
    Ok(10_i64.pow(u32::from(shift)))
}

fn digits(text: &[u8]) -> Result<i64, Error> {
    if text.is_empty() || !text.iter().all(u8::is_ascii_digit) {
        return Err(Error::InvalidTemporal);
    }
    text.iter().try_fold(0i64, |n, b| {
        n.checked_mul(10)
            .and_then(|n| n.checked_add(i64::from(b - b'0')))
            .ok_or(Error::TemporalOutOfRange)
    })
}

fn parse_days(text: &[u8], bc: bool) -> Result<i64, Error> {
    let mut parts = text.split(|b| *b == b'-');
    let year = parts.next().ok_or(Error::InvalidTemporal)?;
    let month = parts.next().ok_or(Error::InvalidTemporal)?;
    let day = parts.next().ok_or(Error::InvalidTemporal)?;
    if year.len() < 4 || month.len() != 2 || day.len() != 2 || parts.next().is_some() {
        return Err(Error::InvalidTemporal);
    }
    let (year, month, day) = (digits(year)?, digits(month)?, digits(day)?);
    if year == 0 || year > 5_874_897 {
        return Err(Error::TemporalOutOfRange);
    }
    let year = if bc { 1 - year } else { year };
    let leap = year % 4 == 0 && (year % 100 != 0 || year % 400 == 0);
    let max_day = match month {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 => {
            if leap {
                29
            } else {
                28
            }
        }
        _ => return Err(Error::TemporalOutOfRange),
    };
    if !(1..=max_day).contains(&day) {
        return Err(Error::TemporalOutOfRange);
    }
    // March starts the year in this calculation, keeping the leap day last.
    let y = year - i64::from(month <= 2);
    let m = if month <= 2 { month + 9 } else { month - 3 };
    let days =
        365 * y + y.div_euclid(4) - y.div_euclid(100) + y.div_euclid(400) + (153 * m + 2) / 5 + day
            - 1
            - 730_425;
    if !DATE_DAYS.contains(&days) {
        return Err(Error::TemporalOutOfRange);
    }
    Ok(days)
}

fn parse_clock(text: &[u8]) -> Result<i64, Error> {
    if text.first() == Some(&b'-') {
        return Err(Error::TemporalOutOfRange);
    }
    if text.len() < 8 || text[2] != b':' || text[5] != b':' {
        return Err(Error::InvalidTemporal);
    }
    let (hour, minute, second) = (
        digits(&text[..2])?,
        digits(&text[3..5])?,
        digits(&text[6..8])?,
    );
    let fraction = if text.len() == 8 {
        0
    } else {
        let frac = text[8..].strip_prefix(b".").ok_or(Error::InvalidTemporal)?;
        if frac.len() > 6 {
            return Err(Error::InvalidTemporal);
        }
        digits(frac)? * 10_i64.pow((6 - frac.len()) as u32)
    };
    let micros = ((hour * 60 + minute) * 60 + second) * MICROS_PER_SECOND + fraction;
    if minute >= 60 || second >= 60 || micros > MICROS_PER_DAY {
        return Err(Error::TemporalOutOfRange);
    }
    Ok(micros)
}

#[cfg(test)]
mod tests;
