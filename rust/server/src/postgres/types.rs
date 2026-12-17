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

use super::catalog_value::{InternalChar, Procedure, Regtype, Vector};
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
            .with_type_modifier(ty.typmod()))
        })
        .collect()
}

pub(super) fn encode(
    encoder: &mut DataRowEncoder,
    columns: &[SelectColumn],
    values: &[ScalarValue],
) -> error::Result<DataRow> {
    if columns.len() != values.len() {
        return Err(sql_error::invalid_row());
    }
    for (column, value) in columns.iter().zip(values) {
        let ty = &column.descriptor.sql_type;
        if ty.oid() == Oid::REGPROC && !value.is_null() {
            let number = value.as_i64().ok().flatten().and_then(|n| u32::try_from(n).ok())
                .ok_or_else(sql_error::invalid_row)?;
            let label = column.procedure_label(Oid(number))?;
            encoder.encode_field(&Procedure(number, &label)).map_err(|_| sql_error::invalid_row())?;
        } else {
            encode_value(encoder, ty, value)?;
        }
    }
    Ok(encoder.take_row())
}

fn encode_value(
    encoder: &mut DataRowEncoder,
    ty: &SqlType,
    value: &ScalarValue,
) -> error::Result<()> {
    let oid = ty.oid();
    let value = value.view(ty).map_err(|_| sql_error::invalid_row())?;
    let result = match value {
        ScalarValueView::Null(_) => encoder.encode_field(&Option::<i64>::None),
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
            match oid {
                Oid::OID_VECTOR | Oid::INT2_VECTOR => encoder.encode_field(&Vector(text)),
                _ => encoder.encode_field(&text),
            }
        }
        ScalarValueView::Binary { bytes, .. } => encoder.encode_field(&bytes),
        ScalarValueView::NamedEnum { .. } => {
            encoder.encode_field(&value.named_enum_label().map_err(|_| sql_error::invalid_row())?)
        }
        _ => return Err(sql_error::unsupported()),
    };
    result.map_err(|_| sql_error::invalid_row())
}

fn encode_integer(
    encoder: &mut DataRowEncoder,
    ty: Oid,
    value: i64,
) -> error::Result<PgWireResult<()>> {
    Ok(match ty {
        Oid::BOOL => encoder.encode_field(&(value != 0)),
        Oid::OID => {
            encoder.encode_field(&u32::try_from(value).map_err(|_| sql_error::invalid_row())?)
        }
        Oid::REGTYPE => encoder.encode_field(&Regtype(
            value.try_into().map_err(|_| sql_error::invalid_row())?,
        )),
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
        let prepared = Prepared {
            sql: "SELECT $1".into(),
            metadata: sql::PreparedMetadata {
                parameters: vec![Some(declaration.clone())],
                columns: Vec::new(),
            },
        };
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
            parameters(&Portal::try_new(&bind, statement.clone()).unwrap())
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
                encode_value(&mut encoder, &declaration, &values[0]).unwrap();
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
        encode_value(&mut encoder, &state, &member).unwrap();
        assert_eq!(encoder.take_row().data.as_ref(), b"\0\0\0\x03a,b");

        let opaque = SqlType::opaque(Oid(19000), -1, Oid::INVALID).unwrap();
        assert!(output_type(&opaque).is_err());
    }

    #[test]
    fn bind_decodes_data_and_nulls_using_prepared_declarations() {
        assert!(check_parameter_oids(&[0, Type::OID.oid()]).is_ok());
        assert!(check_parameter_oids(&[Type::DATE.oid()]).is_err());
        assert!(check_parameter_oids(&[Type::RECORD.oid()]).is_err());
        assert!(check_parameter_oids(&[u32::MAX]).is_err());
        let types = [Oid::OID, Oid::BOOL, Oid::NUMERIC, Oid::VARCHAR].map(Oid::sql_type);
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
        assert!(matches!(values[3].view(&types[3]).unwrap(), ScalarValueView::Null(_)));
        assert_eq!(values[0].as_i64().unwrap(), Some(u32::MAX.into()));
        assert_eq!(values[1].as_i64().unwrap(), Some(1));
        assert_eq!(values[2].as_decimal().unwrap().unwrap().to_sql_text(), "1.235");
        assert!(values[3].is_null());
    }
}
