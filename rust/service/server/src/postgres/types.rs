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
use std::error::Error;

use bytes::BytesMut;
use pgwire::api::portal::{Format, Portal};
use pgwire::api::results::{DataRowEncoder, FieldFormat, FieldInfo};
use pgwire::api::Type;
use pgwire::error::PgWireResult;
use pgwire::messages::data::DataRow;
use pgwire::types::{format::FormatOptions, ToSqlText};
use postgres_types::{to_sql_checked, IsNull, ToSql};
use row_data::Value;
use sql_engine::SelectColumn;
use sql_types::{
    CollationCoercibility, FloatingWidth, IntegerType, IntegerWidth, SqlCollation, SqlType,
    TextCollation, TextType,
};

use crate::session::QueryError;

use super::errors::error;
use super::numeric::Numeric;
use super::Prepared;

pub(super) fn parameter_type(ty: Option<SqlType>) -> Type {
    ty.and_then(data_type).unwrap_or(Type::TEXT)
}

fn data_type(ty: SqlType) -> Option<Type> {
    Some(match ty {
        SqlType::Integer(IntegerType::Signed(IntegerWidth::Bits8 | IntegerWidth::Bits16)) => {
            Type::INT2
        }
        SqlType::Integer(IntegerType::Signed(IntegerWidth::Bits24 | IntegerWidth::Bits32)) => {
            Type::INT4
        }
        SqlType::Integer(IntegerType::Signed(IntegerWidth::Bits64)) => Type::INT8,
        SqlType::Integer(IntegerType::Unsigned(IntegerWidth::Bits8)) => Type::INT2,
        SqlType::Integer(IntegerType::Unsigned(IntegerWidth::Bits16 | IntegerWidth::Bits24)) => {
            Type::INT4
        }
        SqlType::Integer(IntegerType::Unsigned(IntegerWidth::Bits32)) => Type::INT8,
        SqlType::Integer(IntegerType::Unsigned(IntegerWidth::Bits64)) | SqlType::Decimal(_) => {
            Type::NUMERIC
        }
        SqlType::Floating(ty) if ty.width == FloatingWidth::Single => Type::FLOAT4,
        SqlType::Floating(_) => Type::FLOAT8,
        SqlType::Null | SqlType::Varchar(_) | SqlType::Char(_) | SqlType::Text(_) => Type::TEXT,
        SqlType::Binary(_) | SqlType::Varbinary(_) | SqlType::Blob(_) => Type::BYTEA,
        SqlType::Json => Type::JSON,
        _ => return None,
    })
}

pub(super) fn fields(
    columns: &[SelectColumn],
    format: &Format,
) -> Result<Vec<FieldInfo>, QueryError> {
    if columns.len() > i16::MAX as usize {
        return Err(QueryError::Unsupported);
    }
    if matches!(format, Format::Individual(codes) if codes.len() != columns.len() || codes.iter().any(|c| !matches!(c, 0 | 1)))
    {
        return Err(QueryError::InvalidParameters);
    }
    columns
        .iter()
        .enumerate()
        .map(|(index, column)| {
            let ty = data_type(column.descriptor.ty).ok_or(QueryError::Unsupported)?;
            let name =
                String::from_utf8(column.name.clone()).map_err(|_| QueryError::InvalidRow)?;
            let size = match ty {
                Type::INT2 => 2,
                Type::INT4 | Type::FLOAT4 => 4,
                Type::INT8 | Type::FLOAT8 => 8,
                _ => -1,
            };
            Ok(FieldInfo::new(name, None, None, ty, format.format_for(index)).with_type_size(size))
        })
        .collect()
}

pub(super) fn encode(
    encoder: &mut DataRowEncoder,
    columns: &[SelectColumn],
    values: Vec<Value>,
) -> Result<DataRow, QueryError> {
    if columns.len() != values.len() {
        return Err(QueryError::InvalidRow);
    }
    for (column, value) in columns.iter().zip(values) {
        let result = match value {
            Value::Null => encoder.encode_field(&Option::<i64>::None),
            Value::Signed(value) => encode_integer(encoder, column.descriptor.ty, value.into())?,
            Value::Unsigned(value) => encode_integer(encoder, column.descriptor.ty, value.into())?,
            Value::Float32(value) => encoder.encode_field(&value),
            Value::Float64(value) => encoder.encode_field(&value),
            Value::Decimal(value) => encoder.encode_field(&Numeric(value.to_sql_text())),
            Value::Text(bytes, _) => {
                let text = std::str::from_utf8(&bytes).map_err(|_| QueryError::InvalidRow)?;
                if text.contains('\0') {
                    return Err(QueryError::InvalidRow);
                }
                encoder.encode_field(&text)
            }
            Value::Binary(bytes) => encoder.encode_field(&bytes.as_ref()),
            Value::Json(bytes) => {
                let document = json::BinaryDocument::new(&bytes).map_err(|_| QueryError::InvalidRow)?;
                let root = document.root().map_err(|_| QueryError::InvalidRow)?;
                let text = json::format::format(root, Default::default(), &mut |_, _| Err(()))
                    .map_err(|_| QueryError::InvalidRow)?;
                encoder.encode_field(&JsonText(&text))
            }
            _ => return Err(QueryError::Unsupported),
        };
        result.map_err(|_| QueryError::InvalidRow)?;
    }
    Ok(encoder.take_row())
}

// PostgreSQL JSON fields carry the same UTF-8 JSON in text and binary formats.
#[derive(Debug)]
struct JsonText<'a>(&'a [u8]);

impl ToSql for JsonText<'_> {
    fn to_sql(&self, _: &Type, output: &mut BytesMut) -> Result<IsNull, Box<dyn Error + Sync + Send>> {
        output.extend_from_slice(self.0);
        Ok(IsNull::No)
    }

    fn accepts(ty: &Type) -> bool {
        *ty == Type::JSON
    }

    to_sql_checked!();
}

impl ToSqlText for JsonText<'_> {
    fn to_sql_text(
        &self,
        ty: &Type,
        output: &mut BytesMut,
        _: &FormatOptions,
    ) -> Result<IsNull, Box<dyn Error + Sync + Send>> {
        self.to_sql(ty, output)
    }
}

fn encode_integer(
    encoder: &mut DataRowEncoder,
    ty: SqlType,
    value: i128,
) -> Result<PgWireResult<()>, QueryError> {
    Ok(match data_type(ty) {
        Some(Type::INT2) => {
            encoder.encode_field(&i16::try_from(value).map_err(|_| QueryError::InvalidRow)?)
        }
        Some(Type::INT4) => {
            encoder.encode_field(&i32::try_from(value).map_err(|_| QueryError::InvalidRow)?)
        }
        Some(Type::INT8) => {
            encoder.encode_field(&i64::try_from(value).map_err(|_| QueryError::InvalidRow)?)
        }
        Some(Type::NUMERIC) => encoder.encode_field(&Numeric(value.to_string())),
        _ => return Err(QueryError::InvalidRow),
    })
}

pub(super) fn parameters(portal: &Portal<Prepared>) -> PgWireResult<Vec<Value>> {
    let statement = &portal.statement.statement;
    let expected = &statement.metadata.parameters;
    if expected.len() != portal.parameter_len()
        || matches!(&portal.parameter_format, Format::Individual(codes) if codes.len() != expected.len() || codes.iter().any(|c| !matches!(c, 0 | 1)))
    {
        return Err(error(
            "08P01",
            "wrong number of PostgreSQL parameter values or formats",
        ));
    }
    expected
        .iter()
        .copied()
        .enumerate()
        .map(|(i, ty)| {
            let pg_type = portal
                .statement
                .parameter_types
                .get(i)
                .and_then(Option::as_ref)
                .cloned()
                .unwrap_or_else(|| parameter_type(ty));
            if portal.parameters[i].is_none() {
                return Ok(Value::Null);
            }
            let value = match pg_type {
                Type::INT2 => portal
                    .parameter::<i16>(i, &pg_type)?
                    .map(|n| Value::Signed(n.into())),
                Type::INT4 => portal
                    .parameter::<i32>(i, &pg_type)?
                    .map(|n| Value::Signed(n.into())),
                Type::INT8 => portal.parameter::<i64>(i, &pg_type)?.map(Value::Signed),
                Type::FLOAT4 => portal.parameter::<f32>(i, &pg_type)?.map(Value::Float32),
                Type::FLOAT8 => portal.parameter::<f64>(i, &pg_type)?.map(Value::Float64),
                Type::BOOL => portal
                    .parameter::<bool>(i, &pg_type)?
                    .map(|b| Value::Signed(i64::from(b))),
                Type::BYTEA => portal
                    .parameter::<Vec<u8>>(i, &pg_type)?
                    .map(|bytes| Value::Binary(bytes.into())),
                Type::TEXT | Type::VARCHAR | Type::BPCHAR => {
                    let wire_collation = TextCollation::Utf8mb4Bin;
                    let wire_text = TextType::utf8mb4(wire_collation, CollationCoercibility::Coercible);
                    let text = match ty {
                        Some(SqlType::Char(ty) | SqlType::Varchar(ty)) => ty.text,
                        Some(SqlType::Text(ty)) => ty.text,
                        _ => wire_text,
                    };
                    let text = match text.collation {
                        SqlCollation::Supported(collation)
                            if collation.character_set() != wire_collation.character_set() =>
                        {
                            wire_text
                        }
                        _ => text,
                    };
                    portal
                        .parameter::<String>(i, &pg_type)?
                        .map(|s| Value::Text(s.into_bytes().into(), text))
                }
                Type::JSON => {
                    let bytes = portal.parameters[i].as_ref().unwrap();
                    let value = json::parse_binary(bytes, json::ParseOptions::default())
                        .map_err(|failure| error("22032", failure.message))?;
                    Some(Value::Json(value.into()))
                }
                Type::NUMERIC => {
                    let bytes = portal.parameters[i].as_ref().unwrap();
                    let text;
                    let bytes = if portal.parameter_format.format_for(i) == FieldFormat::Binary {
                        text = Numeric::decode(bytes)
                            .ok_or_else(|| error("22P03", "invalid binary numeric parameter"))?;
                        text.as_bytes()
                    } else {
                        bytes.as_ref()
                    };
                    if matches!(ty, Some(SqlType::Integer(IntegerType::Unsigned(_)))) {
                        let value = std::str::from_utf8(bytes)
                            .ok()
                            .and_then(|s| s.parse::<u64>().ok())
                            .ok_or_else(|| {
                                error("22003", "unsigned integer parameter is out of range")
                            })?;
                        Some(Value::Unsigned(value))
                    } else {
                        Some(Value::Decimal(
                            scalar::Decimal::from_sql_text(bytes)
                                .map_err(|_| error("22P02", "invalid numeric parameter"))?
                                .into(),
                        ))
                    }
                }
                _ => {
                    return Err(error(
                        "0A000",
                        format!("unsupported PostgreSQL parameter type {pg_type}"),
                    ))
                }
            };
            Ok(value.unwrap_or(Value::Null))
        })
        .collect()
}
