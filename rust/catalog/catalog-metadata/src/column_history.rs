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
    Signed(sql_types::IntegerWidth),
    Varbinary,
    Varchar,
    Char,
    Timestamp,
    MysqlDateTime,
    Text(sql_types::LobKind),
    Blob(sql_types::LobKind),
    Other,
}

impl ColumnKind {
    pub fn supports_native_fulltext(self) -> bool {
        matches!(self, Self::Varchar | Self::Char | Self::Text(_))
    }

    pub fn supports_native_index_key(self) -> bool {
        matches!(self, Self::Signed(_) | Self::Varbinary | Self::Varchar | Self::Char)
    }
}

pub const CATALOG_VARCHAR: i64 = 22;
pub const CATALOG_CHAR: i64 = 23;
const CATALOG_BINARY_COLLATION: i64 = sql_types::column::BINARY_COLLATION as i64;

pub fn column_kind(column_type: i64, collation: i64) -> ColumnKind {
    if let Some(sql_types::IntegerType::Signed(width)) = catalog_integer_type(column_type) {
        return ColumnKind::Signed(width);
    }
    match (column_type, collation) {
        (CATALOG_VARCHAR, CATALOG_BINARY_COLLATION) => ColumnKind::Varbinary,
        (CATALOG_VARCHAR, _) if catalog_text_collation(collation).is_some() => ColumnKind::Varchar,
        (CATALOG_CHAR, _) if catalog_text_collation(collation).is_some() => ColumnKind::Char,
        (18, 63) => ColumnKind::Timestamp,
        (42, 63) => ColumnKind::MysqlDateTime,
        _ => ColumnKind::Other,
    }
}

pub fn catalog_text_collation(id: i64) -> Option<sql_types::TextCollation> {
    sql_types::TextCollation::from_catalog_id(u16::try_from(id).ok()?)
}

pub fn catalog_integer_type(physical_id: i64) -> Option<sql_types::IntegerType> {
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

#[derive(Clone)]
pub struct ColumnDefinition {
    pub id: i64,
    pub name: Vec<u8>,
    pub data_type: ColumnKind,
    pub text_collation: Option<sql_types::TextCollation>,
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
        text_collation: Option<sql_types::TextCollation>,
        size: u32,
        key_position: i64,
        nullable: bool,
    ) -> Self {
        Self {
            id,
            name,
            data_type,
            text_collation,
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
