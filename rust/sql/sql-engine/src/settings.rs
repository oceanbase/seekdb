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

//! Session inputs that affect parsing and binding.

use binding::BindingContext;
use sql_types::{CharacterSet, TextCollation, column::BINARY_COLLATION};

/// SQL mode flags use the same bit positions as the catalog's sql_mode value.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct SqlMode(u64);

// Keep the catalog bit positions and the order used to format @@sql_mode.
const MODE_NAMES: [&str; 34] = [
    "REAL_AS_FLOAT", "PIPES_AS_CONCAT", "ANSI_QUOTES", "IGNORE_SPACE", "",
    "ONLY_FULL_GROUP_BY", "NO_UNSIGNED_SUBTRACTION", "NO_DIR_IN_CREATE",
    "", "", "", "", "MAXDB", "NO_KEY_OPTIONS", "NO_TABLE_OPTIONS", "NO_FIELD_OPTIONS",
    "MYSQL323", "MYSQL40", "ANSI", "NO_AUTO_VALUE_ON_ZERO", "NO_BACKSLASH_ESCAPES",
    "STRICT_TRANS_TABLES", "STRICT_ALL_TABLES", "NO_ZERO_IN_DATE", "NO_ZERO_DATE",
    "ALLOW_INVALID_DATES", "ERROR_FOR_DIVISION_BY_ZERO", "TRADITIONAL",
    "NO_AUTO_CREATE_USER", "HIGH_NOT_PRECEDENCE", "NO_ENGINE_SUBSTITUTION",
    "PAD_CHAR_TO_FULL_LENGTH", "ERROR_ON_RESOLVE_CAST", "TIME_TRUNCATE_FRACTIONAL",
];
const DIALECT: u64 = (1 << 1) | (1 << 2) | (1 << 3);
const OMIT_OPTIONS: u64 = (1 << 13) | (1 << 14) | (1 << 15);

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SqlModeError {
    Invalid,
}

impl Default for SqlMode {
    fn default() -> Self {
        // The MySQL catalog defaults to STRICT_ALL_TABLES, NO_ZERO_IN_DATE
        // and NO_AUTO_CREATE_USER.
        Self((1 << 22) | (1 << 23) | (1 << 28))
    }
}

impl SqlMode {
    pub fn from_bits(bits: u64) -> Result<Self, SqlModeError> {
        let known = MODE_NAMES.iter().enumerate().filter(|(_, name)| !name.is_empty())
            .fold(0u64, |mask, (bit, _)| mask | (1 << bit));
        if bits & !known != 0 {
            return Err(SqlModeError::Invalid);
        }
        Ok(Self(bits))
    }

    pub fn parse(names: &[u8]) -> Result<Self, SqlModeError> {
        if names.len() >= 512 || names.contains(&0) {
            return Err(SqlModeError::Invalid);
        }
        let mut bits = 0;
        for name in names.split(|byte| matches!(byte, b',' | b' ')).filter(|name| !name.is_empty()) {
            if [b"POSTGRESQL".as_slice(), b"MSSQL", b"DB2"].iter().any(|alias| name.eq_ignore_ascii_case(alias)) {
                bits |= DIALECT | OMIT_OPTIONS;
                continue;
            }
            let bit = MODE_NAMES.iter().position(|mode| name.eq_ignore_ascii_case(mode.as_bytes()))
                .ok_or(SqlModeError::Invalid)?;
            bits |= 1 << bit;
            bits |= match bit {
                12 => DIALECT | OMIT_OPTIONS | (1 << 28),
                16 | 17 => 1 << 29,
                18 => DIALECT | 1,
                27 => (1 << 21) | (1 << 22) | (1 << 23) | (1 << 24) | (1 << 26) | (1 << 28) | (1 << 30),
                _ => 0,
            };
        }
        Self::from_bits(bits)
    }

    pub fn sql_names(self) -> String {
        MODE_NAMES.iter().enumerate().filter_map(|(bit, name)| self.has(bit).then_some(*name))
            .collect::<Vec<_>>().join(",")
    }

    fn has(self, bit: usize) -> bool {
        self.0 & (1 << bit) != 0
    }

    pub fn division_by_zero_is_error(self) -> bool {
        self.has(26) && (self.has(21) || self.has(22))
    }

    pub fn assignment_mode(self) -> scalar::AssignmentMode {
        scalar::AssignmentMode {
            strict: self.has(21) || self.has(22),
            reject_zero_dates: self.has(24),
            truncate_fraction: self.has(33),
        }
    }

    fn no_unsigned_subtraction(self) -> bool {
        self.has(6)
    }

    pub(crate) fn parser_mode(self) -> parser::SqlMode {
        parser::SqlMode {
            fold_identifiers: false,
            ansi_quotes: self.has(2),
            no_backslash_escapes: self.has(20),
            pipes_as_concat: self.has(1),
            high_not_precedence: self.has(29),
            real_as_float: self.has(0),
        }
    }
}

/// The parser consumes lexical modes. The binder applies the parse snapshot
/// to literal types and coercions, including in statements kept for EXECUTE.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct CompileSettings {
    pub postgres_identifiers: bool,
    pub sql_mode: SqlMode,
    pub client_charset: CharacterSet,
    /// A missing character collation means a binary connection.
    pub connection_collation: Option<TextCollation>,
}

impl Default for CompileSettings {
    fn default() -> Self {
        Self {
            postgres_identifiers: false,
            sql_mode: SqlMode::default(), client_charset: CharacterSet::Utf8mb4,
            connection_collation: CharacterSet::Utf8mb4.default_collation(),
        }
    }
}

impl CompileSettings {
    pub fn postgres() -> Self {
        Self { postgres_identifiers: true, ..Self::default() }
    }

    pub(crate) fn parser_mode(self) -> parser::SqlMode {
        let mut mode = self.sql_mode.parser_mode();
        if self.postgres_identifiers {
            mode.fold_identifiers = true;
            mode.ansi_quotes = true;
            mode.pipes_as_concat = true;
        }
        mode
    }

    pub fn same_plan_inputs(self, previous: Self) -> bool {
        self.client_charset == previous.client_charset
            && self.connection_collation == previous.connection_collation
            && self.parser_mode() == previous.parser_mode()
            && self.sql_mode.no_unsigned_subtraction() == previous.sql_mode.no_unsigned_subtraction()
    }

    pub(crate) fn binding(self, database: &[u8], parallel: bool) -> BindingContext<'_> {
        let mut context = BindingContext::for_session(database, parallel);
        context.no_backslash_escapes = self.sql_mode.has(20);
        context.no_unsigned_subtraction = self.sql_mode.no_unsigned_subtraction();
        context.connection_collation = self.connection_collation.map_or(BINARY_COLLATION, TextCollation::catalog_id);
        context.cast_default_collation = context.connection_collation;
        context.utf8_connection = self.connection_collation.is_some();
        context.binary_client = self.client_charset == CharacterSet::Binary;
        context.temporal_converter = Some(&crate::temporal::NativeTemporalLiterals);
        context
    }
}
