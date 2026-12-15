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
use values::{RowView, ScalarValueView, ScalarValue};
use sql::SelectColumn;
use sql_error::SqlState;
use ::types::{LogicalType, LogicalTypeId};
use charset::{CharacterSet, TextCollation};

const PG_ENCODING: CharacterSet = CharacterSet::Utf8mb4;


use super::errors::error;
use super::numeric::Numeric;
use super::Prepared;

pub(super) fn parameter_type(logical_type: Option<&LogicalType>) -> Type {
    logical_type.and_then(data_type).unwrap_or(Type::TEXT)
}

fn data_type(logical_type: &LogicalType) -> Option<Type> {
    use LogicalTypeId::*;
    Some(match logical_type.id() {
        I8 | I16 | U8 => Type::INT2,
        I24 | I32 | U16 | U24 => Type::INT4,
        I64 | U32 => Type::INT8,
        U64 | Decimal => Type::NUMERIC,
        F32 | UnsignedF32 => Type::FLOAT4,
        F64 | UnsignedF64 => Type::FLOAT8,
        Null | Varchar | Char | TinyText | Text | MediumText | LongText => Type::TEXT,
        Binary | Varbinary | TinyBlob | Blob | MediumBlob | LongBlob => Type::BYTEA,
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
            let pg_type =
                data_type(&column.descriptor.logical_type).ok_or_else(sql_error::unsupported)?;
            let name =
                String::from_utf8(column.name.clone()).map_err(|_| sql_error::invalid_row())?;
            let size = match pg_type {
                Type::INT2 => 2,
                Type::INT4 | Type::FLOAT4 => 4,
                Type::INT8 | Type::FLOAT8 => 8,
                _ => -1,
            };
            Ok(
                FieldInfo::new(name, None, None, pg_type, format.format_for(index))
                    .with_type_size(size),
            )
        })
        .collect()
}

pub(super) fn encode(
    encoder: &mut DataRowEncoder,
    columns: &[SelectColumn],
    values: RowView<'_>,
) -> error::Result<DataRow> {
    if columns.len() != values.column_count() {
        return Err(sql_error::invalid_row());
    }
    for (index, column) in columns.iter().enumerate() {
        let value = values.value(index).map_err(|_| sql_error::invalid_row())?;
        let result = match value {
            ScalarValueView::Null(_) => encoder.encode_field(&Option::<i64>::None),
            ScalarValueView::Signed { value, .. } => {
                encode_integer(encoder, &column.descriptor.logical_type, value.into())?
            }
            ScalarValueView::Unsigned { value, .. } => {
                encode_integer(encoder, &column.descriptor.logical_type, value.into())?
            }
            ScalarValueView::Float32 { value, .. } => encoder.encode_field(&value),
            ScalarValueView::Float64 { value, .. } => encoder.encode_field(&value),
            ScalarValueView::Decimal { value, .. } => {
                encoder.encode_field(&Numeric(value.as_decimal().to_sql_text()))
            }
            ScalarValueView::Text { bytes, collation, .. } => {
                let wire = collation.charset().convert_to(PG_ENCODING, bytes)
                    .map_err(|_| sql_error::invalid_row())?;
                let text = std::str::from_utf8(&wire).map_err(|_| sql_error::invalid_row())?;
                if text.contains('\0') {
                    return Err(sql_error::invalid_row());
                }
                encoder.encode_field(&text)
            }
            ScalarValueView::Binary { bytes, .. } => encoder.encode_field(&bytes),
            _ => return Err(sql_error::unsupported()),
        };
        result.map_err(|_| sql_error::invalid_row())?;
    }
    Ok(encoder.take_row())
}

fn encode_integer(
    encoder: &mut DataRowEncoder,
    logical_type: &LogicalType,
    value: i128,
) -> error::Result<PgWireResult<()>> {
    Ok(match data_type(logical_type) {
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

fn wire_declaration(pg_type: &Type) -> LogicalType {
    match *pg_type {
        Type::INT2 => LogicalType::I16,
        Type::INT4 => LogicalType::I32,
        Type::INT8 | Type::BOOL => LogicalType::I64,
        Type::FLOAT4 => LogicalType::F32,
        Type::FLOAT8 => LogicalType::F64,
        Type::BYTEA => LogicalType::varbinary(u32::MAX),
        Type::VARCHAR | Type::TEXT | Type::BPCHAR => {
            LogicalType::varchar(u32::MAX, TextCollation::DEFAULT)
        }
        _ => LogicalType::NULL,
    }
}

pub(super) fn parameters(portal: &Portal<Prepared>) -> PgWireResult<Vec<ScalarValue>> {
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
        .enumerate()
        .map(|(i, expected_type)| {
            let pg_type = portal
                .statement
                .parameter_types
                .get(i)
                .and_then(Option::as_ref)
                .cloned()
                .unwrap_or_else(|| parameter_type(expected_type.as_ref()));
            if portal.parameters[i].is_none() {
                return Ok(ScalarValue::null(
                    expected_type
                        .clone()
                        .unwrap_or_else(|| wire_declaration(&pg_type)),
                ));
            }
            let value = match pg_type {
                Type::INT2 => portal
                    .parameter::<i16>(i, &pg_type)?
                    .map(ScalarValue::smallint),
                Type::INT4 => portal
                    .parameter::<i32>(i, &pg_type)?
                    .map(ScalarValue::integer),
                Type::INT8 => portal
                    .parameter::<i64>(i, &pg_type)?
                    .map(ScalarValue::bigint),
                Type::FLOAT4 => portal.parameter::<f32>(i, &pg_type)?.map(ScalarValue::float),
                Type::FLOAT8 => portal
                    .parameter::<f64>(i, &pg_type)?
                    .map(ScalarValue::double),
                Type::BOOL => portal
                    .parameter::<bool>(i, &pg_type)?
                    .map(|b| ScalarValue::bigint(i64::from(b))),
                Type::BYTEA => portal
                    .parameter::<Vec<u8>>(i, &pg_type)?
                    .map(|bytes| ScalarValue::binary(bytes.into())),
                Type::TEXT | Type::VARCHAR | Type::BPCHAR => {
                    let text = expected_type
                        .as_ref()
                        .and_then(LogicalType::text_collation)
                        .unwrap_or_else(|| statement.metadata.connection_collation());
                    portal.parameter::<String>(i, &pg_type)?.map(|s| {
                        let invalid = || error(SqlState::INVALID_TEXT_REPRESENTATION, "invalid text parameter");
                        if s.contains('\0') {
                            return Err(invalid());
                        }
                        let bytes = PG_ENCODING.convert_to(text.charset(), s.as_bytes()).map_err(|_| invalid())?;
                        ScalarValue::text(bytes.into(), text).map_err(|_| invalid())
                    }).transpose()?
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
                    if matches!(
                        expected_type.as_ref().and_then(LogicalType::integer_id),
                        Some(id) if id.is_unsigned_integer()
                    ) {
                        let value = std::str::from_utf8(bytes)
                            .ok()
                            .and_then(|s| s.parse::<u64>().ok())
                            .ok_or_else(|| {
                                error(SqlState::NUMERIC_VALUE_OUT_OF_RANGE, "unsigned integer parameter is out of range")
                            })?;
                        Some(ScalarValue::unsigned(value))
                    } else {
                        Some(
                            ScalarValue::decimal(
                                values::Decimal::from_sql_text(bytes)
                                    .map_err(|_| error(SqlState::INVALID_TEXT_REPRESENTATION, "invalid numeric parameter"))?,
                            )
                            .map_err(|_| error(SqlState::NUMERIC_VALUE_OUT_OF_RANGE, "numeric parameter out of range"))?,
                        )
                    }
                }
                _ => {
                    return Err(error(
                        SqlState::FEATURE_NOT_SUPPORTED,
                        format!("unsupported PostgreSQL parameter type {pg_type}"),
                    ))
                }
            };
            let Some(value) = value else {
                return Ok(ScalarValue::null(
                    expected_type
                        .clone()
                        .unwrap_or_else(|| wire_declaration(&pg_type)),
                ));
            };
            // Bind when lossless. Values outside the target range still need
            // the normal SQL comparison or assignment diagnostics.
            if let Some(target) = expected_type {
                if let Ok(bound) = value.clone().with_type(target) {
                    return Ok(bound);
                }
            }
            Ok(value)
        })
        .collect()
}
