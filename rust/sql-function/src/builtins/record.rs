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
use values::ScalarValue;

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
    for (value, ty) in values.into_iter().zip(types.iter()) {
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
