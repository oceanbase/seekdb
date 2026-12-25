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

//! Failures surfaced during expression construction and evaluation.

use crate::AssignmentDiagnostic;
use sql_function::{ExecutionInterruption, FunctionError};
use sql_types::{postgres::routines::Arithmetic, IntegerWidth};
use values::DecimalError;

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum Error {
    Function(Box<sql_error::Diagnostic>),
    InvalidProgram,
    ProgramLimit,
    MissingInput,
    InvalidRow,
    TypeMismatch,
    InvalidText,
    InvalidIntegerText,
    UndefinedRelation,
    InvalidIntegerLiteral(IntegerWidth, String),
    InvalidRandomBounds,
    InvalidTemporal,
    TemporalFieldOverflow,
    UnknownSetting,
    Assignment(AssignmentDiagnostic),
    SpillMemory,
    SpillLimit,
    SpillIo(std::io::ErrorKind),
    Overflow {
        operation: Arithmetic,
        left: i64,
        right: i64,
    },
    FloatingOverflow {
        operation: Arithmetic,
        single_precision: bool,
        left_bits: u64,
        right_bits: u64,
    },
    DivisionByZero,
    NegativeSquareRoot,
    InputOutOfRange,
    NegativeSubstringLength,
    StringTooLong,
    ValueTooLong,
    DataTruncated,
    SubqueryCardinality,
    Interrupted(ExecutionInterruption),
    NegationOverflow,
    NumericFunctionOverflow,
    FloatOutOfRange,
    IntegerDomainOutOfRange,
    Decimal(DecimalError),
    SignedOutOfRange {
        width: IntegerWidth,
        value: i128,
    },
}

impl From<values::Error> for Error {
    fn from(error: values::Error) -> Self {
        match error {
            values::Error::MissingStatementTimestamp => Self::MissingInput,
            values::Error::InvalidTemporal | values::Error::UnexpectedTimeZoneTransition => {
                Self::InvalidTemporal
            }
            values::Error::DatumVersionMismatch => Self::Function(Box::new(sql_error::datum_version_report())),
            values::Error::InvalidRow => Self::InvalidRow,
            values::Error::MissingInput => Self::MissingInput,
            values::Error::TypeMismatch => Self::TypeMismatch,
            values::Error::FloatOutOfRange => Self::FloatOutOfRange,
        }
    }
}

impl From<FunctionError> for Error {
    fn from(error: FunctionError) -> Self {
        match error {
            // The SQL execution service retains its detailed diagnostic.
            FunctionError::Function(diagnostic) => Self::Function(diagnostic),
            FunctionError::RandomSourceUnavailable => {
                Self::Function(Box::new(sql_error::Diagnostic::error(
                    sql_error::SqlState::INTERNAL_ERROR,
                    "could not generate random UUID",
                )))
            }
            FunctionError::Service | FunctionError::InvalidProgram => Self::InvalidProgram,
            FunctionError::ProgramLimit => Self::ProgramLimit,
            FunctionError::MissingInput => Self::MissingInput,
            FunctionError::InvalidRow => Self::InvalidRow,
            FunctionError::TypeMismatch => Self::TypeMismatch,
            FunctionError::InvalidText => Self::InvalidText,
            FunctionError::InvalidIntegerText => Self::InvalidIntegerText,
            FunctionError::InvalidRegularExpression => {
                Self::Function(Box::new(sql_error::Diagnostic::error(
                    sql_error::SqlState::INVALID_REGULAR_EXPRESSION,
                    "invalid regular expression",
                )))
            }
            FunctionError::InvalidAclItem(message) => {
                Self::Function(Box::new(sql_error::Diagnostic::error(
                    sql_error::SqlState::INVALID_TEXT_REPRESENTATION,
                    message,
                )))
            }
            FunctionError::InvalidIntegerLiteral(width, input) => {
                Self::InvalidIntegerLiteral(width, input)
            }
            FunctionError::InvalidRandomBounds => Self::InvalidRandomBounds,
            FunctionError::InvalidTemporal => Self::InvalidTemporal,
            FunctionError::TemporalFieldOverflow => Self::TemporalFieldOverflow,
            FunctionError::UnknownSetting => Self::UnknownSetting,
            FunctionError::DivisionByZero => Self::DivisionByZero,
            FunctionError::InputOutOfRange => Self::InputOutOfRange,
            FunctionError::NegativeSquareRoot => Self::NegativeSquareRoot,
            FunctionError::NegativeSubstringLength => Self::NegativeSubstringLength,
            FunctionError::StringTooLong => Self::StringTooLong,
            FunctionError::NegationOverflow => Self::NegationOverflow,
            FunctionError::NumericFunctionOverflow => Self::NumericFunctionOverflow,
            FunctionError::FloatOutOfRange => Self::FloatOutOfRange,
            FunctionError::IntegerDomainOutOfRange => Self::IntegerDomainOutOfRange,
            FunctionError::Overflow {
                operation,
                left,
                right,
            } => Self::Overflow {
                operation,
                left,
                right,
            },
            FunctionError::FloatingOverflow {
                operation,
                single_precision,
                left_bits,
                right_bits,
            } => Self::FloatingOverflow {
                operation,
                single_precision,
                left_bits,
                right_bits,
            },
            FunctionError::Decimal(reason) => Self::Decimal(reason),
            FunctionError::SignedOutOfRange { width, value } => {
                Self::SignedOutOfRange { width, value }
            }
            FunctionError::Interrupted(reason) => Self::Interrupted(reason),
        }
    }
}
