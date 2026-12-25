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
use sql_types::postgres::{time::Time, DateStyle, Array, ArrayDimension, FloatText, Oid, TupleId, Uuid};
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
    let mut dimensions = Vec::new();
    let mut dims = input.dimensions();
    let mut count = 1usize;
    while let Some(d) = dims.next().map_err(|_| invalid())? {
        if dimensions.len() >= Array::MAX_DIMENSIONS || d.len < 0 { return Err(invalid()); }
        d.lower_bound.checked_add(d.len).ok_or_else(invalid)?;
        count = count.checked_mul(d.len as usize).ok_or_else(invalid)?;
        dimensions.push(ArrayDimension { lower: d.lower_bound, len: d.len });
    }

    // Never reserve memory based on an untrusted dimension length.
    let mut elements = Vec::new();
    let mut values = input.values();
    let mut scratch = String::new();
    while let Some(item) = values.next().map_err(|_| invalid())? {
        elements.push(match item {
            Some(raw) if element == Oid::DATE => {
                Some(super::types::binary_date(raw)?.text(DateStyle::Iso))
            }
            Some(raw) if matches!(element, Oid::TIMESTAMP | Oid::TIMESTAMPTZ) => {
                let micros = super::types::binary_timestamp(raw)?;
                Some(values::array::timestamp_text(micros).ok_or_else(invalid)?)
            }
            Some(raw) => Some(decode_element(element, raw, &mut scratch).ok_or_else(invalid)?.to_owned()),
            None => None,
        });
    }
    if dimensions.is_empty() { count = 0; }
    if count != elements.len() { return Err(invalid()); }
    if count == 0 { dimensions.clear(); }
    let text = Array { dimensions, elements }.to_string();
    Ok(ScalarValue::binary(text.into_bytes().into()))
}

fn decode_element<'a>(element: Oid, raw: &'a [u8], scratch: &'a mut String) -> Option<&'a str> {
    scratch.clear();
    match element {
        Oid::TEXT | Oid::NAME if !raw.contains(&0) => return std::str::from_utf8(raw).ok(),
        Oid::BOOL if matches!(raw, [0] | [1]) => {
            return Some(sql_types::postgres::boolean_output(raw[0] != 0));
        }
        Oid::NUMERIC => {
            *scratch = super::numeric::Numeric::decode(raw)?;
            return Some(scratch);
        }
        Oid::CHAR if raw == [0] => return Some(""),
        Oid::CHAR if raw.len() == 1 => return std::str::from_utf8(raw).ok(),
        Oid::BYTEA => {
            *scratch = sql_types::postgres::bytea_output(raw, false);
            return Some(scratch);
        }
        Oid::TIME => {
            let micros = i64::from_be_bytes(raw.try_into().ok()?);
            if !(0..=86_400_000_000).contains(&micros) { return None; }
            write!(scratch, "{}", Time { micros, east: None })
        }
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
        Oid::OID | Oid::REGCLASS | Oid::REGTYPE => write!(scratch, "{}", u32::from_be_bytes(raw.try_into().ok()?)),
        _ => return None,
    }
    .ok()?;
    Some(scratch)
}

#[derive(Debug)]
pub(super) struct ArrayField<'a> {
    pub ty: Oid,
    pub enum_element: Option<Oid>,
    pub text: &'a str,
}

type Encoded = Result<IsNull, Box<dyn std::error::Error + Sync + Send>>;

impl ToSql for ArrayField<'_> {
    fn to_sql(&self, _: &Type, out: &mut BytesMut) -> Encoded {
        let element = self.enum_element.or_else(|| self.ty.array_element()).ok_or("expected array type")?;
        let syntax = if self.enum_element.is_some() { Oid::TEXT_ARRAY } else { self.ty };
        // Reserve the header, then fill in dimensions and nulls after one pass.
        let start = out.len();
        out.put_i32(0);
        out.put_i32(0);
        out.put_u32(element.0);
        let mut count = 0i32;
        let mut has_nulls = false;
        let dimensions = Array::visit(self.text, syntax, |item| {
            if count == 0 {
                out.put_bytes(0, 8);
            }
            count = count.checked_add(1)?;
            match item {
                Some(value) => encode_element(if self.enum_element.is_some() { Oid::TEXT } else { element }, value, out)?,
                None => {
                    has_nulls = true;
                    out.put_i32(-1);
                }
            }
            Some(())
        })
        .ok_or("invalid array value")?;
        if count != 0 {
            // The common one-dimensional case already reserved its header.
            let extra = (dimensions.len() - 1) * 8;
            if extra > 0 {
                let end = out.len();
                out.put_bytes(0, extra);
                out.copy_within(start + 20..end, start + 20 + extra);
            }
            let mut header = &mut out[start..start + 20 + extra];
            header.put_i32(dimensions.len() as i32);
            header.put_i32(i32::from(has_nulls));
            header.put_u32(element.0);
            for dim in dimensions {
                header.put_i32(dim.len);
                header.put_i32(dim.lower);
            }
        }
        Ok(IsNull::No)
    }

    fn accepts(ty: &Type) -> bool {
        Oid(ty.oid()).array_element().is_some()
            || matches!(ty.kind(), postgres_types::Kind::Array(elem)
                if matches!(elem.kind(), postgres_types::Kind::Enum(_)))
    }

    to_sql_checked!();
}

fn encode_element(element: Oid, value: &str, out: &mut BytesMut) -> Option<()> {
    match element {
        Oid::BOOL => {
            out.put_i32(1);
            out.put_u8(u8::from(sql_types::postgres::parse_boolean(value)?));
        }
        Oid::NUMERIC => {
            let start = out.len();
            out.put_i32(0);
            super::numeric::Numeric(value.to_owned()).to_sql(&Type::NUMERIC, out).ok()?;
            let len = i32::try_from(out.len() - start - 4).ok()?;
            out[start..start + 4].copy_from_slice(&len.to_be_bytes());
        }
        Oid::FLOAT4 => {
            out.put_i32(4);
            out.put_f32(value.parse().ok()?);
        }
        Oid::FLOAT8 => {
            out.put_i32(8);
            out.put_f64(value.parse().ok()?);
        }
        Oid::DATE => {
            out.put_i32(4);
            out.put_i32(values::array::date_value(value)?.wire_days());
        }
        Oid::TIMESTAMP | Oid::TIMESTAMPTZ => {
            out.put_i32(8);
            out.put_i64(values::array::timestamp_micros(value)?);
        }
        Oid::TIME => {
            out.put_i32(8);
            out.put_i64(values::array::time_micros(value)?);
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
        Oid::BYTEA => {
            let datum = sql::postgres_input(value.to_owned(), Oid::BYTEA, -1).ok()?;
            let bytes = datum.as_bytes().ok()??;
            out.put_i32(bytes.len().try_into().ok()?);
            out.put_slice(bytes);
        }
        Oid::UUID => {
            let id = sql_types::postgres::parse_uuid(value.as_bytes())?;
            out.put_i32(16);
            out.put_slice(id.as_bytes());
        }
        Oid::OID | Oid::REGCLASS | Oid::REGTYPE => {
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
    fn to_sql_text(&self, _: &Type, out: &mut BytesMut, options: &FormatOptions) -> Encoded {
        if self.ty == Oid::BYTEA_ARRAY && options.bytea_output == "escape" {
            let mut array = Array::parse(self.text, self.ty).ok_or("invalid bytea array")?;
            for item in array.elements.iter_mut().flatten() {
                let datum = sql::postgres_input(std::mem::take(item), Oid::BYTEA, -1)
                    .map_err(|_| "invalid bytea element")?;
                let bytes = datum.as_bytes().map_err(|_| "invalid bytea value")?.ok_or("null bytea element")?;
                *item = sql_types::postgres::bytea_output(bytes, true);
            }
            out.put_slice(array.to_string().as_bytes());
            return Ok(IsNull::No);
        }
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
            enum_element: None,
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
