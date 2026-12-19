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

//! PostgreSQL stores signed microseconds since 2000. Using Unix micros for
//! storage would lose the final 30 years of the timestamp range. Keep the
//! external clock and time-zone APIs on Unix seconds.
use super::Date;

pub const DAY: i64 = 86_400_000_000;
pub const UNIX_OFFSET: i64 = Date::WIRE_EPOCH as i64 * DAY;
pub const MIN: i64 = -211_813_488_000_000_000;
pub const END: i64 = 9_223_371_331_200_000_000;

pub fn finite(micros: i64) -> Option<i64> {
    (MIN..END).contains(&micros).then_some(micros)
}

pub fn from_unix(micros: i64) -> Option<i64> {
    finite(micros.checked_sub(UNIX_OFFSET)?)
}

pub fn unix_seconds(micros: i64) -> i64 {
    micros.div_euclid(1_000_000) + UNIX_OFFSET / 1_000_000
}

pub fn date(micros: i64) -> Option<Date> {
    Date::from_days(micros.div_euclid(DAY) as i32 + Date::WIRE_EPOCH)
}

pub fn midnight(day: Date) -> Option<i64> {
    finite(i64::from(day.wire_days()).checked_mul(DAY)?)
}
