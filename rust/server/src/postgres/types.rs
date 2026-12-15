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
use sql_types::postgres::{Builtin, Oid, TypeRef};
use sql_types::{CollationCoercibility, TextCollation, TextType};

use super::catalog_value::{Procedure, Regtype, Vector};
use super::errors::error;
use super::numeric::{Float, Numeric};
use super::Prepared;

// pgwire echoes supplied types in ParameterDescription. Check them before
// the parser turns both an unknown OID and an inferred parameter into None.
pub(super) fn check_parameter_oids(oids: &[u32]) -> PgWireResult<()> {
    for &oid in oids {
        if oid != 0 && Builtin::from_oid(Oid(oid)).is_none_or(Builtin::pseudo) {
            return Err(error(
                SqlState::FEATURE_NOT_SUPPORTED,
                format!("unsupported PostgreSQL parameter type OID {oid}"),
            ));
        }
    }
    Ok(())
}

fn wire_type(ty: Builtin) -> error::Result<Type> {
    Type::from_oid(ty.oid().0).ok_or_else(sql_error::unsupported)
}

pub(super) fn parameter_type(ty: Option<TypeRef>) -> PgWireResult<Type> {
    let ty = ty.unwrap_or_else(|| Builtin::Text.type_ref());
    Type::from_oid(ty.oid.0)
        .ok_or_else(|| super::errors::query_error(sql_error::unsupported()))
}

pub(super) fn fields(columns: &[SelectColumn], format: &Format) -> error::Result<Vec<FieldInfo>> {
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
            let ty = column.logical_type.ok_or_else(sql_error::unsupported)?;
            let builtin = ty.builtin().ok_or_else(sql_error::unsupported)?;
            let name =
                String::from_utf8(column.name.clone()).map_err(|_| sql_error::invalid_row())?;
            Ok(FieldInfo::new(
                name,
                None,
                None,
                wire_type(builtin)?,
                format.format_for(index),
            )
            .with_type_size(builtin.len_bytes())
            .with_type_modifier(ty.typmod))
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
        let builtin = column.logical_type.and_then(TypeRef::builtin);
        let result = match value {
            Value::Null => encoder.encode_field(&Option::<i64>::None),
            Value::Signed(value) => encode_integer(encoder, builtin, value.into())?,
            Value::Unsigned(value) => encode_integer(encoder, builtin, value.into())?,
            Value::Float32(value) => encoder.encode_field(&Float(value)),
            Value::Float64(value) => encoder.encode_field(&Float(value)),
            Value::Decimal(value) if builtin == Some(Builtin::Int8) => {
                encode_integer(encoder, Some(Builtin::Int8), value.round_to_i128_saturating())?
            }
            Value::Decimal(value) => encoder.encode_field(&Numeric(value.to_sql_text())),
            Value::Text(bytes, _) => {
                let text = std::str::from_utf8(&bytes).map_err(|_| sql_error::invalid_row())?;
                if text.contains('\0') {
                    return Err(sql_error::invalid_row());
                }
                match builtin {
                    Some(Builtin::OidVector | Builtin::Int2Vector) => {
                        encoder.encode_field(&Vector(text))
                    }
                    _ => encoder.encode_field(&text),
                }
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
    ty: Option<Builtin>,
    value: i128,
) -> error::Result<PgWireResult<()>> {
    Ok(match ty {
        Some(Builtin::Bool) => encoder.encode_field(&(value != 0)),
        Some(Builtin::Oid) => {
            encoder.encode_field(&u32::try_from(value).map_err(|_| sql_error::invalid_row())?)
        }
        Some(Builtin::Regtype) => encoder.encode_field(&Regtype(
            value.try_into().map_err(|_| sql_error::invalid_row())?,
        )),
        Some(Builtin::Regproc) => encoder.encode_field(&Procedure(
            value.try_into().map_err(|_| sql_error::invalid_row())?,
        )),
        Some(Builtin::Int2) => {
            encoder.encode_field(&i16::try_from(value).map_err(|_| sql_error::invalid_row())?)
        }
        Some(Builtin::Int4) => {
            encoder.encode_field(&i32::try_from(value).map_err(|_| sql_error::invalid_row())?)
        }
        Some(Builtin::Int8) => {
            encoder.encode_field(&i64::try_from(value).map_err(|_| sql_error::invalid_row())?)
        }
        Some(Builtin::Numeric) => encoder.encode_field(&Numeric(value.to_string())),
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
                .map_or_else(|| parameter_type(ty), Ok)?;
            if portal.parameters[i].is_none() {
                return Ok(Value::Null);
            }
            let value = match pg_type {
                Type::OID => portal
                    .parameter::<u32>(i, &pg_type)?
                    .map(|n| Value::Signed(n.into())),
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
                Type::NAME | Type::TEXT | Type::VARCHAR | Type::BPCHAR => {
                    let text = TextType::utf8mb4(
                        TextCollation::Utf8mb4Bin,
                        CollationCoercibility::Coercible,
                    );
                    portal
                        .parameter::<String>(i, &pg_type)?
                        .map(|s| Value::Text(s.into_bytes().into(), text))
                }
                Type::NUMERIC => {
                    let bytes = portal.parameters[i].as_ref().unwrap();
                    let text;
                    let bytes = if portal.parameter_format.format_for(i) == FieldFormat::Binary {
                        text = Numeric::decode(bytes).ok_or_else(|| {
                            error(
                                SqlState::INVALID_BINARY_REPRESENTATION,
                                "invalid binary numeric parameter",
                            )
                        })?;
                        text.as_bytes()
                    } else {
                        bytes.as_ref()
                    };
                    Some(Value::Decimal(
                        sql_decimal::Decimal::from_sql_text(bytes)
                            .map_err(|_| error(
                                SqlState::INVALID_TEXT_REPRESENTATION,
                                "invalid numeric parameter",
                            ))?
                            .into(),
                    ))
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
