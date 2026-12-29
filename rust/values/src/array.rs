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

//! Comparisons that require resolved element declarations or SQL values.
use crate::Decimal;
use sql_types::{
    postgres::{time::Time, timestamp, Array, Date, DateStyle, Network},
    Oid, SqlType,
};
use std::cmp::Ordering;

pub fn signed_value(value: &str, element: Oid) -> Option<crate::ScalarValue> {
    match element {
        Oid::INT2 => value.parse().ok().map(crate::ScalarValue::smallint),
        Oid::INT4 => value.parse().ok().map(crate::ScalarValue::integer),
        Oid::INT8 => value.parse().ok().map(crate::ScalarValue::bigint),
        _ => None,
    }
}

pub fn storage_text(value: &crate::ScalarValue, element: Oid) -> Result<String, crate::text_output::OutputError> {
    let stored = if element.is_reg_type() { Oid::OID } else { element };
    crate::text_output::type_output(value, stored)
}

pub fn supports_builtin(oid: Oid) -> bool {
    Array::supports_order(oid)
        || matches!(
            oid,
            Oid::NUMERIC_ARRAY
                | Oid::JSONB_ARRAY
                | Oid::XID_ARRAY
                | Oid::TIMESTAMP_ARRAY
                | Oid::DATE_ARRAY | Oid::TIME_ARRAY
                | Oid::TIMESTAMPTZ_ARRAY
                | Oid::INT2_VECTOR_ARRAY
                | Oid::OID_VECTOR_ARRAY
                | Oid::INET_ARRAY
                | Oid::CIDR_ARRAY
        )
}

pub fn supports_order(ty: &SqlType) -> bool {
    ty.builtin().or_else(|| ty.domain_array_storage()).is_some_and(supports_builtin)
        || ty.enum_element().is_some()
}

/// Compare stored arrays using their declared element order, then shape and bounds.
/// Both scalar expressions and partition routing use this SQL ordering.
pub fn compare(ty: &SqlType, left: &[u8], right: &[u8]) -> Option<Ordering> {
    // Enum arrays store OIDs, not labels. The declared rank determines order.
    let oid = ty.builtin().or_else(|| ty.domain_array_storage()).unwrap_or(Oid::TEXT_ARRAY);
    let parse = |bytes: &[u8]| Array::parse(std::str::from_utf8(bytes).ok()?, oid);
    let (a, b) = (parse(left)?, parse(right)?);
    if let Some(element) = ty.enum_element() {
        let members = element.enum_members()?;
        let rank = |s: &str| members.rank(Oid(s.parse().ok()?));
        return a.compare_by(&b, |x, y| Some(rank(x)?.cmp(&rank(y)?)));
    }
    match oid {
        Oid::NUMERIC_ARRAY => a.compare_by(&b, |x, y| {
            Some(
                Decimal::postgres_input(x)
                    .ok()?
                    .compare(&Decimal::postgres_input(y).ok()?),
            )
        }),
        Oid::JSONB_ARRAY => a.compare_by(&b, |x, y| json::postgres::compare(x, y).ok()),
        Oid::XID_ARRAY => a.compare_by(&b, |x, y| {
            Some(x.parse::<u32>().ok()?.cmp(&y.parse().ok()?))
        }),
        Oid::INT2_VECTOR_ARRAY | Oid::OID_VECTOR_ARRAY => {
            let vector = oid.array_element()?;
            a.compare_by(&b, |x, y| {
                Array::parse(x, vector)?.compare(&Array::parse(y, vector)?, vector)
            })
        }
        Oid::INET_ARRAY | Oid::CIDR_ARRAY => {
            let parse = |s: &str| Network::parse(s, oid == Oid::CIDR_ARRAY).map(network_key);
            a.compare_by(&b, |x, y| Some(parse(x)?.cmp(&parse(y)?)))
        }
        Oid::DATE_ARRAY => a.compare_by(&b, |x, y| Some(date_value(x)?.cmp(&date_value(y)?))),
        Oid::TIME_ARRAY => a.compare_by(&b, |x, y| Some(time_micros(x)?.cmp(&time_micros(y)?))),
        Oid::TIMESTAMP_ARRAY | Oid::TIMESTAMPTZ_ARRAY => a.compare_by(&b, |x, y| {
            Some(timestamp_micros(x)?.cmp(&timestamp_micros(y)?))
        }),
        _ => a.compare(&b, oid),
    }
}

/// Array storage is ISO, with timestamp instants normalized to UTC.
/// Apply session formatting only when producing external text.
pub fn calendar_text(
    text: &str, oid: Oid, style: DateStyle, zone_at: impl Fn(i64) -> Option<(i32, String)>,
) -> Option<String> {
    if oid != Oid::TIMESTAMPTZ_ARRAY && matches!(style, DateStyle::Iso) {
        return Some(text.to_owned());
    }
    let mut array = Array::parse(text, oid)?;
    format_calendar_elements(&mut array, oid, style, zone_at)?;
    Some(array.to_string())
}

pub fn format_calendar_elements(
    array: &mut Array, oid: Oid, style: DateStyle, zone_at: impl Fn(i64) -> Option<(i32, String)>,
) -> Option<()> {
    for item in array.elements.iter_mut().flatten() {
        *item = match oid {
            Oid::DATE_ARRAY => date_value(item)?.text(style),
            Oid::TIMESTAMP_ARRAY | Oid::TIMESTAMPTZ_ARRAY => crate::text_output::timestamp_output(
                timestamp_micros(item)?, oid == Oid::TIMESTAMPTZ_ARRAY, style, &zone_at,
            )?,
            _ => return None,
        };
    }
    Some(())
}

pub fn calendar_value(text: &str, element: Oid) -> Option<i64> {
    match element {
        Oid::DATE => Some(date_value(text)?.days().into()),
        Oid::TIMESTAMP | Oid::TIMESTAMPTZ => timestamp_micros(text),
        _ => None,
    }
}

pub fn date_value(s: &str) -> Option<sql_types::postgres::DateValue> {
    sql_types::postgres::DateValue::parse(s, sql_types::postgres::DateOrder::Ymd).ok()
}

pub fn time_micros(s: &str) -> Option<i64> {
    Some(Time::from_storage(s, false).ok()?.micros)
}

// Both timestamp array types store ISO text with no session formatting.
// TIMESTAMPTZ elements have already been converted to UTC on input.
pub fn timestamp_micros(s: &str) -> Option<i64> {
    if let Some(n) = crate::Temporal::parse_timestamp_infinity(s.as_bytes()) {
        return Some(n);
    }
    let (date, clock) = s.strip_suffix(" BC").unwrap_or(s).split_once(' ')?;
    let (year, rest) = date.split_once('-')?;
    let (month, day) = rest.split_once('-')?;
    let year = year.parse::<i32>().ok()?;
    let year = if s.ends_with(" BC") {
        1i32.checked_sub(year)?
    } else {
        year
    };
    let date = Date::from_calendar(year, month.parse().ok()?, day.parse().ok()?)?;
    let clock = Time::from_storage(clock, false).ok()?;
    timestamp::finite(timestamp::midnight(date)?.checked_add(clock.micros)?)
}

pub fn timestamp_text(n: i64) -> Option<String> {
    crate::Temporal::timestamp_infinity(n)
        .map(str::to_owned)
        .or_else(|| timestamp::finite(n).and_then(|t| DateStyle::Iso.timestamp(t, None)))
}

// Sort by address family and the shared prefix, with the shorter prefix
// first. Only addresses in the same network compare by host bits.
pub fn network_key(network: Network) -> (bool, u128, u8, u128) {
    let (ip, width) = match network.address {
        std::net::IpAddr::V4(a) => (u128::from(u32::from(a)), 32),
        std::net::IpAddr::V6(a) => (u128::from(a), 128),
    };
    let mask = u128::MAX
        .checked_shl(u32::from(width - network.bits))
        .unwrap_or(0);
    (width == 128, ip & mask, network.bits, ip & !mask)
}
