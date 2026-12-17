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

//! PostgreSQL array parameters and result fields. The engine stores canonical text.
use std::fmt::Write;

use bytes::{BufMut, BytesMut};
use fallible_iterator::FallibleIterator;
use pgwire::error::PgWireResult;
use pgwire::types::{format::FormatOptions, ToSqlText};
use postgres_types::{to_sql_checked, IsNull, ToSql, Type};
use sql_error::SqlState;
use sql_types::postgres::{Array, FloatText, Oid, TupleId, Uuid};
use values::ScalarValue;

use super::catalog_value::SystemId;
use super::errors::error;

pub(super) fn binary_parameter(ty: Oid, bytes: &[u8]) -> PgWireResult<ScalarValue> {
    let invalid = || {
        error(
            SqlState::INVALID_BINARY_REPRESENTATION,
            "invalid binary array",
        )
    };
    let input = postgres_protocol::types::array_from_sql(bytes).map_err(|_| invalid())?;
    let element = ty.array_element().ok_or_else(invalid)?;
    if element.0 != input.element_type() {
        return Err(invalid());
    }
    let mut dimensions = input.dimensions();
    let dim = dimensions.next().map_err(|_| invalid())?;
    if dimensions.next().map_err(|_| invalid())?.is_some() {
        return Err(error(
            SqlState::FEATURE_NOT_SUPPORTED,
            "multidimensional arrays are not supported",
        ));
    }

    // Size from bytes actually received, never from a declared element count.
    let mut text = String::with_capacity(bytes.len().min(4096));
    if let Some(dim) = dim {
        let end = dim.lower_bound.checked_add(dim.len).ok_or_else(invalid)?;
        if dim.lower_bound != 1 && dim.len > 0 {
            write!(text, "[{}:{}]=", dim.lower_bound, end - 1).unwrap();
        }
    }
    text.push('{');
    let mut values = input.values();
    let mut scratch = String::new();
    let mut first = true;
    while let Some(item) = values.next().map_err(|_| invalid())? {
        if !first {
            text.push(',');
        }
        first = false;
        let value = match item {
            Some(raw) => Some(decode_element(element, raw, &mut scratch).ok_or_else(invalid)?),
            None => None,
        };
        Array::write_element(&mut text, value).unwrap();
    }
    text.push('}');
    Ok(ScalarValue::binary(text.into_bytes().into()))
}

fn decode_element<'a>(element: Oid, raw: &'a [u8], scratch: &'a mut String) -> Option<&'a str> {
    scratch.clear();
    match element {
        Oid::TEXT | Oid::NAME if !raw.contains(&0) => return std::str::from_utf8(raw).ok(),
        Oid::CHAR if raw == [0] => return Some(""),
        Oid::CHAR if raw.len() == 1 => return std::str::from_utf8(raw).ok(),
        Oid::UUID => write!(scratch, "{}", Uuid::from_slice(raw).ok()?),
        Oid::TID => write!(
            scratch,
            "{}",
            TupleId::unpack(SystemId::decode(&Type::TID, raw, true)?)?
        ),
        Oid::FLOAT4 => write!(
            scratch,
            "{}",
            FloatText(f32::from_be_bytes(raw.try_into().ok()?))
        ),
        Oid::FLOAT8 => write!(
            scratch,
            "{}",
            FloatText(f64::from_be_bytes(raw.try_into().ok()?))
        ),
        Oid::INT2 => write!(scratch, "{}", i16::from_be_bytes(raw.try_into().ok()?)),
        Oid::INT4 => write!(scratch, "{}", i32::from_be_bytes(raw.try_into().ok()?)),
        Oid::INT8 => write!(scratch, "{}", i64::from_be_bytes(raw.try_into().ok()?)),
        Oid::OID | Oid::REGCLASS => write!(scratch, "{}", u32::from_be_bytes(raw.try_into().ok()?)),
        _ => return None,
    }
    .ok()?;
    Some(scratch)
}

#[derive(Debug)]
pub(super) struct ArrayField<'a> {
    pub ty: Oid,
    pub text: &'a str,
}

type Encoded = Result<IsNull, Box<dyn std::error::Error + Sync + Send>>;

impl ToSql for ArrayField<'_> {
    fn to_sql(&self, _: &Type, out: &mut BytesMut) -> Encoded {
        let element = self.ty.array_element().ok_or("expected array type")?;
        // Reserve the header, then fill in dimensions and nulls after one pass.
        let start = out.len();
        out.put_i32(0);
        out.put_i32(0);
        out.put_u32(element.0);
        let mut count = 0i32;
        let mut has_nulls = false;
        let lower = Array::visit(self.text, self.ty, |item| {
            if count == 0 {
                out.put_bytes(0, 8);
            }
            count = count.checked_add(1)?;
            match item {
                Some(value) => encode_element(element, value, out)?,
                None => {
                    has_nulls = true;
                    out.put_i32(-1);
                }
            }
            Some(())
        })
        .ok_or("invalid array value")?;
        if count != 0 {
            let mut header = &mut out[start..start + 20];
            header.put_i32(1);
            header.put_i32(i32::from(has_nulls));
            header.put_u32(element.0);
            header.put_i32(count);
            header.put_i32(lower);
        }
        Ok(IsNull::No)
    }

    fn accepts(ty: &Type) -> bool {
        Oid(ty.oid()).array_element().is_some()
    }

    to_sql_checked!();
}

fn encode_element(element: Oid, value: &str, out: &mut BytesMut) -> Option<()> {
    match element {
        Oid::FLOAT4 => {
            out.put_i32(4);
            out.put_f32(value.parse().ok()?);
        }
        Oid::FLOAT8 => {
            out.put_i32(8);
            out.put_f64(value.parse().ok()?);
        }
        Oid::INT2 => {
            out.put_i32(2);
            out.put_i16(value.parse().ok()?);
        }
        Oid::INT4 => {
            out.put_i32(4);
            out.put_i32(value.parse().ok()?);
        }
        Oid::INT8 => {
            out.put_i32(8);
            out.put_i64(value.parse().ok()?);
        }
        Oid::TID => {
            let id = TupleId::parse(value)?;
            out.put_i32(6);
            out.put_slice(&id.packed().to_be_bytes()[2..]);
        }
        Oid::UUID => {
            let id = sql_types::postgres::parse_uuid(value.as_bytes())?;
            out.put_i32(16);
            out.put_slice(id.as_bytes());
        }
        Oid::OID | Oid::REGCLASS => {
            out.put_i32(4);
            out.put_u32(value.parse().ok()?);
        }
        Oid::CHAR if value.len() <= 1 => {
            out.put_i32(1);
            out.put_u8(value.as_bytes().first().copied().unwrap_or(0));
        }
        Oid::TEXT | Oid::NAME => {
            out.put_i32(value.len().try_into().ok()?);
            out.put_slice(value.as_bytes());
        }
        _ => return None,
    }
    Some(())
}

impl ToSqlText for ArrayField<'_> {
    fn to_sql_text(&self, _: &Type, out: &mut BytesMut, _: &FormatOptions) -> Encoded {
        // A complete array must not be quoted again as an individual string.
        out.put_slice(self.text.as_bytes());
        Ok(IsNull::No)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn empty_binary_array_has_no_dimension_or_element_data() {
        let bytes = b"\0\0\0\0\0\0\0\0\0\0\0\x17";
        let value = binary_parameter(Oid::INT4_ARRAY, bytes).unwrap();
        assert_eq!(value.as_bytes().unwrap(), Some(&b"{}"[..]));
        let mut out = BytesMut::new();
        ArrayField {
            ty: Oid::INT4_ARRAY,
            text: "{}",
        }
        .to_sql(&Type::INT4_ARRAY, &mut out)
        .unwrap();
        assert_eq!(out.as_ref(), bytes);
    }

    #[test]
    fn reject_mismatched_element_type_truncation_and_trailing_data() {
        // One int4 with value 42 and a lower bound of zero.
        let bytes = [1i32, 0, 23, 1, 0, 4, 42].map(i32::to_be_bytes).concat();
        let value = binary_parameter(Oid::INT4_ARRAY, &bytes).unwrap();
        assert_eq!(value.as_bytes().unwrap(), Some(&b"[0:0]={42}"[..]));
        assert!(binary_parameter(Oid::INT8_ARRAY, &bytes).is_err());
        for n in 0..bytes.len() {
            assert!(binary_parameter(Oid::INT4_ARRAY, &bytes[..n]).is_err());
        }
        let mut extra = bytes;
        extra.push(0);
        assert!(binary_parameter(Oid::INT4_ARRAY, &extra).is_err());
    }
}
