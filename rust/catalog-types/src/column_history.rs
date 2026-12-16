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
    Signed(sql_types::IntegerWidth),
    Float4,
    Varbinary,
    Varchar(charset::TextCollation),
    Char(charset::TextCollation),
    Timestamp,
    MysqlDateTime,
    Text(sql_types::LobSize, charset::TextCollation),
    Blob(sql_types::LobSize),
    Other,
}

impl ColumnKind {
    /// Combine the column storage constraints with its SQL type identity.
    pub fn declared_type(self, size: u32) -> Option<::sql_types::SqlType> {
        use ::sql_types::{SqlType, Oid};
        match self {
            Self::Boolean => Some(Oid::BOOL.sql_type()),
            Self::Signed(width) => SqlType::integer(width),
            Self::Float4 => Some(Oid::FLOAT4.sql_type()),
            Self::Varbinary => Some(SqlType::varbinary(size)),
            Self::Blob(tier) => Some(SqlType::blob(tier)),
            Self::Varchar(rule) | Self::Char(rule) => {
                let oid = if matches!(self, Self::Char(_)) { Oid::BPCHAR } else { Oid::VARCHAR };
                let ty = oid.declared(size)?;
                if rule == charset::TextCollation::DEFAULT {
                    Some(ty)
                } else {
                    ty.with_collation_oid(Oid::for_text_collation(rule))
                }
            }
            Self::Text(tier, rule) if rule == charset::TextCollation::DEFAULT => {
                SqlType::text(tier, rule).with_collation_oid(Oid::DEFAULT_COLLATION)
            }
            Self::Text(tier, rule) => Some(SqlType::text(tier, rule)),
            _ => None,
        }
    }

    pub fn supports_native_index_key(self) -> bool {
        match self {
            Self::Boolean => true,
            Self::Signed(width) => sql_types::SqlType::integer(width).is_some(),
            _ => false,
        }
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

pub fn catalog_integer_type(physical_id: i64) -> Option<sql_types::IntegerWidth> {
    Some(match physical_id {
        1 => sql_types::IntegerWidth::I8,
        2 => sql_types::IntegerWidth::I16,
        3 => sql_types::IntegerWidth::I24,
        4 => sql_types::IntegerWidth::I32,
        5 => sql_types::IntegerWidth::I64,
        6 => sql_types::IntegerWidth::U8,
        7 => sql_types::IntegerWidth::U16,
        8 => sql_types::IntegerWidth::U24,
        9 => sql_types::IntegerWidth::U32,
        10 => sql_types::IntegerWidth::U64,
        _ => return None,
    })
}

#[derive(Clone)]
pub struct ColumnDefinition {
    pub id: i64,
    pub name: Vec<u8>,
    pub sql_type: Option<::sql_types::SqlType>,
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
        self.sql_type = kind.declared_type(size);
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
            sql_type: data_type.declared_type(size),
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
        assert!(ColumnKind::Signed(sql_types::IntegerWidth::I64).supports_native_index_key());
    }
}
