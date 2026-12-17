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

//! SQL diagnostics. Only public fields are eligible for the client response.

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SqlState(&'static str);

// Generate both the typed codes used by SQL and the names used in server
// logs, including errors supplied directly by the PostgreSQL protocol library.
macro_rules! sql_states {
    ($($name:ident => $code:literal;)+) => {
        impl SqlState {
            $(pub const $name: Self = Self($code);)+

            pub const fn code(self) -> &'static str {
                self.0
            }

            #[deny(unreachable_patterns)]
            pub fn condition(code: &str) -> Option<&'static str> {
                match code {
                    $($code => Some(stringify!($name)),)+
                    _ => None,
                }
            }
        }

        const _: () = {
            $(assert!(valid_code($code), concat!("invalid SQLSTATE for ", stringify!($name)));)+
        };
    };
}

const fn valid_code(code: &str) -> bool {
    let bytes = code.as_bytes();
    if bytes.len() != 5 {
        return false;
    }
    let mut i = 0;
    while i < bytes.len() {
        if !bytes[i].is_ascii_digit() && !bytes[i].is_ascii_uppercase() {
            return false;
        }
        i += 1;
    }
    true
}

sql_states! {
    PROTOCOL_VIOLATION => "08P01";
    FEATURE_NOT_SUPPORTED => "0A000";
    CARDINALITY_VIOLATION => "21000";
    DATA_EXCEPTION => "22000";
    STRING_DATA_RIGHT_TRUNCATION => "22001";
    NUMERIC_VALUE_OUT_OF_RANGE => "22003";
    INVALID_DATETIME_FORMAT => "22007";
    DATETIME_FIELD_OVERFLOW => "22008";
    SUBSTRING_ERROR => "22011";
    DIVISION_BY_ZERO => "22012";
    INVALID_ARGUMENT_FOR_POWER_FUNCTION => "2201F";
    INVALID_PARAMETER_VALUE => "22023";
    INVALID_TEXT_REPRESENTATION => "22P02";
    INVALID_BINARY_REPRESENTATION => "22P03";
    NOT_NULL_VIOLATION => "23502";
    UNIQUE_VIOLATION => "23505";
    NO_ACTIVE_SQL_TRANSACTION => "25P01";
    ACTIVE_SQL_TRANSACTION => "25001";
    READ_ONLY_SQL_TRANSACTION => "25006";
    IN_FAILED_SQL_TRANSACTION => "25P02";
    INVALID_SQL_STATEMENT_NAME => "26000";
    INVALID_AUTHORIZATION_SPECIFICATION => "28000";
    INVALID_PASSWORD => "28P01";
    DEPENDENT_OBJECTS_STILL_EXIST => "2BP01";
    INVALID_SAVEPOINT_SPECIFICATION => "3B001";
    INVALID_CATALOG_NAME => "3D000";
    INVALID_SCHEMA_NAME => "3F000";
    SERIALIZATION_FAILURE => "40001";
    STATEMENT_COMPLETION_UNKNOWN => "40003";
    DEADLOCK_DETECTED => "40P01";
    INSUFFICIENT_PRIVILEGE => "42501";
    SYNTAX_ERROR => "42601";
    DUPLICATE_COLUMN => "42701";
    AMBIGUOUS_ALIAS => "42P09";
    AMBIGUOUS_COLUMN => "42702";
    UNDEFINED_COLUMN => "42703";
    UNDEFINED_OBJECT => "42704";
    DUPLICATE_OBJECT => "42710";
    DUPLICATE_ALIAS => "42712";
    GROUPING_ERROR => "42803";
    DATATYPE_MISMATCH => "42804";
    UNDEFINED_FUNCTION => "42883";
    UNDEFINED_PARAMETER => "42P02";
    AMBIGUOUS_PARAMETER => "42P08";
    AMBIGUOUS_FUNCTION => "42725";
    CANNOT_COERCE => "42846";
    WRONG_OBJECT_TYPE => "42809";
    GENERATED_ALWAYS => "428C9";
    UNDEFINED_TABLE => "42P01";
    DUPLICATE_DATABASE => "42P04";
    DUPLICATE_SCHEMA => "42P06";
    DUPLICATE_TABLE => "42P07";
    INVALID_TABLE_DEFINITION => "42P16";
    INVALID_OBJECT_DEFINITION => "42P17";
    INDETERMINATE_DATATYPE => "42P18";
    INVALID_RECURSION => "42P19";
    WINDOWING_ERROR => "42P20";
    COLLATION_MISMATCH => "42P21";
    DISK_FULL => "53100";
    OUT_OF_MEMORY => "53200";
    PROGRAM_LIMIT_EXCEEDED => "54000";
    OBJECT_IN_USE => "55006";
    LOCK_NOT_AVAILABLE => "55P03";
    QUERY_CANCELED => "57014";
    IO_ERROR => "58030";
    INTERNAL_ERROR => "XX000";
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
    // Never include internal causes in Display, DETAIL, or any protocol field.
    log_detail: Option<Box<str>>,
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
            log_detail: None,
        }
    }

    pub fn with_log_detail(mut self, cause: impl Into<Box<str>>) -> Self {
        self.log_detail = Some(cause.into());
        self
    }

    pub fn log_detail(&self) -> Option<&str> {
        self.log_detail.as_deref()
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
