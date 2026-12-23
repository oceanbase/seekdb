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
use charset::TextCollation;

/// SQL mode flags use the same bit positions as the catalog's sql_mode value.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct SqlMode(u64);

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
pub(crate) enum SqlModeError {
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
    pub(crate) fn with_standard_strings(self) -> Self { Self(self.0 | (1 << 20)) }

    pub(crate) fn with_pipes_as_concat(self) -> Self {
        Self(self.0 | (1 << 1))
    }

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

    fn has(self, bit: usize) -> bool {
        self.0 & (1 << bit) != 0
    }

    pub fn division_by_zero_is_error(self) -> bool {
        self.has(26) && (self.has(21) || self.has(22))
    }

    pub fn assignment_mode(self) -> scalar::AssignmentMode {
        scalar::AssignmentMode {
            strict: self.has(21) || self.has(22),
        }
    }

    pub(crate) fn parser_mode(self) -> parser::SqlMode {
        parser::SqlMode {
            postgres: false,
            plpgsql: false,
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
pub(crate) struct CollapseLimits {
    pub from: usize,
    pub join: usize,
    pub geqo_threshold: Option<usize>,
}

impl Default for CollapseLimits {
    fn default() -> Self { Self { from: 8, join: 8, geqo_threshold: Some(12) } }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct CompileSettings {
    pub explain_write: Option<parser::query::PgExplainOptions>,
    pub index_scan: bool,
    pub index_only_scan: bool,
    pub bitmap_scan: bool,
    pub sequential_scan: bool,
    pub joins: codegen::JoinMethods,
    pub collapse: CollapseLimits,
    pub parallel_scan: bool,
    pub sql_mode: SqlMode,
    pub connection_collation: TextCollation,
    pub has_zone_history: bool,
    pub date_order: crate::temporal::DateOrder,
}

impl Default for CompileSettings {
    fn default() -> Self {
        Self {
            explain_write: None,
            index_scan: true,
            index_only_scan: true,
            bitmap_scan: true,
            sequential_scan: true,
            joins: codegen::JoinMethods::default(),
            collapse: CollapseLimits::default(),
            parallel_scan: true,
            sql_mode: SqlMode::default(),
            connection_collation: TextCollation::DEFAULT,
            has_zone_history: false,
            date_order: crate::temporal::DateOrder::Mdy,
        }
    }
}

impl CompileSettings {
    pub fn same_plan_inputs(self, previous: Self) -> bool {
        self.index_scan == previous.index_scan && self.index_only_scan == previous.index_only_scan
            && self.bitmap_scan == previous.bitmap_scan && self.sequential_scan == previous.sequential_scan
            && self.parallel_scan == previous.parallel_scan
            && self.joins == previous.joins && self.collapse == previous.collapse
            && self.has_zone_history == previous.has_zone_history
            && self.date_order == previous.date_order && self.connection_collation == previous.connection_collation
            && self.sql_mode.parser_mode() == previous.sql_mode.parser_mode()
    }

    pub(crate) fn binding(self, schema: &[u8], parallel: bool) -> BindingContext<'_> {
        let mut context = BindingContext::for_session(schema, parallel);
        context.no_backslash_escapes = self.sql_mode.has(20);
        context.connection_collation = self.connection_collation;
        context.cast_default_collation = context.connection_collation;


        context.temporal_converter = Some(crate::temporal::converter(self.date_order, self.has_zone_history));
        context
    }
}
