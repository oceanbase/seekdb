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

//! Convert catalog column definitions into the session's CXX storage layout.

use catalog_metadata::column_history::ColumnKind;
use table_access::columns::{ColumnDefinition, ColumnHistoryError};

use crate::native_bridge::ffi::{NativeColumnDefinition, NativeColumnType, NativeStorageColumn};
use crate::native_catalog::CatalogError;

pub(crate) fn columns(table: u64, version: i64) -> Result<Vec<NativeColumnDefinition>, CatalogError> {
    definitions(table, version).map(|columns| columns.into_iter().map(adapt).collect())
}

pub(super) fn definitions(table: u64, version: i64) -> Result<Vec<ColumnDefinition>, CatalogError> {
    table_access::columns::columns(table, version).map_err(|error| match error {
        ColumnHistoryError::Storage(error) => CatalogError::Engine(error.code()),
        ColumnHistoryError::InvalidRevision => CatalogError::InvalidSnapshot,
        ColumnHistoryError::Missing => CatalogError::StaleCatalog,
    })
}

pub(crate) fn adapt(column: ColumnDefinition) -> NativeColumnDefinition {
    let data_type = match column.data_type {
        ColumnKind::Signed(width) => NativeColumnType::signed_column(width).0,
        ColumnKind::Varbinary => NativeColumnType::Varbinary,
        ColumnKind::Utf8mb4 => NativeColumnType::Utf8mb4GeneralCi,
        ColumnKind::Utf8mb4Char => NativeColumnType::Utf8mb4CharGeneralCi,
        ColumnKind::Timestamp => NativeColumnType::Timestamp,
        ColumnKind::MysqlDateTime => NativeColumnType::MysqlDateTime,
        ColumnKind::Other => NativeColumnType::Other,
    };
    let storage = column.storage;
    NativeColumnDefinition {
        id: column.id, name: column.name, data_type, size: column.size,
        key_position: column.key_position, nullable: column.nullable,
        visible: column.visible, generated: column.generated,
        not_null_relied: column.not_null_relied, not_null_validated: column.not_null_validated,
        not_null_enabled: column.not_null_enabled,
        storage: NativeStorageColumn {
            id: storage.id, data_type, size: column.size,
            precision: storage.precision, scale: storage.scale, descending: storage.descending,
            autoincrement: storage.autoincrement, nullable_for_read: false, nullable_for_write: false,
            skip_index_attr: storage.skip_index_attr, has_original_default: storage.has_original_default,
            original_default: storage.original_default, has_current_default: storage.has_current_default,
            current_default_is_expression: storage.current_default_is_expression,
            current_default: storage.current_default,
        },
    }
}
