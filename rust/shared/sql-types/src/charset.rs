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

/// UTF-8 is the text encoding. Binary identifies opaque bytes at SQL boundaries.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum CharacterSet {
    Utf8mb4,
    Binary,
}

impl CharacterSet {
    pub const fn sql_name(self) -> &'static str {
        match self {
            Self::Utf8mb4 => "utf8mb4",
            Self::Binary => "binary",
        }
    }

    pub fn from_sql_name(name: &[u8]) -> Option<Self> {
        if name.eq_ignore_ascii_case(b"utf8mb4")
            || name.eq_ignore_ascii_case(b"utf8")
            || name.eq_ignore_ascii_case(b"utf8mb3")
        {
            Some(Self::Utf8mb4)
        } else if name.eq_ignore_ascii_case(b"binary") {
            Some(Self::Binary)
        } else {
            None
        }
    }

    pub fn from_collation_id(id: u16) -> Option<Self> {
        if id == crate::column::BINARY_COLLATION {
            Some(Self::Binary)
        } else {
            TextCollation::from_catalog_id(id).map(TextCollation::charset)
        }
    }

    pub const fn max_bytes_per_char(self) -> u8 {
        match self {
            Self::Utf8mb4 => 4,
            Self::Binary => 1,
        }
    }

    pub const fn default_collation(self) -> Option<TextCollation> {
        match self {
            Self::Utf8mb4 => Some(TextCollation::DEFAULT),
            Self::Binary => None,
        }
    }
}

/// The catalog IDs match OceanBase. All three SQL text collations use PAD SPACE.
/// Raw BINARY/VARBINARY uses byte comparison and has its own catalog ID (63).
#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash)]
#[repr(u8)]
pub enum TextCollation {
    Utf8mb4GeneralCi = 45,
    Utf8mb4Bin = 46,
    Utf8mb4UnicodeCi = 224,
}

impl TextCollation {
    pub const DEFAULT: Self = Self::Utf8mb4GeneralCi;

    pub const fn charset(self) -> CharacterSet {
        CharacterSet::Utf8mb4
    }

    pub const fn sql_name(self) -> &'static str {
        match self {
            Self::Utf8mb4Bin => "utf8mb4_bin",
            Self::Utf8mb4GeneralCi => "utf8mb4_general_ci",
            Self::Utf8mb4UnicodeCi => "utf8mb4_unicode_ci",
        }
    }

    pub const fn catalog_id(self) -> u16 {
        self as u16
    }

    pub fn from_catalog_id(id: u16) -> Option<Self> {
        [
            Self::Utf8mb4GeneralCi,
            Self::Utf8mb4Bin,
            Self::Utf8mb4UnicodeCi,
        ]
        .into_iter()
        .find(|collation| collation.catalog_id() == id)
    }

    pub fn from_sql_name(name: &[u8]) -> Option<Self> {
        let split = name.iter().position(|&c| c == b'_')?;
        let (charset, rule) = name.split_at(split);
        if CharacterSet::from_sql_name(charset)? != CharacterSet::Utf8mb4 {
            return None;
        }
        if rule.eq_ignore_ascii_case(b"_bin") {
            Some(Self::Utf8mb4Bin)
        } else if rule.eq_ignore_ascii_case(b"_general_ci") {
            Some(Self::Utf8mb4GeneralCi)
        } else if rule.eq_ignore_ascii_case(b"_unicode_ci") {
            Some(Self::Utf8mb4UnicodeCi)
        } else {
            None
        }
    }

    /// An explicit character set selects its default. Without either option,
    /// a column inherits the table default and a table inherits the database default.
    pub fn resolve(
        charset: Option<&[u8]>,
        collation: Option<&[u8]>,
        inherited: Self,
    ) -> Option<Self> {
        let default = match charset {
            Some(name) => CharacterSet::from_sql_name(name)?.default_collation()?,
            None => inherited,
        };
        match collation {
            Some(name) => Self::from_sql_name(name),
            None => Some(default),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        column::{ColumnType, ScalarType, BINARY_COLLATION},
        CollationCoercibility,
    };

    #[test]
    fn utf8_names_and_catalog_ids_resolve_to_the_same_rules() {
        for (name, id, rule) in [
            ("UTF8_general_ci", 45, TextCollation::Utf8mb4GeneralCi),
            ("utf8mb3_BIN", 46, TextCollation::Utf8mb4Bin),
            ("Utf8mb4_UNICODE_ci", 224, TextCollation::Utf8mb4UnicodeCi),
        ] {
            assert_eq!(TextCollation::from_sql_name(name.as_bytes()), Some(rule));
            assert_eq!(TextCollation::from_catalog_id(id), Some(rule));
            assert_eq!(
                TextCollation::from_sql_name(rule.sql_name().as_bytes()),
                Some(rule)
            );
            assert_eq!(
                CharacterSet::from_collation_id(id),
                Some(CharacterSet::Utf8mb4)
            );
        }
        assert_eq!(
            CharacterSet::from_collation_id(BINARY_COLLATION),
            Some(CharacterSet::Binary)
        );
        assert_eq!(TextCollation::from_sql_name(b"binary"), None);
        for name in [
            b"latin1_bin".as_slice(),
            b"utf8mb4_0900_ai_ci",
            b"utf8_unicode_ci_extra",
        ] {
            assert_eq!(TextCollation::from_sql_name(name), None);
        }
        let column = ColumnType {
            scalar: ScalarType::Varchar,
            nullable: true,
            precision: -1,
            scale: -1,
            length: 8,
            length_in_characters: true,
            collation: 255,
        };
        assert!(column.sql_type(CollationCoercibility::Implicit).is_none());
    }
}
