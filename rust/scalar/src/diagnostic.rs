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
    AssignmentDiagnostic, AssignmentIssue, DecimalError, Error as Eval, ExecutionInterruption,
};
use sql_error::{Diagnostic, SqlState};

impl From<Eval> for error::Error {
    fn from(error: Eval) -> Self {
        match error {
            Eval::Interrupted(reason) => reason.into(),
            Eval::Assignment(assignment) => assignment.into(),
            _ => diagnostic(error).into(),
        }
    }
}

impl ExecutionInterruption {
    pub fn diagnostic(self) -> Diagnostic {
        let message = match self {
            Self::TransactionTimedOut => "transaction timeout",
            Self::TimedOut => "statement timeout",
            Self::Cancelled | Self::Disconnected => "query canceled",
        };
        Diagnostic::error(SqlState::QUERY_CANCELED, message)
    }
}

impl AssignmentDiagnostic {
    pub fn diagnostic(self) -> Diagnostic {
        diagnostic(Eval::Assignment(self))
    }
}

fn diagnostic(error: Eval) -> Diagnostic {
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
        Eval::InvalidIntegerLiteral(target, input) => {
            use sql_types::{IntegerType, IntegerWidth};
            let name = match target {
                IntegerType::Signed(IntegerWidth::Bits16) => "smallint",
                IntegerType::Signed(IntegerWidth::Bits64) => "bigint",
                _ => "integer",
            };
            return Diagnostic::error(SqlState::INVALID_TEXT_REPRESENTATION,
                format!(r#"invalid input syntax for type {name}: "{input}""#));
        }
        Eval::InvalidIntegerText => (SqlState::INVALID_TEXT_REPRESENTATION, "invalid input syntax for integer"),
        Eval::DivisionByZero | Eval::Decimal(DecimalError::DivisionByZero) => {
            (SqlState::DIVISION_BY_ZERO, "division by zero")
        }
        Eval::Overflow { .. }
        | Eval::UnsignedOverflow { .. }
        | Eval::SignedSubtractOverflow { .. }
        | Eval::MixedIntegerOverflow { .. }
        | Eval::FloatingOverflow { .. }
        | Eval::NegationOverflow
        | Eval::NumericFunctionOverflow
        | Eval::BitDivisionOutOfRange
        | Eval::FloatOutOfRange
        | Eval::IntegerDomainOutOfRange
        | Eval::SignedOutOfRange { .. }
        | Eval::UnsignedOutOfRange { .. }
        | Eval::Decimal(DecimalError::OutOfRange | DecimalError::FloatingSourceOutOfRange)
        | Eval::Assignment(AssignmentDiagnostic {
            issue: AssignmentIssue::OutOfRange,
            ..
        }) => (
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
        Eval::InvalidTemporal
        | Eval::Assignment(AssignmentDiagnostic {
            issue: AssignmentIssue::InvalidDateTime,
            ..
        }) => (SqlState::INVALID_DATETIME_FORMAT, "invalid date or time"),
        Eval::Decimal(DecimalError::InvalidLiteral) => (
            SqlState::INVALID_TEXT_REPRESENTATION,
            "invalid input syntax for type numeric",
        ),
        Eval::DataTruncated => (SqlState::DATA_EXCEPTION, "data truncated"),
        Eval::SubqueryCardinality => (
            SqlState::CARDINALITY_VIOLATION,
            "more than one row returned by a subquery used as an expression",
        ),
        Eval::SpillMemory => (SqlState::OUT_OF_MEMORY, "query memory limit exceeded"),
        Eval::SpillIo(std::io::ErrorKind::StorageFull) => {
            (SqlState::DISK_FULL, "no space left on device")
        }
        Eval::ProgramLimit | Eval::SpillLimit => (
            SqlState::PROGRAM_LIMIT_EXCEEDED,
            "query resource limit exceeded",
        ),
        Eval::Function(report) => return *report,
        Eval::Interrupted(reason) => return reason.diagnostic(),
        Eval::InvalidProgram
        | Eval::MissingInput
        | Eval::InvalidRow
        | Eval::TypeMismatch
        | Eval::UnexpectedTimeZoneTransition
        | Eval::Decimal(DecimalError::InvalidType)
        | Eval::SpillIo(_) => {
            return Diagnostic::error(SqlState::INTERNAL_ERROR, "internal error")
                .with_log_detail(format!("expression evaluation failed: {error:?}"));
        }
    };
    Diagnostic::error(state, message)
}
