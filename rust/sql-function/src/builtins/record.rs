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

use crate::{FunctionCall, FunctionContext, FunctionError};
use sql_types::{Oid, SqlType};
use std::cmp::Ordering;
use values::{record::FieldDescriptor, ScalarValue};

pub(super) fn field_text(bytes: &[u8]) -> Result<String, FunctionError> {
    charset::decode_utf8(bytes)
        .map(str::to_owned)
        .map_err(|_| FunctionError::InvalidText)
}

pub fn record_mismatch<'a, E>(
    left: impl ExactSizeIterator<Item = &'a SqlType>,
    right: impl ExactSizeIterator<Item = &'a SqlType>,
    label: &impl Fn(Oid) -> Result<String, E>,
) -> Result<Option<sql_error::Diagnostic>, E> {
    let mismatch = |message| {
        Some(sql_error::Diagnostic::error(
            sql_error::SqlState::DATATYPE_MISMATCH,
            message,
        ))
    };
    if left.len() != right.len() {
        return Ok(mismatch(
            "cannot compare record types with different numbers of columns".to_string(),
        ));
    }
    for (i, (lhs, rhs)) in left.zip(right).enumerate() {
        if let (Some(a), Some(b)) = (lhs.record_fields(), rhs.record_fields()) {
            fn field(entry: &(String, SqlType)) -> &SqlType {
                &entry.1
            }
            if let Some(error) = record_mismatch(a.iter().map(field), b.iter().map(field), label)? {
                return Ok(Some(error));
            }
        } else if lhs.oid() != rhs.oid() {
            return Ok(mismatch(format!(
                "cannot compare dissimilar column types {} and {} at record column {}",
                label(lhs.oid())?,
                label(rhs.oid())?,
                i + 1
            )));
        }
    }
    Ok(None)
}

/// Decode a selected field with its concrete declaration. A zero-column
/// record still needs its descriptor to distinguish it from plain text.
pub fn record_field_input(raw: String, ty: &SqlType) -> Result<ScalarValue, FunctionError> {
    use super::cast::{postgres_input, text};
    let ty = ty.base_type();
    if ty.record_element().is_some() || ty.oid() == Oid::RECORD_ARRAY {
        return Ok(text(raw));
    }
    if ty.is_composite() || ty.oid() == Oid::RECORD {
        values::record::parse(raw.as_bytes()).map_err(|_| FunctionError::InvalidText)?;
        return Ok(if ty.record_fields().is_some() {
            ScalarValue::record(raw.into_bytes().into(), ty.clone())
        } else {
            text(raw)
        });
    }
    if let Some(value) = values::record::enum_field(ty, &raw).map_err(|_| FunctionError::InvalidText)? {
        return Ok(value);
    }
    match ty.builtin() {
        Some(target) => postgres_input(raw, target, ty.typmod()),
        None => Ok(text(raw)),
    }
}

// A version check belongs to the field that is actually compared.
// Earlier unequal fields and NULL pairs can settle the result first.
struct ComparisonLayouts<'a> {
    left: &'a [FieldDescriptor],
    right: &'a [FieldDescriptor],
    path: Vec<usize>,
}

impl ComparisonLayouts<'_> {
    fn anonymous(
        &mut self, left: &[u8], right: &[u8], ty: &SqlType, other: &SqlType,
    ) -> Result<Ordering, FunctionError> {
        let fields = ty.record_fields().ok_or(FunctionError::TypeMismatch)?;
        let others = other.record_fields().ok_or(FunctionError::TypeMismatch)?;
        self.compare(left, right, fields.iter().map(|(_, ty)| ty), Some(others))
    }

    fn compare<'a>(
        &mut self,
        left: &[u8],
        right: &[u8],
        types: impl ExactSizeIterator<Item = &'a SqlType>,
        others: Option<&[(String, SqlType)]>,
    ) -> Result<Ordering, FunctionError> {
        let fields = |bytes: &[u8], width: usize| {
            if width == 0 && bytes == b"()" {
                return Ok(Vec::new());
            }
            let row = values::record::parse(bytes)?;
            if row.len() != width {
                return Err(FunctionError::InvalidText);
            }
            Ok(row)
        };
        let left = fields(left, types.len())?;
        let right = fields(right, others.map_or(types.len(), <[_]>::len))?;
        let same_width = left.len() == right.len();
        let tracked = !self.left.is_empty() || !self.right.is_empty();
        for (i, ((a, b), ty)) in left.into_iter().zip(right).zip(types).enumerate() {
            let other = others.map_or(ty, |fields| &fields[i].1);
            if ty.oid() != other.oid() {
                return Err(FunctionError::TypeMismatch);
            }
            let (a, b) = match (a, b) {
                (Some(a), Some(b)) => (a, b),
                (None, None) => continue,
                (None, Some(_)) => return Ok(Ordering::Greater),
                (Some(_), None) => return Ok(Ordering::Less),
            };
            if tracked {
                self.path.push(i);
            }
            let order = if ty.record_fields().is_some() {
                self.anonymous(&a, &b, ty, other)?
            } else if ty.oid() == Oid::JSONB {
                json::postgres::compare(&field_text(&a)?, &field_text(&b)?)
                    .map_err(|_| FunctionError::InvalidText)?
            } else {
                let base = ty.base_type();
                if tracked && (base.is_composite() || base.record_element().is_some() || base.oid() == Oid::RECORD_ARRAY)
                    && self.left.iter().chain(self.right).any(|field| {
                        field.version_mismatch && field.path.starts_with(&self.path)
                    })
                {
                    return Err(values::Error::DatumVersionMismatch.into());
                }
                let decode = |raw| record_field_input(String::from_utf8(raw).map_err(|_| FunctionError::InvalidText)?, ty);
                decode(a)?.view(ty)?.compare(decode(b)?.view(ty)?)?
            };
            if tracked {
                self.path.pop();
            }
            if !order.is_eq() {
                return Ok(order);
            }
        }
        if !same_width {
            return Err(FunctionError::TypeMismatch);
        }
        Ok(Ordering::Equal)
    }
}

pub fn record_order<'a>(
    left: &[u8],
    right: &[u8],
    types: impl ExactSizeIterator<Item = &'a SqlType>,
    lhs: &[FieldDescriptor],
    rhs: &[FieldDescriptor],
) -> Result<Ordering, FunctionError> {
    FieldDescriptor::check_row(lhs)?;
    FieldDescriptor::check_row(rhs)?;
    ComparisonLayouts { left: lhs, right: rhs, path: Vec::new() }.compare(left, right, types, None)
}

pub(super) fn element_order(
    (a, ty, left): (&str, &SqlType, &[FieldDescriptor]),
    (b, other, right): (&str, &SqlType, &[FieldDescriptor]),
) -> Result<Ordering, FunctionError> {
    FieldDescriptor::check_row(left)?;
    FieldDescriptor::check_row(right)?;
    ComparisonLayouts { left, right, path: Vec::new() }
        .anonymous(a.as_bytes(), b.as_bytes(), ty, other)
        .map_err(|error| match error {
            FunctionError::TypeMismatch => FunctionError::Function(Box::new(sql_error::Diagnostic::error(
                sql_error::SqlState::DATATYPE_MISMATCH,
                "cannot compare record arrays with incompatible element types",
            ))),
            other => other,
        })
}

/// Equality can stop on a shape mismatch. Ordering compares the row-major
/// contents first and only expands records reached by the comparison.
pub fn record_array_order(
    left: (&ScalarValue, &[SqlType]), right: (&ScalarValue, &[SqlType]), equality: bool,
) -> Result<Ordering, FunctionError> {
    let array = |(value, types): (&ScalarValue, &[SqlType])| {
        let bytes = value.as_bytes()?.ok_or(FunctionError::InvalidText)?;
        let text = std::str::from_utf8(bytes).map_err(|_| FunctionError::InvalidText)?;
        sql_types::postgres::Array::parse(text, Oid::TEXT_ARRAY)
            .filter(|a| a.elements.len() == types.len()).ok_or(FunctionError::InvalidText)
    };
    let a = array(left)?;
    let b = array(right)?;
    if equality && a.dimensions != b.dimensions {
        return Ok(a.shape_order(&b));
    }
    for (i, (x, y)) in a.elements.iter().zip(&b.elements).enumerate() {
        let order = match (x, y) {
            (Some(x), Some(y)) => element_order(
                (x, &left.1[i], &FieldDescriptor::select(left.0.nested_records(), &[i])),
                (y, &right.1[i], &FieldDescriptor::select(right.0.nested_records(), &[i])),
            )?,
            (None, None) => Ordering::Equal,
            (Some(_), None) => Ordering::Less,
            (None, Some(_)) => Ordering::Greater,
        };
        if !order.is_eq() { return Ok(order); }
    }
    Ok(a.shape_order(&b))
}

pub(crate) fn record_send(call: &FunctionCall<'_>) -> Result<ScalarValue, FunctionError> {
    let value = call.value(0)?;
    value.check_record_output()?;
    let bytes = value
        .as_bytes()?
        .ok_or(FunctionError::TypeMismatch)?;
    let mut output = Vec::new();
    encode(
        call.context(),
        call.argument_type(0)?.base_type(),
        bytes,
        &mut output,
        0,
    )?;
    Ok(ScalarValue::binary(output.into()))
}

fn encode(
    context: &FunctionContext<'_>,
    ty: &SqlType,
    bytes: &[u8],
    output: &mut Vec<u8>,
    depth: usize,
) -> Result<(), FunctionError> {
    if depth >= 64 {
        return Err(FunctionError::ProgramLimit);
    }
    let types = match ty.record_fields() {
        Some(fields) => fields.iter().map(|(_, ty)| ty.clone()).collect(),
        None => context.services.composite_types(ty.oid())?,
    };
    let values = if types.is_empty() && bytes == b"()" {
        Vec::new()
    } else {
        values::record::parse(bytes)?
    };
    if values.len() != types.len() {
        return Err(FunctionError::InvalidRow);
    }
    let count = i32::try_from(types.len()).map_err(|_| FunctionError::ProgramLimit)?;
    output.extend_from_slice(&count.to_be_bytes());
    for (value, ty) in values.into_iter().zip(types) {
        output.extend_from_slice(&ty.oid().0.to_be_bytes());
        let offset = output.len();
        output.extend_from_slice(&(-1i32).to_be_bytes());
        let Some(bytes) = value else { continue };
        let ty = ty.base_type();
        if ty.is_composite() || ty.record_fields().is_some() {
            encode(context, ty, &bytes, output, depth + 1)?;
        } else {
            field(context, ty, bytes, output)?;
        }
        let len =
            i32::try_from(output.len() - offset - 4).map_err(|_| FunctionError::ProgramLimit)?;
        output[offset..offset + 4].copy_from_slice(&len.to_be_bytes());
    }
    Ok(())
}

fn field(
    context: &FunctionContext<'_>,
    ty: &SqlType,
    bytes: Vec<u8>,
    output: &mut Vec<u8>,
) -> Result<(), FunctionError> {
    let oid = ty.oid();
    if matches!(
        oid,
        Oid::TEXT | Oid::VARCHAR | Oid::BPCHAR | Oid::NAME | Oid::JSON | Oid::XML
    ) || ty.is_named_enum()
    {
        output.extend(bytes);
        return Ok(());
    }
    let text = field_text(&bytes)?;
    let value = crate::conversion::input_value(Some(context), text, ty)?;
    let integer = || value.as_i64()?.ok_or(FunctionError::InvalidText);
    let float = || value.as_float()?.ok_or(FunctionError::InvalidText);
    match oid {
        Oid::BOOL => output.push(u8::from(integer()? != 0)),
        Oid::INT2 => output.extend_from_slice(&(integer()? as i16).to_be_bytes()),
        Oid::INT4 | Oid::OID => output.extend_from_slice(&(integer()? as i32).to_be_bytes()),
        Oid::INT8 => output.extend_from_slice(&integer()?.to_be_bytes()),
        Oid::FLOAT4 => output.extend_from_slice(&(float()? as f32).to_be_bytes()),
        Oid::FLOAT8 => output.extend_from_slice(&float()?.to_be_bytes()),
        Oid::BYTEA | Oid::UUID => {
            output.extend_from_slice(value.as_bytes()?.ok_or(FunctionError::InvalidText)?)
        }
        _ => {
            return Err(FunctionError::Function(Box::new(
                sql_error::Diagnostic::error(
                    sql_error::SqlState::FEATURE_NOT_SUPPORTED,
                    format!(
                        "binary output for type {} is not supported",
                        oid.display_name()
                    ),
                ),
            )))
        }
    }
    Ok(())
}
