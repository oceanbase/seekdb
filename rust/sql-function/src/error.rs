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

use sql_types::{postgres::routines::Arithmetic, IntegerWidth};
use values::DecimalError;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ExecutionInterruption {
    Cancelled,
    Disconnected,
    TimedOut,
    TransactionTimedOut,
}

impl std::fmt::Display for ExecutionInterruption {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(formatter, "execution interrupted: {self:?}")
    }
}

impl std::error::Error for ExecutionInterruption {}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum FunctionError {
    Function(Box<sql_error::Diagnostic>),
    RandomSourceUnavailable,
    // The execution service retains the original diagnostic.
    Service,
    InvalidProgram,
    ProgramLimit,
    MissingInput,
    InvalidRow,
    TypeMismatch,
    InvalidAclItem(&'static str),
    InvalidRegularExpression,
    InvalidIntegerLiteral(IntegerWidth, String),
    InvalidRandomBounds,
    InvalidTemporal,
    TemporalFieldOverflow,
    InvalidText,
    InvalidIntegerText,
    UnknownSetting,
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

impl From<column_batch::BatchError> for FunctionError {
    fn from(error: column_batch::BatchError) -> Self {
        use column_batch::BatchError;
        match error {
            BatchError::Value(error) => error.into(),
            BatchError::CapacityOverflow => Self::ProgramLimit,
            BatchError::Closed => Self::InvalidRow,
            BatchError::MemoryLimit => Self::Function(Box::new(sql_error::Diagnostic::error(
                sql_error::SqlState::OUT_OF_MEMORY,
                "query memory limit exceeded",
            ))),
        }
    }
}

impl From<values::Error> for FunctionError {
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

impl From<sql_session::SessionError> for FunctionError {
    fn from(error: sql_session::SessionError) -> Self {
        match error {
            sql_session::SessionError::UnknownSetting => Self::UnknownSetting,
        }
    }
}

impl std::fmt::Display for FunctionError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(formatter, "function execution failed: {self:?}")
    }
}

impl std::error::Error for FunctionError {}
