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

//! MySQL text formatting for rows produced by SELECT.

use row_data::Value;
use sql_session::native_client::{NativeColumnType, NativePointColumn, NativePointRow, NativeTextCell, NativeTextColumn, NativeTextRow, SelectColumn};
use sql_types::{IntegerType, SqlType};
use sql_session::native_transaction::ExecutionError;

pub(crate) struct TextEncoder(pub(crate) usize);

impl executor::RowEncoder for TextEncoder {
    type Output = NativeTextRow;
    type Error = ExecutionError;

    fn encode(&mut self, layout: &row_data::RowLayout, values: impl Iterator<Item = Result<Value, scalar::Error>>)
        -> Result<NativeTextRow, ExecutionError>
    {
        let overhead = std::mem::size_of::<NativeTextRow>() + std::mem::size_of::<NativeTextCell>() * layout.len();
        let mut remaining = self.0.checked_sub(overhead).ok_or(ExecutionError::ResultTooLarge)?;
        let mut cells = Vec::with_capacity(layout.len());
        for value in values {
            let cell = match value? {
                Value::Null => NativeTextCell { is_null: true, bytes: Vec::new() },
                Value::Signed(value) => NativeTextCell { is_null: false, bytes: value.to_string().into_bytes() },
                Value::Unsigned(value) => NativeTextCell { is_null: false, bytes: value.to_string().into_bytes() },
                Value::Text(value, _) | Value::Binary(value) => {
                    remaining = remaining.checked_sub(value.len()).ok_or(ExecutionError::ResultTooLarge)?;
                    cells.push(NativeTextCell { is_null: false, bytes: value.to_vec() });
                    continue;
                }
                _ => return Err(ExecutionError::InvalidHandle),
            };
            remaining = remaining.checked_sub(cell.bytes.len()).ok_or(ExecutionError::ResultTooLarge)?;
            cells.push(cell);
        }
        Ok(NativeTextRow { cells })
    }
}

fn wire_type(ty: SqlType) -> Option<(NativeColumnType, u32, bool)> {
    Some(match ty {
        SqlType::Null => (NativeColumnType::Other, 0, false),
        SqlType::Integer(ty) => {
            let (width, unsigned) = match ty {
                IntegerType::Signed(width) => (width, false),
                IntegerType::Unsigned(width) => (width, true),
            };
            let (kind, size) = NativeColumnType::signed_column(width);
            (kind, size, unsigned)
        }
        SqlType::Varchar(ty) => (NativeColumnType::Utf8mb4GeneralCi, ty.max_chars.saturating_mul(4), false),
        SqlType::Char(ty) => (NativeColumnType::Utf8mb4CharGeneralCi, ty.max_chars.saturating_mul(4), false),
        SqlType::Varbinary(ty) => (NativeColumnType::Varbinary, ty.max_bytes, false),
        _ => return None,
    })
}

pub(crate) fn wire_column(column: SelectColumn) -> Option<NativeTextColumn> {
    let (kind, size, is_unsigned) = wire_type(column.descriptor.ty)?;
    Some(NativeTextColumn {
        kind,
        is_unsigned,
        field: NativePointColumn {
            database: column.database, table: column.table, original_table: column.original_table,
            name: column.name, original_name: column.original_name, size, nullable: column.descriptor.nullable,
        },
    })
}

pub(crate) struct BinaryPointEncoder;

impl executor::RowEncoder for BinaryPointEncoder {
    type Output = NativePointRow;
    type Error = ExecutionError;

    fn encode(
        &mut self,
        _: &row_data::RowLayout,
        mut values: impl Iterator<Item = Result<row_data::Value, scalar::Error>>,
    ) -> Result<Self::Output, Self::Error> {
        use ExecutionError::InvalidHandle;
        let value = values.next().ok_or(InvalidHandle)??;
        match value {
            row_data::Value::Null => Ok(Self::Output {
                found: true, is_null: true, payload: Vec::new(),
            }),
            row_data::Value::Binary(payload) | row_data::Value::Text(payload, _) => Ok(Self::Output {
                found: true, is_null: false, payload: payload.to_vec(),
            }),
            _ => Err(InvalidHandle),
        }
    }
}
