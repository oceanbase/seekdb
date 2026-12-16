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

use super::Error;
use values::{ScalarValue, TimestampTimeZone};

pub struct NamedTimeZone {
    zone: chrono_tz::Tz,
}

impl NamedTimeZone {
    pub fn new(zone: chrono_tz::Tz) -> Self {
        Self { zone }
    }
}

impl values::TimestampTimeZone for NamedTimeZone {
    fn offset_at_utc(&self, seconds: i64) -> Result<i32, values::Error> {
        use chrono::Offset;
        let time =
            chrono::DateTime::from_timestamp(seconds, 0).ok_or(values::Error::InvalidTemporal)?;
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

pub(super) fn convert(
    zone: &ScalarValue,
    time: &ScalarValue,
    to_local: bool,
) -> Result<ScalarValue, Error> {
    use chrono::Offset;
    let name = std::str::from_utf8(zone.as_bytes()?.ok_or(Error::TypeMismatch)?)
        .map_err(|_| Error::InvalidText)?;
    let zone = name
        .parse::<chrono_tz::Tz>()
        .ok()
        .or_else(|| {
            chrono_tz::TZ_VARIANTS
                .iter()
                .find(|z| z.name().eq_ignore_ascii_case(name))
                .copied()
        })
        .ok_or_else(|| {
            Error::Function(Box::new(sql_error::Diagnostic::error(
                sql_error::SqlState::INVALID_PARAMETER_VALUE,
                format!("time zone \"{name}\" not recognized"),
            )))
        })?;
    let clock = NamedTimeZone::new(zone);
    let micros = time.as_i64()?.ok_or(Error::TypeMismatch)?;
    let seconds = micros.div_euclid(1_000_000);
    let offset = if to_local {
        clock.offset_at_utc(seconds)?
    } else {
        // PostgreSQL chooses the later instant on a fold and the offset
        // immediately before the transition for a nonexistent local time.
        let local = match clock.offset_at_local(seconds) {
            Err(values::Error::UnexpectedTimeZoneTransition) => {
                let wall = chrono::DateTime::from_timestamp(seconds, 0)
                    .ok_or(Error::TemporalFieldOverflow)?
                    .naive_utc();
                let (_, before) = chrono_tz::GapInfo::new(&wall, &zone)
                    .and_then(|gap| gap.begin)
                    .ok_or(Error::InvalidTemporal)?;
                before.fix().local_minus_utc()
            }
            offset => offset?,
        };
        -local
    };
    let shifted = micros
        .checked_add(i64::from(offset) * 1_000_000)
        .ok_or(Error::TemporalFieldOverflow)?;
    values::CalendarDateTime::from_epoch(Some(shifted)).ok_or(Error::TemporalFieldOverflow)?;
    Ok(ScalarValue::bigint(shifted))
}
