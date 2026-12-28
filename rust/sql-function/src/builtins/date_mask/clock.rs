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

//! Resolve clock fields after the calendar date is known, so zone rules
//! apply to the parsed wall time, including historical transitions.
use super::super::timestamp_input::{self, Zone};
use super::{invalid, set, take_name, take_number};
use crate::FunctionError;
use sql_error::{Diagnostic, SqlState};
use sql_types::{
    postgres::{timestamp, Date},
    Oid,
};
use values::TimestampTimeZone;

#[derive(Default)]
pub(super) struct Clock {
    twelve: bool,
    pm: Option<i32>,
    hour: Option<i32>,
    minute: Option<i32>,
    second: Option<i32>,
    since_midnight: Option<i32>,
    ms: Option<i32>,
    us: Option<i32>,
    pub(super) precision: Option<i32>,
    west: bool,
    zone_hours: Option<i32>,
    zone_minutes: Option<i32>,
    abbreviation: Option<Zone>,
}

impl Clock {
    pub(super) fn consume(
        &mut self,
        field: &str,
        name: &str,
        input: &mut &str,
        fixed: bool,
        skipped_minus: bool,
    ) -> Result<bool, Diagnostic> {
        match field {
            "HH" | "HH12" | "HH24" => {
                self.twelve = field != "HH24";
                set(&mut self.hour, take_number(input, name, 2, fixed)?, name)?;
            }
            "MI" => set(&mut self.minute, take_number(input, name, 2, fixed)?, name)?,
            "SS" => set(&mut self.second, take_number(input, name, 2, fixed)?, name)?,
            "SSSS" | "SSSSS" => set(
                &mut self.since_midnight,
                take_number(input, name, field.len(), fixed)?,
                name,
            )?,
            "AM" | "PM" | "A.M." | "P.M." => {
                let markers = if field.len() == 2 {
                    ["AM", "PM"]
                } else {
                    ["A.M.", "P.M."]
                };
                self.twelve = true;
                set(
                    &mut self.pm,
                    take_name(input, name, &markers, false)? - 1,
                    name,
                )?;
            }
            "MS" | "US" | "FF1" | "FF2" | "FF3" | "FF4" | "FF5" | "FF6" => {
                let scale: usize = if field == "MS" { 3 } else { 6 };
                let width = if field.starts_with("FF") {
                    let n = field.as_bytes()[2] - b'0';
                    self.precision = Some(i32::from(n));
                    usize::from(n)
                } else {
                    scale
                };
                let before = input.len();
                let n = take_number(input, name, width, fixed)?;
                let shift = scale.saturating_sub(before - input.len());
                let slot = if field == "MS" {
                    &mut self.ms
                } else {
                    &mut self.us
                };
                set(slot, n * 10i32.pow(shift as u32), name)?;
            }
            "TZ" if input
                .as_bytes()
                .first()
                .is_some_and(u8::is_ascii_alphabetic) =>
            {
                let len = input
                    .bytes()
                    .take_while(u8::is_ascii_alphabetic)
                    .count()
                    .min(10);
                for end in (1..=len).rev() {
                    if let Ok(Some(zone)) = timestamp_input::zone(&input[..end], input) {
                        self.abbreviation = Some(zone);
                        *input = &input[end..];
                        return Ok(true);
                    }
                }
                return Err(invalid(
                    format!(r#"invalid value "{input}" for "{name}""#),
                    "Time zone abbreviation is not recognized.",
                ));
            }
            "TZ" | "OF" | "TZH" => {
                self.abbreviation = None;
                if input.starts_with(['+', '-', ' ']) {
                    self.west = input.starts_with('-');
                    *input = &input[1..];
                } else {
                    self.west = skipped_minus;
                }
                set(
                    &mut self.zone_hours,
                    take_number(input, name, 2, fixed)?,
                    name,
                )?;
                if field != "TZH" && input.starts_with(':') {
                    *input = &input[1..];
                    set(
                        &mut self.zone_minutes,
                        take_number(input, name, 2, fixed)?,
                        name,
                    )?;
                }
            }
            "TZM" => {
                if self.abbreviation.take().is_some() {
                    self.west = false;
                }
                set(&mut self.zone_minutes, take_number(input, name, 2, fixed)?, name)?;
            }
            _ => return Ok(false),
        }
        Ok(true)
    }

    pub(super) fn timestamp(
        self,
        date: Date,
        raw: &str,
        default: Option<&dyn TimestampTimeZone>,
    ) -> Result<i64, FunctionError> {
        let precision = self.precision.unwrap_or(6);
        let (time, zone) = self.parts(raw)?;
        let wall = wall_time(date, time).ok_or_else(|| overflow(raw))?;
        let utc = timestamp_input::resolve_zone(raw, wall, Oid::TIMESTAMPTZ, zone, default)?;
        timestamp::round(utc, precision).ok_or_else(|| overflow(raw))
    }

    pub(super) fn parts(self, raw: &str) -> Result<(i64, Option<Zone>), FunctionError> {
        let total = self.since_midnight.unwrap_or(0);
        let mut hour = self.hour.unwrap_or(total / 3600);
        let minute = self.minute.unwrap_or(total / 60 % 60);
        let second = self.second.unwrap_or(total % 60);
        if self.twelve {
            if !(1..=12).contains(&hour) {
                let mut error = Diagnostic::error(
                    SqlState::INVALID_DATETIME_FORMAT,
                    format!(r#"hour "{hour}" is invalid for the 12-hour clock"#),
                );
                error.hint =
                    Some("Use the 24-hour clock, or give an hour between 1 and 12.".into());
                return Err(FunctionError::Function(Box::new(error)));
            }
            hour = hour % 12 + self.pm.unwrap_or(0) * 12;
        }
        let fraction = i64::from(self.ms.unwrap_or(0)) * 1000 + i64::from(self.us.unwrap_or(0));
        if !(0..24).contains(&hour)
            || !(0..60).contains(&minute)
            || !(0..60).contains(&second)
            || !(0..1_000_000).contains(&fraction)
        {
            return Err(overflow(raw));
        }
        // The last zone source wins. Retain earlier numeric fields for
        // conflict checks even when a subsequent TZ takes precedence.
        let zone = if self.abbreviation.is_some() {
            self.abbreviation
        } else if self.zone_hours.is_some() || self.zone_minutes.is_some() {
            let hours = self.zone_hours.unwrap_or(0);
            let minutes = self.zone_minutes.unwrap_or(0);
            if !(0..=15).contains(&hours) || !(0..60).contains(&minutes) {
                return Err(FunctionError::Function(Box::new(Diagnostic::error(
                    SqlState::INVALID_TIME_ZONE_DISPLACEMENT_VALUE,
                    format!(r#"time zone displacement out of range: "{raw}""#),
                ))));
            }
            Some(Zone::Fixed(
                (hours * 3600 + minutes * 60) * if self.west { -1 } else { 1 },
            ))
        } else {
            None
        };
        let time = i64::from(hour * 3600 + minute * 60 + second) * 1_000_000 + fraction;
        Ok((time, zone))
    }
}

pub(super) fn wall_time(date: Date, time: i64) -> Option<i64> {
    i64::from(date.wire_days()).checked_mul(timestamp::DAY)?.checked_add(time)
}

fn overflow(raw: &str) -> FunctionError {
    FunctionError::Function(Box::new(Diagnostic::error(
        SqlState::DATETIME_FIELD_OVERFLOW,
        format!(r#"date/time field value out of range: "{raw}""#),
    )))
}
