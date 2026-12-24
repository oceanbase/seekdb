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

//! Resolved scalar operations for SQL execution.

use charset::CharacterSet;
use std::cmp::Ordering;
#[cfg(any(test, feature = "test-support"))]
use std::sync::Arc;
use sql_types::postgres::routines::Arithmetic;
#[cfg(any(test, feature = "test-support"))]
use sql_types::Oid;
use sql_function::{FunctionContext, FunctionError};
pub use sql_function::ExecutionInterruption;
pub use diagnostic::interruption_diagnostic;
pub use sql_types::postgres::Comparison;

mod postgres;
mod subscript;
mod json_subscript;
pub mod record;
pub mod traversal;
pub use postgres::{collect_array, assign_array, type_output, diagnostic_value, input as postgres_input, render as postgres_text, text_array};
mod evaluate;
mod workspace;
mod state;
pub use crate::physical_expr::{
    CaseSelector, ExpressionGroup, FunctionAssertion, FunctionNotice, InputSlot,
    IntegerMembership, PhysicalExpr, PhysicalExprKind, PreparedComparison,
    PreparedSubjectComparison, SubjectCast, WorkspaceLayout,
};
pub use evaluate::{matches_filter, SetRows};
use evaluate::{assign_character, assign_text, cast_integer, compare_choice, EvalValue};
#[cfg(test)]
use evaluate::compare_with_collation;
#[cfg(test)]
use crate::physical_expr::MAX_DEPTH;
pub use workspace::{ExpressionRow, ExpressionWorkspace};
pub use state::ExpressionState;
mod diagnostic;
mod assignment;
mod diagnostics;
pub use assignment::{AssignmentDiagnostic, AssignmentIssue, AssignmentMode, AssignmentSite};
pub use diagnostics::overflow_details;

mod filter_constants;
pub use filter_constants::{bind_filter_constants, startup_test};
pub use sql_function::{interval, regexp_replace, make_interval};

/// Use the same key comparison when sorting and when eliminating adjacent
/// duplicates. The serialized bytes of jsonb do not have its SQL ordering.
pub fn compare_for_ordering(
    left: ScalarValueView<'_>,
    right: ScalarValueView<'_>,
    nulls: NullOrder,
) -> Result<Ordering, Error> {
    if let (Some(a), Some(b)) = (postgres::jsonb_bytes(left), postgres::jsonb_bytes(right)) {
        return json::postgres::compare(
            std::str::from_utf8(a).map_err(|_| Error::InvalidText)?,
            std::str::from_utf8(b).map_err(|_| Error::InvalidText)?,
        ).map_err(|_| Error::InvalidText);
    }
    if let (ScalarValueView::Text { declaration, bytes: a, .. }, ScalarValueView::Text { bytes: b, .. }) = (left, right) {
        if let Some(fields) = declaration.record_fields() {
            return record::field_order(a, b, fields.iter().map(|(_, ty)| ty));
        }
    }
    Ok(left.compare_for_ordering(right, nulls)?)
}
mod control;
pub use charset::TextCollation;
pub use control::ExecControl;
pub use sql_types::{IntegerWidth, SqlType};
pub use sql_types::{ColumnDesc, RowLayout};
pub use values::{Decimal, DecimalError};
pub use values::{NullOrder, OverflowPolicy, Row, RowAccess, ScalarValue, ScalarValueView, Truth};

#[cfg(any(test, feature = "test-support"))]
pub fn test_call<T, const N: usize>(oid: Oid, arguments: [T; N]) -> PhysicalExprKind<T> {
    use sql_function::{CallDescription, FunctionManager};
    let signature = sql_types::postgres::routines::routine(oid).unwrap();
    let function = FunctionManager::prepare(CallDescription {
        function_oid: oid,
        operator_oid: None,
        variadic_array: false,
        argument_types: signature.args.iter().map(|argument| argument.sql_type()).collect(),
        return_type: signature.result.sql_type(),
        input_collation: None,
        null_behavior: signature.null_behavior,
    }).unwrap();
    PhysicalExprKind::Call { function: Arc::new(function), arguments: Box::new(arguments), site: 0, volatility: signature.volatility }
}

/// State and services belong to the current execution, never to a cached plan.
#[derive(Clone, Copy)]
pub struct EvalContext<'a> {
    pub generic_plan: bool,
    pub outer: Option<&'a [ScalarValue]>,
    pub statement_timestamp: Option<i64>,
    pub notice: Option<&'a dyn Fn(String)>,
    pub functions: FunctionContext<'a>,
    pub state: &'a ExpressionState,
    pub warning: Option<&'a dyn Fn(Warning<'_>)>,
    pub assignment_mode: AssignmentMode,
    pub assignment_site: Option<AssignmentSite>,
    pub control: ExecControl<'a>,
}

pub enum Warning<'a> {
    InvalidEncoding { charset: CharacterSet, suffix: &'a [u8] },
    Assignment(AssignmentDiagnostic),
}

pub fn with_standalone_context<R>(run: impl FnOnce(EvalContext<'_>) -> R) -> R {
    sql_function::with_standalone_context(|functions| {
        run(EvalContext::new(functions, &ExpressionState::default(), ExecControl::default()))
    })
}

#[cfg(any(test,feature = "test-support"))]
pub fn with_test_context<R>(run: impl FnOnce(EvalContext<'_>) -> R) -> R {
    sql_function::test_support::with_context(|functions| {
        run(EvalContext::new(functions, &ExpressionState::default(), ExecControl::default()))
    })
}

impl<'a> EvalContext<'a> {
    pub fn new(functions: FunctionContext<'a>, state: &'a ExpressionState, control: ExecControl<'a>) -> Self {
        Self { functions, state, control, generic_plan: false, outer: None, notice: None, statement_timestamp: None, warning: None, assignment_mode: AssignmentMode::default(), assignment_site: None }
    }

    pub fn with_control<'execution>(self, control: &'execution ExecControl<'execution>) -> EvalContext<'execution>
    where 'a: 'execution {
        EvalContext { control: *control, functions: FunctionContext { control, ..self.functions }, ..self }
    }

    pub fn check_iteration(self, index: usize) -> Result<(), Error> {
        if index.is_multiple_of(64) {
            self.control.check().map_err(Error::Interrupted)?;
        }
        Ok(())
    }
}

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
            values::Error::MissingStatementTimestamp=> Self::MissingInput,
            values::Error::InvalidTemporal | values::Error::UnexpectedTimeZoneTransition => Self::InvalidTemporal,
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
            FunctionError::RandomSourceUnavailable => Self::Function(Box::new(sql_error::Diagnostic::error(
                sql_error::SqlState::INTERNAL_ERROR, "could not generate random UUID"))),
            FunctionError::Service | FunctionError::InvalidProgram => Self::InvalidProgram,
            FunctionError::ProgramLimit => Self::ProgramLimit,
            FunctionError::MissingInput => Self::MissingInput,
            FunctionError::InvalidRow => Self::InvalidRow,
            FunctionError::TypeMismatch => Self::TypeMismatch,
            FunctionError::InvalidText => Self::InvalidText,
            FunctionError::InvalidIntegerText => Self::InvalidIntegerText,
            FunctionError::InvalidRegularExpression => Self::Function(Box::new(sql_error::Diagnostic::error(
                sql_error::SqlState::INVALID_REGULAR_EXPRESSION, "invalid regular expression",
            ))),
            FunctionError::InvalidAclItem(message) => Self::Function(Box::new(sql_error::Diagnostic::error(
                sql_error::SqlState::INVALID_TEXT_REPRESENTATION, message,
            ))),
            FunctionError::InvalidIntegerLiteral(width, input) => Self::InvalidIntegerLiteral(width, input),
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
            FunctionError::Overflow { operation, left, right } => Self::Overflow { operation, left, right },
            FunctionError::FloatingOverflow { operation, single_precision, left_bits, right_bits } =>
                Self::FloatingOverflow { operation, single_precision, left_bits, right_bits },
            FunctionError::Decimal(reason) => Self::Decimal(reason),
            FunctionError::SignedOutOfRange { width, value } => Self::SignedOutOfRange { width, value },
            FunctionError::Interrupted(reason) => Self::Interrupted(reason),
        }
    }
}

#[cfg(test)]
mod tests;
