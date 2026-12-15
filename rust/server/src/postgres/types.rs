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
mod record;

use ::types::postgres::{Builtin, Oid};
use ::types::LogicalType;
use charset::{CharacterSet, TextCollation};
use pgwire::api::portal::{Format, Portal};
use pgwire::api::results::{DataRowEncoder, FieldFormat, FieldInfo};
use pgwire::api::Type;
use pgwire::error::PgWireResult;
use pgwire::messages::data::DataRow;
use sql::SelectColumn;
use sql_error::SqlState;
use values::{RowView, ScalarValue, ScalarValueView};

const PG_ENCODING: CharacterSet = CharacterSet::Utf8mb4;

use super::catalog_value::{Procedure, Regtype, Vector};
use super::errors::error;
use super::numeric::{Float, Numeric};
use super::Prepared;

// pgwire echoes supplied types in ParameterDescription. Check them before
// the parser turns both an unknown OID and an inferred parameter into None.
pub(super) fn check_parameter_oids(oids: &[u32]) -> PgWireResult<()> {
    for &oid in oids {
        if oid != 0
            && (Type::from_oid(oid).is_none()
                || Builtin::from_oid(Oid(oid)).is_none_or(Builtin::pseudo))
        {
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

pub(super) fn parameter_type(ty: Option<&LogicalType>) -> PgWireResult<Type> {
    let Some(ty) = ty else {
        return Ok(Type::TEXT);
    };
    ty.builtin()
        .ok_or_else(sql_error::unsupported)
        .and_then(wire_type)
        .map_err(super::errors::query_error)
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
            let ty = &column.descriptor.logical_type;
            let (data_type, len) = record::output_type(ty, 0)?;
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
            .with_type_modifier(ty.typmod()))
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
        encode_value(encoder, &column.descriptor.logical_type, value)?;
    }
    Ok(encoder.take_row())
}

// Top-level columns and composite fields use the same PostgreSQL codecs.
fn encode_value(
    encoder: &mut impl record::FieldWriter,
    ty: &LogicalType,
    value: ScalarValueView<'_>,
) -> error::Result<()> {
    let builtin = ty.builtin();
    let result = match value {
        ScalarValueView::Null(_) => encoder.encode_field(&Option::<i64>::None),
        ScalarValueView::Signed { value, .. } => {
            encode_integer(encoder, builtin, value.into())?
        }
        ScalarValueView::Unsigned { value, .. } => {
            encode_integer(encoder, builtin, value.into())?
        }
        ScalarValueView::Float32 { value, .. } => encoder.encode_field(&Float(value)),
        ScalarValueView::Float64 { value, .. } => encoder.encode_field(&Float(value)),
        ScalarValueView::Decimal { value, .. } if builtin == Some(Builtin::Numeric) => {
            encoder.encode_field(&Numeric(value.as_decimal().to_sql_text()))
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
            match builtin {
                Some(Builtin::OidVector | Builtin::Int2Vector) => {
                    encoder.encode_field(&Vector(text))
                }
                _ => encoder.encode_field(&text),
            }
        }
        ScalarValueView::Binary { bytes, .. } => encoder.encode_field(&bytes),
        ScalarValueView::NamedEnum { declaration, .. } if declaration == ty => {
            encoder.encode_field(&value.named_enum_label().map_err(|_| sql_error::invalid_row())?)
        }
        ScalarValueView::Record { declaration, value, .. } if declaration == ty => {
            encoder.encode_field(&record::Record { declaration, value })
        }
        _ => return Err(sql_error::unsupported()),
    };
    result.map_err(|_| sql_error::invalid_row())
}

fn encode_integer(
    encoder: &mut impl record::FieldWriter,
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
        _ => return Err(sql_error::invalid_row()),
    })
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
    // Parse has already combined supplied and inferred declarations.
    // Use the same declaration for ParameterDescription, NULL and data.
    let text_type = Builtin::Text.logical_type();
    expected
        .iter()
        .enumerate()
        .map(|(i, ty)| {
            let pg_type = parameter_type(ty.as_ref())?;
            let ty = ty.as_ref().unwrap_or(&text_type);
            if portal.parameters[i].is_none() {
                return Ok(ScalarValue::null(ty.clone()));
            }
            let value = match pg_type {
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
                Type::BYTEA => portal
                    .parameter::<Vec<u8>>(i, &pg_type)?
                    .map(|bytes| ScalarValue::binary(bytes.into())),
                Type::NAME | Type::TEXT | Type::VARCHAR | Type::BPCHAR => {
                    let text = TextCollation::C;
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
                            ScalarValue::text(bytes.into(), text).map_err(|_| invalid())
                        })
                        .transpose()?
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
            value.unwrap_or(ScalarValue::NULL).with_type(ty).map_err(|_| {
                error(
                    SqlState::DATATYPE_MISMATCH,
                    format!("parameter ${} does not match its declared type", i + 1),
                )
            })
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use pgwire::api::stmt::StoredStatement;
    use pgwire::messages::extendedquery::Bind;

    #[test]
    fn bind_keeps_supplied_and_inferred_declarations_on_data_and_nulls() {
        assert!(check_parameter_oids(&[0, Type::OID.oid()]).is_ok());
        assert!(check_parameter_oids(&[u32::MAX]).is_err());
        let types = [Builtin::Oid, Builtin::Bool, Builtin::Numeric, Builtin::Varchar]
            .map(Builtin::logical_type);
        let prepared = Prepared {
            sql: "SELECT $1, $2, $3, $4".into(),
            metadata: sql::PreparedMetadata {
                parameters: types.iter().cloned().map(Some).collect(),
                columns: Vec::new(),
            },
        };
        let statement = StoredStatement::new(String::new(), prepared, vec![Some(Type::OID)]);
        let bind = Bind::new(
            None,
            None,
            vec![1, 1, 0, 0],
            vec![
                Some(u32::MAX.to_be_bytes().to_vec().into()),
                Some(vec![1].into()),
                Some("1.235".into()),
                None,
            ],
            vec![],
        );
        let portal = Portal::try_new(&bind, statement.into()).unwrap();
        let values = parameters(&portal).unwrap();
        assert_eq!(values.len(), types.len());
        for (value, ty) in values.iter().zip(types) {
            assert_eq!(value.to_logical_type(), ty);
        }
        assert_eq!(values[0].as_i64().unwrap(), Some(u32::MAX.into()));
        assert_eq!(values[1].as_i64().unwrap(), Some(1));
        assert_eq!(values[2].as_decimal().unwrap().unwrap().to_sql_text(), "1.235");
        assert!(values[3].is_null());
    }
}
