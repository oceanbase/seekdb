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

//! MySQL result values and metadata for rows produced by SELECT.

use std::{mem::size_of, sync::Arc};

use row_data::{CalendarDateTime, Temporal, Value};
use sql_session::native_client::{NativeColumnType, NativePointColumn, NativeTextColumn, SelectColumn};
use sql_types::{IntegerType, SqlType, TemporalType};
use sql_session::native_transaction::ExecutionError;

pub(crate) enum EncodedCell {
    Null,
    Bytes(Arc<[u8]>),
    Integer(u64),
    DateTime(CalendarDateTime),
}

pub(crate) struct ResultEncoder {
    pub(crate) budget: usize,
    pub(crate) binary: bool,
}

impl ResultEncoder {
    pub(crate) fn encode(
        &self, fields: &[NativeTextColumn], values: Vec<Value>,
        time_zone: Option<&dyn row_data::TimestampTimeZone>,
    ) -> Result<Vec<EncodedCell>, ExecutionError> {
        if values.len() != fields.len() {
            return Err(ExecutionError::InvalidHandle);
        }
        let overhead = size_of::<Vec<EncodedCell>>() + size_of::<EncodedCell>() * fields.len();
        let mut remaining = self.budget.checked_sub(overhead).ok_or(ExecutionError::ResultTooLarge)?;
        let mut cells = Vec::with_capacity(fields.len());
        for (value, field) in values.into_iter().zip(fields) {
            let cell = match value {
                Value::Null => EncodedCell::Null,
                Value::Signed(value) if self.binary => EncodedCell::Integer(value as u64),
                Value::Unsigned(value) if self.binary => EncodedCell::Integer(value),
                Value::Signed(value) => EncodedCell::Bytes(value.to_string().into_bytes().into()),
                Value::Unsigned(value) => EncodedCell::Bytes(value.to_string().into_bytes().into()),
                Value::Decimal(value) => EncodedCell::Bytes(value.to_sql_text().into_bytes().into()),
                Value::Text(value, _) | Value::Binary(value) => EncodedCell::Bytes(value),
                Value::Temporal(Temporal::DateTime(epoch)) => {
                    let calendar = CalendarDateTime::from_epoch(epoch).ok_or(ExecutionError::InvalidHandle)?;
                    self.datetime(calendar, field.decimals)
                }
                Value::Temporal(Temporal::CalendarDateTime(calendar)) => self.datetime(calendar, field.decimals),
                Value::Temporal(value @ Temporal::Timestamp(_)) => {
                    use row_data::{DateRepresentation, FractionalSecondsMode, OverflowPolicy, TemporalInputs};
                    let precision = sql_types::FractionalSecondsPrecision::new(u64::from(field.decimals))
                        .ok_or(ExecutionError::InvalidHandle)?;
                    let local = value.assign(
                        TemporalType::DateTime(precision), FractionalSecondsMode::Truncate,
                        DateRepresentation::Calendar, TemporalInputs { time_zone, statement_timestamp: None },
                        OverflowPolicy::Error,
                    ).map_err(|_| ExecutionError::InvalidHandle)?;
                    let Some(Temporal::CalendarDateTime(calendar)) = local else {
                        return Err(ExecutionError::InvalidHandle);
                    };
                    self.datetime(calendar, field.decimals)
                }
                _ => return Err(ExecutionError::InvalidHandle),
            };
            if let EncodedCell::Bytes(bytes) = &cell {
                remaining = remaining.checked_sub(bytes.len()).ok_or(ExecutionError::ResultTooLarge)?;
            }
            cells.push(cell);
        }
        Ok(cells)
    }

    fn datetime(&self, value: CalendarDateTime, decimals: u8) -> EncodedCell {
        if self.binary {
            return EncodedCell::DateTime(value);
        }
        let CalendarDateTime { date, hour, minute, second, microsecond } = value;
        let mut text = format!("{:04}-{:02}-{:02} {hour:02}:{minute:02}:{second:02}", date.year, date.month, date.day);
        if decimals != 0 {
            use std::fmt::Write;

            let fraction = microsecond / 10_u32.pow(u32::from(6 - decimals));
            write!(text, ".{fraction:0width$}", width = usize::from(decimals)).unwrap();
        }
        EncodedCell::Bytes(text.into_bytes().into())
    }
}

pub(crate) struct WireType {
    pub(crate) kind: NativeColumnType,
    pub(crate) size: u32,
    pub(crate) is_unsigned: bool,
    pub(crate) collation: u16,
    pub(crate) decimals: u8,
}

pub(crate) fn wire_type(ty: SqlType) -> Option<WireType> {
    use sql_types::SqlCollation;

    let mut result = WireType {
        kind: NativeColumnType::Other,
        size: 0,
        is_unsigned: false,
        collation: sql_types::column::BINARY_COLLATION,
        decimals: 0,
    };
    match ty {
        SqlType::Null => {}
        SqlType::Decimal(ty) => {
            result.kind = NativeColumnType::DecimalResult;
            result.size = u32::from((ty.precision() - ty.scale()).max(1))
                + u32::from(ty.scale()) + 1 + u32::from(ty.scale() > 0);
            result.decimals = ty.scale();
        }
        SqlType::Integer(ty) => {
            let (width, unsigned) = match ty {
                IntegerType::Signed(width) => (width, false),
                IntegerType::Unsigned(width) => (width, true),
            };
            (result.kind, result.size) = NativeColumnType::signed_column(width);
            result.is_unsigned = unsigned;
        }
        SqlType::Varchar(text) | SqlType::Char(text) => {
            result.kind = if matches!(ty, SqlType::Char(_)) {
                NativeColumnType::Utf8mb4CharGeneralCi
            } else {
                NativeColumnType::Utf8mb4GeneralCi
            };
            result.size = text.max_chars.saturating_mul(4);
            result.collation = match text.text.collation {
                SqlCollation::Native(collation) => collation.catalog_id(),
                SqlCollation::Other(_) => return None,
            };
        }
        SqlType::Varbinary(ty) => {
            result.kind = NativeColumnType::Varbinary;
            result.size = ty.max_bytes;
        }
        SqlType::Temporal(TemporalType::DateTime(precision) | TemporalType::Timestamp(precision)) => {
            result.kind = if matches!(ty, SqlType::Temporal(TemporalType::Timestamp(_))) {
                NativeColumnType::Timestamp
            } else {
                NativeColumnType::DateTimeResult
            };
            result.decimals = precision.digits();
            result.size = 19 + u32::from(result.decimals) + u32::from(result.decimals > 0);
        }
        _ => return None,
    }
    Some(result)
}

pub(crate) fn wire_column(column: &SelectColumn) -> Option<NativeTextColumn> {
    let wire = wire_type(column.descriptor.ty)?;
    Some(NativeTextColumn {
        kind: wire.kind,
        is_unsigned: wire.is_unsigned,
        is_binary: column.computed && matches!(column.descriptor.ty, SqlType::Null | SqlType::Integer(_) | SqlType::Decimal(_)),
        is_primary_key: column.primary_key,
        collation: wire.collation,
        decimals: wire.decimals,
        field: NativePointColumn {
            database: column.database.clone(), table: column.table.clone(), original_table: column.original_table.clone(),
            name: column.name.clone(), original_name: column.original_name.clone(),
            size: column.display_length.unwrap_or(wire.size), nullable: column.descriptor.nullable,
        },
    })
}
