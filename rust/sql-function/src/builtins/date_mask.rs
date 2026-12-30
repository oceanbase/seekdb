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

//! Decode PostgreSQL date and timestamp templates without normalizing invalid calendar days.
mod clock;
use clock::Clock;
use crate::{FunctionCall, FunctionError};
use sql_error::{Diagnostic, SqlState};
use sql_types::postgres::Date;
use values::ScalarValue;

pub(crate) fn to_date(call: &FunctionCall<'_>) -> Result<ScalarValue, FunctionError> {
    let (date, _, _) = parse(&call.text(0)?, &call.text(1)?, false).map_err(|e| FunctionError::Function(Box::new(e)))?;
    Ok(ScalarValue::bigint(i64::from(date.days())))
}

pub(crate) fn to_timestamp(call: &FunctionCall<'_>) -> Result<ScalarValue, FunctionError> {
    let raw = call.text(0)?;
    let (date, clock, _) = parse(&raw, &call.text(1)?, false).map_err(|e| FunctionError::Function(Box::new(e)))?;
    clock.timestamp(date, &raw, call.context().services.time_zone()).map(ScalarValue::bigint)
}

fn invalid(message: impl Into<String>, detail: impl Into<String>) -> Diagnostic {
    let mut error = Diagnostic::error(SqlState::INVALID_DATETIME_FORMAT, message.into());
    error.detail = Some(detail.into()).filter(|s| !s.is_empty());
    error
}

fn set(slot: &mut Option<i32>, value: i32, name: &str) -> Result<(), Diagnostic> {
    if slot.is_some_and(|old| old != value) {
        return Err(invalid(
            format!("conflicting values for \"{name}\" field in formatting string"),
            "This value contradicts a previous setting for the same field type.",
        ));
    }
    *slot = Some(value);
    Ok(())
}

#[derive(Default)]
struct Fields {
    year: Option<i32>,
    short_year: bool,
    century: Option<i32>,
    bc: bool,
    month: Option<i32>,
    day: Option<i32>,
    ordinal: Option<i32>,
    week: Option<i32>,
    month_week: Option<i32>,
    weekday: Option<i32>,
    iso: Option<bool>,
    julian: Option<i32>,
}

impl Fields {
    fn calendar(&mut self, iso: bool) -> Result<(), Diagnostic> {
        if self.iso.is_some_and(|previous| previous != iso) {
            let mut error = Diagnostic::error(
                SqlState::INVALID_DATETIME_FORMAT,
                "invalid combination of date conventions",
            );
            error.hint =
                Some("Do not mix Gregorian and ISO week date conventions in a formatting template.".into());
            return Err(error);
        }
        self.iso = Some(iso);
        Ok(())
    }

    fn resolve(self, raw: &str) -> Result<Date, Diagnostic> {
        let overflow = || {
            Diagnostic::error(
                SqlState::DATETIME_FIELD_OVERFLOW,
                format!("date/time field value out of range: \"{raw}\""),
            )
        };
        let range = || {
            Diagnostic::error(
                SqlState::DATETIME_FIELD_OVERFLOW,
                format!("date out of range: \"{raw}\""),
            )
        };
        if let Some(j) = self.julian {
            return Date::from_julian(j).ok_or_else(range);
        }
        let mut year = self.year.unwrap_or(0);
        if let Some(c) = self.century.filter(|_| self.year.is_none() || self.short_year) {
            let last = self.year.map_or(1, |y| y % 100);
            let base = if c > 0 {
                (i64::from(c) - i64::from(last != 0)) * 100
            } else {
                (i64::from(c) + 1) * 100
            };
            year = i32::try_from(base + i64::from(last)).map_err(|_| overflow())?;
        }
        if year < 0 {
            year = if self.bc {
                year.checked_neg()
            } else {
                year.checked_add(1)
            }
            .ok_or_else(overflow)?;
        } else if self.bc {
            year = 1 - year;
        }
        if !(-4713..=5_874_897).contains(&year) {
            return Err(range());
        }
        let month = self.month.unwrap_or(1);
        let mut day = self.day.unwrap_or(1);
        if self.iso == Some(true) {
            let jan4 = Date::from_calendar(year, 1, 4).ok_or_else(range)?.days();
            let monday = jan4 - (jan4 + 3).rem_euclid(7);
            let week = self.week.unwrap_or(1);
            let weekday = self.weekday.unwrap_or(1);
            if !(1..=53).contains(&week) || !(1..=7).contains(&weekday) {
                return Err(overflow());
            }
            let offset = self.ordinal.unwrap_or(7 * (week - 1) + weekday);
            if !(1..=371).contains(&offset) {
                return Err(overflow());
            }
            return Date::from_days(monday + offset - 1).ok_or_else(range);
        }
        let mut ordinal = self.ordinal;
        if let Some(week) = self.week {
            if !(1..=53).contains(&week) {
                return Err(overflow());
            }
            ordinal = Some((week - 1) * 7 + 1);
        }
        if let Some(n) = ordinal {
            if !(1..=365 + i32::from(Date::leap(year))).contains(&n) {
                return Err(overflow());
            }
            let jan1 = Date::from_calendar(year, 1, 1).ok_or_else(range)?;
            let date = Date::from_days(jan1.days() + n - 1).ok_or_else(range)?;
            if self.month.is_none() && self.day.is_none() {
                return Ok(date);
            }
            if self.day.is_none() {
                day = date.calendar().2;
            }
        }
        if let Some(week) = self.month_week {
            if !(1..=5).contains(&week) {
                return Err(overflow());
            }
            day = (week - 1) * 7 + 1;
        }
        Date::from_calendar(
            year,
            if month == 0 { 1 } else { month },
            if day == 0 { 1 } else { day },
        )
        .ok_or_else(overflow)
    }
}

pub(super) const MONTHS: [&str; 12] = ["January", "February", "March", "April", "May", "June", "July", "August", "September", "October", "November", "December"];
pub(super) const DAYS: [&str; 7] = ["Sunday", "Monday", "Tuesday", "Wednesday", "Thursday", "Friday", "Saturday"];

pub(super) fn token(mask: &str) -> Option<&'static str> {
    [
        "Y,YYY", "SSSSS", "SSSS", "A.M.", "P.M.", "A.D.", "B.C.", "TZH", "TZM", "TZ", "OF", "RM",
        "AM", "PM", "MS", "US", "FF1", "FF2", "FF3", "FF4", "FF5", "FF6",
        "IYYY", "IDDD", "YYYY", "MONTH", "HH24", "HH12", "IYY", "YYY", "DDD", "MON", "DAY", "CC", "YY", "MM",
        "DD", "BC", "AD", "WW", "IW", "ID", "IY", "DY", "HH", "MI", "SS", "FM", "FX", "I", "Y", "J", "W",
        "Q", "D",
    ]
    .into_iter()
    .find(|field| mask.starts_with(field))
}

fn prefix(s: &str, chars: usize) -> &str {
    s.get(..chars)
        .unwrap_or_else(|| &s[..s.char_indices().nth(chars).map_or(s.len(), |(i, _)| i)])
}

fn take_number(input: &mut &str, name: &str, width: usize, fixed: bool) -> Result<i32, Diagnostic> {
    let part = prefix(input, width);
    if fixed && part.len() < width {
        let mut error = invalid(
            format!("source string too short for \"{name}\" formatting field"),
            format!(
                "Field requires {width} characters, but only {} remain.",
                part.len()
            ),
        );
        error.hint = Some("If your source string is not fixed-width, try using the \"FM\" modifier.".into());
        return Err(error);
    }
    let text = if fixed { part } else { *input };
    let sign = usize::from(text.starts_with(['+', '-']));
    let digits = text[sign..].bytes().take_while(u8::is_ascii_digit).count();
    if digits == 0 {
        return Err(invalid(
            format!("invalid value \"{part}\" for \"{name}\""),
            "Value must be an integer.",
        ));
    }
    if fixed && sign + digits < width {
        let mut error = invalid(
            format!("invalid value \"{part}\" for \"{name}\""),
            format!("Field requires {width} characters, but only {} could be parsed.", sign + digits),
        );
        error.hint = Some("If your source string is not fixed-width, try using the \"FM\" modifier.".into());
        return Err(error);
    }
    let n = &text[..sign + digits];
    let value = n.parse::<i32>().map_err(|_| {
        let mut error = Diagnostic::error(
            SqlState::DATETIME_FIELD_OVERFLOW,
            format!("value for \"{name}\" in source string is out of range"),
        );
        error.detail = Some("Value must be in the range -2147483648 to 2147483647.".into());
        error
    })?;
    *input = &input[n.len()..];
    Ok(value)
}

fn take_name(input: &mut &str, name: &str, names: &[&str], short: bool) -> Result<i32, Diagnostic> {
    for (i, item) in names.iter().enumerate() {
        let word = if short { &item[..3] } else { item };
        if input
            .get(..word.len())
            .is_some_and(|s| s.eq_ignore_ascii_case(word))
        {
            *input = &input[word.len()..];
            return Ok(i as i32 + 1);
        }
    }
    let word = input.split_whitespace().next().unwrap_or("");
    Err(invalid(
        format!("invalid value \"{word}\" for \"{name}\""),
        "The given value did not match any of the allowed values for this field.",
    ))
}

pub(super) fn json_datetime(raw: &str, format: &str)
    -> Result<(Option<Date>, Option<i64>, Option<i32>), FunctionError> {
    let (date, clock, dated) = parse(raw, format, true)
        .map_err(|d| FunctionError::Function(Box::new(d)))?;
    let timed = clock.has_time();
    let (time, zone) = clock.parts(raw)?;
    let east = match zone {
        None => None,
        Some(super::timestamp_input::Zone::Fixed(value)) => Some(value),
        _ => return Err(FunctionError::InvalidTemporal),
    };
    if !timed && (!dated || east.is_some()) {
        return Err(FunctionError::InvalidTemporal);
    }
    Ok((dated.then_some(date), timed.then_some(time), east))
}

fn parse(raw: &str, format: &str, strict: bool) -> Result<(Date, Clock, bool), Diagnostic> {
    let mut dated = false;
    let mut clock = Clock::default();
    let mut extra = 0isize;
    let upper = format.to_ascii_uppercase();
    let mut mask = upper.as_str();
    let mut input = raw;
    let mut fields = Fields::default();
    let mut exact = strict;
    let mut fill = false;
    let mut quoted = false;
    let mut after_field = false;
    while !mask.is_empty() && (!input.is_empty() || strict) {
        if strict && mask.starts_with('"') {
            let tail = &format[format.len() - mask.len() + 1..];
            let (literal, rest) = tail.split_once('"').ok_or_else(|| invalid("unterminated quoted string", ""))?;
            input = input.strip_prefix(literal).ok_or_else(|| invalid(
                format!("unmatched format character \"{}\"", literal.chars().next().unwrap_or('"')), ""))?;
            mask = &upper[upper.len() - rest.len()..];
            continue;
        }
        if input.is_empty() {
            return Err(invalid("input string is too short for datetime format", ""));
        }
        if std::mem::take(&mut after_field) && !exact {
            let trimmed = input.trim_start();
            extra = (input.len() - trimmed.len()) as isize;
            input = trimmed;
            if input.is_empty() { break; }
        }
        if mask.starts_with("\\\"") {
            mask = &mask[2..];
            input = &input[prefix(input, 1).len()..];
            continue;
        }
        if mask.starts_with('"') {
            quoted = !quoted;
            mask = &mask[1..];
            continue;
        }
        let Some(field) = token(mask).filter(|_| !quoted) else {
            let ch = format[format.len() - mask.len()..].chars().next().unwrap();
            mask = &mask[ch.len_utf8()..];
            if strict {
                if !"-./,';: ".contains(ch) {
                    return Err(invalid(format!("invalid datetime format separator: \"{ch}\""), ""));
                }
                input = input.strip_prefix(ch).ok_or_else(|| invalid(
                    format!("unmatched format separator \"{ch}\""), ""))?;
            } else if !exact && !quoted && !ch.is_alphanumeric() {
                extra -= 1;
                if let Some(c) = input.chars().next().filter(|c| !c.is_alphanumeric()) {
                    input = &input[c.len_utf8()..];
                    extra += 1;
                }
            } else if !exact && extra > 0 {
                extra -= 1;
            } else {
                input = &input[prefix(input, 1).len()..];
            }
            continue;
        };
        let name = &format[format.len() - mask.len()..][..field.len()];
        mask = &mask[field.len()..];
        if field == "FM" {
            fill = true;
            continue;
        }
        if field == "FX" {
            exact = true;
            continue;
        }
        if !exact {
            let trimmed = input.trim_start();
            extra += (input.len() - trimmed.len()) as isize;
            input = trimmed;
        }
        if input.is_empty() {
            break;
        }
        let fixed = !fill && token(mask).is_some_and(|next| !matches!(next,
            "MON" | "MONTH" | "DY" | "DAY" | "AM" | "PM" | "AD" | "BC" | "TZ" | "OF" | "FM"));
        fill = false;
        let minus = extra > 0 && raw[..raw.len() - input.len()].ends_with('-');
        after_field = true;
        if clock.consume(field, name, &mut input, fixed, minus)? {
            continue;
        }
        dated = true;
        match field {
            "IYYY" | "IYY" | "IY" | "I" | "IDDD" | "IW" | "ID" => fields.calendar(true)?,
            "YYYY" | "YYY" | "YY" | "Y" | "MM" | "MON" | "MONTH" | "DD" | "DDD" | "W" | "WW" => {
                fields.calendar(false)?
            }
            _ => (),
        }
        match field {
            "MONTH" | "MON" => {
                let m = take_name(
                    &mut input,
                    name,
                    &MONTHS,
                    field == "MON",
                )?;
                set(&mut fields.month, m, name)?;
                continue;
            }
            "DAY" | "DY" => {
                take_name(
                    &mut input,
                    name,
                    &DAYS,
                    field == "DY",
                )?;
                continue;
            }
            "BC" | "AD" | "B.C." | "A.D." => {
                let eras = if field.len() == 2 { ["AD", "BC"] } else { ["A.D.", "B.C."] };
                fields.bc = take_name(&mut input, name, &eras, false)? == 2;
                continue;
            }
            "RM" => {
                let month = super::temporal_format::ROMAN.iter().enumerate()
                    .filter(|(_, roman)| input.get(..roman.len()).is_some_and(|part| part.eq_ignore_ascii_case(roman)))
                    .max_by_key(|(_, roman)| roman.len())
                    .ok_or_else(|| invalid(format!(r#"invalid value "{input}" for "{name}""#),
                        "The given value did not match any of the allowed values for this field."))?;
                input = &input[month.1.len()..];
                set(&mut fields.month, month.0 as i32 + 1, name)?;
                continue;
            }
            "Y,YYY" => {
                let high = take_number(&mut input, name, 1, false)?;
                input = input.strip_prefix(',').ok_or_else(|| invalid(
                    format!(r#"invalid value "{input}" for "{name}""#), "Value must be an integer."))?;
                let low = take_number(&mut input, name, 3, false)?;
                let year = high.checked_mul(1000).and_then(|v| v.checked_add(low)).ok_or_else(|| {
                    Diagnostic::error(SqlState::DATETIME_FIELD_OVERFLOW,
                        format!(r#"value for "{name}" in source string is out of range"#))
                })?;
                set(&mut fields.year, year, name)?;
                continue;
            }
            _ => (),
        }
        let width = match field {
            "ID" => 1,
            "HH12" | "HH24" => 2,
            "IDDD" => 3,
            _ => field.len(),
        };
        let before = input.len();
        let n = take_number(&mut input, name, width, fixed)?;
        match field {
            "IYYY" | "IYY" | "IY" | "I" | "YYYY" | "YYY" | "YY" | "Y" => {
                let value = if width < 4 && before - input.len() < 4 {
                    match n {
                        0..=69 | 100..=519 => n + 2000,
                        70..=99 => n + 1900,
                        520..=999 => n + 1000,
                        _ => n,
                    }
                } else {
                    n
                };
                fields.short_year = width <= 2;
                set(&mut fields.year, value, name)?;
            }
            "CC" => set(&mut fields.century, n, name)?,
            "J" => set(&mut fields.julian, n, name)?,
            "MM" => set(&mut fields.month, n, name)?,
            "DD" => set(&mut fields.day, n, name)?,
            "IDDD" | "DDD" => set(&mut fields.ordinal, n, name)?,
            "WW" | "IW" => set(&mut fields.week, n, name)?,
            "W" => set(&mut fields.month_week, n, name)?,
            "ID" => set(&mut fields.weekday, n, name)?,
            // Quarter and weekday names are informational.
            "Q" | "D" => (),
            _ => unreachable!(),
        }
    }
    if strict && !input.is_empty() {
        return Err(invalid("trailing characters remain in input string after datetime format", ""));
    }
    Ok((fields.resolve(raw)?, clock, dated))
}
