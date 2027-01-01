// Copyright (c) 2025 OceanBase.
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

use super::{CopyActivity, Encoding, Field, Oid, text};
use sql_error::{Diagnostic, SqlState};
use std::io::{BufRead, Read};
use values::ScalarValue;

pub(super) const HEADER: &[u8] = b"PGCOPY\n\xff\r\n\0\0\0\0\0\0\0\0\0";
pub(super) const TRAILER: &[u8] = &(-1i16).to_be_bytes();

pub(super) fn validate(fields: &[Field]) -> error::Result<()> {
    for field in fields {
        if !matches!(
            field.ty,
            Oid::BOOL
                | Oid::INT2
                | Oid::INT4
                | Oid::INT8
                | Oid::FLOAT4
                | Oid::FLOAT8
                | Oid::NAME
                | Oid::TEXT
                | Oid::VARCHAR
                | Oid::BPCHAR
                | Oid::BYTEA
                | Oid::UUID
        ) {
            return Err(Diagnostic::error(
                SqlState::FEATURE_NOT_SUPPORTED,
                format!(
                    "binary COPY is not supported for type {}",
                    field.ty.display_name()
                ),
            )
            .into());
        }
    }
    Ok(())
}

fn malformed(message: &str) -> error::Error {
    Diagnostic::error(SqlState::BAD_COPY_FILE_FORMAT, message).into()
}

fn read<const N: usize>(source: &mut impl Read) -> error::Result<[u8; N]> {
    let mut buf = [0; N];
    source.read_exact(&mut buf).map_err(|e| match e.kind() {
        std::io::ErrorKind::UnexpectedEof => malformed("unexpected EOF in COPY data"),
        _ => e.into(),
    })?;
    Ok(buf)
}

fn decode(
    field: &Field,
    data: Vec<u8>,
    encoding: Encoding,
    resolver: catalog::Resolver<'_, '_>,
) -> error::Result<ScalarValue> {
    let invalid = || {
        Diagnostic::error(
            SqlState::INVALID_BINARY_REPRESENTATION,
            format!(
                "incorrect binary data format for type {}",
                field.ty.display_name()
            ),
        )
    };
    let bytes = data.as_slice();
    Ok(match field.ty {
        Oid::BOOL if bytes.len() == 1 => ScalarValue::boolean(bytes[0] != 0),
        Oid::INT2 => {
            ScalarValue::smallint(i16::from_be_bytes(bytes.try_into().map_err(|_| invalid())?))
        }
        Oid::INT4 => {
            ScalarValue::integer(i32::from_be_bytes(bytes.try_into().map_err(|_| invalid())?))
        }
        Oid::INT8 => {
            ScalarValue::bigint(i64::from_be_bytes(bytes.try_into().map_err(|_| invalid())?))
        }
        Oid::FLOAT4 => {
            ScalarValue::float(f32::from_be_bytes(bytes.try_into().map_err(|_| invalid())?))
        }
        Oid::FLOAT8 => {
            ScalarValue::double(f64::from_be_bytes(bytes.try_into().map_err(|_| invalid())?))
        }
        Oid::BYTEA => ScalarValue::binary(data.into()),
        Oid::UUID => {
            if bytes.len() < 16 {
                return Err(Diagnostic::error(
                    SqlState::PROTOCOL_VIOLATION,
                    "insufficient data left in message",
                )
                .into());
            }
            let id = sql_types::postgres::Uuid::from_slice(bytes).map_err(|_| invalid())?;
            ScalarValue::from_bytes(field.logical.base_type(), id.as_bytes())
                .map_err(|_| invalid())?
        }
        Oid::NAME | Oid::TEXT | Oid::VARCHAR | Oid::BPCHAR => {
            let data = if matches!(encoding, Encoding::Utf8 | Encoding::SqlAscii)
                && std::str::from_utf8(&data).is_ok()
                && !data.contains(&0)
            {
                data
            } else {
                sql_function::conversion::decode_bytes(encoding, &data)
                    .map_err(physical_expr::Error::from)?
                    .into_bytes()
            };
            text::input_value(field, resolver, Some(data))?
        }
        _ => return Err(invalid().into()),
    })
}

pub(super) fn read_rows(
    fields: &[Field],
    encoding: Encoding,
    resolver: catalog::Resolver<'_, '_>,
    source: &mut impl BufRead,
    progress: &CopyActivity,
    eval: physical_expr::EvalContext<'_>,
    mut insert: impl FnMut(&[ScalarValue], &[usize]) -> error::Result<()>,
) -> error::Result<()> {
    if read::<11>(source)? != HEADER[..11] {
        return Err(malformed("COPY file signature not recognized"));
    }
    if u32::from_be_bytes(read(source)?) >> 16 != 0 {
        return Err(malformed("unrecognized critical flags in COPY file header"));
    }
    let extra = u64::try_from(i32::from_be_bytes(read(source)?))
        .map_err(|_| malformed("invalid COPY file header extension length"))?;
    if std::io::copy(&mut source.take(extra), &mut std::io::sink())? != extra {
        return Err(malformed(
            "invalid COPY file header (missing extension data)",
        ));
    }
    progress.advance(HEADER.len() + extra as usize, 0, 0, 0);
    let mut values = Vec::with_capacity(fields.len());
    while !source.fill_buf()?.is_empty() {
        let count = i16::from_be_bytes(read(source)?);
        progress.advance(2, 0, 0, 0);
        if count == -1 {
            if !source.fill_buf()?.is_empty() {
                return Err(malformed("received copy data after EOF marker"));
            }
            break;
        }
        if usize::try_from(count).ok() != Some(fields.len()) {
            return Err(malformed(&format!(
                "row field count is {count}, expected {}",
                fields.len()
            )));
        }
        values.clear();
        for field in fields {
            let len = i32::from_be_bytes(read(source)?);
            let value = if len == -1 {
                ScalarValue::NULL
            } else {
                let len = u64::try_from(len).map_err(|_| malformed("invalid field size"))?;
                // Never allocate according to an untrusted length before reading the payload.
                let mut data = Vec::new();
                if source.take(len).read_to_end(&mut data)? as u64 != len {
                    return Err(malformed("unexpected EOF in COPY data"));
                }
                decode(field, data, encoding, resolver)?
            };
            progress.advance(4 + len.max(0) as usize, 0, 0, 0);
            text::check_input(field, &value, eval)?;
            values.push(value);
        }
        insert(&values, &[])?;
    }
    Ok(())
}

pub(super) fn write_row(
    fields: &[Field],
    encoding: Encoding,
    row: &[ScalarValue],
    out: &mut Vec<u8>,
) -> error::Result<()> {
    out.extend(i16::try_from(fields.len())?.to_be_bytes());
    for field in fields {
        let value = &row[field.slot];
        if value.is_null() {
            out.extend((-1i32).to_be_bytes());
            continue;
        }
        let at = out.len();
        out.extend([0; 4]);
        let integer = || {
            value
                .as_i64()
                .map_err(physical_expr::Error::from)?
                .ok_or_else(sql_error::invalid_row)
        };
        let float = || {
            value
                .as_float()
                .map_err(physical_expr::Error::from)?
                .ok_or_else(sql_error::invalid_row)
        };
        match field.ty {
            Oid::BOOL => out.push(u8::from(integer()? != 0)),
            Oid::INT2 => out.extend(i16::try_from(integer()?)?.to_be_bytes()),
            Oid::INT4 => out.extend(i32::try_from(integer()?)?.to_be_bytes()),
            Oid::INT8 => out.extend(integer()?.to_be_bytes()),
            Oid::FLOAT4 => out.extend((float()? as f32).to_be_bytes()),
            Oid::FLOAT8 => out.extend(float()?.to_be_bytes()),
            Oid::UUID => {
                let bytes = value
                    .as_bytes()
                    .map_err(physical_expr::Error::from)?
                    .ok_or_else(sql_error::invalid_row)?;
                let id = sql_types::postgres::Uuid::from_slice(bytes)
                    .map_err(|_| sql_error::invalid_row())?;
                out.extend_from_slice(id.as_bytes());
            }
            Oid::BYTEA | Oid::NAME | Oid::TEXT | Oid::VARCHAR | Oid::BPCHAR => {
                let bytes = value
                    .as_bytes()
                    .map_err(physical_expr::Error::from)?
                    .ok_or_else(sql_error::invalid_row)?;
                if field.ty == Oid::BYTEA || matches!(encoding, Encoding::Utf8 | Encoding::SqlAscii)
                {
                    out.extend_from_slice(bytes);
                } else {
                    let text = std::str::from_utf8(bytes)?;
                    out.extend(
                        sql_function::conversion::encode_text(encoding, text)
                            .map_err(physical_expr::Error::from)?,
                    );
                }
            }
            _ => return Err(sql_error::unsupported()),
        }
        let len = i32::try_from(out.len() - at - 4)?;
        out[at..at + 4].copy_from_slice(&len.to_be_bytes());
    }
    Ok(())
}
