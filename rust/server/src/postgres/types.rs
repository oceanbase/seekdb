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

use super::array::ArrayField;
use super::catalog_value::{InternalChar, Object, SystemId};
use super::errors::error;
use super::numeric::{Float, Numeric};
use super::Prepared;

// Resolve Parse hints here so types newer than postgres-types are not
// silently treated as untyped parameters. Only OID zero requests inference.
pub(super) fn check_parameter_oids(oids: &[u32]) -> PgWireResult<Vec<Option<Type>>> {
    oids.iter().map(|&oid| {
        if oid == 0 {
            return Ok(None);
        }
        Oid(oid).as_builtin()
            .filter(|ty| !ty.pseudo() && ty.sql_type().supports_value())
            .and_then(|ty| wire_type(ty).ok())
            .map(Some)
            .ok_or_else(|| error(
                SqlState::FEATURE_NOT_SUPPORTED,
                format!("unsupported PostgreSQL parameter type OID {oid}"),
            ))
    }).collect()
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

fn wire_type(ty: Oid) -> error::Result<Type> {
    if matches!(ty, Oid::OID8 | Oid::REGDATABASE) {
        return Ok(Type::new(ty.name().into(), ty.0, Kind::Simple, "pg_catalog".into()));
    }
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
    if let Some(size) = ty.native_size() {
        return Ok((Type::new(String::new(), ty.oid().0, Kind::Simple, String::new()), size));
    }
    if ty.is_domain() {
        return output_type(ty.base_type());
    }
    if ty.range_subtype().is_some() {
        return Ok((Type::new("range".into(), ty.oid().0, Kind::Simple, String::new()), -1));
    }
    if let Some(element) = ty.enum_element() {
        let pg = Type::new(String::new(), element.oid().0, Kind::Enum(Vec::new()), String::new());
        return Ok((Type::new(String::new(), ty.oid().0, Kind::Array(pg), String::new()), -1));
    }
    if let Some(element) = ty.record_element() {
        let record = Type::new("record".into(), element.0, Kind::Simple, String::new());
        return Ok((Type::new("_record".into(), ty.oid().0, Kind::Array(record), String::new()), -1));
    }
    if ty.is_composite() || ty.record_fields().is_some() {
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

// Result-local only. Object labels still use the current execution snapshot.
pub(super) struct RowEncoder {
    row: DataRowEncoder,
    columns: Vec<ColumnEncoding>,
}

struct ColumnEncoding {
    options: std::sync::Arc<pgwire::types::format::FormatOptions>,
    base: SqlType,
    format: FieldFormat,
    text: TextOutput,
    procedure_label: bool,
    record: std::cell::OnceCell<Vec<Oid>>,
}

#[derive(Clone, Copy)]
enum TextOutput {
    Plain,
    Json,
    Network,
    Geometry,
    Line,
    Clock,
    Interval,
    Snapshot,
    Point,
    TextOnly,
    Array,
}

impl ColumnEncoding {
    fn new(ty: &SqlType, format: FieldFormat, options: std::sync::Arc<pgwire::types::format::FormatOptions>) -> Self {
        let base = ty.base_type();
        let text = match base.oid() {
            Oid::JSON | Oid::JSONB => TextOutput::Json,
            Oid::INET | Oid::CIDR => TextOutput::Network,
            Oid::LSEG | Oid::BOX | Oid::PATH | Oid::POLYGON => TextOutput::Geometry,
            Oid::TIME | Oid::TIME_WITH_TIME_ZONE => TextOutput::Clock,
            Oid::INTERVAL => TextOutput::Interval,
            Oid::PG_SNAPSHOT | Oid::TXID_SNAPSHOT => TextOutput::Snapshot,
            Oid::PG_NDISTINCT | Oid::PG_DEPENDENCIES | Oid::RECORD => TextOutput::TextOnly,
            Oid::LINE => TextOutput::Line,
            Oid::POINT => TextOutput::Point,
            _ if base.record_element().is_some() || base.record_fields().is_some() || base.is_composite() => TextOutput::TextOnly,
            oid if oid.array_element().is_some() || base.enum_element().is_some() => TextOutput::Array,
            _ => TextOutput::Plain,
        };
        Self {
            options,
            base: base.clone(),
            format,
            text,
            record: Default::default(),
            procedure_label: ty.oid() == Oid::REGPROC && format == FieldFormat::Text,
        }
    }
}

impl RowEncoder {
    pub(super) fn new(columns: &[SelectColumn], fields: Vec<FieldInfo>) -> Self {
        let columns = columns.iter().zip(&fields)
            .map(|(column, field)| ColumnEncoding::new(&column.descriptor.sql_type, field.format(), field.format_options().clone()))
            .collect();
        Self { row: DataRowEncoder::new(fields.into()), columns }
    }

    pub(super) fn encode(
        &mut self,
        columns: &[SelectColumn],
        values: &[ScalarValue],
        names: sql::ObjectNames<'_>,
        zone: &dyn values::TimestampTimeZone,
    ) -> error::Result<DataRow> {
        if columns.len() != values.len() || self.columns.len() != values.len() {
            return Err(sql_error::invalid_row());
        }
        for ((encoding, column), value) in self.columns.iter().zip(columns).zip(values) {
            if column.descriptor.sql_type.native_size().is_some() && !value.is_null() {
                if encoding.format != FieldFormat::Text { return Err(sql_error::unsupported()); }
                let bytes = value.as_bytes().ok().flatten().ok_or_else(sql_error::invalid_row)?;
                let text = names.native_text(&column.descriptor.sql_type, bytes)?;
                self.row.encode_field(&text).map_err(|_| sql_error::invalid_row())?;
            } else if encoding.procedure_label && !value.is_null() {
                let id = value.as_i64().ok().flatten().and_then(|n| u32::try_from(n).ok())
                    .ok_or_else(sql_error::invalid_row)?;
                let label = column.procedure_label(Oid(id))?;
                self.row.encode_field(&Object(id, label.into_owned())).map_err(|_| sql_error::invalid_row())?;
            } else {
                encode_value(&mut self.row, encoding, value, Some(names), zone)?;
            }
        }
        Ok(self.row.take_row())
    }
}

fn timestamp_text(
    text: String, zoned: bool, style: sql_types::postgres::DateStyle, zone: &dyn values::TimestampTimeZone,
) -> error::Result<String> {
    // Compound values store ISO timestamps normalized to UTC.
    if values::Temporal::parse_timestamp_infinity(text.as_bytes()).is_some() { return Ok(text); }
    let instant = sql::postgres_input(text, Oid::TIMESTAMP, -1).map_err(|_| sql_error::invalid_row())?;
    let micros = instant.as_i64().ok().flatten().ok_or_else(sql_error::invalid_row)?;
    let seconds = sql_types::postgres::timestamp::unix_seconds(micros);
    let name;
    let offset = if zoned {
        name = zone.abbreviation_at_utc(seconds).unwrap_or_default();
        Some((zone.offset_at_utc(seconds).map_err(|_| sql_error::invalid_row())?, name.as_str()))
    } else { None };
    style.timestamp(micros, offset).ok_or_else(sql_error::invalid_row)
}

fn record_text<'a>(
    text: &'a str, encoding: &ColumnEncoding, names: Option<sql::ObjectNames<'_>>, zone: &dyn values::TimestampTimeZone,
) -> error::Result<std::borrow::Cow<'a, str>> {
    use sql_types::postgres::DateStyle;
    let element = encoding.base.record_element().and_then(sql_types::SqlType::composite);
    let ty = element.as_ref().unwrap_or(&encoding.base);
    if !ty.is_composite() && ty.record_fields().is_none() { return Ok(text.into()); }
    values::record::LayoutChange::check(text.as_bytes()).map_err(|_| sql_error::datum_version_mismatch())?;
    let Some(names) = names else { return Ok(text.into()) };
    if encoding.record.get().is_none() {
        let types = names.record_types(ty)?;
        let _ = encoding.record.set(types);
    }
    let types = encoding.record.get().ok_or_else(sql_error::invalid_row)?;
    let style = DateStyle::parse(&encoding.options.date_style);
    if !types.iter().any(|t| *t == Oid::TIMESTAMPTZ ||
        (!matches!(style, DateStyle::Iso) && matches!(*t, Oid::DATE | Oid::TIMESTAMP))) {
        return Ok(text.into());
    }
    if element.is_some() {
        // Decode array quoting before applying the record's field escaping.
        let mut array = sql_types::postgres::Array::parse(text, Oid::TEXT_ARRAY)
            .ok_or_else(sql_error::invalid_row)?;
        for row in array.elements.iter_mut().flatten() {
            *row = format_record(row, types, style, zone)?;
        }
        return Ok(array.to_string().into());
    }
    Ok(format_record(text, types, style, zone)?.into())
}

fn format_range(raw:&str,oid:Oid,style:sql_types::postgres::DateStyle,zone:&dyn values::TimestampTimeZone)->error::Result<String>{
    use sql_types::postgres::{range::{parse_range,parse_multirange,Range},DateValue,DateOrder};
    use std::ops::Bound;
    let family=oid.range_family().ok_or_else(sql_error::invalid_row)?;
    let format=|mut span:Range<String>| -> error::Result<String>{
        if let Range::Span{lower,upper}=&mut span{
            for bound in [lower,upper]{
                let (Bound::Included(v)|Bound::Excluded(v))=bound else{continue};
                *v=match family.subtype {
                    Oid::DATE=>DateValue::parse(v,DateOrder::Ymd).map_err(|_|sql_error::invalid_row())?.text(style),
                    Oid::TIMESTAMP|Oid::TIMESTAMPTZ=>timestamp_text(std::mem::take(v),family.subtype==Oid::TIMESTAMPTZ,style,zone)?,
                    _=>return Err(sql_error::invalid_row())
                };
            }
        }
        Ok(span.to_string())
    };
    if oid.is_multirange(){
        let spans=parse_multirange(raw).map_err(|_|sql_error::invalid_row())?.into_iter().map(format).collect::<error::Result<Vec<_>>>()?;
        Ok(format!("{{{}}}",spans.join(",")))
    }else{
        format(parse_range(raw).map_err(|_|sql_error::invalid_row())?)
    }
}

fn format_record(
    text: &str, types: &[Oid], style: sql_types::postgres::DateStyle,
    zone: &dyn values::TimestampTimeZone,
) -> error::Result<String> {
    use sql_types::postgres::DateValue;
    let fields = values::record::parse(text.as_bytes()).map_err(|error| match error {
            values::Error::DatumVersionMismatch => sql_error::datum_version_mismatch(),
            _ => sql_error::invalid_row(),
        })?;
    if fields.len() != types.len() { return Err(sql_error::invalid_row()); }
    let mut out = vec![b'('];
    for (i, (field, &oid)) in fields.into_iter().zip(types).enumerate() {
        if i > 0 { out.push(b','); }
        let Some(field) = field else { continue };
        let formatted = match oid {
            Oid::DATE => {
                let day = sql::postgres_input(String::from_utf8(field)?, oid, -1)?;
                day.as_i64().ok().flatten().and_then(|n| i32::try_from(n).ok()).and_then(DateValue::from_days)
                    .ok_or_else(sql_error::invalid_row)?.text(style)
            }
            Oid::TIMESTAMP | Oid::TIMESTAMPTZ => {
                timestamp_text(String::from_utf8(field)?, oid == Oid::TIMESTAMPTZ, style, zone)?
            }
            _ => {
                values::record::append(&mut out, &field);
                continue;
            }
        };
        values::record::append(&mut out, formatted.as_bytes());
    }
    out.push(b')');
    Ok(String::from_utf8(out)?)
}

fn encode_value(
    encoder: &mut DataRowEncoder,
    encoding: &ColumnEncoding,
    value: &ScalarValue,
    names: Option<sql::ObjectNames<'_>>,
    zone: &dyn values::TimestampTimeZone,
) -> error::Result<()> {
    let ty = &encoding.base;
    let format = encoding.format;
    let oid = ty.oid();
    let native_text = oid == Oid::TEXT && value.is_native_text();
    let value = value.view(ty).map_err(|_| sql_error::invalid_row())?;
    let result = match value {
        ScalarValueView::Null(_) => encoder.encode_field(&Option::<i64>::None),
        ScalarValueView::Signed{value,..} if matches!(oid,Oid::REGCLASS|Oid::REGTYPE|Oid::REGROLE | Oid::REGNAMESPACE|Oid::REGPROC|Oid::REGPROCEDURE|Oid::REGOPERATOR | Oid::REGOPER | Oid::REGCOLLATION | Oid::REGDATABASE | Oid::REGDICTIONARY)=>{
            let id=u32::try_from(value).map_err(|_|sql_error::invalid_row())?;
            let label=if format==FieldFormat::Text {names.ok_or_else(sql_error::invalid_row)?.label(oid,id)?}else{String::new()};
            encoder.encode_field(&Object(id,label))
        }
        ScalarValueView::Signed { value, .. } if oid == Oid::REGCONFIG => {
            let id = u32::try_from(value).map_err(|_| sql_error::invalid_row())?;
            encoder.encode_field(&Object(id, sql_types::postgres::SearchConfig::label(id)))
        }
        ScalarValueView::Signed{value,..} if oid==Oid::MONEY=>encoder.encode_field(&super::catalog_value::MoneyField(value)),
        ScalarValueView::Signed{value:days,..} if oid==Oid::DATE=>{
            let date = i32::try_from(days).ok().and_then(sql_types::postgres::DateValue::from_days)
                .ok_or_else(sql_error::invalid_row)?;
            encoder.encode_field(&super::catalog_value::DateField(date))
        }
        ScalarValueView::Signed{value:micros,..} if matches!(oid,Oid::TIMESTAMP|Oid::TIMESTAMPTZ)=>{
            let offset = if oid == Oid::TIMESTAMPTZ && format == FieldFormat::Text
                && values::Temporal::timestamp_infinity(micros).is_none() {
                let seconds = sql_types::postgres::timestamp::unix_seconds(micros);
                let east = zone.offset_at_utc(seconds).map_err(|_| sql_error::invalid_row())?;
                Some((east, zone.abbreviation_at_utc(seconds).unwrap_or_default()))
            } else {
                None
            };
            encoder.encode_field(&Timestamp(micros, offset))
        }
        ScalarValueView::Signed { value, .. } => encode_integer(encoder, oid, value)?,
        ScalarValueView::Float32 { value, .. } => encoder.encode_field(&Float(value)),
        ScalarValueView::Float64 { value, .. } => encoder.encode_field(&Float(value)),
        ScalarValueView::Decimal { value, .. } if oid == Oid::NUMERIC => {
            encoder.encode_field(&Numeric(value.to_sql_text()))
        }
        ScalarValueView::Text { bytes, .. } if native_text => {
            encoder.encode_field(&super::catalog_value::NativeText(bytes))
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
            match encoding.text {
                TextOutput::Json => encoder.encode_field(&super::catalog_value::JsonField(text)),
                TextOutput::Network => {
                    let value = sql_types::postgres::Network::parse(text, oid == Oid::CIDR)
                        .ok_or_else(sql_error::invalid_row)?;
                    encoder.encode_field(&super::catalog_value::NetworkField(value))
                }
                TextOutput::Line => {
                    let line = sql_types::postgres::Line::parse(text).map_err(|_| sql_error::invalid_row())?;
                    encoder.encode_field(&super::catalog_value::LineField(line))
                }
                TextOutput::Geometry => {
                    let geometry = sql_types::postgres::Geometry::parse(text, oid).map_err(|_| sql_error::invalid_row())?;
                    encoder.encode_field(&super::catalog_value::GeometryField(geometry))
                }
                TextOutput::Clock => {
                    let clock = sql_types::postgres::time::Time::from_storage(text, oid == Oid::TIME_WITH_TIME_ZONE)
                        .map_err(|_| sql_error::invalid_row())?;
                    encoder.encode_field(&super::catalog_value::ClockField(clock))
                }
                TextOutput::Interval => {
                    let interval = sql::interval::parse(text).map_err(|_| sql_error::invalid_row())?;
                    encoder.encode_field(&super::catalog_value::IntervalField(interval))
                }
                TextOutput::Snapshot => {
                    let snapshot = sql_types::postgres::PgSnapshot::parse(text).ok_or_else(sql_error::invalid_row)?;
                    encoder.encode_field(&super::catalog_value::SnapshotField(snapshot))
                }
                TextOutput::Point => {
                    let point = sql_types::postgres::Point::parse(text).map_err(|_| sql_error::invalid_row())?;
                    encoder.encode_field(&super::catalog_value::PointField(point))
                }
                // Keep the declared OID without presenting formatted text
                // as a binary representation of the declared type.
                TextOutput::TextOnly => {
                    if format != FieldFormat::Text {
                        return Err(sql_error::unsupported());
                    }
                    let rendered = record_text(text, encoding, names, zone)?;
                    encoder.encode_field_with_type_and_format(&rendered.as_ref(), &Type::TEXT, format, &Default::default())
                }
                TextOutput::Array => {
                    let resolved;
                    let text = if ty.enum_element().is_some() {
                        resolved = ty.enum_array_text(text).ok_or_else(sql_error::invalid_row)?;
                        &resolved
                    } else if matches!(oid, Oid::TIMESTAMP_ARRAY | Oid::TIMESTAMPTZ_ARRAY | Oid::INTERVAL_ARRAY)
                        && format == FieldFormat::Text {
                        let mut array = sql_types::postgres::Array::parse(text, oid)
                            .ok_or_else(sql_error::invalid_row)?;
                        let options = &encoding.options;
                        let style = sql_types::postgres::DateStyle::parse(&options.date_style);
                        for item in array.elements.iter_mut().flatten() {
                            if oid == Oid::INTERVAL_ARRAY {
                                let duration = sql::interval::parse(item).map_err(|_| sql_error::invalid_row())?;
                                *item = sql::interval::format(duration, &options.interval_style);
                            } else {
                                *item = timestamp_text(std::mem::take(item), oid == Oid::TIMESTAMPTZ_ARRAY, style, zone)?;
                            }
                        }
                        resolved = array.to_string();
                        &resolved
                    } else if matches!(oid, Oid::REGCLASS_ARRAY | Oid::REGTYPE_ARRAY) && format == FieldFormat::Text {
                        // Stored OIDs need the current statement's object names.
                        let mut array = sql_types::postgres::Array::parse(text, oid)
                            .ok_or_else(sql_error::invalid_row)?;
                        for item in array.elements.iter_mut().flatten() {
                            let id = item.parse().map_err(|_| sql_error::invalid_row())?;
                            *item = names.ok_or_else(sql_error::invalid_row)?.label(oid.array_element().ok_or_else(sql_error::invalid_row)?, id)?;
                        }
                        resolved = array.to_string();
                        &resolved
                    } else {
                        text
                    };
                    encoder.encode_field(&ArrayField { ty: oid, text, enum_element: ty.enum_element().map(SqlType::oid) })
                }
                TextOutput::Plain if oid.range_family().is_some_and(|f|matches!(f.subtype,Oid::DATE|Oid::TIMESTAMP|Oid::TIMESTAMPTZ))=>{
                    let style = sql_types::postgres::DateStyle::parse(&encoding.options.date_style);
                    let formatted=format_range(text,oid,style,zone)?;
                    encoder.encode_field(&formatted.as_str())
                }
                TextOutput::Plain => encoder.encode_field(&text),
            }
        }
        ScalarValueView::Binary { bytes, .. } if matches!(oid, Oid::BIT | Oid::VARBIT) => {
            encoder.encode_field(&super::catalog_value::BitField(bytes))
        }
        ScalarValueView::Binary { bytes, .. } if matches!(oid, Oid::MACADDR | Oid::MACADDR8) => {
            encoder.encode_field(&super::catalog_value::MacField(bytes))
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
        Oid::TID|Oid::XID|Oid::XID8|Oid::OID8|Oid::PG_LSN|Oid::CID=>encoder.encode_field(&SystemId(value)),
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
            let format = portal.parameter_format.format_for(i);
            let binary = format == FieldFormat::Binary;
            let value = match pg_type {
                // Use the SQL input functions for text so range and syntax errors
                // have the same SQLSTATE as casts and COPY.
                Type::TIMESTAMPTZ_ARRAY | Type::INTERVAL_ARRAY | Type::TIMESTAMP_ARRAY | Type::XID_ARRAY | Type::INT2_VECTOR_ARRAY | Type::OID_VECTOR_ARRAY
                | Type::BIT | Type::VARBIT | Type::MACADDR | Type::MACADDR8 | Type::LINE | Type::POINT | Type::MONEY | Type::PG_SNAPSHOT | Type::TXID_SNAPSHOT | Type::INTERVAL if !binary => {
                    Some(text_parameter(ty.oid(), bytes)?)
                }
                Type::BOOL_ARRAY | Type::NUMERIC_ARRAY | Type::BYTEA_ARRAY | Type::UUID_ARRAY | Type::TID_ARRAY | Type::INT8_ARRAY | Type::INT4_ARRAY | Type::INT2_ARRAY
                | Type::INET_ARRAY | Type::CIDR_ARRAY
                | Type::FLOAT4_ARRAY | Type::FLOAT8_ARRAY | Type::OID_ARRAY | Type::TEXT_ARRAY
                | Type::REGCLASS_ARRAY | Type::REGTYPE_ARRAY | Type::NAME_ARRAY | Type::CHAR_ARRAY => {
                    let kind = ty.oid();
                    Some(if binary {
                        super::array::binary_parameter(kind, bytes)?
                    } else if matches!(kind, Oid::REGCLASS_ARRAY | Oid::REGTYPE_ARRAY | Oid::NAME_ARRAY | Oid::CHAR_ARRAY) {
                        // Resolve object names on the execution snapshot.
                        let input = if matches!(kind, Oid::REGCLASS_ARRAY | Oid::REGTYPE_ARRAY) { Oid::TEXT_ARRAY } else { kind };
                        let array = std::str::from_utf8(bytes).ok().filter(|s| !s.contains('\0'))
                            .and_then(|s| sql_types::postgres::Array::parse(s, input))
                            .ok_or_else(|| error(SqlState::INVALID_TEXT_REPRESENTATION, format!("invalid input for {pg_type}")))?;
                        ScalarValue::binary(array.to_string().into_bytes().into())
                    } else {
                        text_parameter(kind, bytes)?
                    })
                }
                Type::JSON | Type::JSONB => {
                    let mut raw = bytes;
                    if pg_type == Type::JSONB && binary {
                        let (&version, data) = raw.split_first()
                            .ok_or_else(|| error(SqlState::PROTOCOL_VIOLATION, "insufficient data left in message"))?;
                        if version != 1 {
                            return Err(error(SqlState::INTERNAL_ERROR, format!("unsupported jsonb version number {version}")));
                        }
                        raw = data;
                    }
                    Some(text_parameter(ty.oid(), raw)?)
                }
                Type::INTERVAL => {
                    // The driver's decoder reads all three components without checking length.
                    if bytes.len() < 16 {
                        return Err(error(SqlState::PROTOCOL_VIOLATION, "insufficient data left in message"));
                    }
                    let invalid = || error(SqlState::INVALID_BINARY_REPRESENTATION, "invalid binary interval");
                    if bytes.len() != 16 {
                        return Err(invalid());
                    }
                    let interval: pg_interval::Interval = postgres_types::FromSql::from_sql(&pg_type, bytes)
                        .map_err(|_| invalid())?;
                    Some(ScalarValue::binary(sql::interval::render(interval).into_bytes().into()))
                }
                Type::UUID => {
                    let id = if binary {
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
                Type::BIT | Type::VARBIT => {
                    let invalid = || error(SqlState::INVALID_BINARY_REPRESENTATION, "invalid input for bit string");
                    let (header, data) = bytes.split_first_chunk::<4>().ok_or_else(invalid)?;
                    let len = usize::try_from(i32::from_be_bytes(*header)).map_err(|_| invalid())?;
                    if data.len() != len.div_ceil(8) {
                        return Err(invalid());
                    }
                    let bits: Vec<_> = (0..len).map(|i| b'0' + ((data[i / 8] >> (7 - i % 8)) & 1)).collect();
                    Some(ScalarValue::binary(bits.into()))
                }
                Type::MACADDR | Type::MACADDR8 => {
                    let extended = pg_type == Type::MACADDR8;
                    if !extended && bytes.len() != 6 {
                        return Err(error(SqlState::INVALID_BINARY_REPRESENTATION, "invalid input for macaddr"));
                    }
                    let addr = sql_types::postgres::mac::resize(bytes, extended)
                        .map_err(|_| error(SqlState::INVALID_BINARY_REPRESENTATION, "invalid input for macaddr8"))?;
                    Some(ScalarValue::binary(addr.into()))
                }
                Type::LINE => {
                    let ([a, b, c], []) = bytes.as_chunks::<8>() else {
                        return Err(error(SqlState::INVALID_BINARY_REPRESENTATION, "invalid input for line"));
                    };
                    let line = sql_types::postgres::Line::new([*a, *b, *c].map(f64::from_be_bytes))
                        .map_err(|message| error(SqlState::INVALID_BINARY_REPRESENTATION, message))?;
                    Some(ScalarValue::binary(line.to_string().into_bytes().into()))
                }
                Type::POINT => {
                    let ([x, y], []) = bytes.as_chunks::<8>() else {
                        return Err(error(SqlState::INVALID_BINARY_REPRESENTATION, "invalid input for point"));
                    };
                    let point = sql_types::postgres::Point(f64::from_be_bytes(*x), f64::from_be_bytes(*y));
                    Some(ScalarValue::binary(point.to_string().into_bytes().into()))
                }
                Type::MONEY => {
                    let raw = bytes.try_into().map_err(|_| {
                        error(SqlState::INVALID_BINARY_REPRESENTATION, "invalid input for money")
                    })?;
                    Some(ScalarValue::bigint(i64::from_be_bytes(raw)))
                }
                Type::PG_SNAPSHOT | Type::TXID_SNAPSHOT => {
                    let short = || error(SqlState::PROTOCOL_VIOLATION, "insufficient data left in message");
                    let count = u32::from_be_bytes(*bytes.first_chunk().ok_or_else(short)?) as usize;
                    // A snapshot must fit in one PostgreSQL varlena, including
                    // the length word, count and two 64-bit bounds.
                    if count < (1 << 27) - 3 && bytes.len() < 20 + count * 8 {
                        return Err(short());
                    }
                    let snapshot = sql_types::postgres::PgSnapshot::from_binary(bytes)
                        .ok_or_else(|| error(SqlState::INVALID_BINARY_REPRESENTATION, format!("invalid binary {pg_type}")))?;
                    Some(ScalarValue::binary(snapshot.to_string().into_bytes().into()))
                }
                _ if matches!(ty.oid(), Oid::XID | Oid::XID8 | Oid::OID8) && !binary => {
                    Some(text_parameter(ty.oid(), bytes)?)
                }
                _ if matches!(ty.oid(), Oid::TID | Oid::XID | Oid::XID8 | Oid::OID8 | Oid::CID) => {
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
                Type::REGCLASS => {
                    if binary {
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
                Type::INET | Type::CIDR => Some(network_parameter(ty.oid(), bytes, format)?),
                Type::BYTEA => Some(if binary {
                    ScalarValue::binary(bytes.into())
                } else {
                    text_parameter(Oid::BYTEA, bytes)?
                }),
                Type::CHAR => {
                    let byte = if binary {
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
                        sql_types::postgres::parse_char(bytes)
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
                Type::TIMESTAMPTZ if !binary => {
                    let precision = sql_types::FractionalSecondsPrecision::new(6).unwrap();
                    let micros = values::Temporal::parse_timestamp_infinity(bytes).or_else(||
                        values::Temporal::parse_timestamptz(bytes, precision, zone)
                            .and_then(sql_types::postgres::timestamp::from_unix))
                        .ok_or_else(|| error(SqlState::INVALID_DATETIME_FORMAT, "invalid timestamptz parameter"))?;
                    Some(ScalarValue::bigint(micros))
                }
                Type::DATE | Type::TIMESTAMP | Type::TIMESTAMPTZ => {
                    let value = match temporal_parameter(bytes, &pg_type, binary)? {
                        values::Temporal::Date(Some(days)) => days.into(),
                        values::Temporal::DateTime(Some(n)) => n,
                        _ => return Err(error(SqlState::INVALID_DATETIME_FORMAT, "invalid temporal parameter")),
                    };
                    Some(ScalarValue::bigint(value))
                }
                Type::NUMERIC => {
                    let text;
                    let bytes = if binary {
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
                encode_value(&mut encoder, &ColumnEncoding::new(&declaration, format, Default::default()), &values[0], None, &sql::StatementClock::UTC).unwrap();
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
        encode_value(&mut encoder, &ColumnEncoding::new(&state, FieldFormat::Binary, Default::default()), &member, None, &sql::StatementClock::UTC).unwrap();
        assert_eq!(encoder.take_row().data.as_ref(), b"\0\0\0\x03a,b");

        let opaque = SqlType::opaque(Oid(19000), -1, Oid::INVALID).unwrap();
        assert!(output_type(&opaque).is_err());
    }

    #[test]
    fn mixed_formats_preserve_array_bounds_escapes_and_nulls() {
        // PG17 array_send for a text[] with lower bound -2.
        let text = r#"[-2:3]={NULL,"NULL","","a,b","a\"b","q\\p"}"#;
        let binary = [
            &b"\0\0\0\x01\0\0\0\x01\0\0\0\x19\0\0\0\x06\xff\xff\xff\xfe"[..],
            b"\xff\xff\xff\xff\0\0\0\x04NULL\0\0\0\0",
            b"\0\0\0\x03a,b\0\0\0\x03a\"b\0\0\0\x03q\\p",
        ].concat();
        let types = [Oid::INT4, Oid::TEXT_ARRAY, Oid::TEXT_ARRAY, Oid::TEXT_ARRAY]
            .map(Oid::sql_type);
        let prepared = std::sync::Arc::new(sql::PreparedStatement::protocol(
            "SELECT $1, $2, $3, $4".into(),
            sql::PreparedMetadata::new(types.iter().cloned().map(Some).collect(), Vec::new()),
        ));
        let statement = StoredStatement::new(String::new(), prepared, Vec::new());
        let bind = Bind::new(
            None, None, vec![0, 1, 0, 1],
            vec![Some("9".into()), Some(binary.clone().into()), Some(text.into()), None],
            vec![1, 0, 1, 0],
        );
        let portal = Portal::try_new(&bind, statement.into()).unwrap();
        let values = parameters(&portal, None).unwrap();
        let mut fields = Vec::new();
        let mut codecs = Vec::new();
        for (i, ty) in types.iter().enumerate() {
            let format = portal.result_column_format.format_for(i);
            fields.push(FieldInfo::new(
                i.to_string(), None, None, output_type(ty).unwrap().0, format,
            ));
            codecs.push(ColumnEncoding::new(ty, format, fields[i].format_options().clone()));
        }
        let mut encoder = DataRowEncoder::new(fields.into());
        for _ in 0..2 {
            for (codec, value) in codecs.iter().zip(&values) {
                encode_value(&mut encoder, codec, value, None, &sql::StatementClock::UTC).unwrap();
            }
            let row = encoder.take_row();
            let mut want = vec![0, 0, 0, 4, 0, 0, 0, 9];
            for field in [text.as_bytes(), &binary] {
                want.extend_from_slice(&(field.len() as i32).to_be_bytes());
                want.extend_from_slice(field);
            }
            want.extend_from_slice(&(-1i32).to_be_bytes());
            assert_eq!(row.field_count, 4);
            assert_eq!(row.data.as_ref(), want);
        }
    }

    #[test]
    fn point_bind_distinguishes_overflow_from_invalid_syntax() {
        let prepared = std::sync::Arc::new(sql::PreparedStatement::protocol(
            "SELECT $1::point".into(),
            sql::PreparedMetadata::new(vec![Some(Oid::POINT.sql_type())], Vec::new()),
        ));
        let statement = std::sync::Arc::new(StoredStatement::new(
            String::new(), prepared, vec![Some(Type::POINT)],
        ));
        for (input, expected) in [("(1e400,1)", "22003"), ("bad", "22P02")] {
            let bind = Bind::new(None, None, vec![], vec![Some(input.into())], vec![]);
            let portal = Portal::try_new(&bind, statement.clone()).unwrap();
            let err = parameters(&portal, None).unwrap_err();
            let pgwire::error::PgWireError::ApiError(err) = err else {
                panic!("unexpected bind failure: {err:?}");
            };
            let report = err.downcast_ref::<sql_error::Diagnostic>().unwrap();
            assert_eq!(report.state.code(), expected);
        }
    }

    #[test]
    fn bind_decodes_data_and_nulls_using_prepared_declarations() {
        assert!(check_parameter_oids(&[0, Type::OID.oid()]).is_ok());
        assert!(check_parameter_oids(&[Type::DATE.oid(), Type::TIMESTAMP.oid()]).is_ok());
        assert_eq!(
            check_parameter_oids(&[Type::TIME.oid(), Type::TIMETZ.oid()]).unwrap(),
            [Some(Type::TIME), Some(Type::TIMETZ)],
        );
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
struct Timestamp(i64, Option<(i32, String)>);

impl postgres_types::ToSql for Timestamp {
    fn to_sql(
        &self,
        _: &Type,
        output: &mut bytes::BytesMut,
    ) -> Result<postgres_types::IsNull, Box<dyn std::error::Error + Sync + Send>> {
        output.extend_from_slice(&self.0.to_be_bytes());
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
        let style = sql_types::postgres::DateStyle::parse(&options.date_style);
        let zone = self.1.as_ref().map(|(offset, name)| (*offset, name.as_str()));
        let text = style.timestamp(self.0, zone).ok_or("timestamp out of range")?;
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
                sql_types::postgres::DateValue::from_wire(days).ok_or_else(invalid)?.days(),
            )))
        } else {
            let micros = i64::from_be_bytes(raw.try_into().map_err(|_| invalid())?);
            let value = if Temporal::timestamp_infinity(micros).is_some() {
                micros
            } else {
                sql_types::postgres::timestamp::finite(micros).ok_or_else(invalid)?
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
    .and_then(|value| match value {
        Temporal::DateTime(Some(n)) => sql_types::postgres::timestamp::from_unix(n)
            .map(|n| Temporal::DateTime(Some(n))),
        other => Some(other),
    })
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
