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

// All integer overloads use the same lossless signed payload, including
// mixed-width comparisons. The catalog fixes the operand types at bind time.
#[inline]
fn integer_order(a: &ScalarValue, b: &ScalarValue) -> Result<std::cmp::Ordering, FunctionError> {
    let Ok(Some(left)) = a.as_i64() else { return Err(FunctionError::TypeMismatch) };
    let Ok(Some(right)) = b.as_i64() else { return Err(FunctionError::TypeMismatch) };
    Ok(left.cmp(&right))
}

pub(crate) fn integer_cmp(call: &FunctionCall<'_>) -> Result<ScalarValue, FunctionError> {
    let [a, b] = call.arguments() else { return Err(FunctionError::InvalidProgram) };
    Ok(ScalarValue::bigint(integer_order(a, b)? as i64))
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
    ($($name:ident, $integer:ident => $operation:ident),+ $(,)?) => {
        $(
            pub(crate) fn $name(call: &FunctionCall<'_>) -> Result<ScalarValue, FunctionError> {
                compare(call, Comparison::$operation)
            }
            #[inline(always)]
            pub(crate) fn $integer(
                info: &crate::FunctionInfo,
                a: &ScalarValue,
                b: &ScalarValue,
            ) -> Result<ScalarValue, FunctionError> {
                if info.input_collation().is_some() {
                    return Err(FunctionError::TypeMismatch);
                }
                Ok(ScalarValue::boolean(Comparison::$operation.test(integer_order(a, b)?)))
            }
        )+
    };
}

comparisons!(
    eq, integer_eq => Eq,
    ne, integer_ne => Ne,
    lt, integer_lt => Lt,
    le, integer_le => Le,
    gt, integer_gt => Gt,
    ge, integer_ge => Ge,
);
