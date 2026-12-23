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

//! Decode PostgreSQL interval fields before applying a type modifier. Keep
//! integer amounts separate from fractions, including for ISO durations.
use crate::FunctionError;
use pg_interval::Interval;
use sql_error::{Diagnostic, SqlState};
use sql_types::postgres::interval::{Range as SpanRange, DAY};

#[derive(Clone, Copy, PartialEq)]
enum Unit {
    Millennium,
    Century,
    Decade,
    Year,
    Month,
    Week,
    Day,
    Hour,
    Minute,
    Second,
    Millisecond,
    Microsecond,
}
use Unit::*;

#[derive(Clone, Copy)]
enum Failure {
    Syntax,
    Field,
    Range,
}
use Failure::*;
type Result<T> = std::result::Result<T, Failure>;

fn unit(s: &str) -> Result<Unit> {
    Ok(match s.to_ascii_lowercase().as_str() {
        "millennium" | "millennia" | "millenniums" | "mil" | "mils" => Millennium,
        "century" | "centuries" | "cent" | "c" => Century,
        "decade" | "decades" | "dec" | "decs" => Decade,
        "year" | "years" | "yr" | "yrs" | "y" => Year,
        "mon" | "mons" | "month" | "months" => Month,
        "week" | "weeks" | "w" => Week,
        "day" | "days" | "d" => Day,
        "hour" | "hours" | "h" | "hr" | "hrs" => Hour,
        "minute" | "minutes" | "min" | "mins" | "m" => Minute,
        "second" | "seconds" | "sec" | "secs" | "s" => Second,
        "ms" | "msec" | "msecs" | "msecond" | "mseconds" | "millisecond" | "milliseconds" => {
            Millisecond
        }
        "us" | "usec" | "usecs" | "usecond" | "useconds" | "microsecond" | "microseconds" => {
            Microsecond
        }
        _ => return Err(Syntax),
    })
}

#[derive(Default)]
struct Parts {
    years: i32,
    months: i32,
    days: i32,
    micros: i64,
    seen: u16,
}

fn add(field: &mut i32, n: i128) -> Result<()> {
    *field = (i128::from(*field) + n).try_into().map_err(|_| Field)?;
    Ok(())
}

fn number(s: &str) -> Result<(i128, f64)> {
    let negative = s.starts_with('-');
    let magnitude = s.strip_prefix(['+', '-']).unwrap_or(s);
    let (whole, fraction) = magnitude.split_once('.').unwrap_or((magnitude, ""));
    if (whole.is_empty() && fraction.is_empty())
        || !whole
            .bytes()
            .chain(fraction.bytes())
            .all(|b| b.is_ascii_digit())
    {
        return Err(Syntax);
    }
    let n = if whole.is_empty() {
        0
    } else {
        whole.parse::<u64>().map_err(|_| Field)?
    };
    let frac = if fraction.is_empty() {
        0.0
    } else {
        magnitude[whole.len()..]
            .parse::<f64>()
            .map_err(|_| Syntax)?
    };
    Ok(if negative {
        (-i128::from(n), -frac)
    } else {
        (i128::from(n), frac)
    })
}

impl Parts {
    fn mark(&mut self, fields: &[Unit]) -> Result<()> {
        for &field in fields {
            let bit = 1 << field as u16;
            if self.seen & bit != 0 {
                return Err(Syntax);
            }
            self.seen |= bit;
        }
        Ok(())
    }

    fn time(&mut self, micros: i128) -> Result<()> {
        self.micros = (i128::from(self.micros) + micros)
            .try_into()
            .map_err(|_| Field)?;
        Ok(())
    }

    fn fraction_days(&mut self, n: f64) -> Result<()> {
        add(&mut self.days, n.trunc() as i128)?;
        self.time((n.fract() * DAY as f64).round_ties_even() as i128)
    }

    fn amount(&mut self, unit: Unit, n: i128, fraction: f64) -> Result<()> {
        self.mark(&[unit])?;
        match unit {
            Millennium | Century | Decade | Year => {
                let factor = match unit {
                    Millennium => 1000,
                    Century => 100,
                    Decade => 10,
                    _ => 1,
                };
                add(&mut self.years, n * factor)?;
                add(
                    &mut self.months,
                    (fraction * (12 * factor) as f64).round_ties_even() as i128,
                )
            }
            Month => {
                add(&mut self.months, n)?;
                self.fraction_days(fraction * 30.)
            }
            Week | Day => {
                let factor = if unit == Week { 7 } else { 1 };
                add(&mut self.days, n * factor)?;
                self.fraction_days(fraction * factor as f64)
            }
            Hour | Minute | Second | Millisecond | Microsecond => {
                if unit == Second && fraction != 0. {
                    self.mark(&[Millisecond, Microsecond])?;
                }
                let factor = match unit {
                    Hour => 3_600_000_000,
                    Minute => 60_000_000,
                    Second => 1_000_000,
                    Millisecond => 1000,
                    _ => 1,
                };
                let scaled = fraction * factor as f64;
                let carry = if scaled.fract().abs() > 0.5 {
                    scaled.signum() as i128
                } else {
                    0
                };
                self.time(n * factor + scaled as i128 + carry)
            }
        }
    }

    fn clock(&mut self, token: &str, minutes_first: bool) -> Result<()> {
        if let Some((first, rest)) = token.split_once(':') {
            if first.contains('.') {
                let (n, f) = number(first)?;
                self.amount(Day, n, f)?;
                return self.clock(rest, minutes_first);
            }
        }
        self.mark(&[Hour, Minute, Second, Millisecond, Microsecond])?;
        let negative = token.starts_with('-');
        let text = token.strip_prefix(['+', '-']).unwrap_or(token);
        let (leading, rest) = text.split_once(':').ok_or(Syntax)?;
        let (hour, minute, second) = if let Some((m, s)) = rest.split_once(':') {
            (leading, m, s)
        } else if minutes_first || rest.contains('.') {
            ("0", leading, rest)
        } else {
            (leading, rest, "0")
        };
        let integer = |part: &str| {
            if part.is_empty() || !part.bytes().all(|b| b.is_ascii_digit()) {
                return Err(Syntax);
            }
            part.parse::<u64>().map(i128::from).map_err(|_| Field)
        };
        let h = integer(hour)?;
        let m = integer(minute)?;
        if second.starts_with(['+', '-']) {
            return Err(Syntax);
        }
        let (s, f) = number(second)?;
        if m >= 60 || s > 60 || (s == 60 && f > 0.) {
            return Err(Field);
        }
        let micros = ((h * 60 + m) * 60 + s) * 1_000_000 + (f * 1e6).round_ties_even() as i128;
        if micros > i128::from(i64::MAX) && token.starts_with(['+', '-']) {
            return Err(Syntax);
        }
        self.time(if negative { -micros } else { micros })
    }

    fn finish(self, ago: bool) -> Result<Interval> {
        if self.seen == 0 {
            return Err(Syntax);
        }
        let sign = if ago { -1 } else { 1 };
        if ago && (self.months == i32::MIN || self.years == i32::MIN) {
            return Err(Field);
        }
        let months = (i64::from(self.years) * 12 + i64::from(self.months)) * i64::from(sign);
        let value = Interval::new(
            months.try_into().map_err(|_| Range)?,
            self.days.checked_mul(sign).ok_or(Field)?,
            self.micros.checked_mul(i64::from(sign)).ok_or(Field)?,
        );
        Ok(value)
    }
}

fn postgres(text: &str, style: &str, range: SpanRange) -> Result<Interval> {
    let mut parts = Parts::default();
    let trailing = match range {
        SpanRange::Year => Year,
        SpanRange::Month | SpanRange::YearMonth => Month,
        SpanRange::Day => Day,
        SpanRange::Hour | SpanRange::DayHour => Hour,
        SpanRange::Minute | SpanRange::DayMinute | SpanRange::HourMinute => Minute,
        _ => Second,
    };
    let mut tokens = text
        .split(|c: char| c.is_ascii_whitespace() || c == '@')
        .filter(|part| !part.is_empty())
        .peekable();
    // SQL standard applies a single leading minus to the whole interval.
    // If later fields carry signs each field keeps its own.
    let negative = style == "sql_standard"
        && tokens.peek().is_some_and(|t| t.starts_with('-'))
        && !tokens.clone().skip(1).any(|s| s.starts_with(['+', '-']));
    while let Some(token) = tokens.next() {
        let signed;
        let token = if matches!(token, "-" | "+") {
            let magnitude = tokens.next().filter(|s| s.starts_with(|c: char| c.is_ascii_digit() || c == '.'))
                .ok_or(Syntax)?;
            signed = format!("{token}{magnitude}");
            signed.as_str()
        } else if negative && token.starts_with(|c: char| c.is_ascii_digit() || c == '.') {
            signed = format!("-{token}");
            signed.as_str()
        } else {
            token
        };
        if token.eq_ignore_ascii_case("ago") && tokens.peek().is_none() {
            return parts.finish(true);
        }
        if token.contains(':') {
            parts.clock(token, range == SpanRange::MinuteSecond)?;
            continue;
        }
        let unsigned = token.strip_prefix(['+', '-']).unwrap_or(token);
        if let Some((years, months)) = unsigned.split_once('-') {
            let months = months.parse::<u32>().map_err(|_| Syntax)?;
            if months >= 12 {
                return Err(Field);
            }
            let sign = if token.starts_with('-') { -1 } else { 1 };
            parts.amount(Year, sign * number(years)?.0, 0.)?;
            parts.amount(Month, sign * i128::from(months), 0.)?;
            continue;
        }
        let end = token
            .find(|c: char| c.is_ascii_alphabetic())
            .unwrap_or(token.len());
        let (n, f) = number(&token[..end])?;
        let field = if end < token.len() {
            unit(&token[end..])?
        } else {
            match tokens.peek().copied() {
                Some(next) if next.contains(':') => Day,
                Some(next) if trailing == Hour && number(next).is_ok() => Day,
                None => trailing,
                Some(word) if word.eq_ignore_ascii_case("ago") => trailing,
                Some(word) => {
                    tokens.next();
                    unit(word)?
                }
            }
        };
        parts.amount(field, n, f)?;
    }
    parts.finish(false)
}

pub(super) fn read(
    raw: &str,
    style: &str,
    modifier: i32,
) -> std::result::Result<Interval, FunctionError> {
    let (range, _) = SpanRange::decode(modifier).ok_or(FunctionError::InvalidProgram)?;
    let input = raw.trim();
    if input
        .trim_start_matches(['+', '-'])
        .eq_ignore_ascii_case("infinity")
    {
        return super::extended::interval::parse(input);
    }
    let parsed = if input.starts_with('P') {
        iso(input)
    } else {
        postgres(input, style, range)
    };
    let value = parsed.map_err(|err| {
        let (state, message) = match err {
            Syntax => (
                SqlState::INVALID_DATETIME_FORMAT,
                format!(r#"invalid input syntax for type interval: "{raw}""#),
            ),
            Field => (
                SqlState::INTERVAL_FIELD_OVERFLOW,
                format!(r#"interval field value out of range: "{raw}""#),
            ),
            Range => (
                SqlState::DATETIME_FIELD_OVERFLOW,
                "interval out of range".into(),
            ),
        };
        FunctionError::Function(Box::new(Diagnostic::error(state, message)))
    })?;
    adjust(value, modifier)
}

pub(super) fn adjust(
    mut v: Interval,
    modifier: i32,
) -> std::result::Result<Interval, FunctionError> {
    use SpanRange::*;
    if modifier == -1 || super::extended::interval::infinity(&v).is_some() {
        return Ok(v);
    }
    let (range, precision) = SpanRange::decode(modifier).ok_or(FunctionError::InvalidProgram)?;
    match range {
        Year | Month | YearMonth => {
            if range == Year {
                v.months = v.months / 12 * 12;
            }
            v.days = 0;
            v.microseconds = 0;
        }
        Day => v.microseconds = 0,
        Hour | DayHour => v.microseconds = v.microseconds / 3_600_000_000 * 3_600_000_000,
        Minute | DayMinute | HourMinute => {
            v.microseconds = v.microseconds / 60_000_000 * 60_000_000
        }
        _ => {}
    }
    if let Some(p) = precision {
        let unit = 10i128.pow(6 - p as u32);
        let n = i128::from(v.microseconds);
        let rounded = (n + n.signum() * (unit / 2)) / unit * unit;
        v.microseconds = rounded.try_into().map_err(|_| {
            FunctionError::Function(Box::new(Diagnostic::error(
                SqlState::DATETIME_FIELD_OVERFLOW,
                "interval out of range",
            )))
        })?;
    }
    Ok(v)
}

// ISO input uses a floating number, including exponent notation.
fn iso_number(s: &str) -> Result<(i128, f64)> {
    if !s.starts_with(|c: char| c.is_ascii_digit() || matches!(c, '-' | '.')) {
        return Err(Syntax);
    }
    let value = s.parse::<f64>().map_err(|_| Syntax)?;
    if !value.is_finite() || value.abs() > 1e15 {
        return Err(Field);
    }
    Ok((value.trunc() as i128, value.fract()))
}

fn iso(text: &str) -> Result<Interval> {
    let s = text.strip_prefix('P').ok_or(Syntax)?;
    let (calendar, clock) = s.split_once('T').unwrap_or((s, ""));
    let mut parts = Parts::default();
    for (group, time) in [(calendar, false), (clock, true)] {
        if group.is_empty() {
            continue;
        }
        let units = if time {
            [Hour, Minute, Second]
        } else {
            [Year, Month, Day]
        };
        if group.ends_with(|c: char| c.is_ascii_alphabetic()) {
            let mut rest = group;
            while !rest.is_empty() {
                let end = rest
                    .find(|c: char| c.is_ascii_uppercase() && c != 'E')
                    .ok_or(Syntax)?;
                let (amount, suffix) = rest.split_at(end);
                let unit = match (time, suffix.as_bytes()[0]) {
                    (false, b'Y') => Year,
                    (false, b'M') => Month,
                    (false, b'W') => Week,
                    (false, b'D') => Day,
                    (true, b'H') => Hour,
                    (true, b'M') => Minute,
                    (true, b'S') => Second,
                    _ => return Err(Syntax),
                };
                let (n, f) = iso_number(amount)?;
                parts.amount(unit, n, f)?;
                rest = &suffix[1..];
            }
        } else {
            let separator = if time { ':' } else { '-' };
            let unsigned = group.strip_prefix(['+', '-']).unwrap_or(group);
            let whole = unsigned.split('.').next().unwrap_or_default();
            let width = if time { 6 } else { 8 };
            if whole.len() == width && whole.bytes().all(|b| b.is_ascii_digit()) {
                let (n, f) = iso_number(group)?;
                parts.amount(units[0], n / 10000, 0.)?;
                parts.amount(units[1], n / 100 % 100, 0.)?;
                // The basic time format scales its fraction in microseconds.
                parts.amount(units[2], n % 100, if time { f / 1e6 } else { f })?;
            } else {
                let mut start = 0;
                let mut index = 0;
                for (end, _) in group
                    .match_indices(separator)
                    .filter(|(i, _)| *i > 0)
                    .chain(std::iter::once((group.len(), "")))
                {
                    let (n, f) = iso_number(&group[start..end])?;
                    parts.amount(*units.get(index).ok_or(Syntax)?, n, f)?;
                    start = end + 1;
                    index += 1;
                }
            }
        }
    }
    parts.finish(false)
}
