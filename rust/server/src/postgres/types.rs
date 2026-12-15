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
use sql_types::{
    CollationCoercibility, FloatingWidth, IntegerType, IntegerWidth, SqlType, TextCollation,
    TextType,
};

use sql::OutputError;

use super::errors::error;
use super::numeric::Numeric;
use super::Prepared;

pub(super) fn parameter_type(ty: Option<SqlType>) -> Type {
    ty.and_then(data_type).unwrap_or(Type::TEXT)
}

fn data_type(ty: SqlType) -> Option<Type> {
    Some(match ty {
        SqlType::Integer(IntegerType::Signed(IntegerWidth::Bits8)) => Type::BOOL,
        SqlType::Integer(IntegerType::Signed(IntegerWidth::Bits16)) => Type::INT2,
        SqlType::Integer(IntegerType::Signed(IntegerWidth::Bits24 | IntegerWidth::Bits32)) => {
            Type::INT4
        }
        SqlType::Integer(IntegerType::Signed(IntegerWidth::Bits64)) => Type::INT8,
        SqlType::Integer(IntegerType::Unsigned(IntegerWidth::Bits8)) => Type::INT2,
        SqlType::Integer(IntegerType::Unsigned(IntegerWidth::Bits16 | IntegerWidth::Bits24)) => {
            Type::INT4
        }
        SqlType::Integer(IntegerType::Unsigned(IntegerWidth::Bits32)) => Type::INT8,
        SqlType::Integer(IntegerType::Unsigned(IntegerWidth::Bits64)) | SqlType::Decimal(_) => {
            Type::NUMERIC
        }
        SqlType::Floating(ty) if ty.width == FloatingWidth::Single => Type::FLOAT4,
        SqlType::Floating(_) => Type::FLOAT8,
        SqlType::Temporal(sql_types::TemporalType::Date) => Type::DATE,
        SqlType::Temporal(sql_types::TemporalType::DateTime(_)) => Type::TIMESTAMP,
        SqlType::Domain(sql_types::DomainType::Boolean) => Type::BOOL,
        SqlType::Domain(_) | SqlType::Null | SqlType::Varchar(_) | SqlType::Char(_) | SqlType::Text(_) => Type::TEXT,
        SqlType::Binary(_) | SqlType::Varbinary(_) | SqlType::Blob(_) => Type::BYTEA,
        _ => return None,
    })
}

pub(super) fn fields(
    columns: &[SelectColumn],
    format: &Format,
) -> Result<Vec<FieldInfo>, OutputError> {
    if columns.len() > i16::MAX as usize {
        return Err(OutputError::Unsupported);
    }
    if matches!(format, Format::Individual(codes) if codes.len() != columns.len() || codes.iter().any(|c| !matches!(c, 0 | 1)))
    {
        return Err(OutputError::InvalidParameters);
    }
    columns
        .iter()
        .enumerate()
        .map(|(index, column)| {
            let ty = data_type(column.descriptor.ty).ok_or(OutputError::Unsupported)?;
            let name =
                String::from_utf8(column.name.clone()).map_err(|_| OutputError::InvalidRow)?;
            let size = match ty {
                Type::INT2 => 2,
                Type::INT4 | Type::FLOAT4 => 4,
                Type::BOOL => 1,
                Type::INT8 | Type::FLOAT8 | Type::TIMESTAMP => 8,
                _ => -1,
            };
            Ok(FieldInfo::new(name, None, None, ty, format.format_for(index)).with_type_size(size))
        })
        .collect()
}

pub(super) fn encode(
    encoder: &mut DataRowEncoder,
    columns: &[SelectColumn],
    values: Vec<Value>,
) -> Result<DataRow, OutputError> {
    if columns.len() != values.len() {
        return Err(OutputError::InvalidRow);
    }
    for (column, value) in columns.iter().zip(values) {
        let result = match value {
            Value::Null => encoder.encode_field(&Option::<i64>::None),
            Value::Signed(value) => encode_integer(encoder, column.descriptor.ty, value.into())?,
            Value::Unsigned(value) => encode_integer(encoder, column.descriptor.ty, value.into())?,
            Value::Float32(value) => encoder.encode_field(&Float(value)),
            Value::Float64(value) => encoder.encode_field(&Float(value)),
            Value::Decimal(value) => encoder.encode_field(&Numeric(value.to_sql_text())),
            Value::Temporal(row_data::Temporal::Date(Some(days))) => encoder.encode_field(&Date(days)),
            Value::Temporal(row_data::Temporal::DateTime(Some(micros))) =>
                encoder.encode_field(&Timestamp(micros)),
            Value::Text(bytes, _) if column.descriptor.ty == SqlType::Domain(sql_types::DomainType::Boolean) =>
                encoder.encode_field(&(bytes.as_ref() == b"t")),
            Value::Text(bytes, _) => {
                let text = std::str::from_utf8(&bytes).map_err(|_| OutputError::InvalidRow)?;
                if text.contains('\0') {
                    return Err(OutputError::InvalidRow);
                }
                encoder.encode_field(&text)
            }
            Value::Binary(bytes) => encoder.encode_field(&bytes.as_ref()),
            _ => return Err(OutputError::Unsupported),
        };
        result.map_err(|_| OutputError::InvalidRow)?;
    }
    Ok(encoder.take_row())
}

fn encode_integer(
    encoder: &mut DataRowEncoder,
    ty: SqlType,
    value: i128,
) -> Result<PgWireResult<()>, OutputError> {
    Ok(match data_type(ty) {
        Some(Type::BOOL) => encoder.encode_field(&(value != 0)),
        Some(Type::INT2) => {
            encoder.encode_field(&i16::try_from(value).map_err(|_| OutputError::InvalidRow)?)
        }
        Some(Type::INT4) => {
            encoder.encode_field(&i32::try_from(value).map_err(|_| OutputError::InvalidRow)?)
        }
        Some(Type::INT8) => {
            encoder.encode_field(&i64::try_from(value).map_err(|_| OutputError::InvalidRow)?)
        }
        Some(Type::NUMERIC) => encoder.encode_field(&Numeric(value.to_string())),
        _ => return Err(OutputError::InvalidRow),
    })
}

pub(super) fn parameters(portal: &Portal<Prepared>) -> PgWireResult<Vec<Value>> {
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
        .copied()
        .enumerate()
        .map(|(i, ty)| {
            let pg_type = portal
                .statement
                .parameter_types
                .get(i)
                .and_then(Option::as_ref)
                .cloned()
                .unwrap_or_else(|| parameter_type(ty));
            if portal.parameters[i].is_none() {
                return Ok(Value::Null);
            }
            let value = match pg_type {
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
                Type::TEXT | Type::VARCHAR | Type::BPCHAR => {
                    let text = match ty {
                        Some(SqlType::Char(ty) | SqlType::Varchar(ty)) => ty.text,
                        Some(SqlType::Text(ty)) => ty.text,
                        _ => TextType::utf8mb4(
                            TextCollation::Utf8mb4Bin,
                            CollationCoercibility::Coercible,
                        ),
                    };
                    portal
                        .parameter::<String>(i, &pg_type)?
                        .map(|s| Value::Text(s.into_bytes().into(), text))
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
                    if matches!(ty, Some(SqlType::Integer(IntegerType::Unsigned(_)))) {
                        let value = std::str::from_utf8(bytes)
                            .ok()
                            .and_then(|s| s.parse::<u64>().ok())
                            .ok_or_else(|| {
                                error("22003", "unsigned integer parameter is out of range")
                            })?;
                        Some(Value::Unsigned(value))
                    } else {
                        Some(Value::Decimal(
                            sql_decimal::Decimal::from_sql_text(bytes)
                                .map_err(|_| error("22P02", "invalid numeric parameter"))?
                                .into(),
                        ))
                    }
                }
                _ => {
                    return Err(error(
                        "0A000",
                        format!("unsupported PostgreSQL parameter type {pg_type}"),
                    ))
                }
            };
            Ok(value.unwrap_or(Value::Null))
        })
        .collect()
}

#[derive(Debug)]
struct Float<T>(T);

impl<T: postgres_types::ToSql> postgres_types::ToSql for Float<T> {
    fn to_sql(&self, ty: &Type, output: &mut bytes::BytesMut)
        -> Result<postgres_types::IsNull, Box<dyn std::error::Error + Sync + Send>>
    {
        self.0.to_sql(ty, output)
    }

    fn accepts(ty: &Type) -> bool { T::accepts(ty) }

    postgres_types::to_sql_checked!();
}

impl<T: pgwire::types::ToSqlText> pgwire::types::ToSqlText for Float<T> {
    fn to_sql_text(&self, ty: &Type, output: &mut bytes::BytesMut, options: &pgwire::types::format::FormatOptions)
        -> Result<postgres_types::IsNull, Box<dyn std::error::Error + Sync + Send>>
    {
        let start = output.len();
        let result = self.0.to_sql_text(ty, output, options)?;
        // The shortest round-trip formatter retains a decimal point for integral floats.
        if output[start..].ends_with(b".0") {
            output.truncate(output.len() - 2);
        }
        Ok(result)
    }
}

#[derive(Debug)]
struct Date(i32);

impl postgres_types::ToSql for Date {
    fn to_sql(&self, _: &Type, output: &mut bytes::BytesMut)
        -> Result<postgres_types::IsNull, Box<dyn std::error::Error + Sync + Send>>
    {
        // Wire dates are counted from 2000-01-01, storage dates from 1970-01-01.
        let days = self.0.checked_sub(10_957).ok_or("date out of range")?;
        output.extend_from_slice(&days.to_be_bytes());
        Ok(postgres_types::IsNull::No)
    }

    fn accepts(ty: &Type) -> bool { *ty == Type::DATE }

    postgres_types::to_sql_checked!();
}

impl pgwire::types::ToSqlText for Date {
    fn to_sql_text(&self, _: &Type, output: &mut bytes::BytesMut, _: &pgwire::types::format::FormatOptions)
        -> Result<postgres_types::IsNull, Box<dyn std::error::Error + Sync + Send>>
    {
        let micros = i64::from(self.0).checked_mul(86_400_000_000).ok_or("date out of range")?;
        let date = row_data::CalendarDateTime::from_epoch(Some(micros)).ok_or("date out of range")?.date;
        output.extend_from_slice(format!("{:04}-{:02}-{:02}", date.year, date.month, date.day).as_bytes());
        Ok(postgres_types::IsNull::No)
    }
}

#[derive(Debug)]
struct Timestamp(i64);

impl postgres_types::ToSql for Timestamp {
    fn to_sql(&self, _: &Type, output: &mut bytes::BytesMut)
        -> Result<postgres_types::IsNull, Box<dyn std::error::Error + Sync + Send>>
    {
        // PostgreSQL counts microseconds from 2000-01-01.
        let relative = self.0.checked_sub(946_684_800_000_000).ok_or("timestamp out of range")?;
        output.extend_from_slice(&relative.to_be_bytes());
        Ok(postgres_types::IsNull::No)
    }

    fn accepts(ty: &Type) -> bool { *ty == Type::TIMESTAMP }

    postgres_types::to_sql_checked!();
}

impl pgwire::types::ToSqlText for Timestamp {
    fn to_sql_text(&self, _: &Type, output: &mut bytes::BytesMut, _: &pgwire::types::format::FormatOptions)
        -> Result<postgres_types::IsNull, Box<dyn std::error::Error + Sync + Send>>
    {
        let date = row_data::CalendarDateTime::from_epoch(Some(self.0)).ok_or("timestamp out of range")?;
        let days = self.0.div_euclid(86_400_000_000);
        let weekday = ["Thu", "Fri", "Sat", "Sun", "Mon", "Tue", "Wed"][days.rem_euclid(7) as usize];
        let month = ["Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec"]
            [usize::from(date.date.month) - 1];
        let mut text = format!("{weekday} {month} {:02} {:02}:{:02}:{:02}",
            date.date.day, date.hour, date.minute, date.second);
        if date.microsecond != 0 {
            text.push_str(format!(".{:06}", date.microsecond).trim_end_matches('0'));
        }
        text.push_str(&format!(" {:04}", date.date.year));
        output.extend_from_slice(text.as_bytes());
        Ok(postgres_types::IsNull::No)
    }
}
