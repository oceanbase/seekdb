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

//! Session time zone settings and statement snapshots.

use cxx::UniquePtr;
use row_data::{Error as RowError, TimestampTimeZone};

use crate::native_bridge::ffi;

const MAX_ZONE_NAME: usize = 63;
const UNKNOWN_ZONE: i32 = -5192;

#[derive(Clone, Copy)]
pub(crate) enum TimeZoneSetting {
    Fixed(FixedTimeZone),
    Named { name: [u8; MAX_ZONE_NAME], length: u8 },
}

impl TimeZoneSetting {
    pub(crate) const DEFAULT: Self = Self::Fixed(FixedTimeZone(8 * 3600));

    pub(crate) fn parse(value: &[u8]) -> Result<Self, i32> {
        if let Some(offset) = FixedTimeZone::parse(value) {
            return Ok(Self::Fixed(offset));
        }
        let value = value.trim_ascii_end();
        if value.is_empty() || value.len() > MAX_ZONE_NAME || value.contains(&0) {
            return Err(UNKNOWN_ZONE);
        }
        let mut name = [0; MAX_ZONE_NAME];
        name[..value.len()].copy_from_slice(value);
        let setting = Self::Named { name, length: value.len() as u8 };
        setting.resolve_inner(true)?;
        Ok(setting)
    }

    pub(crate) fn sql_name(self) -> Vec<u8> {
        match self {
            Self::Fixed(offset) => offset.sql_name(),
            Self::Named { name, length } => name[..usize::from(length)].to_vec(),
        }
    }

    pub(crate) fn resolve(self) -> Result<StatementTimeZone, i32> {
        self.resolve_inner(false)
    }

    fn resolve_inner(self, refresh: bool) -> Result<StatementTimeZone, i32> {
        match self {
            Self::Fixed(offset) => Ok(StatementTimeZone::Fixed(offset)),
            Self::Named { name, length } => {
                let mut code = 0;
                let zone = ffi::snapshot_time_zone(&name[..usize::from(length)], refresh, &mut code);
                if zone.is_null() {
                    Err(code)
                } else {
                    Ok(StatementTimeZone::Named(zone))
                }
            }
        }
    }
}

pub(crate) enum StatementTimeZone {
    Fixed(FixedTimeZone),
    Named(UniquePtr<ffi::TimeZoneSnapshot>),
}

// The native snapshot owns copied transition arrays. Its lookups only read
// those arrays, and the process allocator supports freeing from any worker.
unsafe impl Send for ffi::TimeZoneSnapshot {}
unsafe impl Sync for ffi::TimeZoneSnapshot {}

impl StatementTimeZone {
    fn offset_at(&self, seconds: i64, from_utc: bool) -> Result<i32, RowError> {
        match self {
            Self::Fixed(offset) => Ok(offset.0),
            Self::Named(zone) => {
                let mut offset = 0;
                match zone.offset_at(seconds, from_utc, &mut offset) {
                    0 => Ok(offset),
                    -5297 => Err(RowError::InvalidTemporal),
                    _ => Err(RowError::TypeMismatch),
                }
            }
        }
    }
}

impl TimestampTimeZone for StatementTimeZone {
    fn offset_at_utc(&self, seconds: i64) -> Result<i32, RowError> {
        self.offset_at(seconds, true)
    }

    fn offset_at_local(&self, seconds: i64) -> Result<i32, RowError> {
        self.offset_at(seconds, false)
    }
}

#[derive(Clone, Copy)]
pub(crate) struct FixedTimeZone(i32);

impl FixedTimeZone {
    fn parse(name: &[u8]) -> Option<Self> {
        let (sign, clock) = match name.split_first()? {
            (b'+', clock) => (1, clock),
            (b'-', clock) => (-1, clock),
            _ => return None,
        };
        let clock = std::str::from_utf8(clock).ok()?;
        let (hour, minute) = clock.split_once(':')?;
        if !hour.bytes().chain(minute.bytes()).all(|byte| byte.is_ascii_digit()) {
            return None;
        }
        let hour = hour.parse::<i32>().ok()?;
        let minute = minute.parse::<i32>().ok()?;
        if hour > 13 || minute >= 60 {
            return None;
        }
        let offset = sign * (hour * 60 + minute);
        (-779..=780).contains(&offset).then_some(Self(offset * 60))
    }

    fn sql_name(self) -> Vec<u8> {
        let sign = if self.0 < 0 { '-' } else { '+' };
        let minutes = self.0.unsigned_abs() / 60;
        format!("{sign}{:02}:{:02}", minutes / 60, minutes % 60).into_bytes()
    }
}

