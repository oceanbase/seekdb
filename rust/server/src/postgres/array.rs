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

use super::{
    errors::{error, query_error},
    scalar::{self, Output, Scalar, ParameterInput},
    types::sized,
};
use bytes::{BufMut, BytesMut};
use pgwire::{api::results::FieldFormat, error::PgWireResult};
use sql_error::SqlState;
use sql_types::postgres::{Array, ArrayDimension, Oid, VisitError};
use values::ScalarValue;

pub(super) fn decode(
    bytes: &[u8],
    format: FieldFormat,
    element: &Scalar,
    input: &ParameterInput<'_>,
) -> PgWireResult<ScalarValue> {
    let array = match format {
        FieldFormat::Text => {
            element.check_input(format)?;
            let text = scalar::utf8(bytes)?;
            let mut elements = Vec::new();
            let dimensions = Array::visit_with(text, element.ty.oid().typdelim(), |item| {
                elements.push(
                    item.map(|raw| element.text_item(raw, input))
                        .transpose()?,
                );
                Ok(())
            })
            .map_err(|err| match err {
                VisitError::Syntax(e) => query_error(sql::array_input_error(text, e)),
                VisitError::Item { source, .. } => source,
            })?;
            Array {
                dimensions,
                elements,
            }
        }
        FieldFormat::Binary => receive(bytes, element, input)?,
    };
    Ok(ScalarValue::binary(array.to_string().into_bytes().into()))
}

fn receive(mut bytes: &[u8], element: &Scalar, input: &ParameterInput<'_>) -> PgWireResult<Array> {
    let invalid = || {
        error(
            SqlState::INVALID_BINARY_REPRESENTATION,
            "invalid binary array",
        )
    };
    let limit = || {
        error(
            SqlState::PROGRAM_LIMIT_EXCEEDED,
            "array dimensions exceed the maximum allowed",
        )
    };
    fn word(input: &mut &[u8]) -> PgWireResult<i32> {
        Ok(i32::from_be_bytes(scalar::take(input)?))
    }
    let ndim = usize::try_from(word(&mut bytes)?).map_err(|_| invalid())?;
    if ndim > Array::MAX_DIMENSIONS {
        return Err(limit());
    }
    if !matches!(word(&mut bytes)?, 0 | 1) {
        return Err(invalid());
    }
    let actual = word(&mut bytes)? as u32;
    let expected = element.ty.oid().0;
    if actual != expected && actual < 10000 && expected < 10000 {
        return Err(error(
            SqlState::DATATYPE_MISMATCH,
            format!("binary data has array element type {actual} instead of expected {expected}"),
        ));
    }
    let mut count = usize::from(ndim != 0);
    let mut dimensions = Vec::with_capacity(ndim);
    for _ in 0..ndim {
        let len = word(&mut bytes)?;
        let lower = word(&mut bytes)?;
        lower.checked_add(len).ok_or_else(limit)?;
        count = count
            .checked_mul(usize::try_from(len).map_err(|_| limit())?)
            .filter(|n| *n <= 134_217_727)
            .ok_or_else(limit)?;
        dimensions.push(ArrayDimension { lower, len });
    }
    element.check_input(FieldFormat::Binary)?;
    if count == 0 {
        dimensions.clear();
    }
    let mut elements = Vec::new();
    for _ in 0..count {
        let length = word(&mut bytes)?;
        elements.push(if length == -1 {
            None
        } else {
            let len = usize::try_from(length).map_err(|_| invalid())?;
            let raw = bytes.split_off(..len).ok_or_else(invalid)?;
            Some(element.storage(&element.read(raw, FieldFormat::Binary, input)?)?)
        });
    }
    if !bytes.is_empty() {
        return Err(invalid());
    }
    Ok(Array {
        dimensions,
        elements,
    })
}

pub(super) fn encode(
    text: &str,
    ty: Oid,
    element: &Scalar,
    format: FieldFormat,
    cx: &Output<'_>,
    out: &mut BytesMut,
) -> error::Result<()> {
    element.check_output(format)?;
    let cx = Output {
        column: None,
        ..*cx
    };
    let vector = ty.array_element().is_some() && !ty.is_true_array();
    if format == FieldFormat::Text {
        let delimiter = element.ty.oid().typdelim();
        if vector || (element.storage_is_text() && delimiter == ',') {
            out.put_slice(text.as_bytes());
            return Ok(());
        }
        let mut array = Array::parse(text, Oid::TEXT_ARRAY).ok_or_else(sql_error::invalid_row)?;
        if !element.storage_is_text() {
            let mut scratch = BytesMut::new();
            for item in array.elements.iter_mut().flatten() {
                scratch.clear();
                element.write_item(item, format, &cx, &mut scratch)?;
                item.clear();
                item.push_str(std::str::from_utf8(&scratch)?);
            }
        }
        return array
            .write_with(delimiter, out)
            .map_err(|_| sql_error::invalid_row());
    }
    let start = out.len();
    out.put_bytes(0, 12);
    let mut has_nulls = false;
    let write = |item: Option<&str>| {
        if out.len() == start + 12 {
            out.put_bytes(0, 8);
        }
        if let Some(raw) = item {
            sized(out, |out| element.write_item(raw, format, &cx, out))
        } else {
            has_nulls = true;
            out.put_i32(-1);
            Ok(())
        }
    };
    let dimensions = Array::visit_storage(text, ty, write).map_err(|err| match err {
        VisitError::Syntax(_) => sql_error::invalid_row(),
        VisitError::Item { source, .. } => source,
    })?;
    let extra = dimensions.len().saturating_sub(1) * 8;
    if extra != 0 {
        let end = out.len();
        out.put_bytes(0, extra);
        out.copy_within(start + 20..end, start + 20 + extra);
    }
    let mut header = &mut out[start..];
    header.put_i32(dimensions.len() as i32);
    header.put_i32(i32::from(has_nulls));
    header.put_u32(element.ty.oid().0);
    for dim in dimensions {
        header.put_i32(dim.len);
        header.put_i32(dim.lower);
    }
    Ok(())
}
