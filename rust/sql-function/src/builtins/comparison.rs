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

fn field_image(bytes: Vec<u8>, ty: &sql_types::SqlType) -> Result<Vec<u8>, FunctionError> {
    if ty.is_composite() || ty.record_fields().is_some() || ty.oid() == Oid::RECORD {
        let fields = values::record::parse(&bytes)?;
        let mut image = vec![b'('];
        for (index, field) in fields.into_iter().enumerate() {
            if index > 0 {
                image.push(b',');
            }
            if let Some(field) = field {
                values::record::append(&mut image, &field);
            }
        }
        image.push(b')');
        return Ok(image);
    }
    let text = super::record::field_text(&bytes)?;
    if ty.record_element().is_some() || ty.oid().array_element().is_some() {
        let array = sql_types::postgres::Array::parse(
            &text,
            if ty.record_element().is_some() {
                Oid::TEXT_ARRAY
            } else {
                ty.oid()
            },
        )
        .ok_or(FunctionError::InvalidText)?;
        let mut image = Vec::new();
        image.extend_from_slice(&(array.dimensions.len() as u32).to_ne_bytes());
        for dim in array.dimensions {
            image.extend_from_slice(&dim.len.to_ne_bytes());
            image.extend_from_slice(&dim.lower.to_ne_bytes());
        }
        for element in array.elements {
            image.push(u8::from(element.is_some()));
            if let Some(element) = element {
                let bytes = element.as_bytes();
                match ty.oid().array_element() {
                    Some(Oid::INT2) => image.extend_from_slice(
                        &element
                            .parse::<i16>()
                            .map_err(|_| FunctionError::InvalidText)?
                            .to_ne_bytes(),
                    ),
                    Some(Oid::INT4) => image.extend_from_slice(
                        &element
                            .parse::<i32>()
                            .map_err(|_| FunctionError::InvalidText)?
                            .to_ne_bytes(),
                    ),
                    Some(Oid::INT8) => image.extend_from_slice(
                        &element
                            .parse::<i64>()
                            .map_err(|_| FunctionError::InvalidText)?
                            .to_ne_bytes(),
                    ),
                    _ => {
                        image.extend_from_slice(&(bytes.len() as u32).to_ne_bytes());
                        image.extend_from_slice(bytes);
                    }
                }
            }
        }
        return Ok(image);
    }
    Ok(crate::conversion::input_value(None, text, ty)?
        .into_bytes()?
        .to_vec())
}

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
        let ty = ty.base_type();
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
            (Some(a), Some(b))
                if matches!(ty.oid(), Oid::BYTEA | Oid::UUID | Oid::RECORD)
                    || ty.oid().array_element().is_some()
                    || ty.record_element().is_some()
                    || ty.is_composite()
                    || ty.record_fields().is_some() =>
            {
                field_image(a, ty)?.cmp(&field_image(b, ty)?)
            }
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
        Some(Oid::C_COLLATION | Oid::POSIX_COLLATION | Oid::DEFAULT_COLLATION | Oid::UNICODE_FAST_COLLATION) => {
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
