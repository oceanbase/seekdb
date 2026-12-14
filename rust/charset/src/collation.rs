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
use std::cmp::Ordering;

/// PostgreSQL libc C ordering for text in the UTF-8 encoding.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash)]
pub enum TextCollation {
    C,
}

impl TextCollation {
    pub const DEFAULT: Self = Self::C;

    pub const fn charset(self) -> CharacterSet {
        CharacterSet::Utf8mb4
    }

    pub const fn sql_name(self) -> &'static str {
        "C"
    }

    pub fn from_catalog_name(name: &[u8]) -> Option<Self> {
        (name == b"C").then_some(Self::C)
    }

    pub fn from_sql_name(name: &[u8]) -> Option<Self> {
        name.eq_ignore_ascii_case(b"C").then_some(Self::C)
    }

    /// Compare validated text. VARCHAR and TEXT retain all trailing bytes.
    pub fn compare(self, left: &[u8], right: &[u8]) -> Ordering {
        left.cmp(right)
    }

    /// An explicit character set selects its default. Without either option,
    /// a column inherits the table default and a table inherits the database default.
    pub fn resolve(
        charset: Option<&[u8]>,
        collation: Option<&[u8]>,
        inherited: Self,
    ) -> Option<Self> {
        let default = match charset {
            Some(name) => CharacterSet::from_sql_name(name)?.default_collation(),
            None => inherited,
        };
        match collation {
            Some(name) => Self::from_sql_name(name),
            None => Some(default),
        }
    }
}

/// The equality, ordering and hashing key for a fixed CHAR operand.
/// Only U+0020 is padding. Borrow the same bytes for all other characters.
pub fn fixed_char_key(mut bytes: &[u8]) -> &[u8] {
    while let Some(rest) = bytes.strip_suffix(b" ") {
        bytes = rest;
    }
    bytes
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::hash::{DefaultHasher, Hash, Hasher};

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
            key.hash(&mut state);
            state.finish()
        };
        assert_eq!(hash(fixed_char_key(b"a   ")), hash(b"a"));
        for suffix in ["\t", "\u{a0}"] {
            let padded = format!("a{suffix} ");
            assert_eq!(
                fixed_char_key(padded.as_bytes()),
                format!("a{suffix}").as_bytes()
            );
        }
    }
}
