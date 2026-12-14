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
use row_data::{RowView, ScalarView, TypedValue};
use sql::SelectColumn;
use sql_types::{
    CollationCoercibility, IntegerType, LogicalType, LogicalTypeId, TextCollation, TextType,
};

use sql::QueryError;

use super::errors::error;
use super::numeric::Numeric;
use super::Prepared;

pub(super) fn parameter_type(logical_type: Option<&LogicalType>) -> Type {
    logical_type.and_then(data_type).unwrap_or(Type::TEXT)
}

fn data_type(logical_type: &LogicalType) -> Option<Type> {
    use LogicalTypeId::*;
    Some(match logical_type.id() {
        TinyInt | SmallInt | UnsignedTinyInt => Type::INT2,
        MediumInt | Integer | UnsignedSmallInt | UnsignedMediumInt => Type::INT4,
        BigInt | UnsignedInteger => Type::INT8,
        UnsignedBigInt | Decimal => Type::NUMERIC,
        Float | UnsignedFloat => Type::FLOAT4,
        Double | UnsignedDouble => Type::FLOAT8,
        Null | Varchar | Char | TinyText | Text | MediumText | LongText => Type::TEXT,
        Binary | Varbinary | TinyBlob | Blob | MediumBlob | LongBlob => Type::BYTEA,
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
            let pg_type =
                data_type(&column.descriptor.logical_type).ok_or(QueryError::Unsupported)?;
            let name =
                String::from_utf8(column.name.clone()).map_err(|_| QueryError::InvalidRow)?;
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
) -> Result<DataRow, QueryError> {
    if columns.len() != values.column_count() {
        return Err(QueryError::InvalidRow);
    }
    for (index, column) in columns.iter().enumerate() {
        let value = values.value(index).map_err(|_| QueryError::InvalidRow)?;
        let result = match value {
            ScalarView::Null(_) => encoder.encode_field(&Option::<i64>::None),
            ScalarView::Signed(value, _) => {
                encode_integer(encoder, &column.descriptor.logical_type, value.into())?
            }
            ScalarView::Unsigned(value, _) => {
                encode_integer(encoder, &column.descriptor.logical_type, value.into())?
            }
            ScalarView::Float32(value, _) => encoder.encode_field(&value),
            ScalarView::Float64(value, _) => encoder.encode_field(&value),
            ScalarView::Decimal(value, _) => {
                encoder.encode_field(&Numeric(value.as_decimal().to_sql_text()))
            }
            ScalarView::Text(bytes, _, _) => {
                let text = std::str::from_utf8(bytes).map_err(|_| QueryError::InvalidRow)?;
                if text.contains('\0') {
                    return Err(QueryError::InvalidRow);
                }
                encoder.encode_field(&text)
            }
            ScalarView::Binary(bytes, _) => encoder.encode_field(&bytes),
            _ => return Err(QueryError::Unsupported),
        };
        result.map_err(|_| QueryError::InvalidRow)?;
    }
    Ok(encoder.take_row())
}

fn encode_integer(
    encoder: &mut DataRowEncoder,
    logical_type: &LogicalType,
    value: i128,
) -> Result<PgWireResult<()>, QueryError> {
    Ok(match data_type(logical_type) {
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

fn wire_declaration(pg_type: &Type) -> LogicalType {
    match *pg_type {
        Type::INT2 => LogicalType::SMALLINT,
        Type::INT4 => LogicalType::INTEGER,
        Type::INT8 | Type::BOOL => LogicalType::BIGINT,
        Type::FLOAT4 => LogicalType::FLOAT,
        Type::FLOAT8 => LogicalType::DOUBLE,
        Type::BYTEA => LogicalType::varbinary(sql_types::BinaryStringType {
            max_bytes: u32::MAX,
            coercibility: CollationCoercibility::Coercible,
        }),
        Type::VARCHAR | Type::TEXT | Type::BPCHAR => {
            LogicalType::varchar(sql_types::CharacterType {
                max_chars: u32::MAX,
                text: TextType::utf8mb4(
                    TextCollation::Utf8mb4Bin,
                    CollationCoercibility::Coercible,
                ),
            })
        }
        _ => LogicalType::NULL,
    }
}

pub(super) fn parameters(portal: &Portal<Prepared>) -> PgWireResult<Vec<TypedValue>> {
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
                return Ok(TypedValue::null(
                    expected_type
                        .clone()
                        .unwrap_or_else(|| wire_declaration(&pg_type)),
                ));
            }
            let value = match pg_type {
                Type::INT2 => portal
                    .parameter::<i16>(i, &pg_type)?
                    .map(TypedValue::smallint),
                Type::INT4 => portal
                    .parameter::<i32>(i, &pg_type)?
                    .map(TypedValue::integer),
                Type::INT8 => portal
                    .parameter::<i64>(i, &pg_type)?
                    .map(TypedValue::bigint),
                Type::FLOAT4 => portal.parameter::<f32>(i, &pg_type)?.map(TypedValue::float),
                Type::FLOAT8 => portal
                    .parameter::<f64>(i, &pg_type)?
                    .map(TypedValue::double),
                Type::BOOL => portal
                    .parameter::<bool>(i, &pg_type)?
                    .map(|b| TypedValue::bigint(i64::from(b))),
                Type::BYTEA => portal
                    .parameter::<Vec<u8>>(i, &pg_type)?
                    .map(|bytes| TypedValue::binary(bytes.into())),
                Type::TEXT | Type::VARCHAR | Type::BPCHAR => {
                    let text = expected_type
                        .as_ref()
                        .and_then(LogicalType::text_type)
                        .unwrap_or_else(|| {
                            TextType::utf8mb4(
                                TextCollation::Utf8mb4Bin,
                                CollationCoercibility::Coercible,
                            )
                        });
                    portal
                        .parameter::<String>(i, &pg_type)?
                        .map(|s| TypedValue::text(s.into_bytes().into(), text))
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
                    if matches!(
                        expected_type.as_ref().and_then(LogicalType::as_integer),
                        Some(IntegerType::Unsigned(_))
                    ) {
                        let value = std::str::from_utf8(bytes)
                            .ok()
                            .and_then(|s| s.parse::<u64>().ok())
                            .ok_or_else(|| {
                                error("22003", "unsigned integer parameter is out of range")
                            })?;
                        Some(TypedValue::unsigned(value))
                    } else {
                        Some(TypedValue::decimal(sql_decimal::Decimal::from_sql_text(bytes)
                                .map_err(|_| error("22P02", "invalid numeric parameter"))?).map_err(|_| error("22003", "numeric parameter out of range"))?)
                    }
                }
                _ => {
                    return Err(error(
                        "0A000",
                        format!("unsupported PostgreSQL parameter type {pg_type}"),
                    ))
                }
            };
            let Some(value) = value else {
                return Ok(TypedValue::null(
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
