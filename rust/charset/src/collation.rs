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

/// C byte ordering for each supported text encoding.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash, serde::Serialize, serde::Deserialize)]
pub enum TextCollation {
    C,
    Latin1C,
}

impl TextCollation {
    pub const DEFAULT: Self = Self::C;

    pub const fn charset(self) -> CharacterSet {
        match self {
            Self::C => CharacterSet::Utf8mb4,
            Self::Latin1C => CharacterSet::Latin1,
        }
    }

    pub const fn sql_name(self) -> &'static str {
        match self {
            Self::C => "C",
            Self::Latin1C => "latin1_c",
        }
    }

    pub fn from_catalog_name(name: &[u8]) -> Option<Self> {
        match name {
            b"C" => Some(Self::C),
            b"latin1_c" => Some(Self::Latin1C),
            _ => None,
        }
    }

    pub fn from_sql_name(name: &[u8]) -> Option<Self> {
        if name.eq_ignore_ascii_case(b"latin1_c") {
            Some(Self::Latin1C)
        } else {
            name.eq_ignore_ascii_case(b"C").then_some(Self::C)
        }
    }

    /// Compare validated text. VARCHAR and TEXT retain all trailing bytes.
    #[inline]
    pub fn compare(self, left: &[u8], right: &[u8]) -> Ordering {
        self.compare_with_padding(left, right, Padding::Preserve)
    }

    fn key(self, bytes: &[u8], padding: Padding) -> &[u8] {
        match padding {
            Padding::Preserve => bytes,
            Padding::TrimTrailingSpaces => self.charset().trim_end_spaces(bytes),
        }
    }

    #[inline]
    pub fn compare_with_padding(self, left: &[u8], right: &[u8], padding: Padding) -> Ordering {
        self.key(left, padding).cmp(self.key(right, padding))
    }

    pub fn equals(self, left: &[u8], right: &[u8], padding: Padding) -> bool {
        self.compare_with_padding(left, right, padding).is_eq()
    }

    pub fn hash_into(self, bytes: &[u8], padding: Padding, state: &mut impl Hasher) {
        self.key(bytes, padding).hash(state)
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

#[cfg(test)]
mod tests {
    use super::*;
    use std::hash::{DefaultHasher, Hasher};

    #[test]
    fn text_names_do_not_accept_legacy_collations_or_numbers() {
        for name in ["utf8mb4", "UTF8", "utf8mb3"] {
            assert_eq!(
                CharacterSet::from_sql_name(name.as_bytes()),
                Some(CharacterSet::Utf8mb4)
            );
        }
        for name in [
            "utf8mb4_general_ci",
            "utf8_unicode_ci",
            "utf8mb3_bin",
            "utf8mb4_bin",
            "utf8mb4_unicode_ci",
            "utf8mb4_name_case",
            "binary",
            "45",
            "46",
            "224",
            "63",
            "POSIX",
            "",
        ] {
            assert_eq!(TextCollation::from_sql_name(name.as_bytes()), None);
            assert_eq!(TextCollation::from_catalog_name(name.as_bytes()), None);
            assert_eq!(CharacterSet::from_sql_name(name.as_bytes()), None);
        }
        assert_eq!(
            TextCollation::from_catalog_name(b"C"),
            Some(TextCollation::C)
        );
        assert_eq!(TextCollation::from_catalog_name(b"c"), None);
        assert_eq!(
            TextCollation::resolve(Some(b"utf8"), Some(b"C"), TextCollation::DEFAULT),
            Some(TextCollation::C)
        );
    }

    #[test]
    fn utf8_bytes_follow_c_order_and_only_char_strips_ascii_spaces() {
        let sorted = ["A", "Z", "a", "a ", "e\u{301}", "é", "中", "😀"];
        for pair in sorted.windows(2) {
            assert_eq!(
                TextCollation::C.compare(pair[0].as_bytes(), pair[1].as_bytes()),
                Ordering::Less
            );
        }
        for (left, right) in [("e", "é"), ("STRASSE", "straße")] {
            assert_eq!(
                TextCollation::C.compare(left.as_bytes(), right.as_bytes()),
                Ordering::Less
            );
        }
        let hash = |key: &[u8]| {
            let mut state = DefaultHasher::new();
            TextCollation::C.hash_into(key, Padding::TrimTrailingSpaces, &mut state);
            state.finish()
        };
        assert_eq!(hash(b"a   "), hash(b"a"));
        for suffix in ["\t", "\u{a0}"] {
            let padded = format!("a{suffix} ");
            assert_eq!(
                TextCollation::C
                    .charset()
                    .trim_end_spaces(padded.as_bytes()),
                format!("a{suffix}").as_bytes()
            );
        }
    }
}
