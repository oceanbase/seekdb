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

use crate::{FunctionCall, FunctionError};
use charset::TextCollation;
use sql_types::{postgres::Comparison, Oid};
use values::ScalarValue;

/// Compare field representations in PostgreSQL's record_image_ops family.
/// Pass-by-value Datums sort as unsigned words, preserving signed zero.
pub fn record_image_order<'a>(
    left: &[u8],
    right: &[u8],
    fields: impl ExactSizeIterator<Item = &'a sql_types::SqlType>,
) -> Result<std::cmp::Ordering, FunctionError> {
    use std::cmp::Ordering;
    let left = values::record::parse(left)?;
    let right = values::record::parse(right)?;
    if left.len() != fields.len() || right.len() != fields.len() {
        return Err(FunctionError::InvalidText);
    }
    for ((a, b), ty) in left.into_iter().zip(right).zip(fields) {
        let word = |field: Vec<u8>| -> Result<u64, FunctionError> {
            let text = super::record::field_text(&field)?;
            let value = crate::conversion::input_value(None, text, ty)?;
            Ok(match ty.oid() {
                Oid::FLOAT8 => value
                    .as_float()?
                    .ok_or(FunctionError::InvalidText)?
                    .to_bits(),
                Oid::FLOAT4 => u64::from(
                    (value.as_float()?.ok_or(FunctionError::InvalidText)? as f32).to_bits(),
                ),
                _ => value.as_i64()?.ok_or(FunctionError::InvalidText)? as u64,
            })
        };
        let cmp = match (a, b) {
            (None, None) => Ordering::Equal,
            (Some(_), None) => Ordering::Less,
            (None, Some(_)) => Ordering::Greater,
            (Some(a), Some(b)) if ty.is_text() || ty.oid() == Oid::NUMERIC => a.cmp(&b),
            (Some(a), Some(b)) => word(a)?.cmp(&word(b)?),
        };
        if !cmp.is_eq() {
            return Ok(cmp);
        }
    }
    Ok(Ordering::Equal)
}

pub(crate) fn record_image(call: &FunctionCall<'_>) -> Result<ScalarValue, FunctionError> {
    use sql_types::postgres::builtins::procedure::*;
    let bytes = |index| {
        call.value(index)?
            .as_bytes()?
            .ok_or(FunctionError::TypeMismatch)
    };
    let (left, right) = (bytes(0)?, bytes(1)?);
    let op = match call.info.description.function_oid {
        RECORD_IMAGE_EQ | RECORD_IMAGE_NE => {
            let equal = values::record::parse(left)? == values::record::parse(right)?;
            return Ok(ScalarValue::boolean(
                equal == (call.info.description.function_oid == RECORD_IMAGE_EQ),
            ));
        }
        RECORD_IMAGE_LT => Comparison::Lt,
        RECORD_IMAGE_LE => Comparison::Le,
        RECORD_IMAGE_GT => Comparison::Gt,
        RECORD_IMAGE_GE => Comparison::Ge,
        _ => return Err(FunctionError::InvalidProgram),
    };
    let ty = call.argument_type(0)?;
    let order = if let Some(fields) = ty.record_fields() {
        record_image_order(left, right, fields.iter().map(|(_, ty)| ty))?
    } else {
        let fields = call.context().services.composite_types(ty.oid())?;
        record_image_order(left, right, fields.iter())?
    };
    Ok(ScalarValue::boolean(op.test(order)))
}

pub(crate) fn integer_cmp(call: &FunctionCall<'_>) -> Result<ScalarValue, FunctionError> {
    let left = call.value(0)?.as_i64()?.ok_or(FunctionError::TypeMismatch)?;
    let right = call.value(1)?.as_i64()?.ok_or(FunctionError::TypeMismatch)?;
    Ok(ScalarValue::bigint(left.cmp(&right) as i64))
}

fn compare(call: &FunctionCall<'_>, operation: Comparison) -> Result<ScalarValue, FunctionError> {
    let left = call.view(0)?;
    let right = call.view(1)?;
    if call.argument_type(0)?.oid() == Oid::JSONB && call.argument_type(1)?.oid() == Oid::JSONB {
        let order = json::postgres::compare(&call.text(0)?, &call.text(1)?)
            .map_err(|_| FunctionError::InvalidText)?;
        return Ok(ScalarValue::boolean(operation.test(order)));
    }
    let a = call.argument_type(0)?.oid();
    let b = call.argument_type(1)?.oid();
    let calendar = |ty| matches!(ty, Oid::DATE | Oid::TIMESTAMP | Oid::TIMESTAMPTZ);
    if a != b && calendar(a) && calendar(b) {
        let zoned = a == Oid::TIMESTAMPTZ || b == Oid::TIMESTAMPTZ;
        let left = calendar_key(call, 0, a, zoned)?;
        let right = calendar_key(call, 1, b, zoned)?;
        return Ok(ScalarValue::boolean(operation.test(left.cmp(&right))));
    }
    let order = match call.input_collation() {
        None => left.compare(right)?,
        Some(Oid::C_COLLATION | Oid::POSIX_COLLATION | Oid::DEFAULT_COLLATION) => {
            left.compare_text(right, TextCollation::C)?
        }
        Some(_) => return Err(FunctionError::TypeMismatch),
    };
    Ok(ScalarValue::boolean(operation.test(order)))
}

// A finite date can lie far outside the timestamp range. Comparisons
// still order it between the two infinities, even after applying a zone.
fn calendar_key(call: &FunctionCall<'_>, index: usize, ty: Oid, zoned: bool) -> Result<i128, FunctionError> {
    use sql_types::postgres::{Date, timestamp};
    let n = call.value(index)?.as_i64()?.ok_or(FunctionError::TypeMismatch)?;
    let wall = if ty == Oid::DATE {
        if n == i64::from(i32::MIN) { return Ok(i128::MIN); }
        if n == i64::from(i32::MAX) { return Ok(i128::MAX); }
        let date = Date::from_days(n as i32).ok_or(FunctionError::TemporalFieldOverflow)?;
        i128::from(date.wire_days()) * i128::from(timestamp::DAY)
    } else {
        if n == i64::MIN { return Ok(i128::MIN); }
        if n == i64::MAX { return Ok(i128::MAX); }
        i128::from(n)
    };
    if !zoned || ty == Oid::TIMESTAMPTZ {
        return Ok(wall);
    }
    let local = (wall + i128::from(timestamp::UNIX_OFFSET)).div_euclid(1_000_000);
    let east = call.context().services.time_zone()
        .map(|tz| tz.offset_at_local(local as i64)).transpose()?.unwrap_or(0);
    Ok(wall - i128::from(east) * 1_000_000)
}

macro_rules! comparisons {
    ($($name:ident => $operation:ident),+ $(,)?) => {
        $(
            pub(crate) fn $name(call: &FunctionCall<'_>) -> Result<ScalarValue, FunctionError> {
                compare(call, Comparison::$operation)
            }
        )+
    };
}

comparisons!(eq => Eq, ne => Ne, lt => Lt, le => Le, gt => Gt, ge => Ge);
