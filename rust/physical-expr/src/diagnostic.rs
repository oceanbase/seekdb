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

use crate::{
    AssignmentDiagnostic, AssignmentIssue, Error as Eval,
};
use sql_error::{Diagnostic, SqlState};
use sql_function::ExecutionInterruption;
use values::DecimalError;

impl From<Eval> for ::error::Error {
    fn from(error: Eval) -> Self {
        match error {
            Eval::Interrupted(reason) => reason.into(),
            Eval::Assignment(assignment) => assignment.into(),
            _ => diagnostic(error).into(),
        }
    }
}

pub fn interruption_diagnostic(reason: ExecutionInterruption) -> Diagnostic {
    use ExecutionInterruption::*;
    let message = match reason {
        TransactionTimedOut => return Diagnostic::transaction_timeout(),
        TimedOut => "canceling statement due to statement timeout",
        Cancelled => "canceling statement due to user request",
        Disconnected => "query canceled",
    };
    Diagnostic::error(SqlState::QUERY_CANCELED, message)
}

impl AssignmentDiagnostic {
    pub fn diagnostic(self) -> Diagnostic {
        diagnostic(Eval::Assignment(self))
    }
}

fn integer_name(width: sql_types::IntegerWidth) -> &'static str {
    match width {
        sql_types::IntegerWidth::I16 => "smallint",
        sql_types::IntegerWidth::I64 => "bigint",
        _ => "integer",
    }
}

pub(super) fn diagnostic(error: Eval) -> Diagnostic {
    let (state, message) = match error {
        Eval::Assignment(AssignmentDiagnostic {
            issue: AssignmentIssue::TypeMismatch,
            ..
        }) => (SqlState::DATATYPE_MISMATCH, "data type mismatch"),
        Eval::InvalidRandomBounds => (
            SqlState::INVALID_PARAMETER_VALUE,
            "lower bound must be less than or equal to upper bound",
        ),
        Eval::UndefinedRelation => (SqlState::UNDEFINED_TABLE, "relation does not exist"),
        Eval::InvalidText => (SqlState::INVALID_TEXT_REPRESENTATION, "invalid input syntax for type"),
        Eval::UnknownSetting => (SqlState::UNDEFINED_OBJECT, "unknown configuration parameter"),
        Eval::InvalidIntegerLiteral(target, input) => {
            let name = integer_name(target);
            return Diagnostic::error(SqlState::INVALID_TEXT_REPRESENTATION,
                format!(r#"invalid input syntax for type {name}: "{input}""#));
        }
        Eval::InvalidIntegerText => (SqlState::INVALID_TEXT_REPRESENTATION, "invalid input syntax for integer"),
        Eval::NegativeSubstringLength => (SqlState::SUBSTRING_ERROR, "negative substring length not allowed"),
        Eval::InputOutOfRange => (SqlState::NUMERIC_VALUE_OUT_OF_RANGE, "input is out of range"),
        Eval::Decimal(DecimalError::LogNegative) => (SqlState::INVALID_ARGUMENT_FOR_LOG, "cannot take logarithm of a negative number"),
        Eval::Decimal(DecimalError::LogZero) => (SqlState::INVALID_ARGUMENT_FOR_LOG, "cannot take logarithm of zero"),
        Eval::Decimal(DecimalError::ZeroToNegativePower) => (
            SqlState::INVALID_ARGUMENT_FOR_POWER_FUNCTION,
            "zero raised to a negative power is undefined",
        ),
        Eval::Decimal(DecimalError::ComplexPower) => (
            SqlState::INVALID_ARGUMENT_FOR_POWER_FUNCTION,
            "a negative number raised to a non-integer power yields a complex result",
        ),
        Eval::NegativeSquareRoot | Eval::Decimal(DecimalError::NegativeSquareRoot) => (
            SqlState::INVALID_ARGUMENT_FOR_POWER_FUNCTION,
            "cannot take square root of a negative number",
        ),
        Eval::DivisionByZero | Eval::Decimal(DecimalError::DivisionByZero) => {
            (SqlState::DIVISION_BY_ZERO, "division by zero")
        }
        Eval::SignedOutOfRange { width, .. }
        | Eval::Assignment(AssignmentDiagnostic {
            issue: AssignmentIssue::OutOfRange(width),
            ..
        }) => return Diagnostic::error(
            SqlState::NUMERIC_VALUE_OUT_OF_RANGE,
            format!("{} out of range", integer_name(width)),
        ),
        // Checked i64 operations fail before the narrower destination-width check.
        Eval::Overflow { .. } | Eval::NegationOverflow => (
            SqlState::NUMERIC_VALUE_OUT_OF_RANGE,
            "bigint out of range",
        ),
        Eval::FloatingOverflow { .. } => (SqlState::NUMERIC_VALUE_OUT_OF_RANGE, "value out of range: overflow"),
        Eval::NumericFunctionOverflow
        | Eval::FloatOutOfRange
        | Eval::IntegerDomainOutOfRange
        | Eval::Decimal(DecimalError::OutOfRange | DecimalError::FloatingSourceOutOfRange) => (
            SqlState::NUMERIC_VALUE_OUT_OF_RANGE,
            "numeric value out of range",
        ),
        Eval::StringTooLong
        | Eval::ValueTooLong
        | Eval::Assignment(AssignmentDiagnostic {
            issue: AssignmentIssue::TooLong,
            ..
        }) => (SqlState::STRING_DATA_RIGHT_TRUNCATION, "value too long"),
        Eval::TemporalFieldOverflow => (SqlState::DATETIME_FIELD_OVERFLOW, "date/time field value out of range"),
        Eval::InvalidTemporal => (SqlState::INVALID_DATETIME_FORMAT, "invalid date or time"),
        Eval::Decimal(DecimalError::InvalidLiteral) => (
            SqlState::INVALID_TEXT_REPRESENTATION,
            "invalid input syntax for type numeric",
        ),
        Eval::DataTruncated => (SqlState::DATA_EXCEPTION, "data truncated"),
        Eval::SubqueryCardinality => (
            SqlState::CARDINALITY_VIOLATION,
            "more than one row returned by a subquery used as an expression",
        ),
        Eval::SpillMemory => (SqlState::OUT_OF_MEMORY, "out of memory"),
        Eval::SpillIo(std::io::ErrorKind::StorageFull) => {
            (SqlState::DISK_FULL, "could not extend file: No space left on device")
        }
        Eval::SpillLimit(limit) => {
            return Diagnostic::error(
                SqlState::CONFIGURATION_LIMIT_EXCEEDED,
                format!(
                    "temporary file size exceeds \"temp_file_limit\" ({}kB)",
                    limit / 1024
                ),
            );
        }
        Eval::ProgramLimit => (
            SqlState::PROGRAM_LIMIT_EXCEEDED,
            "query resource limit exceeded",
        ),
        Eval::SpillUnsupported => (
            SqlState::FEATURE_NOT_SUPPORTED,
            "cannot spill value type",
        ),
        Eval::SpillSchemaMismatch => {
            return Diagnostic::error(SqlState::INTERNAL_ERROR, "spilled row schema mismatch")
                .with_log_detail("spilled row does not match the expected row layout");
        }
        Eval::SpillRowTooLarge => (
            SqlState::PROGRAM_LIMIT_EXCEEDED,
            "row is too large to sort on disk",
        ),
        Eval::SpillIo(_) => {
            return Diagnostic::error(SqlState::INTERNAL_ERROR, "could not write to temporary file")
                .with_log_detail(format!("temporary file I/O failed: {error:?}"));
        }
        Eval::Function(report) => return *report,
        Eval::Interrupted(reason) => return interruption_diagnostic(reason),
        Eval::InvalidProgram
        | Eval::MissingInput
        | Eval::InvalidRow
        | Eval::TypeMismatch
        | Eval::Decimal(DecimalError::InvalidType) => {
            return Diagnostic::error(SqlState::INTERNAL_ERROR, "internal error")
                .with_log_detail(format!("expression evaluation failed: {error:?}"));
        }
    };
    Diagnostic::error(state, message)
}
