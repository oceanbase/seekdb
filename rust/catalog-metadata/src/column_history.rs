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

/// The stored column type and collation numbers come from the catalog schema.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum ColumnKind {
    Signed(sql_types::LogicalTypeId),
    Varbinary,
    Utf8mb4(sql_types::TextCollation),
    Utf8mb4Char(sql_types::TextCollation),
    Timestamp,
    MysqlDateTime,
    Text(sql_types::LogicalTypeId, sql_types::TextCollation),
    Blob(sql_types::LogicalTypeId),
    Other,
}

impl ColumnKind {
    pub fn supports_native_index_key(self) -> bool {
        // The native text index reader orders its keys with general_ci.
        matches!(self, Self::Signed(_) | Self::Varbinary
            | Self::Utf8mb4(sql_types::TextCollation::Utf8mb4GeneralCi)
            | Self::Utf8mb4Char(sql_types::TextCollation::Utf8mb4GeneralCi))
    }
}

pub fn column_kind(column_type: i64, collation: i64) -> ColumnKind {
    if let Some(width) = catalog_integer_type(column_type).filter(|id| id.is_signed_integer()) {
        return ColumnKind::Signed(width);
    }
    match (column_type, collation) {
        (22, 63) => ColumnKind::Varbinary,
        (22 | 23, id) => {
            let Some(text) = u16::try_from(id).ok().and_then(sql_types::TextCollation::from_catalog_id) else {
                return ColumnKind::Other;
            };
            if column_type == 22 { ColumnKind::Utf8mb4(text) } else { ColumnKind::Utf8mb4Char(text) }
        }
        (18, 63) => ColumnKind::Timestamp,
        (42, 63) => ColumnKind::MysqlDateTime,
        _ => ColumnKind::Other,
    }
}

pub fn catalog_integer_type(physical_id: i64) -> Option<sql_types::LogicalTypeId> {


    Some(match physical_id {
        1 => sql_types::LogicalTypeId::I8,
        2 => sql_types::LogicalTypeId::I16,
        3 => sql_types::LogicalTypeId::I24,
        4 => sql_types::LogicalTypeId::I32,
        5 => sql_types::LogicalTypeId::I64,
        6 => sql_types::LogicalTypeId::U8,
        7 => sql_types::LogicalTypeId::U16,
        8 => sql_types::LogicalTypeId::U24,
        9 => sql_types::LogicalTypeId::U32,
        10 => sql_types::LogicalTypeId::U64,
        _ => return None,
    })
}

#[derive(Clone)]
pub struct ColumnDefinition {
    pub id: i64,
    pub name: Vec<u8>,
    pub data_type: ColumnKind,
    pub size: u32,
    pub key_position: i64,
    pub nullable: bool,
    pub visible: bool,
    pub generated: bool,
    pub not_null_relied: bool,
    pub not_null_validated: bool,
    pub not_null_enabled: bool,
    pub storage: ColumnStorage,
}

#[derive(Clone)]
pub struct ColumnStorage {
    pub id: u64,
    pub precision: i16,
    pub scale: i16,
    pub descending: bool,
    pub autoincrement: bool,
    pub skip_index_attr: u64,
    pub has_original_default: bool,
    pub original_default: Vec<u8>,
    pub has_current_default: bool,
    pub current_default_is_expression: bool,
    pub current_default: Vec<u8>,
}

impl ColumnDefinition {
    pub fn for_create(
        id: i64,
        name: Vec<u8>,
        data_type: ColumnKind,
        size: u32,
        key_position: i64,
        nullable: bool,
    ) -> Self {
        Self {
            id,
            name,
            data_type,
            size,
            key_position,
            nullable,
            visible: true,
            generated: false,
            not_null_relied: false,
            not_null_validated: false,
            not_null_enabled: false,
            storage: ColumnStorage {
                id: id as u64,
                precision: -1,
                scale: -1,
                descending: false,
                autoincrement: false,
                skip_index_attr: 0,
                has_original_default: false,
                original_default: Vec::new(),
                has_current_default: false,
                current_default_is_expression: false,
                current_default: Vec::new(),
            },
        }
    }
}
