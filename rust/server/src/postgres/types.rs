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
use super::errors::error;
use super::scalar::{Output, Scalar};
use super::Prepared;
use ::sql_types::{Oid, SqlType};
use bytes::{BufMut, BytesMut};
use pgwire::api::portal::{Format, Portal};
use pgwire::api::results::{FieldFormat, FieldInfo};
use pgwire::api::Type;
use pgwire::error::PgWireResult;
use pgwire::messages::data::DataRow;
use postgres_types::Kind;
use sql::SelectColumn;
use sql_error::SqlState;
use values::ScalarValue;

// Resolve Parse hints here so types newer than postgres-types are not
// silently treated as untyped parameters. Only OID zero requests inference.
pub(super) fn check_parameter_oids(oids: &[u32]) -> PgWireResult<Vec<Option<Type>>> {
    oids.iter()
        .map(|&oid| {
            if oid == 0 {
                return Ok(None);
            }
            Oid(oid)
                .as_builtin()
                .filter(|ty| !ty.pseudo() && ty.sql_type().supports_value())
                .and_then(|ty| wire_type(ty).ok())
                .map(Some)
                .ok_or_else(|| {
                    error(
                        SqlState::FEATURE_NOT_SUPPORTED,
                        format!("unsupported PostgreSQL parameter type OID {oid}"),
                    )
                })
        })
        .collect()
}

pub(super) fn wire_type(ty: Oid) -> error::Result<Type> {
    if let Some(pg) = Type::from_oid(ty.0) {
        return Ok(pg);
    }
    if !ty.is_builtin() || ty.pseudo() || !ty.supports_value() {
        return Err(sql_error::unsupported());
    }
    let kind = match ty.array_element() {
        Some(element) => Kind::Array(wire_type(element)?),
        None => Kind::Simple,
    };
    Ok(Type::new(ty.name().into(), ty.0, kind, "pg_catalog".into()))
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
    if ty.range_subtype().is_some() {
        return Ok((
            Type::new("range".into(), ty.oid().0, Kind::Simple, String::new()),
            -1,
        ));
    }
    if let Some(element) = ty.enum_element() {
        let pg = Type::new(
            String::new(),
            element.oid().0,
            Kind::Enum(Vec::new()),
            String::new(),
        );
        return Ok((
            Type::new(String::new(), ty.oid().0, Kind::Array(pg), String::new()),
            -1,
        ));
    }
    if let Some(element) = ty.record_element() {
        let record = Type::new("record".into(), element.0, Kind::Simple, String::new());
        return Ok((
            Type::new(
                "_record".into(),
                ty.oid().0,
                Kind::Array(record),
                String::new(),
            ),
            -1,
        ));
    }
    if ty.is_composite() || ty.record_fields().is_some() {
        return Ok((
            Type::new("record".into(), ty.oid().0, Kind::Simple, String::new()),
            -1,
        ));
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
            Ok(
                FieldInfo::new(name, None, None, data_type, format.format_for(index))
                    .with_type_size(len)
                    .with_type_modifier(ty.base_type().typmod()),
            )
        })
        .collect()
}

pub(super) struct RowEncoder {
    row: BytesMut,
    columns: Vec<ColumnEncoding>,
}

struct ColumnEncoding {
    field: FieldInfo,
    base: SqlType,
    scalar: Scalar,
    record: std::cell::OnceCell<Vec<Oid>>,
}

impl ColumnEncoding {
    fn new(column: &SelectColumn, field: FieldInfo) -> error::Result<Self> {
        let declared = &column.descriptor.sql_type;
        let base = declared.base_type();
        let output = declared.text_output_oid();
        let base = if field.format() == FieldFormat::Text && output != base.oid() {
            output.sql_type()
        } else {
            base.clone()
        };
        let scalar = if let Some(element) = base.enum_element() {
            Scalar::new(element.clone(), output_type(element)?.0)
        } else if let Some(element) = base.array_storage_element().filter(|el| {
            el.typdelim() != ',' || (base.oid().is_true_array() && !base.oid().pseudo())
        }) {
            Scalar::new(element.sql_type(), wire_type(element)?)
        } else {
            Scalar::new(base.clone(), field.datatype().clone())
        };
        Ok(Self {
            base,
            field,
            scalar,
            record: Default::default(),
        })
    }

    fn write(
        &self,
        value: &ScalarValue,
        context: &Output<'_>,
        out: &mut BytesMut,
    ) -> error::Result<()> {
        let format = self.field.format();
        let ty = &self.base;
        if let Some(storage) = ty.domain_array_storage().filter(|oid| oid.typdelim() != ',') {
            if format != FieldFormat::Text {
                return Err(sql_error::unsupported());
            }
            return super::array::encode(
                stored_text(value)?,
                storage,
                &self.scalar,
                format,
                context,
                out,
            );
        }
        if ty.is_composite() || ty.record_element().is_some() || ty.record_fields().is_some() {
            if format != FieldFormat::Text {
                return Err(sql_error::unsupported());
            }
            let raw = stored_text(value)?;
            out.put_slice(record_text(raw, self, context.names, context.zone)?.as_bytes());
            return Ok(());
        }
        if ty.enum_element().is_some() || (ty.oid().is_true_array() && !ty.oid().pseudo()) {
            let raw = stored_text(value)?;
            let labels;
            let text = if ty.enum_element().is_some() {
                labels = ty.enum_array_text(raw).ok_or_else(sql_error::invalid_row)?;
                &labels
            } else {
                raw
            };
            return super::array::encode(text, ty.oid(), &self.scalar, format, context, out);
        }
        self.scalar.write(value, format, context, out)
    }
}

fn stored_text(value: &ScalarValue) -> error::Result<&str> {
    let raw = value
        .as_bytes()
        .ok()
        .flatten()
        .ok_or_else(sql_error::invalid_row)?;
    Ok(std::str::from_utf8(raw)?)
}

pub(super) fn sized(
    out: &mut BytesMut,
    write: impl FnOnce(&mut BytesMut) -> error::Result<()>,
) -> error::Result<()> {
    let start = out.len();
    out.put_i32(0);
    write(out)?;
    let len = i32::try_from(out.len() - start - 4).map_err(|_| sql_error::invalid_row())?;
    out[start..start + 4].copy_from_slice(&len.to_be_bytes());
    Ok(())
}

impl RowEncoder {
    pub(super) fn new(columns: &[SelectColumn], fields: Vec<FieldInfo>) -> error::Result<Self> {
        let columns = columns
            .iter()
            .zip(fields)
            .map(|(column, field)| ColumnEncoding::new(column, field))
            .collect::<error::Result<_>>()?;
        Ok(Self {
            row: BytesMut::with_capacity(128),
            columns,
        })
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
        self.row.clear();
        for ((encoding, column), value) in self.columns.iter().zip(columns).zip(values) {
            if value.is_null() {
                self.row.put_i32(-1);
                continue;
            }
            let context = Output {
                names,
                zone,
                column: Some(column),
                options: encoding.field.format_options(),
            };
            sized(&mut self.row, |out| encoding.write(value, &context, out))?;
        }
        Ok(DataRow::new(self.row.split(), values.len() as i16))
    }
}

fn record_text<'a>(
    text: &'a str,
    encoding: &ColumnEncoding,
    names: sql::ObjectNames<'_>,
    zone: &dyn values::TimestampTimeZone,
) -> error::Result<std::borrow::Cow<'a, str>> {
    use sql_types::postgres::DateStyle;
    let element = encoding
        .base
        .record_element()
        .and_then(sql_types::SqlType::composite);
    let ty = element.as_ref().unwrap_or(&encoding.base);
    if !ty.is_composite() && ty.record_fields().is_none() {
        return Ok(text.into());
    }
    values::record::LayoutChange::check(text.as_bytes())
        .map_err(|_| sql_error::datum_version_mismatch())?;
    if encoding.record.get().is_none() {
        let types = names.record_types(ty)?;
        let _ = encoding.record.set(types);
    }
    let types = encoding.record.get().ok_or_else(sql_error::invalid_row)?;
    let style = DateStyle::parse(&encoding.field.format_options().date_style);
    values::record::output(text, types, element.is_some(), style, Some(zone)).map_err(|error| {
        match error {
            values::Error::DatumVersionMismatch => sql_error::datum_version_mismatch(),
            _ => sql_error::invalid_row(),
        }
    })
}

pub(super) fn parameters(
    portal: &Portal<Prepared>,
    temporal_input: impl Fn(&str, &SqlType) -> PgWireResult<ScalarValue>,
) -> PgWireResult<Vec<ScalarValue>> {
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
            let oid = ty.oid();
            let value = if oid.is_true_array() {
                let element = oid
                    .array_element()
                    .ok_or_else(|| error(SqlState::DATATYPE_MISMATCH, "expected array"))?;
                let scalar = Scalar::new(
                    element.sql_type(),
                    wire_type(element).map_err(super::errors::query_error)?,
                );
                super::array::decode(bytes, format, &scalar, &temporal_input)?
            } else {
                Scalar::new(oid.sql_type(), pg_type).read(bytes, format, &temporal_input)?
            };
            if oid.is_reg_type() && value.as_bytes().is_ok() {
                return Ok(value);
            }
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
