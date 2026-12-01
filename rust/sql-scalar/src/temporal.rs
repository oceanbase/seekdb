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
}
