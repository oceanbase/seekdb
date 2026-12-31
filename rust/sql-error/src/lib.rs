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
pub struct SqlState([u8; 5]);

impl SqlState {
    pub const UNDEFINED_CURSOR: Self = Self::INVALID_CURSOR_NAME;
    pub const fn from_code(code: &str) -> Option<Self> {
        let bytes = code.as_bytes();
        if bytes.len() != 5 {
            return None;
        }
        let mut i = 0;
        while i < bytes.len() {
            if !bytes[i].is_ascii_digit() && !bytes[i].is_ascii_uppercase() {
                return None;
            }
            i += 1;
        }
        Some(Self([bytes[0], bytes[1], bytes[2], bytes[3], bytes[4]]))
    }

}

// Generate both the typed codes used by SQL and the names used in server
// logs, including errors supplied directly by the PostgreSQL protocol library.
macro_rules! sql_states {
    ($($name:ident => $code:literal;)+) => {
        impl SqlState {
            $(pub const $name: Self = Self::from_code($code).expect("invalid SQLSTATE");)+

            pub fn code(&self) -> &str {
                std::str::from_utf8(&self.0).expect("SQLSTATE is ASCII")
            }

            /// Resolve registered PostgreSQL condition names and SQLSTATE literals.
            pub fn from_condition(value: &str) -> Option<Self> {
                // PL functions can raise application-defined codes. Keep
                // them inline so user input never needs to be interned.
                if let Some(code) = Self::from_code(value) {
                    return Some(code);
                }
                match value.to_ascii_uppercase().as_str() {
                    $(stringify!($name) => Some(Self::$name),)+
                    _ => None,
                }
            }

            #[deny(unreachable_patterns)]
            pub fn condition(code: &str) -> Option<&'static str> {
                match code {
                    $($code => Some(stringify!($name)),)+
                    _ => None,
                }
            }
        }
    };
}

sql_states! {
    SUCCESSFUL_COMPLETION => "00000";
    WARNING => "01000";
    PROTOCOL_VIOLATION => "08P01";
    TRIGGERED_DATA_CHANGE_VIOLATION => "27000";
    READING_SQL_DATA_NOT_PERMITTED => "2F004";
    FUNCTION_EXECUTED_NO_RETURN_STATEMENT => "2F005";
    EXTERNAL_ROUTINE_EXCEPTION => "38000";
    TRIGGER_PROTOCOL_VIOLATED => "39P01";
    FEATURE_NOT_SUPPORTED => "0A000";
    TOO_MANY_ROWS => "P0003";
    CASE_NOT_FOUND => "20000";
    CARDINALITY_VIOLATION => "21000";
    ERROR_IN_ASSIGNMENT => "22005";
    NO_DATA_FOUND => "P0002";
    ASSERT_FAILURE => "P0004";
    STACKED_DIAGNOSTICS_ACCESSED_WITHOUT_ACTIVE_HANDLER => "0Z002";
    DATA_EXCEPTION => "22000";
    NAME_TOO_LONG => "42622";
    STRING_DATA_RIGHT_TRUNCATION => "22001";
    NUMERIC_VALUE_OUT_OF_RANGE => "22003";
    INVALID_DATETIME_FORMAT => "22007";
    DATETIME_FIELD_OVERFLOW => "22008";
    INVALID_TIME_ZONE_DISPLACEMENT_VALUE => "22009";
    SUBSTRING_ERROR => "22011";
    STRING_DATA_LENGTH_MISMATCH => "22026";
    DIVISION_BY_ZERO => "22012";
    INVALID_PRECEDING_OR_FOLLOWING_SIZE => "22013";
    INVALID_ARGUMENT_FOR_NTILE => "22014";
    INVALID_ARGUMENT_FOR_NTH_VALUE => "22016";
    INVALID_ARGUMENT_FOR_LOG => "2201E";
    INVALID_ARGUMENT_FOR_POWER_FUNCTION => "2201F";
    INVALID_ARGUMENT_FOR_WIDTH_BUCKET_FUNCTION => "2201G";
    INTERVAL_FIELD_OVERFLOW => "22015";
    NULL_VALUE_NOT_ALLOWED => "22004";
    CHARACTER_NOT_IN_REPERTOIRE => "22021";
    DUPLICATE_JSON_OBJECT_KEY_VALUE => "22030";
    INVALID_JSON_TEXT => "22032";
    MORE_THAN_ONE_SQL_JSON_ITEM => "22034";
    NO_SQL_JSON_ITEM => "22035";
    NON_UNIQUE_KEYS_IN_JSON_OBJECT => "22037";
    INVALID_ARGUMENT_FOR_SQL_JSON_DATETIME_FUNCTION => "22031";
    INVALID_SQL_JSON_SUBSCRIPT => "22033";
    NON_NUMERIC_SQL_JSON_ITEM => "22036";
    SINGLETON_SQL_JSON_ITEM_REQUIRED => "22038";
    SQL_JSON_SCALAR_REQUIRED => "2203F";
    SQL_JSON_ARRAY_NOT_FOUND => "22039";
    SQL_JSON_MEMBER_NOT_FOUND => "2203A";
    SQL_JSON_NUMBER_NOT_FOUND => "2203B";
    SQL_JSON_OBJECT_NOT_FOUND => "2203C";
    INVALID_USE_OF_ESCAPE_CHARACTER => "2200C";
    INVALID_ESCAPE_SEQUENCE => "22025";
    INVALID_ROW_COUNT_IN_LIMIT_CLAUSE => "2201W";
    INVALID_ROW_COUNT_IN_RESULT_OFFSET_CLAUSE => "2201X";
    INVALID_REGULAR_EXPRESSION => "2201B";
    ARRAY_SUBSCRIPT_ERROR => "2202E";
    INVALID_TABLESAMPLE_ARGUMENT => "2202H";
    INVALID_TABLESAMPLE_REPEAT => "2202G";
    INVALID_PARAMETER_VALUE => "22023";
    SEQUENCE_GENERATOR_LIMIT_EXCEEDED => "2200H";
    BAD_COPY_FILE_FORMAT => "22P04";
    INVALID_TEXT_REPRESENTATION => "22P02";
    UNTRANSLATABLE_CHARACTER => "22P05";
    INVALID_BINARY_REPRESENTATION => "22P03";
    DATUM_VERSION_MISMATCH => "22P07";
    INVALID_TRANSACTION_TERMINATION => "2D000";
    NOT_NULL_VIOLATION => "23502";
    FOREIGN_KEY_VIOLATION => "23503";
    INVALID_FOREIGN_KEY => "42830";
    CHECK_VIOLATION => "23514";
    WITH_CHECK_OPTION_VIOLATION => "44000";
    EXCLUSION_VIOLATION => "23P01";
    UNIQUE_VIOLATION => "23505";
    INVALID_CURSOR_STATE => "24000";
    INVALID_TRANSACTION_STATE => "25000";
    NO_ACTIVE_SQL_TRANSACTION => "25P01";
    ACTIVE_SQL_TRANSACTION => "25001";
    READ_ONLY_SQL_TRANSACTION => "25006";
    IN_FAILED_SQL_TRANSACTION => "25P02";
    IDLE_IN_TRANSACTION_SESSION_TIMEOUT => "25P03";
    TRANSACTION_TIMEOUT => "25P04";
    INVALID_SQL_STATEMENT_NAME => "26000";
    INVALID_AUTHORIZATION_SPECIFICATION => "28000";
    INVALID_PASSWORD => "28P01";
    PRIVILEGE_NOT_GRANTED => "01007";
    PRIVILEGE_NOT_REVOKED => "01006";
    INVALID_GRANT_OPERATION => "0LP01";
    DEPENDENT_OBJECTS_STILL_EXIST => "2BP01";
    RAISE_EXCEPTION => "P0001";
    INVALID_SAVEPOINT_SPECIFICATION => "3B001";
    INVALID_CURSOR_NAME => "34000";
    INVALID_CATALOG_NAME => "3D000";
    INVALID_SCHEMA_NAME => "3F000";
    INVALID_SCHEMA_DEFINITION => "42P15";
    SERIALIZATION_FAILURE => "40001";
    STATEMENT_COMPLETION_UNKNOWN => "40003";
    DEADLOCK_DETECTED => "40P01";
    INSUFFICIENT_PRIVILEGE => "42501";
    INVALID_COLUMN_REFERENCE => "42P10";
    SYNTAX_ERROR => "42601";
    DUPLICATE_COLUMN => "42701";
    AMBIGUOUS_ALIAS => "42P09";
    AMBIGUOUS_COLUMN => "42702";
    UNDEFINED_COLUMN => "42703";
    RESERVED_NAME => "42939";
    INVALID_NAME => "42602";
    UNDEFINED_OBJECT => "42704";
    DUPLICATE_FUNCTION => "42723";
INVALID_FUNCTION_DEFINITION => "42P13";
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
    DUPLICATE_CURSOR => "42P03";
    DUPLICATE_DATABASE => "42P04";
    DUPLICATE_PREPARED_STATEMENT => "42P05";
    DUPLICATE_SCHEMA => "42P06";
    DUPLICATE_TABLE => "42P07";
    INVALID_COLUMN_DEFINITION => "42611";
    INVALID_TABLE_DEFINITION => "42P16";
    INVALID_CURSOR_DEFINITION => "42P11";
    INVALID_OBJECT_DEFINITION => "42P17";
    INDETERMINATE_DATATYPE => "42P18";
    INVALID_RECURSION => "42P19";
    WINDOWING_ERROR => "42P20";
    COLLATION_MISMATCH => "42P21";
    DISK_FULL => "53100";
    INSUFFICIENT_RESOURCES => "53000";
    OUT_OF_MEMORY => "53200";
    PROGRAM_LIMIT_EXCEEDED => "54000";
    STATEMENT_TOO_COMPLEX => "54001";
    TOO_MANY_COLUMNS => "54011";
    OBJECT_NOT_IN_PREREQUISITE_STATE => "55000";
    OBJECT_IN_USE => "55006";
    CANT_CHANGE_RUNTIME_PARAM => "55P02";
    LOCK_NOT_AVAILABLE => "55P03";
    UNSAFE_NEW_ENUM_VALUE_USAGE => "55P04";
    QUERY_CANCELED => "57014";
    IO_ERROR => "58030";
    INTERNAL_ERROR => "XX000";
    DATA_CORRUPTED => "XX001";
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Severity {
    Debug,
    Log,
    Info,
    Notice,
    Warning,
    Error,
    Fatal,
}

impl Severity {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Debug => "DEBUG",
            Self::Log => "LOG",
            Self::Info => "INFO",
            Self::Notice => "NOTICE",
            Self::Warning => "WARNING",
            Self::Error => "ERROR",
            Self::Fatal => "FATAL",
        }
    }
}

/// One-based character location inside a command submitted by a routine.
/// This is independent of the client statement's error position.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct InternalQuery {
    pub sql: String,
    pub position: usize,
}

#[derive(Clone, Debug, Eq, PartialEq, thiserror::Error)]
#[error("{message}")]
pub struct Diagnostic {
    pub state: SqlState,
    pub severity: Severity,
    pub message: String,
    pub detail: Option<String>,
    pub hint: Option<String>,
    pub context: Option<String>,
    /// One-based character offset in the original statement.
    pub position: Option<usize>,
    pub internal_query: Option<Box<InternalQuery>>,
    pub schema: Option<String>,
    pub table: Option<String>,
    pub column: Option<String>,
    pub datatype: Option<String>,
    pub constraint: Option<String>,
    // Never include internal causes in Display, DETAIL, or any protocol field.
    log_detail: Option<Box<str>>,
}

/// A syntax node carries a byte offset. The statement owner can resolve
/// this to a one-based character position in the original client input.
#[derive(Debug, thiserror::Error)]
#[error("{diagnostic}")]
pub struct LocatedDiagnostic {
    pub diagnostic: Diagnostic,
    pub offset: usize,
}

impl Diagnostic {
    /// Inspect a binding error before the parser resolves its byte offset.
    /// The offset carries no change of outcome. Other error wrappers, such
    /// as transaction failures, must still take precedence over their cause.
    pub fn from_error(error: &error::Error) -> Option<&Self> {
        error.downcast_ref::<Self>().or_else(|| {
            error.downcast_ref::<LocatedDiagnostic>().map(|located| &located.diagnostic)
        })
    }

    pub fn at_offset(self, offset: usize) -> LocatedDiagnostic {
        LocatedDiagnostic { diagnostic: self, offset }
    }

    pub fn idle_transaction_timeout() -> Self {
        Self::new(Severity::Fatal, SqlState::IDLE_IN_TRANSACTION_SESSION_TIMEOUT,
            "terminating connection due to idle-in-transaction timeout")
    }

    pub fn transaction_timeout() -> Self {
        Self::new(Severity::Fatal, SqlState::TRANSACTION_TIMEOUT,
            "terminating connection due to transaction timeout")
    }

    pub fn error(state: SqlState, message: impl Into<String>) -> Self {
        Self::new(Severity::Error, state, message)
    }

    pub fn new(severity: Severity, state: SqlState, message: impl Into<String>) -> Self {
        Self {
            state,
            severity,
            message: message.into(),
            detail: None,
            hint: None,
            context: None,
            position: None,
            internal_query: None,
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
pub fn datum_version_mismatch() -> error::Error {
    datum_version_report().into()
}

pub fn datum_version_report() -> Diagnostic {
    version_error("row type of datum tuple was altered after the datum's creation")
}

pub fn outdated_tuple_descriptor() -> error::Error {
    version_error("using outdated tuple descriptor when deforming row type").into()
}

fn version_error(message: &'static str) -> Diagnostic {
    let mut error = Diagnostic::error(SqlState::DATUM_VERSION_MISMATCH, message);
    error.hint = Some("See server log for additional details.".into());
    error
}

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

pub fn generated_column(column: &[u8], insert: bool) -> Diagnostic {
    let name = String::from_utf8_lossy(column);
    let message = if insert {
        format!(r#"cannot insert a non-DEFAULT value into column "{name}""#)
    } else {
        format!(r#"column "{name}" can only be updated to DEFAULT"#)
    };
    let mut report = Diagnostic::error(SqlState::GENERATED_ALWAYS, message);
    report.detail = Some(format!(r#"Column "{name}" is a generated column."#));
    report
}

pub fn missing_record_field(record: &str, field: &str) -> error::Error {
    Diagnostic::error(
        SqlState::UNDEFINED_COLUMN,
        format!(r#"record "{record}" has no field "{field}""#),
    )
    .into()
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

pub fn unknown_column() -> error::Error {
    Diagnostic::error(SqlState::UNDEFINED_COLUMN, "column does not exist").into()
}

pub fn invalid_definition() -> error::Error {
    Diagnostic::error(
        SqlState::INVALID_TABLE_DEFINITION,
        "invalid table definition",
    )
    .into()
}

pub struct Notice {
    pub severity: &'static str,
    pub state: SqlState,
    pub message: String,
    pub detail: Option<String>,
    pub hint: Option<String>,
    pub context: Option<String>,
    pub position: Option<usize>,
}

impl Notice {
    pub fn new(severity: &'static str, state: SqlState, message: String) -> Self {
        Self { severity, state, message, detail: None, hint: None, context: None, position: None }
    }
}

impl From<Diagnostic> for Notice {
    fn from(d: Diagnostic) -> Self {
        Self { severity: d.severity.as_str(), state: d.state, message: d.message,
            detail: d.detail, hint: d.hint, context: d.context, position: d.position }
    }
}

pub fn read_only(command: &str) -> error::Error {
    Diagnostic::error(SqlState::READ_ONLY_SQL_TRANSACTION,
        format!("cannot execute {command} in a read-only transaction")).into()
}

pub fn missing_relation(name: &str) -> error::Error {
    Diagnostic::error(
        SqlState::UNDEFINED_TABLE,
        format!("relation \"{name}\" does not exist"),
    )
    .into()
}
