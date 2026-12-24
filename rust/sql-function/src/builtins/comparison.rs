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

use crate::{call::postgres_utf8, FunctionCall, FunctionError};
use charset::TextCollation;
use sql_types::{postgres::{Array, Comparison, Network}, Oid, SqlType};
use std::cmp::Ordering;
use values::{ScalarValue, ScalarValueView};

fn bytes(value: ScalarValueView<'_>) -> Option<(&SqlType, &[u8])> {
    match value {
        ScalarValueView::Text { declaration, bytes, .. }
        | ScalarValueView::Binary { declaration, bytes, .. } => Some((declaration, bytes)),
        _ => None,
    }
}

/// Shared by SQL ordering, comparisons and range bounds. Return None for
/// ordinary scalars so the caller can apply its resolved collation or NULL order.
pub fn compare_postgres(
    left: ScalarValueView<'_>, right: ScalarValueView<'_>,
) -> Result<Option<Ordering>, FunctionError> {
    let (Some((ty, a)), Some((other, b))) = (bytes(left), bytes(right)) else {
        return Ok(None);
    };
    let oid = ty.oid();
    if oid != other.oid() {
        return Ok(None);
    }
    let order = match oid {
        Oid::JSONB => json::postgres::compare(postgres_utf8(a)?, postgres_utf8(b)?)
            .map_err(|_| FunctionError::InvalidText)?,
        Oid::INET | Oid::CIDR => {
            let key = |raw| Network::parse(postgres_utf8(raw)?, oid == Oid::CIDR)
                .map(values::array::network_key).ok_or(FunctionError::InvalidText);
            key(a)?.cmp(&key(b)?)
        }
        _ if ty.range_subtype().is_some() || oid.is_multirange() => {
            super::ranges::range_compare(ty, a, b)?
        }
        _ => {
            let Some(element) = oid.array_element().filter(|e| e.range_family().is_some()) else {
                return Ok(None);
            };
            // array_cmp supplies NULL placement, shape and lower-bound ties.
            let parse = |raw| Array::parse(postgres_utf8(raw)?, oid).ok_or(FunctionError::InvalidText);
            let element = element.sql_type();
            parse(a)?.compare_by(&parse(b)?, |x, y| {
                super::ranges::range_compare(&element, x.as_bytes(), y.as_bytes()).ok()
            }).ok_or(FunctionError::InvalidText)?
        }
    };
    Ok(Some(order))
}

/// Compare the stored field images without SQL coercion or collation.
/// Decoding the record framing removes any optional quoting while
/// preserving NULL fields and the original scale of numeric fields.
pub(crate) fn record_image(call: &FunctionCall<'_>) -> Result<ScalarValue, FunctionError> {
    let fields = |index| {
        let bytes = call.value(index)?.as_bytes()?.ok_or(FunctionError::TypeMismatch)?;
        values::record::parse(bytes).map_err(|_| FunctionError::InvalidText)
    };
    let equal = fields(0)? == fields(1)?;
    let positive = call.info.description.function_oid == sql_types::postgres::builtins::procedure::RECORD_IMAGE_EQ;
    Ok(ScalarValue::boolean(equal == positive))
}

pub(crate) fn integer_cmp(call: &FunctionCall<'_>) -> Result<ScalarValue, FunctionError> {
    let left = call.value(0)?.as_i64()?.ok_or(FunctionError::TypeMismatch)?;
    let right = call.value(1)?.as_i64()?.ok_or(FunctionError::TypeMismatch)?;
    Ok(ScalarValue::bigint(left.cmp(&right) as i64))
}

fn compare(call: &FunctionCall<'_>, operation: Comparison) -> Result<ScalarValue, FunctionError> {
    let left = call.view(0)?;
    let right = call.view(1)?;
    if let Some(order) = compare_postgres(left, right)? {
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
