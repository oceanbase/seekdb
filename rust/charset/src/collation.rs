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

use crate::CharacterSet;
use std::{
    cmp::Ordering,
    hash::{Hash, Hasher},
};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Padding {
    Preserve,
    TrimTrailingSpaces,
}

/// PostgreSQL libc C ordering for text in the UTF-8 encoding.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash, serde::Serialize, serde::Deserialize)]
pub enum TextCollation {
    C,
}

impl TextCollation {
    pub const DEFAULT: Self = Self::C;

    pub const fn charset(self) -> CharacterSet {
        match self {
            Self::C => CharacterSet::Utf8mb4,
        }
    }

    pub const fn sql_name(self) -> &'static str {
        match self {
            Self::C => "C",
        }
    }

    pub fn from_catalog_name(name: &[u8]) -> Option<Self> {
        (name == b"C").then_some(Self::C)
    }

    pub fn from_sql_name(name: &[u8]) -> Option<Self> {
        name.eq_ignore_ascii_case(b"C").then_some(Self::C)
    }

    /// Compare validated text. VARCHAR and TEXT retain all trailing bytes.
    #[inline]
    pub fn compare(self, left: &[u8], right: &[u8]) -> Ordering {
        self.compare_with_padding(left, right, Padding::Preserve)
    }

    #[inline]
    pub fn sort_key(self, bytes: &[u8], padding: Padding) -> &[u8] {
        match padding {
            Padding::Preserve => bytes,
            Padding::TrimTrailingSpaces => self.charset().trim_end_spaces(bytes),
        }
    }

    #[inline]
    pub fn compare_with_padding(self, left: &[u8], right: &[u8], padding: Padding) -> Ordering {
        match self {
            Self::C => self.sort_key(left, padding).cmp(self.sort_key(right, padding)),
        }
    }

    pub fn equals(self, left: &[u8], right: &[u8], padding: Padding) -> bool {
        self.compare_with_padding(left, right, padding).is_eq()
    }

    pub fn hash_into(self, bytes: &[u8], padding: Padding, state: &mut impl Hasher) {
        match self {
            Self::C => self.sort_key(bytes, padding).hash(state),
        }
    }

    /// An explicit character set selects its default. Without either option,
    /// a column inherits the table default and a table inherits the database default.
    pub fn resolve(
        charset: Option<&[u8]>,
        collation: Option<&[u8]>,
        inherited: Self,
    ) -> Option<Self> {
        let explicit = match charset {
            Some(name) => Some(CharacterSet::from_sql_name(name)?),
            None => None,
        };
        match collation {
            Some(name) => {
                let rule = Self::from_sql_name(name)?;
                explicit
                    .is_none_or(|cs| cs == rule.charset())
                    .then_some(rule)
            }
            None => Some(explicit.map_or(inherited, CharacterSet::default_collation)),
        }
    }
}
