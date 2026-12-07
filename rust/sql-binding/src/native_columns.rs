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

use table_access::{read_transaction, CatalogTable, Error, ProjectedRow};

use crate::native_bridge::ffi::{NativeColumnDefinition, NativeColumnType, NativeStorageColumn};
use crate::native_catalog::{latest_catalog_rows, CatalogError};

const GENERATED: i64 = (1 << 0) | (1 << 1);
const DEFAULT_EXPRESSION: i64 = 1 << 3;
const INVISIBLE: i64 = 1 << 6;
const NOT_NULL: i64 = 1 << 13;
const NOT_NULL_ENABLED: i64 = 1 << 14;
const NOT_NULL_VALIDATED: i64 = 1 << 15;
const NOT_NULL_RELIES: i64 = 1 << 16;

struct Revision {
    id: i64,
    version: i64,
    definition: Option<NativeColumnDefinition>,
}

pub(crate) fn columns(
    table: u64,
    version: i64,
) -> Result<Vec<NativeColumnDefinition>, CatalogError> {
    const FIELDS: &[&str] = &[
        "column_id",
        "schema_version",
        "is_deleted",
        "column_name",
        "data_type",
        "collation_type",
        "data_length",
        "rowkey_position",
        "nullable",
        "is_hidden",
        "column_flags",
        "order_in_rowkey",
        "autoincrement",
        "data_precision",
        "data_scale",
        "skip_index_attr",
        "orig_default_value",
        "orig_default_value_v2",
        "cur_default_value",
        "cur_default_value_v2",
    ];
    let history = read_transaction(|statement| {
        let table = i64::try_from(table)
            .ok()
            .filter(|id| *id != 0)
            .ok_or(Error::InvalidArgument)?;
        let mut history = Vec::new();
        statement.scan_integer_prefix(CatalogTable::ColumnHistory, table, FIELDS, |row| {
            let id = integer(&row, 0)?;
            let version = integer(&row, 1)?;
            let deleted = integer(&row, 2)? != 0;
            let definition = if deleted {
                None
            } else {
                Some(decode_definition(id, &row)?)
            };
            history.push(Revision {
                id,
                version,
                definition,
            });
            Ok(())
        })?;
        Ok(history)
    })
    .map_err(|error| CatalogError::Engine(error.code()))?;
    let latest = latest_catalog_rows(version, history, |row| (row.id, row.version))?;
    if latest.is_empty() {
        return Err(CatalogError::StaleCatalog);
    }
    Ok(latest
        .into_values()
        .filter_map(|row| row.definition)
        .collect())
}

fn decode_definition(
    id: i64,
    row: &ProjectedRow<'_>,
) -> table_access::Result<NativeColumnDefinition> {
    let name = row.bytes(3)?.ok_or(Error::Unexpected)?.to_vec();
    let data_type = catalog_type(integer(row, 4)?, integer(row, 5)?);
    let size = integer(row, 6)?.max(0) as u32;
    let key_position = integer(row, 7)?;
    let nullable = integer(row, 8)? != 0;
    let hidden = integer(row, 9)? != 0;
    let flags = row.integer(10)?.unwrap_or_default();
    let descending = match integer(row, 11)? {
        0 => false,
        -1 => true,
        _ => return Err(Error::Unexpected),
    };
    let autoincrement = integer(row, 12)? != 0;
    let precision = row.integer(13)?.unwrap_or(-1) as i16;
    let scale = row.integer(14)?.unwrap_or(-1) as i16;
    let skip_index_attr = row.integer(15)?.unwrap_or_default() as u64;
    let default = |current, older| {
        row.bytes(current)?
            .map_or_else(|| row.bytes(older), |value| Ok(Some(value)))
    };
    let original_default = default(17, 16)?;
    let current_default = default(19, 18)?;
    let not_null = flags & NOT_NULL != 0;

    Ok(NativeColumnDefinition {
        id,
        name,
        data_type,
        size,
        key_position,
        nullable,
        visible: !hidden && flags & INVISIBLE == 0,
        generated: flags & GENERATED != 0,
        not_null_relied: not_null && flags & NOT_NULL_RELIES != 0,
        not_null_validated: not_null && flags & NOT_NULL_VALIDATED != 0,
        not_null_enabled: not_null && flags & NOT_NULL_ENABLED != 0,
        storage: NativeStorageColumn {
            id: id as u64,
            data_type,
            size,
            precision,
            scale,
            descending,
            autoincrement,
            nullable_for_read: false,
            nullable_for_write: false,
            skip_index_attr,
            has_original_default: original_default.is_some(),
            original_default: original_default.unwrap_or_default().to_vec(),
            has_current_default: current_default.is_some(),
            current_default_is_expression: flags & DEFAULT_EXPRESSION != 0,
            current_default: current_default.unwrap_or_default().to_vec(),
        },
    })
}

fn integer(row: &ProjectedRow<'_>, index: usize) -> table_access::Result<i64> {
    row.integer(index)?.ok_or(Error::Unexpected)
}

fn catalog_type(column_type: i64, collation: i64) -> NativeColumnType {
    if let Some(sql_types::IntegerType::Signed(width)) = catalog_integer_type(column_type) {
        return NativeColumnType::signed_column(width).0;
    }
    // These are the physical type and collation IDs in __all_column_history.
    match (column_type, collation) {
        (22, 63) => NativeColumnType::Varbinary,
        (22, 45) => NativeColumnType::Utf8mb4GeneralCi,
        _ => NativeColumnType::Other,
    }
}

pub(crate) fn catalog_integer_type(physical_id: i64) -> Option<sql_types::IntegerType> {
    use sql_types::{IntegerType::*, IntegerWidth::*};

    Some(match physical_id {
        1 => Signed(Bits8),
        2 => Signed(Bits16),
        3 => Signed(Bits24),
        4 => Signed(Bits32),
        5 => Signed(Bits64),
        6 => Unsigned(Bits8),
        7 => Unsigned(Bits16),
        8 => Unsigned(Bits24),
        9 => Unsigned(Bits32),
        10 => Unsigned(Bits64),
        _ => return None,
    })
}
