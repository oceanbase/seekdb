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
    Boolean,
    Signed(types::LogicalTypeId),
    Float4,
    Varbinary,
    Varchar(charset::TextCollation),
    Char(charset::TextCollation),
    Timestamp,
    MysqlDateTime,
    Text(types::LogicalTypeId, charset::TextCollation),
    Blob(types::LogicalTypeId),
    Other,
}

impl ColumnKind {
    /// Native constraints and the catalog identity used in SQL.
    pub fn declared_type(self, size: u32) -> Option<::types::LogicalType> {
        use ::types::{
            postgres::{Builtin, Oid},
            LogicalType,
        };
        match self {
            Self::Boolean => Some(Builtin::Bool.logical_type()),
            Self::Signed(width) if width.is_signed_integer() => LogicalType::integer(width),
            Self::Float4 => Some(Builtin::Float4.logical_type()),
            Self::Varbinary => Some(LogicalType::varbinary(size)),
            Self::Blob(tier) => LogicalType::blob(tier),
            Self::Varchar(_) => Builtin::Varchar.declared(size),
            Self::Char(_) => Builtin::Bpchar.declared(size),
            Self::Text(tier, rule) => {
                LogicalType::text(tier, rule)?.with_collation_oid(Oid::DEFAULT_COLLATION)
            }
            _ => None,
        }
    }

    pub fn supports_native_index_key(self) -> bool {
        // The native index reader currently accepts signed integer keys only.
        matches!(self, Self::Boolean) || matches!(self, Self::Signed(id) if id.is_signed_integer())
    }
}

pub fn column_kind(column_type: i64, collation: i64) -> ColumnKind {
    if let Some(width) = catalog_integer_type(column_type).filter(|id| id.is_signed_integer()) {
        return ColumnKind::Signed(width);
    }
    match (column_type, collation) {
        (22, 63) => ColumnKind::Varbinary,
        // Historical numeric text rules do not identify the C ordering.
        (22 | 23, _) => ColumnKind::Other,
        (18, 63) => ColumnKind::Timestamp,
        (42, 63) => ColumnKind::MysqlDateTime,
        _ => ColumnKind::Other,
    }
}

pub fn catalog_integer_type(physical_id: i64) -> Option<types::LogicalTypeId> {
    Some(match physical_id {
        1 => types::LogicalTypeId::I8,
        2 => types::LogicalTypeId::I16,
        3 => types::LogicalTypeId::I24,
        4 => types::LogicalTypeId::I32,
        5 => types::LogicalTypeId::I64,
        6 => types::LogicalTypeId::U8,
        7 => types::LogicalTypeId::U16,
        8 => types::LogicalTypeId::U24,
        9 => types::LogicalTypeId::U32,
        10 => types::LogicalTypeId::U64,
        _ => return None,
    })
}

#[derive(Clone)]
pub struct ColumnDefinition {
    pub id: i64,
    pub name: Vec<u8>,
    pub logical_type: Option<::types::LogicalType>,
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
    pub fn change_type(&mut self, kind: ColumnKind, size: u32) {
        self.logical_type = kind.declared_type(size);
        self.data_type = kind;
        self.size = size;
    }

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
            logical_type: data_type.declared_type(size),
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn numeric_legacy_rules_never_become_c_index_keys() {
        for rule in [45, 46, 224] {
            assert!(column_kind(22, rule) == ColumnKind::Other);
            assert!(column_kind(23, rule) == ColumnKind::Other);
        }
        assert!(column_kind(22, 63) == ColumnKind::Varbinary);
        assert!(!ColumnKind::Varchar(charset::TextCollation::C).supports_native_index_key());
        assert!(!ColumnKind::Varbinary.supports_native_index_key());
        assert!(ColumnKind::Signed(types::LogicalTypeId::I64).supports_native_index_key());
    }
}
