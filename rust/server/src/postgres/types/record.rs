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

//! PostgreSQL composite output. The parent declaration supplies the field
//! order and identities. Child payloads use the ordinary scalar encoders.

use super::{encode_value, wire_type, DataRowEncoder, LogicalType, PgWireResult, Type};
use bytes::{BufMut, BytesMut};
use pgwire::types::{format::FormatOptions, ToSqlText};
use postgres_types::{to_sql_checked, IsNull, Kind, ToSql};
use std::error::Error;
use values::RecordView;

/// Validate nested schemas even for a zero-row result. Bound recursion before
/// invoking the per-value codecs, including nested text quoting.
pub(super) fn output_type(ty: &LogicalType, depth: usize) -> error::Result<(Type, i16)> {
    if let Some(builtin) = ty.builtin() {
        return Ok((wire_type(builtin)?, builtin.len_bytes()));
    }
    if let Some(fields) = ty.fields() {
        if depth >= 32 || fields.len() > i32::MAX as usize {
            return Err(sql_error::unsupported());
        }
        for field in fields {
            output_type(&field.logical_type, depth + 1)?;
        }
        return Ok((Type::RECORD, -1));
    }
    if ty.enum_members().is_some() {
        // RowDescription transmits the database-local OID and length only.
        // No type/namespace name or label dictionary travels in this message.
        let pg = Type::new(
            String::new(),
            ty.oid().0,
            Kind::Enum(Vec::new()),
            String::new(),
        );
        return Ok((pg, 4));
    }
    Err(sql_error::unsupported())
}

pub(super) trait FieldWriter {
    fn encode_field<T: ToSql + ToSqlText>(&mut self, value: &T) -> PgWireResult<()>;
}

impl FieldWriter for DataRowEncoder {
    fn encode_field<T: ToSql + ToSqlText>(&mut self, value: &T) -> PgWireResult<()> {
        DataRowEncoder::encode_field(self, value)
    }
}

/// A composite writes its own length and null markers around each payload.
struct Payload<'a> {
    ty: Type,
    bytes: &'a mut BytesMut,
    text: Option<&'a FormatOptions>,
}

impl FieldWriter for Payload<'_> {
    fn encode_field<T: ToSql + ToSqlText>(&mut self, value: &T) -> PgWireResult<()> {
        if let Some(options) = self.text {
            value.to_sql_text(&self.ty, self.bytes, options)?;
        } else {
            value.to_sql(&self.ty, self.bytes)?;
        }
        Ok(())
    }
}

#[derive(Debug)]
pub(super) struct Record<'a> {
    pub(super) declaration: &'a LogicalType,
    pub(super) value: RecordView<'a>,
}

type Encoded = Result<IsNull, Box<dyn Error + Send + Sync>>;

impl Record<'_> {
    fn write(&self, out: &mut BytesMut, text: Option<&FormatOptions>) -> Encoded {
        let fields = self.declaration.fields().ok_or("missing record schema")?;
        if fields.len() != self.value.len() {
            return Err("inconsistent record width".into());
        }
        if text.is_some() {
            out.put_u8(b'(');
        } else {
            out.put_i32(fields.len().try_into()?);
        }
        let mut scratch = BytesMut::new();
        for (index, field) in fields.iter().enumerate() {
            let ty = &field.logical_type;
            let value = self.value.get(index).map_err(|_| "missing record field")?;
            if text.is_some() {
                if index != 0 {
                    out.put_u8(b',');
                }
            } else {
                out.put_u32(ty.oid().0);
                if value.is_null() {
                    out.put_i32(-1);
                }
            }
            if value.is_null() {
                continue;
            }
            // Enum payloads are labels in both formats, never member OIDs.
            let pg = match ty.builtin() {
                Some(builtin) => wire_type(builtin).map_err(|_| "unsupported record field")?,
                None if ty.fields().is_some() => Type::RECORD,
                None if ty.enum_members().is_some() => Type::TEXT,
                _ => return Err("unsupported record field".into()),
            };
            scratch.clear();
            let mut payload = Payload {
                ty: pg,
                bytes: &mut scratch,
                text,
            };
            encode_value(&mut payload, ty, value).map_err(|_| "invalid record field")?;
            if text.is_some() {
                quote(out, &scratch)?;
            } else {
                out.put_i32(scratch.len().try_into()?);
                out.put_slice(&scratch);
            }
        }
        if text.is_some() {
            out.put_u8(b')');
        }
        Ok(IsNull::No)
    }
}

// Parentheses, delimiters and whitespace require quotes. Inside a quoted
// field both double quotes and backslashes are doubled. NULL has no bytes,
// whereas the non-null empty string is represented by two quote marks.
fn quote(out: &mut BytesMut, field: &[u8]) -> Result<(), Box<dyn Error + Send + Sync>> {
    let quoted = field.is_empty()
        || field.iter().any(|b| {
            b.is_ascii_whitespace() || matches!(b, b'(' | b')' | b',' | b'"' | b'\\' | 11)
        });
    if !quoted {
        out.put_slice(field);
        return Ok(());
    }
    let escaped = field.iter().filter(|b| matches!(b, b'"' | b'\\')).count();
    if out.len() + field.len() + escaped + 2 > 0x3fff_ffff {
        return Err("composite exceeds PostgreSQL message size".into());
    }
    out.put_u8(b'"');
    for &b in field {
        if matches!(b, b'"' | b'\\') {
            out.put_u8(b);
        }
        out.put_u8(b);
    }
    out.put_u8(b'"');
    Ok(())
}

impl ToSql for Record<'_> {
    fn to_sql(&self, _: &Type, out: &mut BytesMut) -> Encoded {
        self.write(out, None)
    }
    fn accepts(ty: &Type) -> bool {
        *ty == Type::RECORD
    }
    to_sql_checked!();
}

impl ToSqlText for Record<'_> {
    fn to_sql_text(&self, _: &Type, out: &mut BytesMut, options: &FormatOptions) -> Encoded {
        self.write(out, Some(options))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ::types::postgres::{Builtin, Oid};
    use bytes::Buf;
    use pgwire::api::results::{FieldFormat, FieldInfo};
    use values::ScalarValue;

    fn encoded(value: &ScalarValue, format: FieldFormat) -> Option<BytesMut> {
        let ty = value.to_logical_type();
        let (pg, len) = output_type(&ty, 0).unwrap();
        assert_eq!(pg.oid(), ty.oid().0);
        let field = FieldInfo::new("item".into(), None, None, pg, format).with_type_size(len);
        let mut encoder = DataRowEncoder::new(vec![field].into());
        encode_value(&mut encoder, &ty, value.view()).unwrap();
        let mut data = encoder.take_row().data;
        let size = data.get_i32();
        if size == -1 {
            return None;
        }
        assert_eq!(size as usize, data.len());
        Some(data)
    }

    #[test]
    fn record_fields_use_enum_labels_and_nested_binary_headers() {
        let state = LogicalType::named_enum(Oid(13070), [(Oid(13075), "a,b".into())]).unwrap();
        let member = ScalarValue::named_enum(&state, Oid(13075)).unwrap();
        assert_eq!(
            encoded(&member, FieldFormat::Binary).unwrap().as_ref(),
            b"a,b"
        );
        let empty = LogicalType::row([]);
        let ty = LogicalType::row([state, LogicalType::numeric(9, 2).unwrap(), empty.clone()]);
        let row = ScalarValue::record(
            &ty,
            vec![
                member,
                ScalarValue::NULL,
                ScalarValue::record(&empty, vec![]).unwrap(),
            ],
        )
        .unwrap();
        assert_eq!(
            encoded(&row, FieldFormat::Text).unwrap().as_ref(),
            br#"("a,b",,"()")"#
        );
        let mut bytes = encoded(&row, FieldFormat::Binary).unwrap();
        assert_eq!(bytes.get_i32(), 3);
        assert_eq!((bytes.get_u32(), bytes.get_i32()), (13070, 3));
        assert_eq!(bytes.split_to(3).as_ref(), b"a,b");
        assert_eq!((bytes.get_u32(), bytes.get_i32()), (1700, -1));
        assert_eq!(
            (bytes.get_u32(), bytes.get_i32(), bytes.get_i32()),
            (2249, 4, 0)
        );
        assert!(bytes.is_empty());
        assert!(encoded(&ScalarValue::null(ty), FieldFormat::Binary).is_none());
    }

    #[test]
    fn record_quotes_empty_and_special_values_but_leaves_null_empty() {
        let text = Builtin::Unknown.logical_type();
        let ty = LogicalType::row([text.clone(), text.clone(), text.clone(), text.clone()]);
        let mut fields = vec![ScalarValue::NULL];
        for bytes in [b"".as_slice(), b"x y", br#"a"b\c"#] {
            fields.push(ScalarValue::from_bytes(&text, bytes).unwrap());
        }
        let row = ScalarValue::record(&ty, fields).unwrap();
        assert_eq!(
            encoded(&row, FieldFormat::Text).unwrap().as_ref(),
            br#"(,"","x y","a""b\\c")"#
        );
        let mut data = encoded(&row, FieldFormat::Binary).unwrap();
        assert_eq!(
            (data.get_i32(), data.get_u32(), data.get_i32()),
            (4, 705, -1)
        );
        assert_eq!((data.get_u32(), data.get_i32()), (705, 0));
        let unsupported = LogicalType::opaque(Oid(19000), -1, Oid::INVALID).unwrap();
        assert!(output_type(&LogicalType::row([unsupported]), 0).is_err());
    }
}
