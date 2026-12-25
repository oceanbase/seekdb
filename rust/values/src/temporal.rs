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

use sql_types::postgres::time::Abbreviation;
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

/// Resolve seconds east of UTC at an instant or at a local wall time.
pub trait TimestampTimeZone: Send {
    fn abbreviation_at_utc(&self, seconds: i64) -> Option<String>;

    /// Interpret an explicit abbreviation at a dated local wall time.
    fn abbreviation_offset(&self, name: &str, wall: i64) -> Option<Abbreviation> {
        let offset = self.offset_at_local(wall).ok()?;
        let at = wall.checked_sub(i64::from(offset))?;
        self.abbreviation_offset_at_utc(name, at)
    }

    /// For an existing instant, never reinterpret it as a local clock reading.
    fn abbreviation_offset_at_utc(&self, name: &str, at: i64) -> Option<Abbreviation> {
        if !self.abbreviation_at_utc(at)?.eq_ignore_ascii_case(name) { return None; }
        Some(Abbreviation::Standard(self.offset_at_utc(at).ok()?))
    }

    fn offset_at_utc(&self, seconds: i64) -> Result<i32, Error>;
    fn offset_at_local(&self, seconds: i64) -> Result<i32, Error>;
}

// PostgreSQL timestamps extend beyond Jiff's civil date range. After the
// last zone transition, recurring rules repeat with the Gregorian cycle.
// Shift only the lookup, preserving the original timestamp for arithmetic.
fn zone_lookup_second(seconds: i64) -> i64 {
    const CYCLE: i64 = 146_097 * 86_400;
    const BASE: i64 = 13_569_465_600; // 2400-01-01 UTC
    if seconds > jiff::Timestamp::MAX.as_second() - 86_400 {
        BASE + (seconds - BASE) % CYCLE
    } else {
        seconds
    }
}

// Jiff's public transition iterator also generates future POSIX recurrences.
// Use the finite TZif table from the same bundled database instead. A miss
// must not enumerate thousands of future summers and winters.
fn historical_offset(zone: &jiff::tz::TimeZone, name: &str, at: i64) -> Option<Abbreviation> {
    use jiff_core::tz::tzif::TimeZone;
    let Some(id) = zone.iana_name() else {
        // A POSIX rule has at most two designations, in adjacent seasons.
        let instant = jiff::Timestamp::from_second(at).ok()?;
        let current = zone.to_offset_info(instant);
        let (east, dst) = if current.abbreviation().eq_ignore_ascii_case(name) {
            (current.offset(), current.dst())
        } else {
            let next = zone.following(instant).next()?;
            if !next.abbreviation().eq_ignore_ascii_case(name) { return None; }
            (next.offset(), next.dst())
        };
        return Some(if dst == jiff::tz::Dst::Yes { Abbreviation::Daylight(east.seconds()) }
            else { Abbreviation::Standard(east.seconds()) });
    };
    thread_local! {
        static LAST: std::cell::RefCell<Option<(&'static str, TimeZone)>> =
            const { std::cell::RefCell::new(None) };
    }
    LAST.with_borrow_mut(|entry| {
        if entry.as_ref().is_none_or(|(key, _)| *key != id) {
            let (key, data) = jiff_tzdb::get(id)?;
            *entry = Some((key, TimeZone::parse(data).ok()?));
        }
        let table = &entry.as_ref()?.1;
        let label = table.designations.iter().position(|s| s.eq_ignore_ascii_case(name))?;
        let mut types = table.types.iter().filter(|ty| usize::from(ty.designation) == label);
        let first = types.next()?;
        if types.all(|ty| ty.offset == first.offset && ty.dst == first.dst) {
            return Some(if first.dst.is_dst() { Abbreviation::Daylight(first.offset.seconds()) }
                else { Abbreviation::Standard(first.offset.seconds()) });
        }
        let transitions = &table.transitions;
        let split = transitions.timestamps.partition_point(|t| t.as_second() <= at);
        let (past, future) = transitions.infos.split_at(split);
        // As in pg_interpret_timezone_abbrev, prefer the latest past use,
        // then the first future use, even for a retired abbreviation.
        past.iter().rev().chain(future).find_map(|info| {
            let ty = &table.types[usize::from(info.type_index)];
            (usize::from(ty.designation) == label).then(|| Abbreviation::Dynamic(ty.offset.seconds()))
        })
    })
}

impl TimestampTimeZone for jiff::tz::TimeZone {
    fn abbreviation_at_utc(&self, seconds: i64) -> Option<String> {
        let instant = jiff::Timestamp::from_second(zone_lookup_second(seconds)).ok()?;
        Some(self.to_offset_info(instant).abbreviation().into())
    }

    fn abbreviation_offset_at_utc(&self, name: &str, at: i64) -> Option<Abbreviation> {
        let instant = jiff::Timestamp::from_second(zone_lookup_second(at)).ok()?;
        historical_offset(self, name, instant.as_second())
    }

    fn offset_at_utc(&self, seconds: i64) -> Result<i32, Error> {
        let instant = jiff::Timestamp::from_second(zone_lookup_second(seconds)).map_err(|_| Error::InvalidTemporal)?;
        Ok(self.to_offset(instant).seconds())
    }

    fn offset_at_local(&self, seconds: i64) -> Result<i32, Error> {
        let seconds = zone_lookup_second(seconds);
        let wall = jiff::Timestamp::from_second(seconds).map_err(|_| Error::InvalidTemporal)?;
        // PostgreSQL uses the later instant for a gap (pre-transition offset)
        // and for a fold (post-transition offset).
        let instant = self.to_ambiguous_timestamp(jiff::tz::TimeZone::UTC.to_datetime(wall))
            .later().map_err(|_| Error::InvalidTemporal)?;
        i32::try_from(seconds - instant.as_second()).map_err(|_| Error::InvalidTemporal)
    }
}

/// Inputs for temporal conversion. The statement timestamp is UTC in microseconds.
#[derive(Clone, Copy, Default)]
pub struct TemporalInputs<'a> {
    pub time_zone: Option<&'a dyn TimestampTimeZone>,
    pub statement_timestamp: Option<i64>,
}

const MIN_DATETIME_MICROSECONDS: i64 = -62_167_132_800_000_000;
const MAX_DATETIME_MICROSECONDS: i64 = 253_402_300_799_999_999;
const MICROS_PER_DAY: i64 = 86_400_000_000;
const MICROS_PER_SECOND: i64 = 1_000_000;
const DAYS_BEFORE_EPOCH: i64 = 719_527;
const MAX_TIME_MICROSECONDS: i64 = (838 * 3600 + 59 * 60 + 59) * MICROS_PER_SECOND;

/// PostgreSQL numeric offsets are east of UTC and bounded by 15:59:59.
/// Parse only the suffix, leaving validation of the civil time to Temporal.
fn numeric_offset(text: &[u8]) -> Option<i32> {
    fn digits(bytes: &[u8]) -> Option<i32> {
        if !(1..=2).contains(&bytes.len()) || !bytes.iter().all(u8::is_ascii_digit) {
            return None;
        }
        Some(bytes.iter().fold(0, |n, b| n * 10 + i32::from(*b - b'0')))
    }
    let (sign, rest) = text.split_first()?;
    let (hours, minutes, seconds) = match rest {
        [h1, h2, m1, m2] if *h2 != b':' => (digits(&[*h1, *h2])?, digits(&[*m1, *m2])?, 0),
        _ => {
            let mut parts = rest.split(|b| *b == b':');
            let hours = digits(parts.next()?)?;
            let minutes = digits(parts.next().unwrap_or(b"00"))?;
            let seconds = digits(parts.next().unwrap_or(b"00"))?;
            if parts.next().is_some() {
                return None;
            }
            (hours, minutes, seconds)
        }
    };
    if hours > 15 || minutes > 59 || seconds > 59 {
        return None;
    }
    let offset = hours * 3600 + minutes * 60 + seconds;
    match sign {
        b'+' => Some(offset),
        b'-' => Some(-offset),
        _ => None,
    }
}

impl Temporal {
    /// PostgreSQL reserves both endpoints. Preserve them across epoch and
    /// time zone conversions so comparisons use the ordinary signed order.
    pub fn timestamp_infinity(micros: i64) -> Option<&'static str> {
        match micros {
            i64::MAX => Some("infinity"),
            i64::MIN => Some("-infinity"),
            _ => None,
        }
    }

    pub fn parse_timestamp_infinity(input: &[u8]) -> Option<i64> {
        let text = input.trim_ascii();
        if text.eq_ignore_ascii_case(b"infinity") || text.eq_ignore_ascii_case(b"+infinity") {
            Some(i64::MAX)
        } else if text.eq_ignore_ascii_case(b"-infinity") {
            Some(i64::MIN)
        } else {
            None
        }
    }

    /// ISO PostgreSQL wire and cast representation of a UTC instant.
    pub fn timestamptz_text(micros: i64, offset: i32) -> Option<String> {
        use std::fmt::Write;
        if let Some(text) = Self::timestamp_infinity(micros) {
            return Some(text.to_owned());
        }
        let local = micros.checked_add(i64::from(offset) * MICROS_PER_SECOND)?;
        let mut text = Self::DateTime(Some(local)).iso_text()?;
        let seconds = offset.unsigned_abs();
        text.push(if offset < 0 { '-' } else { '+' });
        write!(text, "{:02}", seconds / 3600).ok()?;
        if seconds % 3600 != 0 {
            write!(text, ":{:02}", seconds / 60 % 60).ok()?;
        }
        if seconds % 60 != 0 {
            write!(text, ":{:02}", seconds % 60).ok()?;
        }
        Some(text)
    }

    /// Resolve a local timestamp to absolute microseconds exactly once, at
    /// input. Both SQL literals and text-format Bind parameters use this path.
    pub fn parse_timestamptz(
        input: &[u8],
        precision: FractionalSecondsPrecision,
        zone: Option<&dyn TimestampTimeZone>,
    ) -> Option<i64> {
        if let Some(value) = Self::parse_timestamp_infinity(input) {
            return Some(value);
        }
        let text = input.trim_ascii();
        let (civil, offset) = match text
            .get(10..)?
            .iter()
            .position(|b| matches!(b, b'+' | b'-' | b'z' | b'Z'))
        {
            Some(i) => {
                let (civil, suffix) = text.split_at(10 + i);
                let offset = if suffix.eq_ignore_ascii_case(b"Z") {
                    0
                } else {
                    numeric_offset(suffix)?
                };
                (civil.trim_ascii_end(), Some(offset))
            }
            None => (text, None),
        };
        let mut normalized;
        let civil = if civil.len() == 10 {
            normalized = civil.to_vec();
            normalized.extend_from_slice(b" 00:00:00");
            normalized.as_slice()
        } else if civil.get(10) == Some(&b'T') || civil.len() == 16 {
            normalized = civil.to_vec();
            if normalized[10] == b'T' {
                normalized[10] = b' ';
            }
            if normalized.len() == 16 {
                normalized.extend_from_slice(b":00");
            }
            normalized.as_slice()
        } else {
            civil
        };
        let Self::DateTime(Some(micros)) = Self::parse_canonical_literal(
            civil,
            TemporalType::DateTime(precision),
            DateRepresentation::Epoch,
            FractionalSecondsMode::Round,
        )?
        else {
            return None;
        };
        let seconds = match (offset, zone) {
            (Some(seconds), _) => seconds,
            (None, Some(zone)) => zone.offset_at_local(micros.div_euclid(1_000_000)).ok()?,
            (None, None) => 0,
        };
        micros.checked_sub(i64::from(seconds) * 1_000_000)
    }

    /// After canonical parsing fails, distinguish a valid field layout
    /// with impossible values from a malformed date or timestamp.
    pub fn field_overflow(text: &[u8]) -> bool {
        let Some((day, rest)) = text.split_at_checked(10) else { return false };
        let Some(date) = date_fields(day) else { return false };
        let invalid_date = date.year == 0 || date.to_days().is_err();
        if rest.is_empty() {
            return invalid_date;
        }
        rest.strip_prefix(b" ")
            .and_then(|clock| clock_fields(clock, 2))
            .is_some_and(|(hour, minute, second, _)| {
                invalid_date || hour > 23 || minute >= 60 || second >= 60
            })
    }

    pub fn iso_text(self) -> Option<String> {
        let micros = match self {
            Self::Date(Some(days)) => i64::from(days).checked_mul(86_400_000_000)?,
            Self::DateTime(Some(value)) => value,
            _ => return None,
        };
        let t = CalendarDateTime::from_epoch(Some(micros))?;
        let mut text = format!("{:04}-{:02}-{:02}", t.date.year, t.date.month, t.date.day);
        if matches!(self, Self::DateTime(_)) {
            text.push_str(&format!(" {:02}:{:02}:{:02}", t.hour, t.minute, t.second));
            if t.microsecond != 0 {
                text.push_str(format!(".{:06}", t.microsecond).trim_end_matches('0'));
            }
        }
        Some(text)
    }

    /// Parse canonical DATE, DATETIME and TIME literals. The full SQL conversion
    /// rules, including invalid-date modes, can be handled by the caller.
    pub fn parse_canonical_literal(
        text: &[u8],
        target: TemporalType,
        dates: DateRepresentation,
        mode: FractionalSecondsMode,
    ) -> Option<Self> {
        let value = match target {
            TemporalType::Date => {
                let (date, days) = parse_date(text)?;
                match dates {
                    DateRepresentation::Epoch => Self::Date(Some(i32::try_from(days).ok()?)),
                    DateRepresentation::Calendar => Self::CalendarDate(date),
                }
            }
            TemporalType::DateTime(_) => {
                let (date, clock) = text.split_at_checked(10)?;
                let (date, days) = parse_date(date)?;
                let (hour, minute, second, microsecond) = parse_clock(clock.strip_prefix(b" ")?, 2)?;
                if hour > 23 {
                    return None;
                }
                let calendar = CalendarDateTime { date, hour: hour as u8, minute, second, microsecond };
                match dates {
                    DateRepresentation::Epoch => {
                        Self::DateTime(Some(days * MICROS_PER_DAY + calendar.microseconds_since_midnight()))
                    }
                    DateRepresentation::Calendar => Self::CalendarDateTime(calendar),
                }
            }
            TemporalType::Time(_) => {
                let (clock, sign) = text.strip_prefix(b"-").map_or((text, 1), |clock| (clock, -1));
                let (hour, minute, second, microsecond) = parse_clock(clock, 3)?;
                let seconds = i64::from(hour) * 3600 + i64::from(minute) * 60 + i64::from(second);
                let magnitude = seconds * MICROS_PER_SECOND + i64::from(microsecond);
                if magnitude > MAX_TIME_MICROSECONDS {
                    return None;
                }
                Self::Time(sign * magnitude)
            }
            _ => return None,
        };
        value.assign(target, mode, dates, TemporalInputs::default(), OverflowPolicy::Error).ok()?
    }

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

    pub fn assign(
        self,
        target: TemporalType,
        mode: FractionalSecondsMode,
        dates: DateRepresentation,
        context: TemporalInputs<'_>,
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

fn parse_digits(text: &[u8]) -> Option<u32> {
    if text.is_empty() || text.len() > 6 || !text.iter().all(u8::is_ascii_digit) {
        return None;
    }
    Some(text.iter().fold(0, |value, digit| value * 10 + u32::from(digit - b'0')))
}

fn date_fields(text: &[u8]) -> Option<CalendarDate> {
    let [_, _, _, _, b'-', _, _, b'-', _, _] = text else { return None };
    let date = CalendarDate {
        year: parse_digits(&text[..4])? as u16,
        month: parse_digits(&text[5..7])? as u8,
        day: parse_digits(&text[8..])? as u8,
    };
    Some(date)
}

fn parse_date(text: &[u8]) -> Option<(CalendarDate, i64)> {
    let date = date_fields(text)?;
    (date.year != 0).then_some(())?;
    Some((date, date.to_days().ok()?))
}

fn parse_clock(text: &[u8], max_hour_digits: usize) -> Option<(u16, u8, u8, u32)> {
    clock_fields(text, max_hour_digits).filter(|&(_, minute, second, _)| minute < 60 && second < 60)
}

fn clock_fields(text: &[u8], max_hour_digits: usize) -> Option<(u16, u8, u8, u32)> {
    let mut parts = text.splitn(3, |&byte| byte == b':');
    let hour = parts.next()?;
    let minute = parts.next()?;
    let tail = parts.next()?;
    let (second, microsecond) = if let Some(dot) = tail.iter().position(|&byte| byte == b'.') {
        let fraction = &tail[dot + 1..];
        if fraction.len() > 6 {
            return None;
        }
        (&tail[..dot], parse_digits(fraction)? * 10_u32.pow(6 - fraction.len() as u32))
    } else {
        (tail, 0)
    };
    if !(2..=max_hour_digits).contains(&hour.len()) || minute.len() != 2 || second.len() != 2 {
        return None;
    }
    let hour = parse_digits(hour)? as u16;
    let minute = parse_digits(minute)? as u8;
    let second = parse_digits(second)? as u8;
    Some((hour, minute, second, microsecond))
}

fn local_datetime_from_time(duration: i64, context: TemporalInputs<'_>) -> Result<i64, Error> {
    let now = context.statement_timestamp.ok_or(Error::MissingStatementTimestamp)?;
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
    let seconds = value.div_euclid(MICROS_PER_SECOND);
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
    /// Calendar arithmetic clamps an overflowing day to the last day of
    /// the destination month, keeping the local time of day.
    pub fn add_months(mut self, months: i64) -> Option<Self> {
        let month = (i64::from(self.date.year) * 12 + i64::from(self.date.month) - 1).checked_add(months)?;
        if !(0..120_000).contains(&month) {
            return None;
        }
        self.date.year = (month / 12) as u16;
        self.date.month = (month % 12 + 1) as u8;
        self.date.day = self.date.day.min(self.date.days_in_month());
        Some(self)
    }

    pub fn from_epoch(epoch: Option<i64>) -> Option<Self> {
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

    pub fn to_epoch(self) -> Result<Option<i64>, Error> {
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
