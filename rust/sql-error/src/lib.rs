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

//! Client-visible SQL diagnostics. Storage and execution errors stay with their owners.

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SqlState(&'static str);

impl SqlState {
    pub const PROTOCOL_VIOLATION: Self = Self("08P01");
    pub const FEATURE_NOT_SUPPORTED: Self = Self("0A000");
    pub const CARDINALITY_VIOLATION: Self = Self("21000");
    pub const DATA_EXCEPTION: Self = Self("22000");
    pub const STRING_DATA_RIGHT_TRUNCATION: Self = Self("22001");
    pub const NUMERIC_VALUE_OUT_OF_RANGE: Self = Self("22003");
    pub const INVALID_DATETIME_FORMAT: Self = Self("22007");
    pub const DIVISION_BY_ZERO: Self = Self("22012");
    pub const INVALID_PARAMETER_VALUE: Self = Self("22023");
    pub const INVALID_TEXT_REPRESENTATION: Self = Self("22P02");
    pub const INVALID_BINARY_REPRESENTATION: Self = Self("22P03");
    pub const NOT_NULL_VIOLATION: Self = Self("23502");
    pub const UNIQUE_VIOLATION: Self = Self("23505");
    pub const ACTIVE_SQL_TRANSACTION: Self = Self("25001");
    pub const READ_ONLY_SQL_TRANSACTION: Self = Self("25006");
    pub const IN_FAILED_SQL_TRANSACTION: Self = Self("25P02");
    pub const INVALID_SAVEPOINT_SPECIFICATION: Self = Self("3B001");
    pub const INVALID_CATALOG_NAME: Self = Self("3D000");
    pub const SERIALIZATION_FAILURE: Self = Self("40001");
    pub const STATEMENT_COMPLETION_UNKNOWN: Self = Self("40003");
    pub const DEADLOCK_DETECTED: Self = Self("40P01");
    pub const INSUFFICIENT_PRIVILEGE: Self = Self("42501");
    pub const SYNTAX_ERROR: Self = Self("42601");
    pub const DUPLICATE_COLUMN: Self = Self("42701");
    pub const AMBIGUOUS_COLUMN: Self = Self("42702");
    pub const DUPLICATE_ALIAS: Self = Self("42712");
    pub const GROUPING_ERROR: Self = Self("42803");
    pub const INVALID_RECURSION: Self = Self("42P19");
    pub const WINDOWING_ERROR: Self = Self("42P20");
    pub const GENERATED_ALWAYS: Self = Self("428C9");
    pub const UNDEFINED_COLUMN: Self = Self("42703");
    pub const UNDEFINED_OBJECT: Self = Self("42704");
    pub const UNDEFINED_TABLE: Self = Self("42P01");
    pub const DUPLICATE_DATABASE: Self = Self("42P04");
    pub const DUPLICATE_TABLE: Self = Self("42P07");
    pub const COLLATION_MISMATCH: Self = Self("42P21");
    pub const DISK_FULL: Self = Self("53100");
    pub const OUT_OF_MEMORY: Self = Self("53200");
    pub const PROGRAM_LIMIT_EXCEEDED: Self = Self("54000");
    pub const LOCK_NOT_AVAILABLE: Self = Self("55P03");
    pub const QUERY_CANCELED: Self = Self("57014");
    pub const INTERNAL_ERROR: Self = Self("XX000");

    pub const fn code(self) -> &'static str {
        self.0
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Severity {
    Error,
    Fatal,
}

#[derive(Clone, Debug, thiserror::Error)]
#[error("{message}")]
pub struct Diagnostic {
    pub state: SqlState,
    pub severity: Severity,
    pub message: String,
    pub detail: Option<String>,
    pub hint: Option<String>,
    /// One-based character offset in the original statement.
    pub position: Option<usize>,
    pub schema: Option<String>,
    pub table: Option<String>,
    pub column: Option<String>,
    pub datatype: Option<String>,
    pub constraint: Option<String>,
}

impl Diagnostic {
    pub fn error(state: SqlState, message: impl Into<String>) -> Self {
        Self {
            state,
            severity: Severity::Error,
            message: message.into(),
            detail: None,
            hint: None,
            position: None,
            schema: None,
            table: None,
            column: None,
            datatype: None,
            constraint: None,
        }
    }
}

/// Failures shared by several SQL stages. Use with ok_or_else to keep
/// formatting and allocation off the success path.
pub fn unsupported() -> error::Error {
    Diagnostic::error(
        SqlState::FEATURE_NOT_SUPPORTED,
        "SQL feature is not supported",
    )
    .into()
}

pub fn invalid_row() -> error::Error {
    Diagnostic::error(SqlState::DATA_EXCEPTION, "invalid row value").into()
}

pub fn syntax() -> error::Error {
    Diagnostic::error(SqlState::SYNTAX_ERROR, "invalid SQL").into()
}

pub fn undefined_column(name: &[u8]) -> error::Error {
    Diagnostic::error(
        SqlState::UNDEFINED_COLUMN,
        format!(
            "column \"{}\" does not exist",
            String::from_utf8_lossy(name)
        ),
    )
    .into()
}

pub fn invalid_parameters() -> error::Error {
    Diagnostic::error(
        SqlState::PROTOCOL_VIOLATION,
        "incorrect statement parameters",
    )
    .into()
}
