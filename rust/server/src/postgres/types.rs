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
use pgwire::api::portal::{Format, Portal};
use pgwire::api::results::{DataRowEncoder, FieldFormat, FieldInfo};
use pgwire::api::Type;
use pgwire::error::PgWireResult;
use pgwire::messages::data::DataRow;
use row_data::Value;
use sql::SelectColumn;
use sql_error::SqlState;
use sql_types::{
    CollationCoercibility, FloatingWidth, IntegerType, IntegerWidth, SqlType, TextCollation,
    TextType,
};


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
        _ => return None,
    })
}

pub(super) fn fields(
    columns: &[SelectColumn],
    format: &Format,
) -> error::Result<Vec<FieldInfo>> {
    if columns.len() > i16::MAX as usize {
        return Err(sql_error::unsupported());
    }
    if matches!(format, Format::Individual(codes) if codes.len() != columns.len() || codes.iter().any(|c| !matches!(c, 0 | 1)))
    {
        return Err(sql_error::invalid_parameters());
    }
    columns
        .iter()
        .enumerate()
        .map(|(index, column)| {
            let ty = if column.is_catalog_boolean() {
                Type::BOOL
            } else {
                data_type(column.descriptor.ty).ok_or_else(sql_error::unsupported)?
            };
            let name =
                String::from_utf8(column.name.clone()).map_err(|_| sql_error::invalid_row())?;
            let size = match ty {
                Type::BOOL => 1,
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
) -> error::Result<DataRow> {
    if columns.len() != values.len() {
        return Err(sql_error::invalid_row());
    }
    for (column, value) in columns.iter().zip(values) {
        let result = match value {
            Value::Null => encoder.encode_field(&Option::<i64>::None),
            Value::Signed(value) if column.is_catalog_boolean() => encoder.encode_field(&(value != 0)),
            Value::Signed(value) => encode_integer(encoder, column.descriptor.ty, value.into())?,
            Value::Unsigned(value) => encode_integer(encoder, column.descriptor.ty, value.into())?,
            Value::Float32(value) => encoder.encode_field(&value),
            Value::Float64(value) => encoder.encode_field(&value),
            Value::Decimal(value) => encoder.encode_field(&Numeric(value.to_sql_text())),
            Value::Text(bytes, _) => {
                let text = std::str::from_utf8(&bytes).map_err(|_| sql_error::invalid_row())?;
                if text.contains('\0') {
                    return Err(sql_error::invalid_row());
                }
                encoder.encode_field(&text)
            }
            Value::Binary(bytes) => encoder.encode_field(&bytes.as_ref()),
            _ => return Err(sql_error::unsupported()),
        };
        result.map_err(|_| sql_error::invalid_row())?;
    }
    Ok(encoder.take_row())
}

fn encode_integer(
    encoder: &mut DataRowEncoder,
    ty: SqlType,
    value: i128,
) -> error::Result<PgWireResult<()>> {
    Ok(match data_type(ty) {
        Some(Type::INT2) => {
            encoder.encode_field(&i16::try_from(value).map_err(|_| sql_error::invalid_row())?)
        }
        Some(Type::INT4) => {
            encoder.encode_field(&i32::try_from(value).map_err(|_| sql_error::invalid_row())?)
        }
        Some(Type::INT8) => {
            encoder.encode_field(&i64::try_from(value).map_err(|_| sql_error::invalid_row())?)
        }
        Some(Type::NUMERIC) => encoder.encode_field(&Numeric(value.to_string())),
        _ => return Err(sql_error::invalid_row()),
    })
}

pub(super) fn parameters(portal: &Portal<Prepared>) -> PgWireResult<Vec<Value>> {
    let statement = &portal.statement.statement;
    let expected = &statement.metadata.parameters;
    if expected.len() != portal.parameter_len()
        || matches!(&portal.parameter_format, Format::Individual(codes) if codes.len() != expected.len() || codes.iter().any(|c| !matches!(c, 0 | 1)))
    {
        return Err(error(
            SqlState::PROTOCOL_VIOLATION,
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
                    let text = match ty {
                        Some(SqlType::Char(ty) | SqlType::Varchar(ty)) => ty.text,
                        Some(SqlType::Text(ty)) => ty.text,
                        _ => TextType::utf8mb4(
                            TextCollation::Utf8mb4Bin,
                            CollationCoercibility::Coercible,
                        ),
                    };
                    portal
                        .parameter::<String>(i, &pg_type)?
                        .map(|s| Value::Text(s.into_bytes().into(), text))
                }
                Type::NUMERIC => {
                    let bytes = portal.parameters[i].as_ref().unwrap();
                    let text;
                    let bytes = if portal.parameter_format.format_for(i) == FieldFormat::Binary {
                        text = Numeric::decode(bytes)
                            .ok_or_else(|| error(SqlState::INVALID_BINARY_REPRESENTATION, "invalid binary numeric parameter"))?;
                        text.as_bytes()
                    } else {
                        bytes.as_ref()
                    };
                    if matches!(ty, Some(SqlType::Integer(IntegerType::Unsigned(_)))) {
                        let value = std::str::from_utf8(bytes)
                            .ok()
                            .and_then(|s| s.parse::<u64>().ok())
                            .ok_or_else(|| {
                                error(SqlState::NUMERIC_VALUE_OUT_OF_RANGE, "unsigned integer parameter is out of range")
                            })?;
                        Some(Value::Unsigned(value))
                    } else {
                        Some(Value::Decimal(
                            sql_decimal::Decimal::from_sql_text(bytes)
                                .map_err(|_| error(SqlState::INVALID_TEXT_REPRESENTATION, "invalid numeric parameter"))?
                                .into(),
                        ))
                    }
                }
                _ => {
                    return Err(error(
                        SqlState::FEATURE_NOT_SUPPORTED,
                        format!("unsupported PostgreSQL parameter type {pg_type}"),
                    ))
                }
            };
            Ok(value.unwrap_or(Value::Null))
        })
        .collect()
}
