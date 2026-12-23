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

use super::{fields, finite_result, Error, Fields, FunctionCall, ScalarValue};
use crate::builtins::calendar::{scaled, unit, unit_error};
use sql_types::Oid;

pub(crate) fn extract_interval(call: &FunctionCall<'_>) -> Result<ScalarValue, Error> {
    let name = call.text(0)?.to_ascii_lowercase();
    let field = unit(&name).ok_or_else(|| unit_error(&name, Oid::INTERVAL, false))?;
    let part = call.return_type().oid() == Oid::FLOAT8;
    let span = fields(call, 1)?;
    if matches!(
        field,
        "dow"
            | "isodow"
            | "doy"
            | "timezone"
            | "timezone_hour"
            | "timezone_minute"
            | "julian"
            | "isoyear"
    ) {
        return Err(unit_error(&name, Oid::INTERVAL, true));
    }
    if matches!(span, Fields::NEGATIVE | Fields::POSITIVE) {
        if matches!(
            field,
            "month" | "quarter" | "week" | "minute" | "second" | "millisecond" | "microsecond"
        ) {
            return Ok(ScalarValue::NULL);
        }
        let negative = span == Fields::NEGATIVE;
        if part {
            return Ok(ScalarValue::double(if negative {
                f64::NEG_INFINITY
            } else {
                f64::INFINITY
            }));
        }
        let n = values::Decimal::from_sql_text(if negative { b"-Infinity" } else { b"Infinity" })
            .map_err(Error::Decimal)?;
        return ScalarValue::decimal(n).map_err(Error::from);
    }
    let months = i128::from(span.months);
    let days = i128::from(span.days);
    let micros = i128::from(span.micros);
    let (n, scale) = match field {
        "microsecond" => (micros % 60_000_000, 0),
        "millisecond" => (micros % 60_000_000, 3),
        "second" => (micros % 60_000_000, 6),
        "minute" => (micros / 60_000_000 % 60, 0),
        "hour" => (micros / 3_600_000_000, 0),
        "day" => (days, 0),
        "week" => (days / 7, 0),
        "month" => (months % 12, 0),
        "quarter" => (months % 12 / 3 + if months < 0 { -1 } else { 1 }, 0),
        "year" => (months / 12, 0),
        "decade" => (months / 120, 0),
        "century" => (months / 1200, 0),
        "millennium" => (months / 12000, 0),
        "epoch" => {
            let seconds = months / 12 * 31_557_600 + (days + months % 12 * 30) * 86_400;
            (seconds * 1_000_000 + micros, 6)
        }
        _ => return Err(unit_error(&name, Oid::INTERVAL, true)),
    };
    scaled(n, scale, part)
}

pub(crate) fn truncate_interval(call: &FunctionCall<'_>) -> Result<ScalarValue, Error> {
    let name = call.text(0)?.to_ascii_lowercase();
    let field = unit(&name)
        .filter(|&u| u != "epoch")
        .ok_or_else(|| unit_error(&name, Oid::INTERVAL, false))?;
    let (month_width, day, clock) = match field {
        "millennium" => (12000, false, 0),
        "century" => (1200, false, 0),
        "decade" => (120, false, 0),
        "year" => (12, false, 0),
        "quarter" => (3, false, 0),
        "month" => (1, false, 0),
        "day" => (1, true, 0),
        "hour" => (1, true, 3_600_000_000),
        "minute" => (1, true, 60_000_000),
        "second" => (1, true, 1_000_000),
        "millisecond" => (1, true, 1_000),
        "microsecond" => (1, true, 1),
        _ => {
            let mut err = unit_error(&name, Oid::INTERVAL, true);
            if field == "week" {
                if let Error::Function(d) = &mut err {
                    d.detail = Some("Months usually have fractional weeks.".into());
                }
            }
            return Err(err);
        }
    };
    let span = fields(call, 1)?;
    if matches!(span, Fields::NEGATIVE | Fields::POSITIVE) {
        return Ok(call.value(1)?.clone());
    }
    finite_result(
        i128::from(span.months / month_width * month_width),
        if day { span.days.into() } else { 0 },
        if clock == 0 {
            0
        } else {
            i128::from(span.micros / clock * clock)
        },
    )
}

pub(crate) fn interval_hash(call: &FunctionCall<'_>) -> Result<ScalarValue, Error> {
    // PostgreSQL hashes the low word of the normalized duration as a signed int8.
    let n = fields(call, 0)?.key() as i64;
    let hi = (n >> 32) as u32;
    let folded = n as u32 ^ if n < 0 { !hi } else { hi };
    let extended = call.arguments().len() == 2;
    let seed = if extended {
        call.value(1)?.as_i64()?.ok_or(Error::TypeMismatch)? as u64
    } else {
        0
    };
    let hash = sql_types::postgres::hash_bytes_extended(&folded.to_le_bytes(), seed);
    Ok(if extended {
        ScalarValue::bigint(hash as i64)
    } else {
        ScalarValue::integer(hash as i32)
    })
}
