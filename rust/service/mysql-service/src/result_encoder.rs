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

use row_data::{RowEncoder, Value};
use sql_session::native_client::{NativeColumnType, NativePointColumn, NativeTextCell, NativeTextColumn, NativeTextRow, SelectColumn};
use sql_types::{IntegerType, SqlType};
use sql_session::native_transaction::ExecutionError;

pub(crate) struct ResultEncoder {
    pub(crate) budget: usize,
    pub(crate) binary: bool,
}

impl RowEncoder for ResultEncoder {
    type Output = NativeTextRow;
    type Error = ExecutionError;

    fn encode(&mut self, layout: &row_data::RowLayout, values: impl Iterator<Item = Result<Value, ExecutionError>>)
        -> Result<NativeTextRow, ExecutionError>
    {
        let overhead = std::mem::size_of::<NativeTextRow>() + std::mem::size_of::<NativeTextCell>() * layout.len();
        let mut remaining = self.budget.checked_sub(overhead).ok_or(ExecutionError::ResultTooLarge)?;
        let mut cells = Vec::with_capacity(layout.len());
        for value in values {
            let cell = match value? {
                Value::Null => NativeTextCell { is_null: true, bytes: Vec::new() },
                Value::Signed(value) if self.binary => NativeTextCell { is_null: false, bytes: value.to_le_bytes().to_vec() },
                Value::Unsigned(value) if self.binary => NativeTextCell { is_null: false, bytes: value.to_le_bytes().to_vec() },
                Value::Signed(value) => NativeTextCell { is_null: false, bytes: value.to_string().into_bytes() },
                Value::Unsigned(value) => NativeTextCell { is_null: false, bytes: value.to_string().into_bytes() },
                Value::Decimal(value) => NativeTextCell { is_null: false, bytes: value.to_sql_text().into_bytes() },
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
                SqlCollation::Supported(collation) => collation.catalog_id(),
                SqlCollation::Other(_) => return None,
            };
        }
        SqlType::Varbinary(ty) => {
            result.kind = NativeColumnType::Varbinary;
            result.size = ty.max_bytes;
        }
        _ => return None,
    }
    Some(result)
}

pub(crate) fn wire_column(column: SelectColumn) -> Option<NativeTextColumn> {
    let wire = wire_type(column.descriptor.ty)?;
    Some(NativeTextColumn {
        kind: wire.kind,
        is_unsigned: wire.is_unsigned,
        collation: wire.collation,
        decimals: wire.decimals,
        field: NativePointColumn {
            database: column.database, table: column.table, original_table: column.original_table,
            name: column.name, original_name: column.original_name, size: wire.size, nullable: column.descriptor.nullable,
        },
    })
}
