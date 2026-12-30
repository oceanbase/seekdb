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

mod range;
use super::{
    catalog_value::*,
    errors::{error, query_error},
    numeric::{Float, Numeric},
};
use bytes::BytesMut;
use pgwire::{
    api::results::FieldFormat,
    error::{PgWireError, PgWireResult},
    types::{format::FormatOptions, ToSqlText},
};
use postgres_types::{ToSql, Type};
use sql_error::{Diagnostic, SqlState};
use sql_types::{Oid, SqlType};
use values::{ScalarValue, ScalarValueView};

pub(super) type Temporal<'a> = dyn Fn(&str, &SqlType) -> PgWireResult<ScalarValue> + 'a;

#[derive(Clone, Copy)]
pub(super) struct Output<'a> {
    pub names: sql::ObjectNames<'a>,
    pub zone: &'a dyn values::TimestampTimeZone,
    pub column: Option<&'a sql::SelectColumn>,
    pub options: &'a FormatOptions,
}

pub(super) struct Scalar {
    pub ty: SqlType,
    pg: Type,
}

pub(super) fn short() -> PgWireError {
    error(
        SqlState::PROTOCOL_VIOLATION,
        "insufficient data left in message",
    )
}

fn invalid() -> PgWireError {
    error(
        SqlState::INVALID_BINARY_REPRESENTATION,
        "invalid binary parameter",
    )
}

pub(super) fn take<const N: usize>(bytes: &mut &[u8]) -> PgWireResult<[u8; N]> {
    let (part, rest) = bytes.split_first_chunk().ok_or_else(short)?;
    *bytes = rest;
    Ok(*part)
}

fn fixed<const N: usize>(bytes: &[u8]) -> PgWireResult<[u8; N]> {
    bytes
        .try_into()
        .map_err(|_| if bytes.len() < N { short() } else { invalid() })
}

pub(super) fn utf8(bytes: &[u8]) -> PgWireResult<&str> {
    std::str::from_utf8(bytes)
        .ok()
        .filter(|text| !text.contains('\0'))
        .ok_or_else(|| {
            error(
                SqlState::CHARACTER_NOT_IN_REPERTOIRE,
                "invalid UTF-8 in parameter",
            )
        })
}

impl Scalar {
    pub fn new(ty: SqlType, pg: Type) -> Self {
        Self { ty, pg }
    }

    pub fn check_input(&self, format: FieldFormat) -> PgWireResult<()> {
        match self.ty.oid() {
            Oid::ACLITEM if format == FieldFormat::Binary => Err(error(
                SqlState::UNDEFINED_FUNCTION,
                "no binary input function available for type aclitem",
            )),
            Oid::JSONPATH | Oid::ACLITEM => Err(self.unsupported()),
            oid if format == FieldFormat::Binary
                && oid.range_family().is_some()
                && oid != Oid::INT4_RANGE =>
            {
                Err(self.unsupported())
            }
            Oid::INT2_VECTOR | Oid::OID_VECTOR if format == FieldFormat::Binary => {
                Err(self.unsupported())
            }
            _ => Ok(()),
        }
    }

    fn unsupported(&self) -> PgWireError {
        error(
            SqlState::FEATURE_NOT_SUPPORTED,
            format!("unsupported PostgreSQL parameter type {}", self.pg),
        )
    }

    pub fn read(
        &self,
        bytes: &[u8],
        format: FieldFormat,
        temporal: &Temporal<'_>,
    ) -> PgWireResult<ScalarValue> {
        self.check_input(format)?;
        match format {
            FieldFormat::Text => self.in_text(utf8(bytes)?, temporal),
            FieldFormat::Binary => self.in_binary(bytes),
        }
    }

    pub fn in_text(&self, raw: &str, temporal: &Temporal<'_>) -> PgWireResult<ScalarValue> {
        let oid = self.ty.oid();
        if let Some(number) = values::array::signed_value(raw, oid) {
            return Ok(number);
        }
        match oid {
            Oid::DATE
            | Oid::TIMESTAMP
            | Oid::TIMESTAMPTZ
            | Oid::TIME
            | Oid::TIME_WITH_TIME_ZONE => temporal(raw, &self.ty),
            oid if oid.is_calendar_range() => temporal(raw, &self.ty),
            oid if oid.is_reg_type() => Ok(match raw.trim().parse::<u32>() {
                Ok(id) => ScalarValue::bigint(id.into()),
                Err(_) => ScalarValue::binary(raw.as_bytes().into()),
            }),
            Oid::TEXT | Oid::VARCHAR | Oid::BPCHAR => {
                Ok(ScalarValue::binary(raw.as_bytes().into()))
            }
            Oid::CHAR => Ok(ScalarValue::binary(
                [sql_types::postgres::parse_char(raw.as_bytes())].into(),
            )),
            Oid::CID | Oid::PG_LSN => SystemId::decode(&self.pg, raw.as_bytes(), false)
                .map(ScalarValue::bigint)
                .ok_or_else(|| {
                    error(
                        SqlState::INVALID_TEXT_REPRESENTATION,
                        format!("invalid input for {}", self.pg),
                    )
                }),
            _ => sql::postgres_input(raw.to_owned(), oid, -1).map_err(query_error),
        }
    }

    pub fn in_binary(&self, bytes: &[u8]) -> PgWireResult<ScalarValue> {
        let oid = self.ty.oid();
        let pg_type = &self.pg;
        let value = match oid {
            Oid::INT2 => ScalarValue::smallint(i16::from_be_bytes(fixed(bytes)?)),
            Oid::INT4 => ScalarValue::integer(i32::from_be_bytes(fixed(bytes)?)),
            Oid::INT8 | Oid::MONEY => ScalarValue::bigint(i64::from_be_bytes(fixed(bytes)?)),
            Oid::FLOAT4 => ScalarValue::float(f32::from_be_bytes(fixed(bytes)?)),
            Oid::FLOAT8 => ScalarValue::double(f64::from_be_bytes(fixed(bytes)?)),
            Oid::BOOL => ScalarValue::boolean(fixed::<1>(bytes)?[0] != 0),
            Oid::OID => ScalarValue::bigint(u32::from_be_bytes(fixed(bytes)?).into()),
            id if id.is_reg_type() => ScalarValue::bigint(u32::from_be_bytes(fixed(bytes)?).into()),
            Oid::TID | Oid::XID | Oid::XID8 | Oid::OID8 | Oid::CID | Oid::PG_LSN => {
                if bytes.len() < oid.len_bytes() as usize {
                    return Err(short());
                }
                ScalarValue::bigint(SystemId::decode(pg_type, bytes, true).ok_or_else(invalid)?)
            }
            Oid::CHAR => ScalarValue::binary(fixed::<1>(bytes)?.into()),
            Oid::BYTEA => ScalarValue::binary(bytes.into()),
            Oid::NAME | Oid::TEXT | Oid::VARCHAR | Oid::BPCHAR | Oid::JSON | Oid::JSONB => {
                let raw = if oid == Oid::JSONB {
                    let (&version, raw) = bytes.split_first().ok_or_else(short)?;
                    if version != 1 {
                        return Err(error(
                            SqlState::INTERNAL_ERROR,
                            format!("unsupported jsonb version number {version}"),
                        ));
                    }
                    raw
                } else {
                    bytes
                };
                let raw = utf8(raw)?;
                if matches!(oid, Oid::JSON | Oid::JSONB | Oid::NAME) {
                    return sql::postgres_input(raw.to_owned(), oid, -1).map_err(query_error);
                }
                ScalarValue::binary(raw.as_bytes().into())
            }
            Oid::NUMERIC => {
                let raw = Numeric::decode(bytes).ok_or_else(invalid)?;
                return sql::postgres_input(raw, oid, -1).map_err(query_error);
            }
            Oid::DATE => ScalarValue::bigint(binary_date(bytes)?.days().into()),
            Oid::TIMESTAMP | Oid::TIMESTAMPTZ => ScalarValue::bigint(binary_timestamp(bytes)?),
            Oid::TIME | Oid::TIME_WITH_TIME_ZONE => clock(bytes, oid == Oid::TIME_WITH_TIME_ZONE)?,
            Oid::INTERVAL => {
                if bytes.len() < 16 {
                    return Err(short());
                }
                if bytes.len() != 16 {
                    return Err(invalid());
                }
                let span: pg_interval::Interval =
                    postgres_types::FromSql::from_sql(pg_type, bytes).map_err(|_| invalid())?;
                ScalarValue::binary(sql::interval::render(span).into_bytes().into())
            }
            Oid::UUID => ScalarValue::binary(fixed::<16>(bytes)?.into()),
            Oid::INET | Oid::CIDR => network(oid, bytes)?,
            Oid::BIT | Oid::VARBIT => {
                let (header, data) = bytes.split_first_chunk().ok_or_else(short)?;
                let len = usize::try_from(i32::from_be_bytes(*header)).map_err(|_| invalid())?;
                if data.len() < len.div_ceil(8) {
                    return Err(short());
                }
                if data.len() != len.div_ceil(8) {
                    return Err(invalid());
                }
                let bits: Vec<_> = (0..len)
                    .map(|i| b'0' + ((data[i / 8] >> (7 - i % 8)) & 1))
                    .collect();
                ScalarValue::binary(bits.into())
            }
            Oid::INT4_RANGE => range::receive(bytes)?,
            Oid::MACADDR | Oid::MACADDR8 => {
                let extended = oid == Oid::MACADDR8;
                if !extended && bytes.len() != 6 {
                    return Err(error(
                        SqlState::INVALID_BINARY_REPRESENTATION,
                        "invalid input for macaddr",
                    ));
                }
                let addr = sql_types::postgres::mac::resize(bytes, extended).map_err(|_| {
                    error(
                        SqlState::INVALID_BINARY_REPRESENTATION,
                        "invalid input for macaddr8",
                    )
                })?;
                ScalarValue::binary(addr.into())
            }
            Oid::LINE => {
                let ([a, b, c], []) = bytes.as_chunks::<8>() else {
                    return Err(error(
                        SqlState::INVALID_BINARY_REPRESENTATION,
                        "invalid input for line",
                    ));
                };
                let line = sql_types::postgres::Line::new([*a, *b, *c].map(f64::from_be_bytes))
                    .map_err(|message| error(SqlState::INVALID_BINARY_REPRESENTATION, message))?;
                ScalarValue::binary(line.to_string().into_bytes().into())
            }
            Oid::POINT => {
                let ([x, y], []) = bytes.as_chunks::<8>() else {
                    return Err(error(
                        SqlState::INVALID_BINARY_REPRESENTATION,
                        "invalid input for point",
                    ));
                };
                let point =
                    sql_types::postgres::Point(f64::from_be_bytes(*x), f64::from_be_bytes(*y));
                ScalarValue::binary(point.to_string().into_bytes().into())
            }
            Oid::BOX => {
                let geometry =
                    sql_types::postgres::Geometry::from_box_binary(bytes).ok_or_else(|| {
                        error(
                            SqlState::INVALID_BINARY_REPRESENTATION,
                            "invalid input for box",
                        )
                    })?;
                ScalarValue::binary(geometry.to_string().into_bytes().into())
            }
            Oid::PG_SNAPSHOT | Oid::TXID_SNAPSHOT => {
                let count = u32::from_be_bytes(*bytes.first_chunk().ok_or_else(short)?) as usize;
                if count < (1 << 27) - 3 && bytes.len() < 20 + count * 8 {
                    return Err(short());
                }
                let snapshot =
                    sql_types::postgres::PgSnapshot::from_binary(bytes).ok_or_else(|| {
                        error(
                            SqlState::INVALID_BINARY_REPRESENTATION,
                            format!("invalid binary {pg_type}"),
                        )
                    })?;
                ScalarValue::binary(snapshot.to_string().into_bytes().into())
            }

            _ => return Err(self.unsupported()),
        };
        Ok(value)
    }

    pub fn text_item(&self, raw: &str, temporal: &Temporal<'_>) -> PgWireResult<String> {
        if matches!(self.ty.oid(), Oid::TEXT | Oid::VARCHAR | Oid::BPCHAR) {
            return Ok(raw.to_owned());
        }
        self.storage(&self.in_text(raw, temporal)?)
    }

    pub fn storage(&self, value: &ScalarValue) -> PgWireResult<String> {
        let oid = self.ty.oid();
        if oid.is_reg_type() {
            if let Ok(Some(raw)) = value.as_bytes() {
                return Ok(utf8(raw)?.to_owned());
            }
        }
        sql::array_item_text(value, oid).map_err(query_error)
    }

    pub fn check_output(&self, format: FieldFormat) -> error::Result<()> {
        if format == FieldFormat::Binary {
            match self.ty.oid() {
                Oid::ACLITEM => {
                    return Err(Diagnostic::error(
                        SqlState::UNDEFINED_FUNCTION,
                        "no binary output function available for type aclitem",
                    )
                    .into())
                }
                Oid::PG_NDISTINCT
                | Oid::PG_DEPENDENCIES
                | Oid::RECORD
                | Oid::JSONPATH
                | Oid::TSVECTOR
                | Oid::TSQUERY
                | Oid::CIRCLE => return Err(sql_error::unsupported()),
                oid if oid.range_family().is_some() && oid != Oid::INT4_RANGE => {
                    return Err(sql_error::unsupported());
                }
                _ => {}
            }
        }
        Ok(())
    }

    pub fn storage_is_text(&self) -> bool {
        matches!(
            self.ty.oid(),
            Oid::TEXT
                | Oid::VARCHAR
                | Oid::BPCHAR
                | Oid::NAME
                | Oid::JSON
                | Oid::JSONB
                | Oid::JSONPATH
                | Oid::INT2
                | Oid::INT4
                | Oid::INT8
                | Oid::OID
                | Oid::BOOL
                | Oid::UUID
                | Oid::NUMERIC
                | Oid::INET
                | Oid::CIDR
                | Oid::BIT
                | Oid::VARBIT
                | Oid::INT4_RANGE
                | Oid::ACLITEM
                | Oid::POINT
                | Oid::BOX
                | Oid::INT2_VECTOR
                | Oid::OID_VECTOR
        ) || self.ty.base_type().is_named_enum()
    }

    pub fn write_item(
        &self,
        raw: &str,
        format: FieldFormat,
        cx: &Output<'_>,
        out: &mut BytesMut,
    ) -> error::Result<()> {
        if self.ty.base_type().is_named_enum()
            || self.ty.base_type().oid().range_family().is_some()
            || matches!(
                self.ty.oid(),
                Oid::TEXT | Oid::VARCHAR | Oid::BPCHAR | Oid::NAME | Oid::JSON | Oid::JSONB
            )
        {
            return self.write_text_value(raw, format, cx, out);
        }
        let value = sql::array_element(raw, self.ty.oid())?;
        self.write(&value, format, cx, out)
    }

    pub fn write(
        &self,
        value: &ScalarValue,
        format: FieldFormat,
        cx: &Output<'_>,
        out: &mut BytesMut,
    ) -> error::Result<()> {
        self.check_output(format)?;
        let oid = self.ty.oid();
        let value = value.view(&self.ty).map_err(|_| sql_error::invalid_row())?;
        let mut encoder = Writer {
            pg: &self.pg,
            format,
            options: cx.options,
            out,
        };
        let zone = cx.zone;
        match value {
            ScalarValueView::Signed { value, .. } if oid.is_reg_type() => {
                let id = u32::try_from(value).map_err(|_| sql_error::invalid_row())?;
                let label = match (format, oid, cx.column) {
                    (FieldFormat::Binary, _, _) => String::new(),
                    (_, Oid::REGCONFIG, _) => sql_types::postgres::SearchConfig::label(id),
                    (_, Oid::REGPROC, Some(column)) => {
                        column.procedure_label(Oid(id))?.into_owned()
                    }
                    _ => cx.names.label(oid, id)?,
                };
                encoder.encode_field(&Object(id, label))
            }
            ScalarValueView::Signed { value, .. } if oid == Oid::MONEY => {
                encoder.encode_field(&MoneyField(value))
            }
            ScalarValueView::Signed { value: days, .. } if oid == Oid::DATE => {
                let date = i32::try_from(days)
                    .ok()
                    .and_then(sql_types::postgres::DateValue::from_days)
                    .ok_or_else(sql_error::invalid_row)?;
                encoder.encode_field(&DateField(date))
            }
            ScalarValueView::Signed { value: micros, .. }
                if matches!(oid, Oid::TIMESTAMP | Oid::TIMESTAMPTZ) =>
            {
                let offset = if oid == Oid::TIMESTAMPTZ
                    && format == FieldFormat::Text
                    && values::Temporal::timestamp_infinity(micros).is_none()
                {
                    let seconds = sql_types::postgres::timestamp::unix_seconds(micros);
                    let east = zone
                        .offset_at_utc(seconds)
                        .map_err(|_| sql_error::invalid_row())?;
                    Some((east, zone.abbreviation_at_utc(seconds).unwrap_or_default()))
                } else {
                    None
                };
                encoder.encode_field(&Timestamp(micros, offset))
            }
            ScalarValueView::Signed { value, .. } => encode_integer(&mut encoder, oid, value),
            ScalarValueView::Float32 { value, .. } => encoder.encode_field(&Float(value)),
            ScalarValueView::Float64 { value, .. } => encoder.encode_field(&Float(value)),
            ScalarValueView::Decimal { value, .. } if oid == Oid::NUMERIC => {
                encoder.encode_field(&Numeric(value.to_sql_text()))
            }
            ScalarValueView::Text { bytes, .. } if oid == Oid::CHAR => {
                let [byte] = bytes else {
                    return Err(sql_error::invalid_row());
                };
                encoder.encode_field(&InternalChar(*byte))
            }
            ScalarValueView::Text {
                bytes, collation, ..
            } => {
                let wire = collation
                    .charset()
                    .convert_to(charset::CharacterSet::Utf8mb4, bytes)
                    .map_err(|_| sql_error::invalid_row())?;
                let text = std::str::from_utf8(&wire).map_err(|_| sql_error::invalid_row())?;
                if text.contains('\0') {
                    return Err(sql_error::invalid_row());
                }
                self.write_text_value(text, format, cx, out)
            }
            ScalarValueView::Binary { bytes, .. } if matches!(oid, Oid::BIT | Oid::VARBIT) => {
                encoder.encode_field(&BitField(bytes))
            }
            ScalarValueView::Binary { bytes, .. }
                if matches!(oid, Oid::MACADDR | Oid::MACADDR8) =>
            {
                encoder.encode_field(&MacField(bytes))
            }
            ScalarValueView::Binary { bytes, .. } if oid == Oid::UUID => {
                let id = sql_types::postgres::Uuid::from_slice(bytes)
                    .map_err(|_| sql_error::invalid_row())?;
                encoder.encode_field(&UuidField(id))
            }
            ScalarValueView::Binary { bytes, .. } => encoder.encode_field(&bytes),
            ScalarValueView::NamedEnum { .. } => encoder.encode_field(
                &value
                    .named_enum_label()
                    .map_err(|_| sql_error::invalid_row())?,
            ),
            _ => Err(sql_error::unsupported()),
        }
    }

    fn write_text_value(
        &self,
        text: &str,
        format: FieldFormat,
        cx: &Output<'_>,
        out: &mut BytesMut,
    ) -> error::Result<()> {
        let oid = self.ty.oid();
        let mut encoder = Writer {
            pg: &self.pg,
            format,
            options: cx.options,
            out,
        };
        match oid {
            Oid::JSON | Oid::JSONB => encoder.encode_field(&JsonField(text)),
            Oid::INET | Oid::CIDR => {
                let value = sql_types::postgres::Network::parse(text, oid == Oid::CIDR)
                    .ok_or_else(sql_error::invalid_row)?;
                encoder.encode_field(&NetworkField(value))
            }
            Oid::LINE => {
                let line =
                    sql_types::postgres::Line::parse(text).map_err(|_| sql_error::invalid_row())?;
                encoder.encode_field(&LineField(line))
            }
            Oid::LSEG | Oid::BOX | Oid::PATH | Oid::POLYGON => {
                let geometry = sql_types::postgres::Geometry::parse(text, oid)
                    .map_err(|_| sql_error::invalid_row())?;
                encoder.encode_field(&GeometryField(geometry))
            }
            Oid::TIME | Oid::TIME_WITH_TIME_ZONE => {
                let clock = sql_types::postgres::time::Time::from_storage(
                    text,
                    oid == Oid::TIME_WITH_TIME_ZONE,
                )
                .map_err(|_| sql_error::invalid_row())?;
                encoder.encode_field(&ClockField(clock))
            }
            Oid::INTERVAL => {
                let interval = sql::interval::parse(text).map_err(|_| sql_error::invalid_row())?;
                encoder.encode_field(&IntervalField(interval))
            }
            Oid::PG_SNAPSHOT | Oid::TXID_SNAPSHOT => {
                let snapshot = sql_types::postgres::PgSnapshot::parse(text)
                    .ok_or_else(sql_error::invalid_row)?;
                encoder.encode_field(&SnapshotField(snapshot))
            }
            Oid::POINT => {
                let point = sql_types::postgres::Point::parse(text)
                    .map_err(|_| sql_error::invalid_row())?;
                encoder.encode_field(&PointField(point))
            }

            Oid::INT4_RANGE if format == FieldFormat::Binary => range::send(text, cx, out),
            oid if oid.is_calendar_range() => {
                let style = sql_types::postgres::DateStyle::parse(&cx.options.date_style);
                let formatted = values::text_output::calendar_text(text, oid, style, Some(cx.zone))
                    .ok_or_else(sql_error::invalid_row)?;
                out.extend_from_slice(formatted.as_bytes());
                Ok(())
            }
            Oid::INT2_VECTOR | Oid::OID_VECTOR if format == FieldFormat::Binary => {
                let element = oid.array_element().ok_or_else(sql_error::invalid_row)?;
                let scalar = Self::new(element.sql_type(), super::types::wire_type(element)?);
                super::array::encode(text, oid, &scalar, format, cx, out)
            }
            _ => {
                out.extend_from_slice(text.as_bytes());
                Ok(())
            }
        }
    }
}

struct Writer<'a> {
    pg: &'a Type,
    format: FieldFormat,
    options: &'a FormatOptions,
    out: &'a mut BytesMut,
}
impl Writer<'_> {
    fn encode_field<T: ToSql + ToSqlText>(&mut self, value: &T) -> error::Result<()> {
        match self.format {
            FieldFormat::Text => self.out_text(value),
            FieldFormat::Binary => self.out_binary(value),
        }
    }
    fn out_text(&mut self, value: &impl ToSqlText) -> error::Result<()> {
        value
            .to_sql_text(self.pg, self.out, self.options)
            .map(|_| ())
            .map_err(|_| sql_error::invalid_row())
    }
    fn out_binary(&mut self, value: &impl ToSql) -> error::Result<()> {
        value
            .to_sql(self.pg, self.out)
            .map(|_| ())
            .map_err(|_| sql_error::invalid_row())
    }
}

fn encode_integer(encoder: &mut Writer<'_>, ty: Oid, value: i64) -> error::Result<()> {
    match ty {
        Oid::BOOL => encoder.encode_field(&(value != 0)),
        Oid::OID => {
            encoder.encode_field(&u32::try_from(value).map_err(|_| sql_error::invalid_row())?)
        }
        Oid::TID | Oid::XID | Oid::XID8 | Oid::OID8 | Oid::PG_LSN | Oid::CID => {
            encoder.encode_field(&SystemId(value))
        }
        Oid::INT2 => {
            encoder.encode_field(&i16::try_from(value).map_err(|_| sql_error::invalid_row())?)
        }
        Oid::INT4 => {
            encoder.encode_field(&i32::try_from(value).map_err(|_| sql_error::invalid_row())?)
        }
        Oid::INT8 => encoder.encode_field(&value),
        _ => Err(sql_error::invalid_row()),
    }
}

fn clock(bytes: &[u8], zoned: bool) -> PgWireResult<ScalarValue> {
    let (time, zone) = bytes.split_first_chunk().ok_or_else(short)?;
    let micros = i64::from_be_bytes(*time);
    if !(0..=86_400_000_000).contains(&micros) {
        return Err(error(
            SqlState::DATETIME_FIELD_OVERFLOW,
            "time out of range",
        ));
    }
    let east = if zoned {
        let west = i32::from_be_bytes(fixed(zone)?);
        if west.unsigned_abs() >= 16 * 3600 {
            return Err(error(
                SqlState::INVALID_TIME_ZONE_DISPLACEMENT_VALUE,
                "time zone displacement out of range",
            ));
        }
        Some(-west)
    } else {
        if !zone.is_empty() {
            return Err(invalid());
        }
        None
    };
    let time = sql_types::postgres::time::Time { micros, east };
    Ok(ScalarValue::binary(time.to_string().into_bytes().into()))
}

fn network(oid: Oid, bytes: &[u8]) -> PgWireResult<ScalarValue> {
    let width = match bytes.first().ok_or_else(short)? {
        2 => 4,
        3 => 16,
        _ => return Err(invalid()),
    };
    if *bytes.get(1).ok_or_else(short)? > width * 8 || *bytes.get(3).ok_or_else(short)? != width {
        return Err(invalid());
    }
    if bytes.len() < 4 + usize::from(width) {
        return Err(short());
    }
    let raw = postgres_protocol::types::inet_from_sql(bytes).map_err(|_| invalid())?;
    let network = sql_types::postgres::Network::new(raw.addr(), raw.netmask(), oid == Oid::CIDR)
        .ok_or_else(invalid)?;
    Ok(ScalarValue::binary(network.to_string().into_bytes().into()))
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
        let zone = self
            .1
            .as_ref()
            .map(|(offset, name)| (*offset, name.as_str()));
        let text = style
            .timestamp(self.0, zone)
            .ok_or("timestamp out of range")?;
        output.extend_from_slice(text.as_bytes());
        Ok(postgres_types::IsNull::No)
    }
}

pub(super) fn binary_date(raw: &[u8]) -> PgWireResult<sql_types::postgres::DateValue> {
    let days = i32::from_be_bytes(fixed(raw)?);
    sql_types::postgres::DateValue::from_wire(days)
        .ok_or_else(|| error(SqlState::DATETIME_FIELD_OVERFLOW, "date out of range"))
}

pub(super) fn binary_timestamp(raw: &[u8]) -> PgWireResult<i64> {
    let micros = i64::from_be_bytes(fixed(raw)?);
    if values::Temporal::timestamp_infinity(micros).is_some() {
        return Ok(micros);
    }
    sql_types::postgres::timestamp::finite(micros)
        .ok_or_else(|| error(SqlState::DATETIME_FIELD_OVERFLOW, "timestamp out of range"))
}
