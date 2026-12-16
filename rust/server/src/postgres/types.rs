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

use super::catalog_value::{ArrayField, SystemId};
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
    Type::from_oid(ty.oid.0).ok_or_else(|| super::errors::query_error(sql_error::unsupported()))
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
            let (data_type, length) = if let Some(builtin) = ty.builtin() {
                (wire_type(builtin)?, builtin.len_bytes())
            } else {
                if format.format_for(index) == FieldFormat::Binary {
                    return Err(sql_error::unsupported());
                }
                (
                    Type::new(
                        "record".into(),
                        ty.oid.0,
                        postgres_types::Kind::Simple,
                        String::new(),
                    ),
                    -1,
                )
            };
            let name =
                String::from_utf8(column.name.clone()).map_err(|_| sql_error::invalid_row())?;
            Ok(FieldInfo::new(
                name,
                None,
                None,
                data_type,
                format.format_for(index),
            )
            .with_type_size(length)
            .with_type_modifier(ty.base_type().typmod))
        })
        .collect()
}

pub(super) fn encode(
    encoder: &mut DataRowEncoder,
    columns: &[SelectColumn],
    values: Vec<Value>,
    names: sql::ObjectNames<'_>,
    zone: chrono_tz::Tz,
    format: &Format,
) -> error::Result<DataRow> {
    if columns.len() != values.len() {
        return Err(sql_error::invalid_row());
    }
    for (slot, (column, value)) in columns.iter().zip(values).enumerate() {
        let builtin = column.logical_type.and_then(TypeRef::builtin);
        let result = match value {
            Value::Null => encoder.encode_field(&Option::<i64>::None),
            Value::Signed(value)
                if matches!(
                    builtin,
                    Some(Builtin::Regclass | Builtin::Regnamespace | Builtin::Regtype | Builtin::Regproc | Builtin::Regprocedure | Builtin::Regoperator)
                ) =>
            {
                let oid = u32::try_from(value).map_err(|_| sql_error::invalid_row())?;
                let label = if format.format_for(slot) == FieldFormat::Text {
                    names.label(builtin.unwrap(), oid)?
                } else {
                    String::new()
                };
                encoder.encode_field(&super::catalog_value::Object(oid, label))
            }
            Value::Signed(value) if builtin == Some(Builtin::Money) =>
                encoder.encode_field(&super::catalog_value::MoneyField(value)),
            Value::Signed(value) => encode_integer(encoder, builtin, value.into())?,
            Value::Unsigned(value) => encode_integer(encoder, builtin, value.into())?,
            Value::Float32(value) => encoder.encode_field(&Float(value)),
            Value::Float64(value) => encoder.encode_field(&Float(value)),
            Value::Decimal(value) if builtin == Some(Builtin::Int8) => encode_integer(
                encoder,
                Some(Builtin::Int8),
                value.round_to_i128_saturating(),
            )?,
            Value::Decimal(value) => encoder.encode_field(&Numeric(value.to_sql_text())),
            Value::EnumSetInner(value) if builtin.is_none() => {
                let label = std::str::from_utf8(&value.label).map_err(|_| sql_error::invalid_row())?;
                encoder.encode_field(&label)
            }
            Value::Text(bytes, _) => {
                let text = std::str::from_utf8(&bytes).map_err(|_| sql_error::invalid_row())?;
                if text.contains('\0') {
                    return Err(sql_error::invalid_row());
                }
                match builtin {
                    Some(ty @ (Builtin::Inet | Builtin::Cidr)) => {
                        let value = sql_types::postgres::Network::parse(text, ty == Builtin::Cidr)
                            .ok_or_else(sql_error::invalid_row)?;
                        encoder.encode_field(&super::catalog_value::NetworkField(value))
                    }
                    Some(ty @ (Builtin::Lseg | Builtin::Box2D | Builtin::Path | Builtin::Polygon)) => {
                        let geometry = sql_types::postgres::Geometry::parse(text, ty).map_err(|_| sql_error::invalid_row())?;
                        encoder.encode_field(&super::catalog_value::GeometryField(geometry))
                    }
                    Some(Builtin::Interval) => {
                        let interval = pg_interval::Interval::from_postgres(text).map_err(|_| sql_error::invalid_row())?;
                        encoder.encode_field(&interval)
                    }
                    Some(Builtin::Point) => {
                        let point = sql_types::postgres::Point::parse(text).map_err(|_| sql_error::invalid_row())?;
                        encoder.encode_field(&super::catalog_value::PointField(point))
                    }
                    Some(ty) if ty.array_element().is_some() => {
                        let array = sql_types::postgres::Array::parse(text, ty).ok_or_else(sql_error::invalid_row)?;
                        encoder.encode_field(&ArrayField { ty, array })
                    }
                    _ => encoder.encode_field(&text),
                }
            }
            Value::Temporal(row_data::Temporal::Date(Some(days))) => {
                let date = chrono::DateTime::from_timestamp(i64::from(days) * 86400, 0)
                    .ok_or_else(sql_error::invalid_row)?
                    .date_naive();
                encoder.encode_field(&date)
            }
            Value::Temporal(row_data::Temporal::DateTime(Some(micros))) => {
                use chrono::TimeZone;
                if builtin == Some(Builtin::TimestampTz) {
                    let local = chrono::DateTime::from_timestamp_micros(micros)
                        .ok_or_else(sql_error::invalid_row)?
                        .naive_utc();
                    let instant = zone
                        .from_local_datetime(&local)
                        .latest()
                        .ok_or_else(sql_error::invalid_row)?;
                    encoder.encode_field(&instant.fixed_offset())
                } else {
                    encoder.encode_field(&Timestamp(micros))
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
        Some(Builtin::Tid | Builtin::Xid | Builtin::Xid8 | Builtin::Cid) => {
            encoder.encode_field(&SystemId(value.try_into().map_err(|_| sql_error::invalid_row())?))
        }
        Some(Builtin::Oid) => {
            encoder.encode_field(&u32::try_from(value).map_err(|_| sql_error::invalid_row())?)
        }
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
                Type::POINT => {
                    let bytes = portal.parameters[i].as_deref().unwrap();
                    let point = if portal.parameter_format.format_for(i) == FieldFormat::Binary {
                        let ([x, y], []) = bytes.as_chunks::<8>() else {
                            return Err(error(SqlState::INVALID_BINARY_REPRESENTATION, "invalid input for point".to_owned()));
                        };
                        sql_types::postgres::Point(f64::from_be_bytes(*x), f64::from_be_bytes(*y))
                    } else {
                        std::str::from_utf8(bytes).ok().and_then(|s| sql_types::postgres::Point::parse(s).ok())
                            .ok_or_else(|| error(SqlState::INVALID_TEXT_REPRESENTATION, "invalid input for point".to_owned()))?
                    };
                    Some(Value::Text(point.to_string().into_bytes().into(), TextType::utf8mb4(
                        sql_types::TextCollation::Utf8mb4Bin, sql_types::CollationCoercibility::Coercible)))
                }
                Type::MONEY => {
                    let bytes = portal.parameters[i].as_deref().unwrap();
                    let cents = if portal.parameter_format.format_for(i) == FieldFormat::Binary {
                        i64::from_be_bytes(bytes.try_into().map_err(|_| error(
                            SqlState::INVALID_BINARY_REPRESENTATION, "invalid input for money".to_owned()))?)
                    } else {
                        std::str::from_utf8(bytes).ok()
                            .and_then(sql_types::postgres::Money::parse)
                            .ok_or_else(|| error(SqlState::INVALID_TEXT_REPRESENTATION,
                                "invalid input for money".to_owned()))?.0
                    };
                    Some(Value::Signed(cents))
                }
                Type::TID | Type::XID | Type::XID8 | Type::CID => {
                    let bytes = portal.parameters[i].as_deref().unwrap();
                    let binary = portal.parameter_format.format_for(i) == FieldFormat::Binary;
                    let id = SystemId::decode(&pg_type, bytes, binary).ok_or_else(|| {
                        let state = if binary {
                            SqlState::INVALID_BINARY_REPRESENTATION
                        } else {
                            SqlState::INVALID_TEXT_REPRESENTATION
                        };
                        error(state, format!("invalid input for {pg_type}"))
                    })?;
                    Some(Value::Signed(id))
                }
                Type::REGCLASS => {
                    let bytes = portal.parameters[i].as_deref().unwrap();
                    if portal.parameter_format.format_for(i) == FieldFormat::Binary {
                        let raw = bytes.try_into().map_err(|_| error(
                            SqlState::INVALID_BINARY_REPRESENTATION, "invalid input for regclass".to_owned()))?;
                        Some(Value::Signed(u32::from_be_bytes(raw).into()))
                    } else {
                        Some(Value::Text(bytes.into(), TextType::utf8mb4(
                            TextCollation::Utf8mb4Bin, CollationCoercibility::Coercible)))
                    }
                }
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
                Type::DATE | Type::TIMESTAMP => {
                    let raw = portal.parameters[i].as_deref().unwrap();
                    let binary = portal.parameter_format.format_for(i) == FieldFormat::Binary;
                    Some(Value::Temporal(temporal_parameter(raw, &pg_type, binary)?))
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
                            .map_err(|_| {
                                error(
                                    SqlState::INVALID_TEXT_REPRESENTATION,
                                    "invalid numeric parameter",
                                )
                            })?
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

#[derive(Debug)]
struct Timestamp(i64);

impl postgres_types::ToSql for Timestamp {
    fn to_sql(
        &self,
        _: &Type,
        output: &mut bytes::BytesMut,
    ) -> Result<postgres_types::IsNull, Box<dyn std::error::Error + Sync + Send>> {
        // PostgreSQL counts microseconds from 2000-01-01.
        let relative = self
            .0
            .checked_sub(946_684_800_000_000)
            .ok_or("timestamp out of range")?;
        output.extend_from_slice(&relative.to_be_bytes());
        Ok(postgres_types::IsNull::No)
    }

    fn accepts(ty: &Type) -> bool {
        *ty == Type::TIMESTAMP
    }

    postgres_types::to_sql_checked!();
}

impl pgwire::types::ToSqlText for Timestamp {
    fn to_sql_text(
        &self,
        _: &Type,
        output: &mut bytes::BytesMut,
        options: &pgwire::types::format::FormatOptions,
    ) -> Result<postgres_types::IsNull, Box<dyn std::error::Error + Sync + Send>> {
        if !options.date_style.starts_with("ISO") {
            let local = chrono::DateTime::from_timestamp_micros(self.0).ok_or("timestamp out of range")?.naive_utc();
            if options.date_style.starts_with("Postgres") {
                let pattern = if options.date_style.ends_with("DMY") {
                    "%a %d %b %H:%M:%S"
                } else {
                    "%a %b %d %H:%M:%S"
                };
                let fraction = self.0.rem_euclid(1_000_000);
                let mut text = local.format(pattern).to_string();
                if fraction != 0 {
                    text.push_str(format!(".{fraction:06}").trim_end_matches('0'));
                }
                text.push_str(&local.format(" %Y").to_string());
                output.extend_from_slice(text.as_bytes());
                return Ok(postgres_types::IsNull::No);
            }
            return pgwire::types::ToSqlText::to_sql_text(&local, &Type::TIMESTAMP, output, options);
        }
        let text = row_data::Temporal::DateTime(Some(self.0))
            .iso_text()
            .ok_or("timestamp out of range")?;
        output.extend_from_slice(text.as_bytes());
        Ok(postgres_types::IsNull::No)
    }
}

fn temporal_parameter(raw: &[u8], ty: &Type, binary: bool) -> PgWireResult<row_data::Temporal> {
    use row_data::{DateRepresentation, FractionalSecondsMode, Temporal};
    if binary {
        let invalid = || {
            error(
                SqlState::INVALID_BINARY_REPRESENTATION,
                "invalid binary date or timestamp",
            )
        };
        return if *ty == Type::DATE {
            let days = i32::from_be_bytes(raw.try_into().map_err(|_| invalid())?);
            Ok(Temporal::Date(Some(
                days.checked_add(10_957).ok_or_else(invalid)?,
            )))
        } else {
            let micros = i64::from_be_bytes(raw.try_into().map_err(|_| invalid())?);
            Ok(Temporal::DateTime(Some(
                micros
                    .checked_add(946_684_800_000_000)
                    .ok_or_else(invalid)?,
            )))
        };
    }
    let target = if *ty == Type::DATE {
        sql_types::TemporalType::Date
    } else {
        sql_types::TemporalType::DateTime(sql_types::FractionalSecondsPrecision::new(6).unwrap())
    };
    Temporal::parse_canonical_literal(
        raw,
        target,
        DateRepresentation::Epoch,
        FractionalSecondsMode::Round,
    )
    .ok_or_else(|| {
        error(
            if Temporal::field_overflow(raw) {
                SqlState::DATETIME_FIELD_OVERFLOW
            } else {
                SqlState::INVALID_DATETIME_FORMAT
            },
            "invalid date or timestamp",
        )
    })
}
