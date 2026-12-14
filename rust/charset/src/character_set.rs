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

use crate::TextCollation;

/// Only text has a character set. Byte strings have no encoding.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum CharacterSet {
    Utf8mb4,
}

impl CharacterSet {
    pub const fn sql_name(self) -> &'static str {
        "utf8mb4"
    }

    pub fn from_sql_name(name: &[u8]) -> Option<Self> {
        if name.eq_ignore_ascii_case(b"utf8mb4")
            || name.eq_ignore_ascii_case(b"utf8")
            || name.eq_ignore_ascii_case(b"utf8mb3")
        {
            Some(Self::Utf8mb4)
        } else {
            None
        }
    }

    pub const fn max_bytes_per_char(self) -> u8 {
        4
    }

    pub const fn default_collation(self) -> TextCollation {
        TextCollation::DEFAULT
    }
}
