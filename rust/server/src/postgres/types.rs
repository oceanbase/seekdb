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
use ::sql_types::{SqlType, Oid};
use charset::CharacterSet;
use pgwire::api::portal::{Format, Portal};
use pgwire::api::results::{DataRowEncoder, FieldFormat, FieldInfo};
use pgwire::api::Type;
use pgwire::error::PgWireResult;
use pgwire::messages::data::DataRow;
use postgres_types::Kind;
use sql::SelectColumn;
use sql_error::SqlState;
use values::{ScalarValue, ScalarValueView};

const PG_ENCODING: CharacterSet = CharacterSet::Utf8mb4;

use super::catalog_value::{ArrayField, InternalChar, Object, SystemId};
use super::errors::error;
use super::numeric::{Float, Numeric};
use super::Prepared;

// pgwire echoes supplied types in ParameterDescription. Check them before
// the parser turns both an unknown OID and an inferred parameter into None.
pub(super) fn check_parameter_oids(oids: &[u32]) -> PgWireResult<()> {
    for &oid in oids {
        if oid != 0
            && (Type::from_oid(oid).is_none() || Oid(oid).as_builtin().is_none_or(|ty| ty.pseudo() || !ty.sql_type().supports_value()))
        {
            return Err(error(
                SqlState::FEATURE_NOT_SUPPORTED,
                format!("unsupported PostgreSQL parameter type OID {oid}"),
            ));
        }
    }
    Ok(())
}

fn text_parameter(ty: Oid, bytes: &[u8]) -> PgWireResult<ScalarValue> {
    let raw = std::str::from_utf8(bytes)
        .map_err(|_| error(SqlState::CHARACTER_NOT_IN_REPERTOIRE, "invalid UTF-8 in parameter"))?;
    sql::postgres_input(raw.to_owned(), ty, -1)
        .map_err(super::errors::query_error)
}

fn network_parameter(ty: Oid, bytes: &[u8], format: FieldFormat) -> PgWireResult<ScalarValue> {
    if format == FieldFormat::Text {
        return text_parameter(ty, bytes);
    }
    let invalid = || error(SqlState::INVALID_BINARY_REPRESENTATION, "invalid binary network address");
    if bytes.len() < 4 {
        return Err(error(SqlState::PROTOCOL_VIOLATION, "insufficient data left in message"));
    }
    let raw = postgres_protocol::types::inet_from_sql(bytes).map_err(|_| invalid())?;
    let network = sql_types::postgres::Network::new(raw.addr(), raw.netmask(), ty == Oid::CIDR)
        .ok_or_else(invalid)?;
    ScalarValue::text(network.to_string().into_bytes().into(), charset::TextCollation::C)
        .map_err(|_| invalid())
}

fn array_parameter(ty: Oid, bytes: &[u8], format: FieldFormat) -> PgWireResult<ScalarValue> {
    use fallible_iterator::FallibleIterator;
    if format == FieldFormat::Text {
        return text_parameter(ty, bytes);
    }
    let invalid = || error(SqlState::INVALID_BINARY_REPRESENTATION, "invalid binary array");
    let input = postgres_protocol::types::array_from_sql(bytes).map_err(|_| invalid())?;
    let element = ty.array_element().ok_or_else(invalid)?;
    if element.0 != input.element_type() {
        return Err(invalid());
    }
    let mut dimensions = input.dimensions();
    let lower = dimensions.next().map_err(|_| invalid())?.map_or(1, |dim| dim.lower_bound);
    if dimensions.next().map_err(|_| invalid())?.is_some() {
        return Err(error(SqlState::FEATURE_NOT_SUPPORTED, "multidimensional arrays are not supported"));
    }
    let mut values = input.values();
    let mut elements = Vec::new();
    while let Some(item) = values.next().map_err(|_| invalid())? {
        let text = match item {
            None => None,
            Some(data) => Some(match element {
                Oid::UUID => sql_types::postgres::Uuid::from_slice(data).map_err(|_| invalid())?.to_string(),
                Oid::TID => SystemId::decode(&Type::TID, data, true)
                    .and_then(sql_types::postgres::TupleId::unpack).ok_or_else(invalid)?.to_string(),
                Oid::FLOAT4 => sql_types::postgres::FloatText(
                    f32::from_be_bytes(data.try_into().map_err(|_| invalid())?)
                ).to_string(),
                Oid::FLOAT8 => sql_types::postgres::FloatText(
                    f64::from_be_bytes(data.try_into().map_err(|_| invalid())?)
                ).to_string(),
                Oid::INT8 => i64::from_be_bytes(data.try_into().map_err(|_| invalid())?).to_string(),
                Oid::INT4 => i32::from_be_bytes(data.try_into().map_err(|_| invalid())?).to_string(),
                Oid::INT2 => i16::from_be_bytes(data.try_into().map_err(|_| invalid())?).to_string(),
                Oid::OID => u32::from_be_bytes(data.try_into().map_err(|_| invalid())?).to_string(),
                Oid::TEXT => std::str::from_utf8(data).map_err(|_| invalid())?.to_owned(),
                _ => return Err(invalid()),
            }),
        };
        elements.push(text);
    }
    let array = sql_types::postgres::Array { lower, elements };
    Ok(ScalarValue::text(array.to_string().into_bytes().into(), charset::TextCollation::C)
        .map_err(|_| invalid())?)
}

fn wire_type(ty: Oid) -> error::Result<Type> {
    Type::from_oid(ty.0).ok_or_else(sql_error::unsupported)
}

pub(super) fn parameter_type(ty: Option<&SqlType>) -> PgWireResult<Type> {
    let Some(ty) = ty else {
        return Ok(Type::TEXT);
    };
    ty.builtin()
        .ok_or_else(sql_error::unsupported)
        .and_then(wire_type)
        .map_err(super::errors::query_error)
}

fn output_type(ty: &SqlType) -> error::Result<(Type, i16)> {
    if let Some(builtin) = ty.builtin() {
        return Ok((wire_type(builtin)?, builtin.len_bytes()));
    }
    if ty.is_named_enum() {
        // RowDescription needs the database-local OID and type length.
        let pg = Type::new(
            String::new(),
            ty.oid().0,
            Kind::Enum(Vec::new()),
            String::new(),
        );
        return Ok((pg, 4));
    }
    if ty.is_domain() {
        return output_type(ty.base_type());
    }
    if let Some(element) = ty.record_element() {
        let record = Type::new("record".into(), element.0, Kind::Simple, String::new());
        return Ok((Type::new("_record".into(), ty.oid().0, Kind::Array(record), String::new()), -1));
    }
    if ty.is_composite() {
        return Ok((Type::new("record".into(), ty.oid().0, Kind::Simple, String::new()), -1));
    }
    Err(sql_error::unsupported())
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
            let ty = &column.descriptor.sql_type;
            let (data_type, len) = output_type(ty)?;
            let name =
                String::from_utf8(column.name.clone()).map_err(|_| sql_error::invalid_row())?;
            Ok(FieldInfo::new(
                name,
                None,
                None,
                data_type,
                format.format_for(index),
            )
            .with_type_size(len)
            .with_type_modifier(ty.base_type().typmod()))
        })
        .collect()
}

pub(super) fn encode(
    encoder: &mut DataRowEncoder,
    columns: &[SelectColumn],
    values: &[ScalarValue],
    names: sql::ObjectNames<'_>,
    zone: chrono_tz::Tz,
    format: &Format,
) -> error::Result<DataRow> {
    if columns.len() != values.len() {
        return Err(sql_error::invalid_row());
    }
    for (slot, (column, value)) in columns.iter().zip(values).enumerate() {
        if column.descriptor.sql_type.oid() == Oid::REGPROC
            && format.format_for(slot) == FieldFormat::Text
            && !value.is_null()
        {
            let id = value.as_i64().ok().flatten().and_then(|n| u32::try_from(n).ok())
                .ok_or_else(sql_error::invalid_row)?;
            let label = column.procedure_label(Oid(id))?;
            encoder.encode_field(&Object(id, label.into_owned())).map_err(|_| sql_error::invalid_row())?;
            continue;
        }
        encode_value(
            encoder,
            &column.descriptor.sql_type,
            value,
            Some(names),
            zone,
            format.format_for(slot),
        )?;
    }
    Ok(encoder.take_row())
}

fn encode_value(
    encoder: &mut DataRowEncoder,
    ty: &SqlType,
    value: &ScalarValue,
    names: Option<sql::ObjectNames<'_>>,
    zone: chrono_tz::Tz,
    format: FieldFormat,
) -> error::Result<()> {
    let ty = ty.base_type();
    let oid = ty.oid();
    let value = value.view(ty).map_err(|_| sql_error::invalid_row())?;
    let result = match value {
        ScalarValueView::Null(_) => encoder.encode_field(&Option::<i64>::None),
        ScalarValueView::Signed{value,..} if matches!(oid,Oid::REGCLASS|Oid::REGTYPE|Oid::REGROLE | Oid::REGNAMESPACE|Oid::REGPROC|Oid::REGPROCEDURE|Oid::REGOPERATOR)=>{
            let id=u32::try_from(value).map_err(|_|sql_error::invalid_row())?;
            let label=if format==FieldFormat::Text {names.ok_or_else(sql_error::invalid_row)?.label(oid,id)?}else{String::new()};
            encoder.encode_field(&Object(id,label))
        }
        ScalarValueView::Signed{value,..} if oid==Oid::MONEY=>encoder.encode_field(&super::catalog_value::MoneyField(value)),
        ScalarValueView::Signed{value:days,..} if oid==Oid::DATE=>{
            let date=chrono::DateTime::from_timestamp(days.checked_mul(86400).ok_or_else(sql_error::invalid_row)?,0).ok_or_else(sql_error::invalid_row)?.date_naive();
            encoder.encode_field(&date)
        }
        ScalarValueView::Signed{value:micros,..} if matches!(oid,Oid::TIMESTAMP|Oid::TIMESTAMPTZ)=>{
                if oid == Oid::TIMESTAMPTZ && values::Temporal::timestamp_infinity(micros).is_none() {
                    let instant = chrono::DateTime::from_timestamp_micros(micros)
                        .ok_or_else(sql_error::invalid_row)?;
                    let offset = instant.with_timezone(&zone).fixed_offset().offset().local_minus_utc();
                    encoder.encode_field(&Timestamp(micros, Some(offset)))
                } else {
                    encoder.encode_field(&Timestamp(micros, None))
                }
            }
        ScalarValueView::Signed { value, .. } => encode_integer(encoder, oid, value)?,
        ScalarValueView::Float32 { value, .. } => encoder.encode_field(&Float(value)),
        ScalarValueView::Float64 { value, .. } => encoder.encode_field(&Float(value)),
        ScalarValueView::Decimal { value, .. } if oid == Oid::NUMERIC => {
            encoder.encode_field(&Numeric(value.to_sql_text()))
        }
        ScalarValueView::Text { bytes, .. } if oid == Oid::CHAR => {
            let [byte] = bytes else { return Err(sql_error::invalid_row()) };
            encoder.encode_field(&InternalChar(*byte))
        }
        ScalarValueView::Text {
            bytes, collation, ..
        } => {
            let wire = collation
                .charset()
                .convert_to(PG_ENCODING, bytes)
                .map_err(|_| sql_error::invalid_row())?;
            let text = std::str::from_utf8(&wire).map_err(|_| sql_error::invalid_row())?;
            if text.contains('\0') {
                return Err(sql_error::invalid_row());
            }
                match Some(oid) {
                    Some(Oid::JSON | Oid::JSONB) => encoder.encode_field(&super::catalog_value::JsonField(text)),
                    Some(ty @ (Oid::INET | Oid::CIDR)) => {
                        let value = sql_types::postgres::Network::parse(text, ty == Oid::CIDR)
                            .ok_or_else(sql_error::invalid_row)?;
                        encoder.encode_field(&super::catalog_value::NetworkField(value))
                    }
                    Some(ty @ (Oid::LSEG | Oid::BOX | Oid::PATH | Oid::POLYGON)) => {
                        let geometry = sql_types::postgres::Geometry::parse(text, ty).map_err(|_| sql_error::invalid_row())?;
                        encoder.encode_field(&super::catalog_value::GeometryField(geometry))
                    }
                    Some(Oid::INTERVAL) => {
                        let interval = sql::interval::parse(text).map_err(|_| sql_error::invalid_row())?;
                        encoder.encode_field(&super::catalog_value::IntervalField(interval))
                    }
                    Some(Oid::PG_SNAPSHOT) => {
                        let snapshot = sql_types::postgres::PgSnapshot::parse(text).ok_or_else(sql_error::invalid_row)?;
                        encoder.encode_field(&super::catalog_value::SnapshotField(snapshot))
                    }
                    Some(Oid::POINT) => {
                        let point = sql_types::postgres::Point::parse(text).map_err(|_| sql_error::invalid_row())?;
                        encoder.encode_field(&super::catalog_value::PointField(point))
                    }
                    // The array is already formatted. Passing it as a
                    // string to an array encoder would quote the entire
                    // value as one element. Keep the real OID on the field.
                    _ if ty.record_element().is_some() => {
                        if format != FieldFormat::Text {
                            return Err(sql_error::unsupported());
                        }
                        encoder.encode_field_with_type_and_format(&text, &Type::TEXT, format, &Default::default())
                    }
                    Some(ty) if ty.array_element().is_some() => {
                        let mut array = sql_types::postgres::Array::parse(text, ty).ok_or_else(sql_error::invalid_row)?;
                        if ty == Oid::REGCLASS_ARRAY && format == FieldFormat::Text {
                            for item in array.elements.iter_mut().flatten() {
                                let id = item.parse().map_err(|_| sql_error::invalid_row())?;
                                *item = names.ok_or_else(sql_error::invalid_row)?.label(Oid::REGCLASS, id)?;
                            }
                        }
                        encoder.encode_field(&ArrayField { ty, array })
                    }
                    _ => encoder.encode_field(&text),
                }
            }
        ScalarValueView::Binary { bytes, .. } if oid == Oid::UUID => {
            let id = sql_types::postgres::Uuid::from_slice(bytes).map_err(|_| sql_error::invalid_row())?;
            encoder.encode_field(&super::catalog_value::UuidField(id))
        }
        ScalarValueView::Binary { bytes, .. } => encoder.encode_field(&bytes),
        ScalarValueView::NamedEnum { .. } => {
            encoder.encode_field(&value.named_enum_label().map_err(|_| sql_error::invalid_row())?)
        }
        _ => return Err(sql_error::unsupported()),
    };
    result.map_err(|_| sql_error::invalid_row())
}

fn encode_integer(encoder: &mut DataRowEncoder, ty: Oid, value: i64) -> error::Result<PgWireResult<()>> {
    Ok(match ty {
        Oid::BOOL => encoder.encode_field(&(value != 0)),
        Oid::OID => {
            encoder.encode_field(&u32::try_from(value).map_err(|_| sql_error::invalid_row())?)
        }
        Oid::TID|Oid::XID|Oid::XID8|Oid::PG_LSN|Oid::CID=>encoder.encode_field(&SystemId(value)),
        Oid::INT2 => {
            encoder.encode_field(&i16::try_from(value).map_err(|_| sql_error::invalid_row())?)
        }
        Oid::INT4 => {
            encoder.encode_field(&i32::try_from(value).map_err(|_| sql_error::invalid_row())?)
        }
        Oid::INT8 => encoder.encode_field(&value),
        _ => return Err(sql_error::invalid_row()),
    })
}

pub(super) fn parameters(portal: &Portal<Prepared>, zone: Option<&dyn values::TimestampTimeZone>) -> PgWireResult<Vec<ScalarValue>> {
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
    // Parse has already combined supplied and inferred declarations.
    // Describe and decode each parameter with its prepared declaration.
    let text_type = Oid::TEXT.sql_type();
    expected
        .iter()
        .enumerate()
        .map(|(i, ty)| {
            let pg_type = parameter_type(ty.as_ref())?;
            let ty = ty.as_ref().unwrap_or(&text_type);
            let Some(bytes) = portal.parameters[i].as_deref() else {
                return Ok(ScalarValue::NULL);
            };
            let value = match pg_type {
                Type::UUID_ARRAY | Type::TID_ARRAY | Type::INT8_ARRAY | Type::INT4_ARRAY | Type::INT2_ARRAY
                | Type::FLOAT4_ARRAY | Type::FLOAT8_ARRAY
                | Type::OID_ARRAY | Type::TEXT_ARRAY => Some(array_parameter(
                    Oid(pg_type.oid()), portal.parameters[i].as_deref().unwrap(),
                    portal.parameter_format.format_for(i),
                )?),
                Type::JSON | Type::JSONB => {
                    let mut raw = portal.parameters[i].as_deref().unwrap();
                    if pg_type == Type::JSONB && portal.parameter_format.format_for(i) == FieldFormat::Binary {
                        let (&version, data) = raw.split_first()
                            .ok_or_else(|| error(SqlState::PROTOCOL_VIOLATION, "insufficient data left in message"))?;
                        if version != 1 {
                            return Err(error(SqlState::INTERNAL_ERROR, format!("unsupported jsonb version number {version}")));
                        }
                        raw = data;
                    }
                    let input = std::str::from_utf8(raw)
                        .map_err(|_| error(SqlState::INVALID_TEXT_REPRESENTATION, "invalid UTF-8 in JSON"))?;
                    Some(sql::postgres_input(input.to_owned(), Oid(pg_type.oid()), -1)
                        .map_err(super::errors::query_error)?)
                }
                Type::INTERVAL => {
                    let raw = portal.parameters[i].as_deref().unwrap();
                    if portal.parameter_format.format_for(i) == FieldFormat::Binary {
                        // The driver's decoder reads all three components without checking length.
                        if raw.len() < 16 {
                            return Err(error(SqlState::PROTOCOL_VIOLATION, "insufficient data left in message"));
                        }
                        let invalid = || error(SqlState::INVALID_BINARY_REPRESENTATION, "invalid binary interval");
                        if raw.len() != 16 {
                            return Err(invalid());
                        }
                        let interval: pg_interval::Interval = postgres_types::FromSql::from_sql(&pg_type, raw)
                            .map_err(|_| invalid())?;
                        Some(ScalarValue::binary(sql::interval::render(interval).into_bytes().into()))
                    } else {
                        let input = std::str::from_utf8(raw)
                            .map_err(|_| error(SqlState::INVALID_TEXT_REPRESENTATION, "invalid UTF-8 in interval"))?;
                        Some(sql::postgres_input(input.to_owned(), Oid::INTERVAL, -1)
                            .map_err(|_| error(SqlState::INVALID_DATETIME_FORMAT, "invalid interval parameter"))?)
                    }
                }
                Type::UUID => {
                    let bytes = portal.parameters[i].as_deref().unwrap();
                    let id = if portal.parameter_format.format_for(i) == FieldFormat::Binary {
                        if bytes.len() < 16 {
                            return Err(error(SqlState::PROTOCOL_VIOLATION, "insufficient data left in message"));
                        }
                        sql_types::postgres::Uuid::from_slice(bytes)
                            .map_err(|_| error(SqlState::INVALID_BINARY_REPRESENTATION, "invalid binary UUID"))?
                    } else {
                        sql_types::postgres::parse_uuid(bytes)
                            .ok_or_else(|| error(SqlState::INVALID_TEXT_REPRESENTATION, "invalid input syntax for type uuid"))?
                    };
                    Some(ScalarValue::binary(id.as_bytes().as_slice().into()))
                }
                Type::POINT => {
                    let point = if portal.parameter_format.format_for(i) == FieldFormat::Binary {
                        let ([x, y], []) = bytes.as_chunks::<8>() else {
                            return Err(error(SqlState::INVALID_BINARY_REPRESENTATION, "invalid input for point".to_owned()));
                        };
                        sql_types::postgres::Point(f64::from_be_bytes(*x), f64::from_be_bytes(*y))
                    } else {
                        std::str::from_utf8(bytes).ok().and_then(|s| sql_types::postgres::Point::parse(s).ok())
                            .ok_or_else(|| error(SqlState::INVALID_TEXT_REPRESENTATION, "invalid input for point".to_owned()))?
                    };
                    Some(ScalarValue::binary(point.to_string().into_bytes().into()))
                }
                Type::MONEY => {
                    let cents = if portal.parameter_format.format_for(i) == FieldFormat::Binary {
                        i64::from_be_bytes(bytes.try_into().map_err(|_| error(
                            SqlState::INVALID_BINARY_REPRESENTATION, "invalid input for money".to_owned()))?)
                    } else {
                        std::str::from_utf8(bytes).ok()
                            .and_then(sql_types::postgres::Money::parse)
                            .ok_or_else(|| error(SqlState::INVALID_TEXT_REPRESENTATION,
                                "invalid input for money".to_owned()))?.0
                    };
                    Some(ScalarValue::bigint(cents))
                }
                Type::PG_SNAPSHOT => {
                    let bytes = portal.parameters[i].as_deref().unwrap();
                    let snapshot = if portal.parameter_format.format_for(i) == FieldFormat::Binary {
                        let short = || error(SqlState::PROTOCOL_VIOLATION, "insufficient data left in message");
                        let count = u32::from_be_bytes(*bytes.first_chunk().ok_or_else(short)?) as usize;
                        // A snapshot must fit in one PostgreSQL varlena, including
                        // the length word, count and two 64-bit bounds.
                        if count < (1 << 27) - 3 && bytes.len() < 20 + count * 8 {
                            return Err(short());
                        }
                        sql_types::postgres::PgSnapshot::from_binary(bytes)
                            .ok_or_else(|| error(SqlState::INVALID_BINARY_REPRESENTATION, "invalid binary pg_snapshot"))?
                    } else {
                        std::str::from_utf8(bytes).ok().and_then(sql_types::postgres::PgSnapshot::parse)
                            .ok_or_else(|| error(SqlState::INVALID_TEXT_REPRESENTATION, "invalid input for pg_snapshot"))?
                    };
                    Some(ScalarValue::binary(snapshot.to_string().into_bytes().into()))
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
                    Some(ScalarValue::bigint(id))
                }
                Type::REGCLASS_ARRAY | Type::NAME_ARRAY | Type::CHAR_ARRAY => {
                    let kind = ty.oid();
                    let array = if portal.parameter_format.format_for(i) == FieldFormat::Binary {
                        kind.array_element().and_then(|element| ArrayField::decode_binary(bytes, element))
                            .ok_or_else(|| error(SqlState::INVALID_BINARY_REPRESENTATION, format!("invalid input for {pg_type}")))?
                    } else {
                        // regclass names are resolved on the execution snapshot.
                        let input = if kind == Oid::REGCLASS_ARRAY { Oid::TEXT_ARRAY } else { kind };
                        std::str::from_utf8(bytes).ok().filter(|s| !s.contains('\0'))
                            .and_then(|s| sql_types::postgres::Array::parse(s, input))
                            .ok_or_else(|| error(SqlState::INVALID_TEXT_REPRESENTATION, format!("invalid input for {pg_type}")))?
                    };
                    Some(ScalarValue::binary(array.to_string().into_bytes().into()))
                }
                Type::REGCLASS => {
                    if portal.parameter_format.format_for(i) == FieldFormat::Binary {
                        let raw = bytes.try_into().map_err(|_| error(
                            SqlState::INVALID_BINARY_REPRESENTATION, "invalid input for regclass".to_owned()))?;
                        Some(ScalarValue::bigint(u32::from_be_bytes(raw).into()))
                    } else {
                        Some(ScalarValue::binary(bytes.into()))
                    }
                }
                Type::OID => portal
                    .parameter::<u32>(i, &pg_type)?
                    .map(|n| ScalarValue::bigint(n.into())),
                Type::INT2 => portal
                    .parameter::<i16>(i, &pg_type)?
                    .map(ScalarValue::smallint),
                Type::INT4 => portal
                    .parameter::<i32>(i, &pg_type)?
                    .map(ScalarValue::integer),
                Type::INT8 => portal
                    .parameter::<i64>(i, &pg_type)?
                    .map(ScalarValue::bigint),
                Type::FLOAT4 => portal
                    .parameter::<f32>(i, &pg_type)?
                    .map(ScalarValue::float),
                Type::FLOAT8 => portal
                    .parameter::<f64>(i, &pg_type)?
                    .map(ScalarValue::double),
                Type::BOOL => portal
                    .parameter::<bool>(i, &pg_type)?
                    .map(|b| ScalarValue::bigint(i64::from(b))),
                Type::INET | Type::CIDR => Some(network_parameter(ty.oid(), bytes, portal.parameter_format.format_for(i))?),
                Type::BYTEA => Some(if portal.parameter_format.format_for(i) == FieldFormat::Binary {
                    ScalarValue::binary(bytes.into())
                } else {
                    text_parameter(Oid::BYTEA, bytes)?
                }),
                Type::CHAR => {
                    let byte = if portal.parameter_format.format_for(i) == FieldFormat::Binary {
                        let [byte] = bytes else {
                            return Err(error(
                                SqlState::INVALID_BINARY_REPRESENTATION,
                                "expected one byte for binary \"char\" parameter",
                            ));
                        };
                        *byte
                    } else {
                        if bytes.contains(&0) || std::str::from_utf8(bytes).is_err() {
                            return Err(error(
                                SqlState::INVALID_TEXT_REPRESENTATION,
                                "invalid text parameter",
                            ));
                        }
                        values::parse_postgres_char(bytes)
                    };
                    Some(ScalarValue::binary([byte].into()))
                }
                Type::NAME | Type::TEXT | Type::VARCHAR | Type::BPCHAR => {
                    let text = ty.text_collation().ok_or_else(|| {
                        error(SqlState::DATATYPE_MISMATCH, "expected a text parameter type")
                    })?;
                    portal
                        .parameter::<String>(i, &pg_type)?
                        .map(|s| {
                            let invalid = || {
                                error(
                                    SqlState::INVALID_TEXT_REPRESENTATION,
                                    "invalid text parameter",
                                )
                            };
                            if s.contains('\0') {
                                return Err(invalid());
                            }
                            let bytes = PG_ENCODING
                                .convert_to(text.charset(), s.as_bytes())
                                .map_err(|_| invalid())?;
                            Ok(ScalarValue::binary(bytes.into()))
                        })
                        .transpose()?
                }
                Type::TIMESTAMPTZ if portal.parameter_format.format_for(i) == FieldFormat::Text => {
                    let precision = sql_types::FractionalSecondsPrecision::new(6).unwrap();
                    let raw = portal.parameters[i].as_deref().unwrap();
                    let micros = values::Temporal::parse_timestamptz(raw, precision, zone)
                        .ok_or_else(|| error(SqlState::INVALID_DATETIME_FORMAT, "invalid timestamptz parameter"))?;
                    Some(ScalarValue::bigint(micros))
                }
                Type::DATE | Type::TIMESTAMP | Type::TIMESTAMPTZ => {
                    let raw = portal.parameters[i].as_deref().unwrap();
                    let binary = portal.parameter_format.format_for(i) == FieldFormat::Binary;
                    Some(ScalarValue::bigint(match temporal_parameter(raw,&pg_type,binary)?{
    values::Temporal::Date(Some(days))=>days.into(),values::Temporal::DateTime(Some(n))=>n,
    _=>return Err(error(SqlState::INVALID_DATETIME_FORMAT,"invalid temporal parameter"))
}))
                }
                Type::NUMERIC => {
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
                        bytes
                    };
                    Some(
                        ScalarValue::decimal(values::Decimal::from_sql_text(bytes).map_err(
                            |_| {
                                error(
                                    SqlState::INVALID_TEXT_REPRESENTATION,
                                    "invalid numeric parameter",
                                )
                            },
                        )?)
                        .map_err(|_| {
                            error(
                                SqlState::NUMERIC_VALUE_OUT_OF_RANGE,
                                "numeric parameter out of range",
                            )
                        })?,
                    )
                }
                _ => {
                    return Err(error(
                        SqlState::FEATURE_NOT_SUPPORTED,
                        format!("unsupported PostgreSQL parameter type {pg_type}"),
                    ))
                }
            };
            let value = value.unwrap_or(ScalarValue::NULL);
            if ty.oid()==Oid::REGCLASS && value.as_bytes().is_ok(){return Ok(value);}
            value.validate_type(ty).map_err(|_| {
                error(
                    SqlState::DATATYPE_MISMATCH,
                    format!("parameter ${} does not match its declared type", i + 1),
                )
            })?;
            Ok(value)
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use pgwire::api::stmt::StoredStatement;
    use pgwire::messages::extendedquery::Bind;

    #[test]
    fn internal_char_round_trips_binary_bytes_and_text_escapes() {
        let declaration = Oid::CHAR.sql_type();
        let (wire, size) = output_type(&declaration).unwrap();
        assert_eq!((&wire, size), (&Type::CHAR, 1));
        let prepared = std::sync::Arc::new(sql::PreparedStatement::protocol(
            "SELECT $1".into(),
            sql::PreparedMetadata::new(vec![Some(declaration.clone())], Vec::new()),
        ));
        let statement = std::sync::Arc::new(StoredStatement::new(
            String::new(),
            prepared,
            vec![Some(wire)],
        ));
        let decode = |format: FieldFormat, bytes: &[u8]| {
            let bind = Bind::new(
                None,
                None,
                vec![format.value()],
                vec![Some(bytes.to_vec().into())],
                vec![],
            );
            parameters(&Portal::try_new(&bind, statement.clone()).unwrap(), None)
        };
        for (byte, text) in [
            (0, b"".as_slice()),
            (b'A', b"A"),
            (0x7f, b"\x7f"),
            (0x80, b"\\200"),
            (0xc3, b"\\303"),
            (0xff, b"\\377"),
        ] {
            let binary = [byte];
            for (format, payload) in [(FieldFormat::Text, text), (FieldFormat::Binary, &binary)] {
                let values = decode(format, payload).unwrap();
                assert_eq!(values[0].as_bytes().unwrap(), Some(binary.as_slice()));
                let field = FieldInfo::new("c".into(), None, None, Type::CHAR, format);
                let mut encoder = DataRowEncoder::new(vec![field].into());
                encode_value(&mut encoder, &declaration, &values[0], None, chrono_tz::UTC, format).unwrap();
                let expected = [&(payload.len() as i32).to_be_bytes(), payload].concat();
                assert_eq!(encoder.take_row().data.as_ref(), expected);
            }
        }
        assert_eq!(
            decode(FieldFormat::Text, "é".as_bytes()).unwrap(),
            decode(FieldFormat::Binary, &[0xc3]).unwrap()
        );
        for malformed in [b"\\30".as_slice(), b"\\308", b"\\303x"] {
            assert_eq!(
                decode(FieldFormat::Text, malformed).unwrap(),
                decode(FieldFormat::Binary, b"\\").unwrap()
            );
        }
        assert!(decode(FieldFormat::Binary, b"").is_err());
        assert!(decode(FieldFormat::Binary, b"ab").is_err());
        assert!(decode(FieldFormat::Text, &[0xc3]).is_err());
    }

    #[test]
    fn named_enum_uses_its_catalog_oid_and_binary_label() {
        let state = SqlType::named_enum(Oid(13070), [(Oid(13075), "a,b".into())]).unwrap();
        let member = ScalarValue::named_enum(&state, Oid(13075)).unwrap();
        let (pg, size) = output_type(&state).unwrap();
        assert_eq!((pg.oid(), size), (13070, 4));
        let field = FieldInfo::new("item".into(), None, None, pg, FieldFormat::Binary)
            .with_type_size(size);
        let mut encoder = DataRowEncoder::new(vec![field].into());
        encode_value(&mut encoder, &state, &member, None, chrono_tz::UTC, FieldFormat::Binary).unwrap();
        assert_eq!(encoder.take_row().data.as_ref(), b"\0\0\0\x03a,b");

        let opaque = SqlType::opaque(Oid(19000), -1, Oid::INVALID).unwrap();
        assert!(output_type(&opaque).is_err());
    }

    #[test]
    fn bind_decodes_data_and_nulls_using_prepared_declarations() {
        assert!(check_parameter_oids(&[0, Type::OID.oid()]).is_ok());
        assert!(check_parameter_oids(&[Type::DATE.oid(), Type::TIMESTAMP.oid()]).is_ok());
        assert!(check_parameter_oids(&[Type::TIME.oid()]).is_err());
        assert!(check_parameter_oids(&[Type::RECORD.oid()]).is_err());
        assert!(check_parameter_oids(&[u32::MAX]).is_err());
        let types = [Oid::OID, Oid::BOOL, Oid::NUMERIC, Oid::VARCHAR, Oid::INTERVAL, Oid::INTERVAL].map(Oid::sql_type);
        let prepared = std::sync::Arc::new(sql::PreparedStatement::protocol(
            "SELECT $1, $2, $3, $4, $5, $6".into(),
            sql::PreparedMetadata::new(types.iter().cloned().map(Some).collect(), Vec::new()),
        ));
        let statement = StoredStatement::new(String::new(), prepared, vec![Some(Type::OID)]);
        let bind = Bind::new(
            None,
            None,
            vec![1, 1, 0, 0, 0, 1],
            vec![
                Some(u32::MAX.to_be_bytes().to_vec().into()),
                Some(vec![1].into()),
                Some("1.235".into()),
                None,
                Some("1 month 2 days 03:04:05".into()),
                Some([11_045_000_000i64.to_be_bytes().as_slice(),
                      &2i32.to_be_bytes(), &1i32.to_be_bytes()].concat().into()),
            ],
            vec![],
        );
        let portal = Portal::try_new(&bind, statement.into()).unwrap();
        let values = parameters(&portal, None).unwrap();
        assert_eq!(values.len(), types.len());
        assert!(matches!(values[3].view(&types[3]).unwrap(), ScalarValueView::Null(_)));
        assert_eq!(values[0].as_i64().unwrap(), Some(u32::MAX.into()));
        assert_eq!(values[1].as_i64().unwrap(), Some(1));
        assert_eq!(values[2].as_decimal().unwrap().unwrap().to_sql_text(), "1.235");
        assert!(values[3].is_null());
        assert_eq!(values[4].as_bytes().unwrap().unwrap(), b"1 mon 2 days 03:04:05");
        assert_eq!(values[5].as_bytes().unwrap(), values[4].as_bytes().unwrap());
    }
}

#[derive(Debug)]
struct Timestamp(i64, Option<i32>);

impl postgres_types::ToSql for Timestamp {
    fn to_sql(
        &self,
        _: &Type,
        output: &mut bytes::BytesMut,
    ) -> Result<postgres_types::IsNull, Box<dyn std::error::Error + Sync + Send>> {
        // PostgreSQL counts microseconds from 2000-01-01.
        let relative = if values::Temporal::timestamp_infinity(self.0).is_some() {
            self.0
        } else {
            self.0.checked_sub(946_684_800_000_000).ok_or("timestamp out of range")?
        };
        output.extend_from_slice(&relative.to_be_bytes());
        Ok(postgres_types::IsNull::No)
    }

    fn accepts(ty: &Type) -> bool {
        matches!(*ty, Type::TIMESTAMP | Type::TIMESTAMPTZ)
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
        if let Some(text) = values::Temporal::timestamp_infinity(self.0) {
            output.extend_from_slice(text.as_bytes());
            return Ok(postgres_types::IsNull::No);
        }
        if let Some(offset) = self.1 {
            let text = values::Temporal::timestamptz_text(self.0, offset)
                .ok_or("timestamp out of range")?;
            output.extend_from_slice(text.as_bytes());
            return Ok(postgres_types::IsNull::No);
        }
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
        let text = values::Temporal::DateTime(Some(self.0))
            .iso_text()
            .ok_or("timestamp out of range")?;
        output.extend_from_slice(text.as_bytes());
        Ok(postgres_types::IsNull::No)
    }
}

fn temporal_parameter(raw: &[u8], ty: &Type, binary: bool) -> PgWireResult<values::Temporal> {
    use values::{DateRepresentation, FractionalSecondsMode, Temporal};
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
            let value = if Temporal::timestamp_infinity(micros).is_some() {
                micros
            } else {
                micros.checked_add(946_684_800_000_000)
                    .filter(|n| Temporal::timestamp_infinity(*n).is_none())
                    .ok_or_else(invalid)?
            };
            Ok(Temporal::DateTime(Some(value)))
        };
    }
    if *ty == Type::TIMESTAMP {
        if let Some(value) = Temporal::parse_timestamp_infinity(raw) {
            return Ok(Temporal::DateTime(Some(value)));
        }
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
