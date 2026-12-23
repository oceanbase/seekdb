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

use charset::{CharacterSet, EncodingError};
use std::cmp::Ordering;
use std::sync::Arc;
use sql_types::{postgres::{routines::Arithmetic, NoticeArgument}, Oid};
use sql_function::{conversion, FunctionContext, FunctionError, FunctionInfo};
pub use sql_function::ExecutionInterruption;
pub use diagnostic::interruption_diagnostic;
pub use sql_types::postgres::Comparison;

use sql_types::postgres::routines::SessionFunction;
mod postgres;
mod subscript;
mod json_subscript;
pub mod record;
pub mod traversal;
pub use postgres::{collect_array, assign_array, type_output, diagnostic_value, input as postgres_input, render as postgres_text, text_array};
mod state;
pub use state::ExpressionState;
mod diagnostic;
mod assignment;
mod diagnostics;
pub use assignment::{AssignmentDiagnostic, AssignmentIssue, AssignmentMode, AssignmentSite};
pub use diagnostics::overflow_details;

mod filter_constants;
mod json_table;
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
        if declaration.range_subtype().is_some() || declaration.oid().is_multirange() {
            return Ok(sql_function::range_compare(declaration,a,b)?)
        }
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

fn compare_with_collation(
    left: ScalarValueView<'_>,
    right: ScalarValueView<'_>,
    collation: Option<TextCollation>,
) -> Result<Ordering, Error> {
    if let (Some(a), Some(b)) = (postgres::jsonb_bytes(left), postgres::jsonb_bytes(right)) {
        return json::postgres::compare(
            std::str::from_utf8(a).map_err(|_| Error::InvalidText)?,
            std::str::from_utf8(b).map_err(|_| Error::InvalidText)?,
        ).map_err(|_| Error::InvalidText);
    }
    Ok(match collation {
        Some(rule) => left.compare_text(right, rule)?,
        None => left.compare(right)?,
    })
}

fn compare_choice(
    left: ScalarValueView<'_>,
    right: ScalarValueView<'_>,
    collation: Option<TextCollation>,
) -> Result<Ordering, Error> {
    use ScalarValueView::{Decimal as DecimalValue, Float32, Float64, Signed};
    Ok(match (left, right) {
        (Float32 { .. } | Float64 { .. }, _) | (_, Float32 { .. } | Float64 { .. }) => {
            ScalarValueView::float64(left.to_double()?)
                .compare(ScalarValueView::float64(right.to_double()?))?
        }
        (Signed { value, .. }, DecimalValue { value: decimal, .. }) => {
            Decimal::from_integer(i128::from(value)).compare(decimal)
        }
        (DecimalValue { .. }, Signed { .. }) => compare_choice(right, left, collation)?.reverse(),
        _ => compare_with_collation(left, right, collation)?,
    })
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

fn cast_integer(
    target: IntegerWidth,
    value: ScalarValueView<'_>,
    overflow: OverflowPolicy,
) -> Result<ScalarValue, Error> {
    Ok(conversion::cast_integer(target, value, overflow)?)
}

fn decimal_operand(value: ScalarValueView<'_>) -> Result<std::borrow::Cow<'_, Decimal>, Error> {
    use std::borrow::Cow;
    match value {
        ScalarValueView::Decimal { value, .. } => Ok(Cow::Borrowed(value)),
        ScalarValueView::Signed { value, .. } => {
            Ok(Cow::Owned(Decimal::from_integer(i128::from(value))))
        }
        _ => Err(Error::TypeMismatch),
    }
}

/// Original member offsets allow collision checks with the selected SQL
/// equality and retain the original expression for plan display.
#[derive(Debug)]
pub struct IntegerMembership {
    equality: Oid,
    buckets: std::collections::HashMap<i32, Vec<usize>>,
    null: Option<usize>,
}

impl IntegerMembership {
    pub fn prepare(equality: Oid, members: &[Arc<PhysicalExpr>]) -> Option<Arc<Self>> {
        let mut index = Self { equality, buckets: Default::default(), null: None };
        for (i, member) in members.iter().enumerate() {
            match member.evaluate(&[]).ok()?.as_i64().ok()? {
                None => index.null = Some(i),
                Some(word) => {
                    let hash = sql_types::postgres::hash_int4(i32::try_from(word).ok()?);
                    index.buckets.entry(hash).or_default().push(i);
                }
            }
        }
        Some(Arc::new(index))
    }
}

/// Control forms reuse the selected comparison without reevaluating the subject.
#[derive(Clone, Debug)]
pub enum PreparedComparison {
    UserComparison(Oid),
    Catalog(Arc<FunctionInfo>),
    Native(Comparison, Option<TextCollation>),
}

impl PreparedComparison {
    fn test(&self, left: &ScalarValue, right: ScalarValue, left_type: &SqlType, right_type: &SqlType, context: EvalContext<'_>) -> Result<Truth, Error> {
        match self {
            Self::UserComparison(oid) => Ok(context.functions.services
                .call(SessionFunction::UserComparison { procedure: *oid, operator: None }, &[left.clone(), right])?.truth()?),
            Self::Catalog(function) => Ok(function.invoke(&[left.clone(), right], &context.functions)?.truth()?),
            Self::Native(operation, collation) => {
                if left.is_null() || right.is_null() {
                    return Ok(if *operation == Comparison::NullSafeEq {
                        Truth::from(left.is_null() && right.is_null())
                    } else {
                        Truth::Unknown
                    });
                }
                let ordering = if let Some(fields) = left_type.record_fields() {
                    record::anonymous_order(left.as_bytes()?.ok_or(Error::TypeMismatch)?,
                        right.as_bytes()?.ok_or(Error::TypeMismatch)?, fields)?
                } else if left_type.is_composite() && right_type.is_composite() {
                    let types = context.functions.services.composite_types(left_type.oid())?;
                    record::field_order(left.as_bytes()?.ok_or(Error::TypeMismatch)?,
                        right.as_bytes()?.ok_or(Error::TypeMismatch)?, types.iter())?
                } else {
                    compare_choice(left.view(left_type)?, right.view(right_type)?, *collation)?
                };
                Ok(Truth::from(operation.test(ordering)))
            }
        }
    }
}

/// A range bound or CASE arm may need a cast of the original subject.
#[derive(Clone, Debug)]
pub struct SubjectCast {
    pub target: SqlType,
    /// A binary cast still adapts the local value representation.
    pub function: Option<Arc<FunctionInfo>>,
}

#[derive(Clone, Debug)]
pub struct PreparedSubjectComparison {
    pub comparison: PreparedComparison,
    pub cast: Option<Arc<SubjectCast>>,
}

impl From<PreparedComparison> for PreparedSubjectComparison {
    fn from(comparison: PreparedComparison) -> Self {
        Self { comparison, cast: None }
    }
}

impl PreparedSubjectComparison {
    fn test(
        &self,
        left: &ScalarValue,
        right: impl FnOnce() -> Result<ScalarValue, Error>,
        left_type: &SqlType,
        right_type: &SqlType,
        context: EvalContext<'_>,
    ) -> Result<Truth, Error> {
        let Some(cast) = &self.cast else {
            return self.comparison.test(left, right()?, left_type, right_type, context);
        };
        let converted = match &cast.function {
            Some(function) => function.invoke(std::slice::from_ref(left), &context.functions)?,
            None => conversion::convert_value(&context.functions, left.clone(), left_type, &cast.target)?,
        };
        self.comparison.test(&converted, right()?, &cast.target, right_type, context)
    }
}

fn checked_floating_range(
    value: f64,
    min: f64,
    max: f64,
    overflow: OverflowPolicy,
) -> Result<f64, Error> {
    if value < min || value > max {
        if overflow == OverflowPolicy::Error {
            return Err(Error::FloatOutOfRange);
        }
        Ok(value.clamp(min, max))
    } else {
        Ok(value)
    }
}

fn assign_floating(
    value: ScalarValueView<'_>,
    target: &SqlType,
    overflow: OverflowPolicy,
) -> Result<ScalarValue, Error> {
    if value.is_null() {
        return Ok(ScalarValue::NULL);
    }
    let number = value.to_double()?;
    let single = target.oid() == Oid::FLOAT4;
    let max = if single {
        f64::from(f32::MAX)
    } else {
        f64::MAX
    };
    // An infinite source already has a valid IEEE representation. Only a
    // finite input that exceeds the destination range is an overflow.
    let nonfinite = match value {
        ScalarValueView::Float32 { value, .. } => !value.is_finite(),
        ScalarValueView::Float64 { value, .. } => !value.is_finite(),
        ScalarValueView::Decimal { value, .. } => !value.is_finite(),
        _ => false,
    };
    let number = if nonfinite { number } else {
        checked_floating_range(number, -max, max, overflow)?
    };
    let result = if single {
        ScalarValue::float(number as f32)
    } else {
        ScalarValue::double(number)
    };
    result.validate_type(target)?;
    Ok(result)
}

fn assign_character(
    bytes: Arc<[u8]>,
    target: &SqlType,
    overflow: OverflowPolicy,
) -> Result<ScalarValue, Error> {
    let width = target.max_chars().ok_or(Error::TypeMismatch)? as usize;
    let cs = target.text_collation().ok_or(Error::TypeMismatch)?.charset();
    let pad = target.is_char();
    if !pad && bytes.len() <= width {
        return Ok(ScalarValue::bytes(target, bytes)?);
    }
    let (end, chars) = cs.prefix_by_chars(&bytes, width).map_err(|_| Error::TypeMismatch)?;
    if end < bytes.len() && overflow == OverflowPolicy::Error
        && (width == 0 || !cs.trim_end_spaces(&bytes[end..]).is_empty())
    {
        return Err(Error::ValueTooLong);
    }
    let bytes = if pad && chars < width {
        let mut padded = bytes[..end].to_vec();
        cs.append_spaces(&mut padded, width - chars).map_err(|_| Error::StringTooLong)?;
        Arc::from(padded)
    } else if end != bytes.len() {
        Arc::from(&bytes[..end])
    } else {
        bytes
    };
    Ok(ScalarValue::bytes(target, bytes)?)
}

fn assign_text(
    value: ScalarValueView<'_>,
    target: &SqlType,
    overflow: OverflowPolicy,
) -> Result<ScalarValue, Error> {
    let cs = target.text_collation().ok_or(Error::TypeMismatch)?.charset();
    let limit = target.max_bytes().ok_or(Error::TypeMismatch)? as usize;
    let bytes = value.as_bytes()?.ok_or(Error::TypeMismatch)?;
    if bytes.len() <= limit {
        return Ok(value.into_owned().with_type(target)?);
    }
    let prefix = cs.prefix_by_bytes(bytes, limit).map_err(|_| Error::TypeMismatch)?;
    if overflow == OverflowPolicy::Error && !cs.trim_end_spaces(&bytes[prefix.len()..]).is_empty() {
        return Err(Error::ValueTooLong);
    }
    Ok(ScalarValue::from_bytes(target, prefix)?)
}

/// SQL text is already validated. Binary input has no source encoding and
/// must be interpreted using the encoding requested by CONVERT USING.
fn convert_charset(
    value: ScalarValue,
    source_type: &SqlType,
    target: TextCollation,
    context: EvalContext<'_>,
) -> Result<ScalarValue, Error> {
    let charset = target.charset();
    let bytes: Arc<[u8]> = match value.view(source_type)? {
        ScalarValueView::Null(_) => return Ok(ScalarValue::NULL),
        ScalarValueView::Signed { value, .. } => Arc::from(value.to_string().into_bytes()),
        ScalarValueView::Decimal { value, .. } => Arc::from(value.to_sql_text().into_bytes()),
        ScalarValueView::Text { collation, bytes, .. } => {
            let src = collation.charset();
            if src == charset {
                if source_type.is_varchar() {
                    return Ok(value);
                }
                value.into_bytes()?
            } else {
                src.convert_to(charset, bytes).map_err(|_| Error::TypeMismatch)?.into()
            }
        }
        ScalarValueView::Binary { .. } => value.into_bytes()?,
        _ => return Err(Error::TypeMismatch),
    };
    match ScalarValue::text(bytes.clone(), target) {
        Ok(value) => Ok(value),
        Err(EncodingError::InvalidInput { valid_up_to }) => {
            if let Some(warn) = context.warning {
                warn(Warning::InvalidEncoding { charset, suffix: &bytes[valid_up_to..] });
            }
            Ok(ScalarValue::NULL)
        }
        Err(_) => Err(Error::TypeMismatch),
    }
}

fn text_result(
    value: ScalarValue,
    source_type: &SqlType,
    target: Option<TextCollation>,
) -> Result<ScalarValue, Error> {
    if !value.is_null() && target.is_some_and(|target| {
        !source_type.text_collation().is_some_and(|rule| rule.charset() == target.charset())
    }) {
        return Err(Error::TypeMismatch);
    }
    Ok(value)
}

#[derive(Clone, Debug)]
pub struct CaseSelector<T> {
    pub input: T,
    pub comparisons: Box<[PreparedSubjectComparison]>,
}

#[derive(Clone, Debug)]
pub struct FunctionAssertion {
    pub condition: Arc<PhysicalExpr>,
    pub message: Option<Arc<PhysicalExpr>>,
}

impl FunctionAssertion {
    fn check(&self, inputs: &[ScalarValue], context: EvalContext<'_>) -> Result<(), Error> {
        if self.condition.evaluate_with_context(inputs, context)?.as_i64()? == Some(1) {
            return Ok(());
        }
        let message = self.message.as_ref()
            .map(|msg| msg.evaluate_with_context(inputs, context)).transpose()?;
        let message = match message.as_ref().map(ScalarValue::as_bytes).transpose()?.flatten() {
            Some(bytes) => String::from_utf8_lossy(bytes).into_owned(),
            None => "assertion failed".to_owned(),
        };
        Err(Error::Function(Box::new(sql_error::Diagnostic::error(
            sql_error::SqlState::ASSERT_FAILURE, message,
        ))))
    }
}

#[derive(Clone, Debug)]
pub struct FunctionNotice {
    pub parts: Vec<String>,
    pub arguments: Vec<NoticeArgument<(usize, sql_types::Oid)>>,
}

impl FunctionNotice {
    pub fn render(&self, inputs: &[ScalarValue], functions: Option<FunctionContext<'_>>) -> Result<String, Error> {
        let mut text = self.parts[0].clone();
        for (arg, suffix) in self.arguments.iter().zip(&self.parts[1..]) {
            let setting;
            let (value, ty) = match arg {
                NoticeArgument::Input((i, ty)) => (inputs.get(*i).ok_or(Error::MissingInput)?, *ty),
                NoticeArgument::RowJson { input: (i, _), fields } => {
                    let input = inputs.get(*i).ok_or(Error::MissingInput)?;
                    if let Some(bytes) = input.as_bytes()? {
                        text.push_str(&record::json(bytes, fields)?);
                    } else {
                        text.push_str("<NULL>");
                    }
                    text.push_str(suffix);
                    continue;
                }
                NoticeArgument::Setting(key) => {
                    let name = ScalarValue::binary(key.as_bytes().to_vec().into());
                    setting = functions.ok_or(Error::MissingInput)?.services
                        .call(SessionFunction::CurrentSetting, &[name])?;
                    (&setting, Oid::TEXT)
                }
            };
            if value.is_null() {
                text.push_str("<NULL>");
            } else {
                text.push_str(&diagnostic_value(value, ty)?);
            }
            text.push_str(suffix);
        }
        Ok(text)
    }
}

/// Position in the input row of a physical operator.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct InputSlot(pub usize);

#[derive(Clone, Debug)]
pub enum PhysicalExprKind<T = Arc<PhysicalExpr>> {
    Input(InputSlot),
    /// A correlated value needed after grouping has replaced the input row.
    OuterInput(InputSlot),
    InvalidAttribute { number: i16, current: Option<Oid> },
    Parameter {
        slot: usize,
    },
    Like {
        input: T,
        pattern: T,
        escape: T,
        insensitive: bool,
        cache: std::sync::OnceLock<regex::Regex>,
    },
    ArrayComparison {
        input: T,
        array: T,
        function: Arc<FunctionInfo>,
        all: bool,
    },
    /// The body has its own input slots and projection scope. Only the
    /// arguments are children in the caller's expression tree.
    SqlCall {
        function: Oid, plpgsql: bool,
        arguments: Vec<T>, body: Arc<PhysicalExpr>, returns_set: bool,
        strict: bool, assertions: Vec<FunctionAssertion>, notices: Vec<FunctionNotice>,
    },
    SessionCall { function: SessionFunction, arguments: Vec<T>, fields: Box<[(String, sql_types::Oid)]> },
    StatementTimestamp { utc: bool, now_call: bool, precision: sql_types::FractionalSecondsPrecision },
    MinMax {
        inputs: Vec<T>,
        greatest: bool,
        collation: Option<TextCollation>,
    },
    Field {
        input: T,
        slot: usize,
        ty: SqlType,
    },
    Array {
        inputs: Vec<T>,
        element: Oid,
    },
    Range { inputs: Vec<T> },
    Record {
        inputs: Vec<T>,
        types: Vec<SqlType>,
    },
    ArrayAccess { array: T, key: T, ty: Oid, membership: bool },
    Subscript { array: T, bounds: Box<[T]>, spec: sql_types::postgres::ArraySubscripts },
    Constant(ScalarValue),
    Call {
        function: Arc<FunctionInfo>,
        arguments: Box<[T]>,
        site: usize,
        volatility: sql_types::postgres::routines::Volatility,
    },
    /// Only for comparisons without a pg_operator (e.g. NULL-safe equality).
    NativeCompare(Comparison, Option<TextCollation>, T, T),
    NullIf(PreparedComparison, T, T),
    And(Vec<T>),
    Or(Vec<T>),
    Xor(Vec<T>),
    Not(T),
    Truth(T),
    IsNull(T),
    IsNotNull(T),
    RecordNull { input: T, negated: bool, row_width: Option<usize> },
    IsTruth {
        input: T,
        expected: Truth,
        negated: bool,
    },
    Between {
        operators: [PreparedSubjectComparison; 2],
        input: T,
        lower: T,
        upper: T,
        negated: bool,
    },
    In {
        index: Option<Arc<IntegerMembership>>,
        operator: PreparedComparison,
        input: T,
        members: Vec<T>,
        /// NOT IN uses <> ALL, IN uses = ANY.
        all: bool,
    },
    FirstNonNull {
        inputs: Vec<T>,
        text_type: Option<TextCollation>,
    },
    /// Literal input, I/O conversion, or an approved binary layout adaptation.
    Convert { input: T },
    BinaryCast { input: T },
    /// COLLATE preserves the source type and typmod, changing only its collation.
    Collate { input: T, target: SqlType },
    AssignFloating {
        input: T,
        target: SqlType,
        overflow: OverflowPolicy,
    },
    AssignCharacter {
        input: T,
        target: SqlType,
        overflow: OverflowPolicy,
    },
    AssignText {
        input: T,
        target: SqlType,
        overflow: OverflowPolicy,
    },
    AssignBinary {
        input: T,
        max_bytes: u32,
        overflow: OverflowPolicy,
    },
    ToBinary(T),
    ConvertCharset {
        input: T,
        target: TextCollation,
    },
    CastInteger {
        input: T,
        target: IntegerWidth,
        overflow: OverflowPolicy,
    },
    AssignSqlValue { input: T, target: SqlType },
    AssignDecimal {
        input: T,
        target: SqlType,
        overflow: OverflowPolicy,
    },
    Case {
        selector: Option<CaseSelector<T>>,
        arms: Vec<(T, T)>,
        otherwise: Option<T>,
        text_type: Option<TextCollation>,
    },
}


impl<T> PhysicalExprKind<T> {
    /// Resolves child references from an external expression representation.
    pub fn try_map_children<U, E>(
        self,
        mut map: impl FnMut(T) -> Result<U, E>,
    ) -> Result<PhysicalExprKind<U>, E> {
        Ok(match self {
            Self::Input(value) => PhysicalExprKind::Input(value),
            Self::OuterInput(value) => PhysicalExprKind::OuterInput(value),
            Self::InvalidAttribute { number, current } => PhysicalExprKind::InvalidAttribute { number, current },
            Self::Parameter { slot } => PhysicalExprKind::Parameter { slot },
            Self::Like { input, pattern, escape, cache, insensitive } => PhysicalExprKind::Like {
                input: map(input)?, pattern: map(pattern)?, escape: map(escape)?, cache, insensitive,
            },
            Self::ArrayComparison { input, array, function, all } => PhysicalExprKind::ArrayComparison {
                input: map(input)?, array: map(array)?, function, all,
            },
            Self::SqlCall { arguments, body, returns_set, strict, assertions, notices, function, plpgsql } => PhysicalExprKind::SqlCall {
                function, plpgsql,
                arguments: arguments.into_iter().map(&mut map).collect::<Result<_, _>>()?,
                body, returns_set, strict, assertions, notices,
            },
            Self::SessionCall { function, arguments, fields } => PhysicalExprKind::SessionCall {
                fields,
                function, arguments: arguments.into_iter().map(&mut map).collect::<Result<_, _>>()?,
            },
            Self::StatementTimestamp { utc, now_call, precision } => PhysicalExprKind::StatementTimestamp { utc, now_call, precision },
            Self::MinMax { inputs, greatest, collation } => PhysicalExprKind::MinMax {
                inputs: inputs.into_iter().map(&mut map).collect::<Result<_, _>>()?,
                greatest,
                collation,
            },
            Self::Field { input, slot, ty } => PhysicalExprKind::Field {
                input: map(input)?,
                slot,
                ty,
            },
            Self::Array { inputs, element } => PhysicalExprKind::Array {
                inputs: inputs.into_iter().map(&mut map).collect::<Result<_, _>>()?,
                element,
            },
            Self::Range { inputs } => PhysicalExprKind::Range {
                inputs: inputs.into_iter().map(&mut map).collect::<Result<_, _>>()?,
            },
            Self::Record { inputs, types } => PhysicalExprKind::Record {
                inputs: inputs.into_iter().map(&mut map).collect::<Result<_, _>>()?,
                types,
            },
            Self::Subscript { array, bounds, spec } => PhysicalExprKind::Subscript {
                array: map(array)?, bounds: bounds.into_vec().into_iter().map(&mut map).collect::<Result<_,_>>()?, spec,
            },
            Self::ArrayAccess { array, key, ty, membership } => PhysicalExprKind::ArrayAccess {
                array: map(array)?, key: map(key)?, ty, membership,
            },
            Self::Constant(value) => PhysicalExprKind::Constant(value),
            Self::Call { function, arguments, site, volatility } => PhysicalExprKind::Call {
                function, site, volatility, arguments: arguments.into_vec().into_iter().map(&mut map).collect::<Result<_,_>>()?,
            },
            Self::NativeCompare(operation, collation, left, right) =>
                PhysicalExprKind::NativeCompare(operation, collation, map(left)?, map(right)?),
            Self::NullIf(comparison, left, right) => PhysicalExprKind::NullIf(comparison, map(left)?, map(right)?),
            Self::And(value) => PhysicalExprKind::And(value.into_iter().map(&mut map).collect::<Result<_, _>>()?),
            Self::Or(value) => PhysicalExprKind::Or(value.into_iter().map(&mut map).collect::<Result<_, _>>()?),
            Self::Xor(value) => PhysicalExprKind::Xor(value.into_iter().map(&mut map).collect::<Result<_, _>>()?),
            Self::Not(value) => PhysicalExprKind::Not(map(value)?),
            Self::Truth(value) => PhysicalExprKind::Truth(map(value)?),
            Self::IsNull(value) => PhysicalExprKind::IsNull(map(value)?),
            Self::IsNotNull(value) => PhysicalExprKind::IsNotNull(map(value)?),
            Self::RecordNull { input, negated, row_width } => PhysicalExprKind::RecordNull { input: map(input)?, negated, row_width },
            Self::IsTruth { input, expected, negated } => PhysicalExprKind::IsTruth {
                input: map(input)?,
                expected,
                negated,
            },
            Self::Between {
                operators,
                input,
                lower,
                upper,
                negated,
            } => PhysicalExprKind::Between {
                operators,
                input: map(input)?,
                lower: map(lower)?,
                upper: map(upper)?,
                negated,
            },
            Self::In {
                index,
                operator,
                input,
                members,
                all,
            } => PhysicalExprKind::In {
                index,
                operator,
                input: map(input)?,
                members: members.into_iter().map(&mut map).collect::<Result<_, _>>()?,
                all,
            },
            Self::FirstNonNull { inputs, text_type } => PhysicalExprKind::FirstNonNull {
                inputs: inputs.into_iter().map(&mut map).collect::<Result<_, _>>()?,
                text_type,
            },
            Self::BinaryCast { input } => PhysicalExprKind::BinaryCast { input: map(input)? },
            Self::Convert { input } => PhysicalExprKind::Convert { input: map(input)? },
            Self::Collate { input, target } => PhysicalExprKind::Collate { input: map(input)?, target },
            Self::AssignFloating { input, target, overflow } => PhysicalExprKind::AssignFloating {
                input: map(input)?,
                target,
                overflow,
            },
            Self::AssignCharacter { input, target, overflow } => PhysicalExprKind::AssignCharacter {
                input: map(input)?,
                target,
                overflow,
            },
            Self::AssignText { input, target, overflow } => PhysicalExprKind::AssignText {
                input: map(input)?,
                target,
                overflow,
            },
            Self::AssignBinary { input, max_bytes, overflow } => PhysicalExprKind::AssignBinary {
                input: map(input)?,
                max_bytes,
                overflow,
            },
            Self::ToBinary(value) => PhysicalExprKind::ToBinary(map(value)?),
            Self::ConvertCharset { input, target } => PhysicalExprKind::ConvertCharset { input: map(input)?, target },
            Self::CastInteger { input, target, overflow } => PhysicalExprKind::CastInteger {
                input: map(input)?,
                target,
                overflow,
            },
            Self::AssignSqlValue { input, target } => PhysicalExprKind::AssignSqlValue {
                input: map(input)?, target,
            },
            Self::AssignDecimal { input, target, overflow } => PhysicalExprKind::AssignDecimal {
                input: map(input)?,
                target,
                overflow,
            },
            Self::Case { selector, arms, otherwise, text_type } => PhysicalExprKind::Case {
                selector: selector.map(|selector| Ok(CaseSelector { input: map(selector.input)?, comparisons: selector.comparisons })).transpose()?,
                arms: arms.into_iter().map(|(condition, value)| Ok((map(condition)?, map(value)?))).collect::<Result<_, _>>()?,
                otherwise: otherwise.map(&mut map).transpose()?,
                text_type,
            },
        })
    }

    fn visit_children(&self, mut visit: impl FnMut(&T)) {
        match self {
            Self::Input(_) | Self::OuterInput(_)
            | Self::InvalidAttribute { .. }
            | Self::Parameter { .. }
            | Self::StatementTimestamp { .. }
            | Self::Constant(_) => {}
            Self::Call { arguments, .. } => arguments.iter().for_each(&mut visit),
            Self::Like { input, pattern, escape, .. } => {
                visit(input);
                visit(pattern);
                visit(escape);
            }
            Self::Subscript { array, bounds, .. } => {
                visit(array);
                for value in bounds { visit(value); }
            }
            Self::ArrayComparison { input: left, array: right, .. }
            | Self::ArrayAccess { array: left, key: right, .. }
            | Self::NativeCompare(_, _, left, right) | Self::NullIf(_, left, right) => {
                visit(left);
                visit(right);
            }
            Self::SqlCall { arguments: value, .. }
            | Self::SessionCall { arguments: value, .. }
            | Self::And(value)
            | Self::Or(value)
            | Self::Xor(value) => {
                value.iter().for_each(&mut visit);
            }
            Self::Not(value)
            | Self::Truth(value)
            | Self::IsNull(value)
            | Self::IsNotNull(value)
            | Self::ToBinary(value) => {
                visit(value);
            }
            Self::IsTruth { input, .. }
            | Self::RecordNull { input, .. }
            | Self::Field { input, .. }
            | Self::BinaryCast { input }
            | Self::Convert { input }
            | Self::Collate { input, .. }
            | Self::AssignFloating { input, .. }
            | Self::AssignCharacter { input, .. }
            | Self::AssignText { input, .. }
            | Self::AssignBinary { input, .. }
            | Self::ConvertCharset { input, .. }
            | Self::CastInteger { input, .. }
            | Self::AssignSqlValue { input, .. }
            | Self::AssignDecimal { input, .. } => {
                visit(input);
            }
            Self::Between { input, lower, upper, .. } => {
                visit(input);
                visit(lower);
                visit(upper);
            }
            Self::In { input, members, .. } => {
                visit(input);
                members.iter().for_each(&mut visit);
            }
            Self::MinMax { inputs, .. }
            | Self::Array { inputs, .. }
            | Self::Range { inputs }
            | Self::Record { inputs, .. }
            | Self::FirstNonNull { inputs, .. }
            => inputs.iter().for_each(&mut visit),
            Self::Case { selector, arms, otherwise, .. } => {
                if let Some(selector) = selector {
                    visit(&selector.input);
                }
                for (condition, value) in arms {
                    visit(condition);
                    visit(value);
                }
                otherwise.iter().for_each(&mut visit);
            }
        }
    }

    pub fn assignment(input: T, target: &SqlType, overflow: OverflowPolicy) -> Option<Self> {
        Some(match target.oid() {
            Oid::INT2 | Oid::INT4 | Oid::INT8 => Self::CastInteger {
                input,
                target: target.integer_width()?,
                overflow,
            },
            Oid::NUMERIC => {
                Self::AssignDecimal {
                    input,
                    target: target.clone(),
                    overflow,
                }
            }
            Oid::FLOAT4 | Oid::FLOAT8 => Self::AssignFloating {
                input,
                target: target.clone(),
                overflow,
            },
            Oid::BPCHAR | Oid::VARCHAR if target.max_chars().is_some() => Self::AssignCharacter {
                input,
                target: target.clone(),
                overflow,
            },
            Oid::TEXT if target.is_text_lob() => Self::AssignText {
                input,
                target: target.clone(),
                overflow,
            },
            Oid::BYTEA if let Some(max_bytes) = target.max_bytes() => Self::AssignBinary {
                input,
                max_bytes,
                overflow,
            },
            Oid::BOOL | Oid::OID | Oid::REGPROC | Oid::REGTYPE | Oid::BYTEA => {
                Self::AssignSqlValue {
                    input,
                    target: target.clone(),
                }
            }
            _ if target.is_text() => Self::AssignSqlValue {
                input,
                target: target.clone(),
            },
            _ => return None,
        })
    }
}

const MAX_DEPTH: usize = 64;
const MAX_EVALUATION_NODES: usize = 65_536;

/// An immutable executable expression. Each child is independently owned.
#[derive(Debug)]
pub struct PhysicalExpr {
    kind: PhysicalExprKind,
    result_type: SqlType,
    projection_slot: Option<usize>,
    depth: usize,
    size: usize,
}

type ProjectionMemo = std::cell::RefCell<Vec<Option<ScalarValue>>>;

enum EvalValue<'a> {
    Borrowed(ScalarValueView<'a>),
    Shared(&'a ScalarValue, &'a SqlType),
    Owned(ScalarValue, &'a SqlType),
}

impl EvalValue<'_> {
    fn view(&self) -> Result<ScalarValueView<'_>, Error> {
        Ok(match self {
            Self::Borrowed(value) => *value,
            Self::Shared(value, declaration) => value.view(declaration)?,
            Self::Owned(value, declaration) => value.view(declaration)?,
        })
    }

    fn record_array_key(&self) -> Result<(&ScalarValue, &[SqlType]), Error> {
        let value = match self {
            Self::Owned(value, _) => Some(value),
            Self::Shared(value, _) => Some(*value),
            Self::Borrowed(_) => None,
        };
        value.and_then(|v| Some((v, v.record_array_types()?))).ok_or_else(|| {
            Error::Function(Box::new(sql_error::Diagnostic::error(
                sql_error::SqlState::FEATURE_NOT_SUPPORTED,
                "record array comparison requires element descriptors",
            )))
        })
    }

    fn into_owned(self) -> ScalarValue {
        match self {
            Self::Borrowed(value) => value.into_owned(),
            Self::Shared(value, _) => value.clone(),
            Self::Owned(value, _) => value,
        }
    }
}

impl PhysicalExpr {
    pub fn try_new(kind: PhysicalExprKind, result_type: SqlType) -> Result<Arc<Self>, Error> {
        Self::with_projection_slot(kind, result_type, None)
    }

    pub fn with_projection_slot(
        kind: PhysicalExprKind,
        result_type: SqlType,
        projection_slot: Option<usize>,
    ) -> Result<Arc<Self>, Error> {
        let mut depth = 1;
        let mut size = 1usize;
        kind.visit_children(|child| {
            depth = depth.max(child.depth + 1);
            size = size.saturating_add(child.size);
        });
        if let PhysicalExprKind::SqlCall { body, .. } = &kind {
            depth = depth.max(body.depth + 1);
            size = size.saturating_add(body.size);
        }
        if depth > MAX_DEPTH || size > MAX_EVALUATION_NODES {
            return Err(Error::ProgramLimit);
        }
        Ok(Arc::new(Self { kind, result_type, projection_slot, depth, size }))
    }

    pub fn input(slot: InputSlot, result_type: SqlType) -> Arc<Self> {
        Arc::new(Self { kind: PhysicalExprKind::Input(slot), result_type, projection_slot: None, depth: 1, size: 1 })
    }

    pub fn constant(value: ScalarValue, result_type: SqlType) -> Arc<Self> {
        Arc::new(Self { kind: PhysicalExprKind::Constant(value), result_type, projection_slot: None, depth: 1, size: 1 })
    }

    pub fn result_type(&self) -> &SqlType {
        &self.result_type
    }

    /// Charge the tree and retained literal buffers to its cache entry.
    /// Shared subtrees are conservatively counted at each reference.
    pub fn retained_bytes(&self) -> usize {
        let mut bytes = size_of::<Self>() + 2 * size_of::<usize>();
        if let PhysicalExprKind::Constant(value) = &self.kind {
            bytes += value.retained_payload_bytes();
        }
        if let PhysicalExprKind::SqlCall { body, assertions, notices, .. } = &self.kind {
            bytes += assertions.capacity() * size_of::<FunctionAssertion>();
            for check in assertions {
                bytes += check.condition.retained_bytes();
                bytes += check.message.as_ref().map_or(0, |msg| msg.retained_bytes());
            }
            bytes += body.retained_bytes() + notices.capacity() * size_of::<FunctionNotice>();
            for n in notices {
                bytes += n.parts.capacity() * size_of::<String>() + n.parts.iter().map(String::capacity).sum::<usize>();
                bytes += n.arguments.capacity() * size_of::<NoticeArgument<(usize, sql_types::Oid)>>();
                for argument in &n.arguments {
                    match argument {
                        NoticeArgument::Setting(key) => bytes += key.capacity(),
                        NoticeArgument::RowJson { fields, .. } => {
                            bytes += fields.capacity() * size_of::<(String, Oid)>()
                                + fields.iter().map(|(name, _)| name.capacity()).sum::<usize>();
                        }
                        NoticeArgument::Input(_) => {}
                    }
                }
            }
        }
        self.kind.visit_children(|child| bytes += size_of::<Arc<Self>>() + child.retained_bytes());
        bytes
    }

    /// Report the bound scalar routines, without exposing runtime function
    /// pointers, parameter values or the contents of evaluation caches.
    pub fn visit_functions(&self, visit: &mut impl FnMut(Oid)) {
        if let PhysicalExprKind::Call { function, .. }
        | PhysicalExprKind::ArrayComparison { function, .. } = &self.kind {
            visit(function.oid());
        }
        self.kind.visit_children(|child| child.visit_functions(visit));
    }

    pub fn visit_inputs(&self, visit: &mut impl FnMut(InputSlot)) {
        if let Some(slot) = self.input_slot() { visit(slot); }
        self.kind.visit_children(|child| child.visit_inputs(visit));
    }

    /// Input domains survive even when a producer has folded a literal
    /// into an untyped projection payload.
    pub fn visit_input_types(&self, visit: &mut impl FnMut(InputSlot, &SqlType)) {
        if let Some(slot) = self.input_slot() { visit(slot, self.result_type()); }
        self.kind.visit_children(|child| child.visit_input_types(visit));
    }

    /// Position in the per-row projection memo, if shared by several expressions.
    pub fn projection_slot(&self) -> Option<usize> {
        self.projection_slot
    }

    pub fn input_slot(&self) -> Option<InputSlot> {
        match self.kind {
            PhysicalExprKind::Input(slot) => Some(slot),
            _ => None,
        }
    }

    pub fn kind(&self) -> &PhysicalExprKind {
        &self.kind
    }

    pub fn evaluate_projection<'a>(
        expressions: &'a [Arc<Self>],
        slots: usize,
        input: impl Fn(InputSlot, &'a SqlType) -> Result<ScalarValueView<'a>, Error>,
        parameters: &'a [ScalarValue],
        context: EvalContext<'_>,
    ) -> Result<Vec<ScalarValue>, Error> {
        let mut values = Vec::with_capacity(expressions.len());
        Self::project(expressions.iter().enumerate().map(|(i, e)| (i, e.as_ref())),
            slots, |slot, ty| input(slot, ty).map(EvalValue::Borrowed),
            parameters, context, |_, value| { values.push(value); Ok(()) })?;
        Ok(values)
    }

    /// Emit computed output slots in SQL order, sharing the memo only within this row.
    pub fn evaluate_projection_into<'a>(
        expressions: impl Iterator<Item = (usize, &'a Self)>,
        slots: usize,
        input: impl Fn(InputSlot) -> Result<&'a ScalarValue, Error>,
        parameters: &'a [ScalarValue],
        context: EvalContext<'_>,
        write: impl FnMut(usize, ScalarValue) -> Result<(), Error>,
    ) -> Result<(), Error> {
        // Owned rows can contain a per-value descriptor that cannot be
        // reconstructed from a byte view and the column type alone.
        Self::project(expressions, slots, |slot, ty| Ok(EvalValue::Shared(input(slot)?, ty)),
            parameters, context, write)
    }

    fn project<'a>(
        expressions: impl Iterator<Item = (usize, &'a Self)>,
        slots: usize,
        input: impl Fn(InputSlot, &'a SqlType) -> Result<EvalValue<'a>, Error>,
        parameters: &'a [ScalarValue],
        context: EvalContext<'_>,
        mut write: impl FnMut(usize, ScalarValue) -> Result<(), Error>,
    ) -> Result<(), Error> {
        let memo = (slots != 0).then(|| std::cell::RefCell::new(vec![None; slots]));
        for (index, expression) in expressions {
            context.check_iteration(index)?;
            write(index, expression.eval(&input, parameters, context, memo.as_ref())?)?;
        }
        Ok(())
    }

    pub fn evaluate(&self, inputs: &[ScalarValue]) -> Result<ScalarValue, Error> {
        with_standalone_context(|context| self.evaluate_with_context(inputs, context))
    }

    pub fn evaluate_with_context(
        &self,
        inputs: &[ScalarValue],
        context: EvalContext<'_>,
    ) -> Result<ScalarValue, Error> {
        self.evaluate_with_values(inputs, &[], context)
    }

    pub fn evaluate_with_values(&self, inputs: &[ScalarValue], parameters: &[ScalarValue], context: EvalContext<'_>) -> Result<ScalarValue, Error> {
        self.eval(
            &|slot, declaration| {
                let value = inputs.get(slot.0).ok_or(Error::MissingInput)?;
                Ok(EvalValue::Shared(value, declaration))
            },
            parameters,
            context,
            None,
        )
    }

    pub fn evaluate_row(&self, row: &(impl RowAccess + ?Sized)) -> Result<ScalarValue, Error> {
        with_standalone_context(|context| self.evaluate_row_with_parameters(row, &[], context))
    }

    pub fn evaluate_row_with_parameters(
        &self,
        row: &(impl RowAccess + ?Sized),
        parameters: &[ScalarValue],
        context: EvalContext<'_>,
    ) -> Result<ScalarValue, Error> {
        self.evaluate_with_borrowed_input(
            |slot, declaration| Ok(row.value(slot.0, declaration)?),
            parameters,
            context,
        )
    }

    pub fn evaluate_with_input(
        &self,
        input: impl Fn(InputSlot) -> Result<ScalarValue, Error>,
        parameters: &[ScalarValue],
        context: EvalContext<'_>,
    ) -> Result<ScalarValue, Error> {
        self.eval(&|slot, declaration| Ok(EvalValue::Owned(input(slot)?, declaration)), parameters, context, None)
    }

    pub fn evaluate_with_borrowed_input<'a>(
        &'a self,
        input: impl Fn(InputSlot, &'a SqlType) -> Result<ScalarValueView<'a>, Error>,
        parameters: &'a [ScalarValue],
        context: EvalContext<'_>,
    ) -> Result<ScalarValue, Error> {
        self.eval(&|slot, declaration| input(slot, declaration).map(EvalValue::Borrowed), parameters, context, None)
    }

    pub fn contains_set(&self) -> bool {
        self.returns_set() || self.has_set_argument()
    }

    pub fn has_set_argument(&self) -> bool {
        let mut found = false;
        self.kind.visit_children(|child| found = found || child.contains_set());
        found
    }

    pub fn returns_set(&self) -> bool {
        match self.kind() {
            PhysicalExprKind::SessionCall { function, .. } => function.returns_set(),
            PhysicalExprKind::Call { function, .. } => function.row_function().is_some_and(|f| f.returns_set()),
            _ => false,
        }
    }

    pub fn evaluate_set(
        &self,
        parameters: &[ScalarValue],
        context: EvalContext<'_>,
    ) -> Result<SetRows, Error> {
        self.evaluate_set_reserved(parameters, context, &mut |_| true)
    }

    pub fn evaluate_set_reserved(
        &self,
        parameters: &[ScalarValue],
        context: EvalContext<'_>,
        reserve: &mut dyn FnMut(usize) -> bool,
    ) -> Result<SetRows, Error> {
        self.set_rows(context.outer.unwrap_or_default(), parameters, context, reserve)
    }

    pub fn evaluate_set_with_values(
        &self,
        inputs: &[ScalarValue],
        parameters: &[ScalarValue],
        context: EvalContext<'_>,
    ) -> Result<SetRows, Error> {
        self.set_rows(inputs, parameters, context, &mut |_| true)
    }

    fn set_rows(
        &self,
        inputs: &[ScalarValue],
        parameters: &[ScalarValue],
        context: EvalContext<'_>,
        reserve: &mut dyn FnMut(usize) -> bool,
    ) -> Result<SetRows, Error> {
        if let Some((op,arguments)) = json_table::plan(self) {
            return json_table::evaluate(op,arguments,self.result_type(),inputs,parameters,context,reserve);
        }
        let fields: &[(String, sql_types::Oid)] = match self.kind() {
            PhysicalExprKind::SessionCall { fields, .. } => fields,
            _ => &[],
        };
        let result = self.result_type();
        if result.base_type().is_composite() && !self.returns_set() && fields.is_empty()
            && !matches!(self.kind(), PhysicalExprKind::SqlCall { returns_set: true, .. })
        {
            let types = context.functions.services.composite_types(result.base_type().oid())?;
            let value = self.evaluate_with_values(inputs, parameters, context)?;
            let row = record::expand(&value, types)?;
            return Ok(Box::new(std::iter::once(Ok(row))));
        }
        let set = match self.kind() {
            PhysicalExprKind::Call { function, arguments, .. } =>
                function.row_function().map(|function| (function, arguments.as_ref())),
            PhysicalExprKind::SessionCall { function, arguments, .. }
                if function.returns_set() || !fields.is_empty() || !function.output_fields().is_empty()
                    || matches!(function, SessionFunction::JsonPopulate { scan: true, .. }) =>
                Some((*function, arguments.as_slice())),
            _ => None,
        };
        let Some((function, arguments)) = set else {
            let value = self.evaluate_with_values(inputs, parameters, context)?;
            return Ok(Box::new(std::iter::once(Ok(vec![value]))));
        };
        let args = arguments
            .iter()
            .map(|a| a.evaluate_with_values(inputs, parameters, context))
            .collect::<Result<Vec<_>, _>>()?;
        if function.strict() && args.iter().any(ScalarValue::is_null) {
            if function.returns_set() {
                return Ok(Box::new(std::iter::empty()));
            }
            let width = fields.len().max(function.output_fields().len());
            let row = vec![ScalarValue::NULL; width];
            return Ok(Box::new(std::iter::once(Ok(row))));
        }
        let rows = context.functions.services.call_set_in(function, &args, self.result_type(), sql_function::SetContext { fields, reserve })?;
        Ok(Box::new(rows.map(|row| row.map_err(Error::from))))
    }

    pub fn evaluate_without_row(&self, parameters: &[ScalarValue], context: EvalContext<'_>) -> Result<ScalarValue, Error> {
        self.eval(&|_, _| Err(Error::MissingInput), parameters, context, None)
    }

    fn operand<'a>(
        &'a self,
        input: &impl Fn(InputSlot, &'a SqlType) -> Result<EvalValue<'a>, Error>,
        parameters: &'a [ScalarValue],
        context: EvalContext<'_>,
        memo: Option<&ProjectionMemo>,
    ) -> Result<EvalValue<'a>, Error> {
        match &self.kind {
            PhysicalExprKind::Input(slot) => input(*slot, &self.result_type),
            PhysicalExprKind::Parameter { slot } => {
                let value = parameters.get(*slot).ok_or(Error::MissingInput)?;
                Ok(EvalValue::Shared(value, &self.result_type))
            }
            PhysicalExprKind::Constant(value) => Ok(EvalValue::Shared(value, &self.result_type)),
            _ => Ok(EvalValue::Owned(self.eval(input, parameters, context, memo)?, &self.result_type)),
        }
    }

    fn eval<'a>(
        &'a self,
        input: &impl Fn(InputSlot, &'a SqlType) -> Result<EvalValue<'a>, Error>,
        parameters: &'a [ScalarValue],
        context: EvalContext<'_>,
        memo: Option<&ProjectionMemo>,
    ) -> Result<ScalarValue, Error> {
        let Some((slot, memo)) = self.projection_slot.zip(memo) else {
            return self.eval_kind(input, parameters, context, memo);
        };
        if let Some(value) = memo.borrow().get(slot).ok_or(Error::InvalidRow)?.as_ref() {
            return Ok(value.clone());
        }
        let value = self.eval_kind(input, parameters, context, Some(memo))?;
        memo.borrow_mut()[slot] = Some(value.clone());
        Ok(value)
    }

    fn eval_kind<'a>(
        &'a self,
        input: &impl Fn(InputSlot, &'a SqlType) -> Result<EvalValue<'a>, Error>,
        parameters: &'a [ScalarValue],
        context: EvalContext<'_>,
        memo: Option<&ProjectionMemo>,
    ) -> Result<ScalarValue, Error> {
        let child = |expr: &'a Arc<Self>| expr.eval(input, parameters, context, memo);
        let operand = |expr: &'a Arc<Self>| expr.operand(input, parameters, context, memo);
        let kind = &self.kind;
        match kind {
            PhysicalExprKind::OuterInput(slot) => context.outer.and_then(|row| row.get(slot.0))
                .cloned().ok_or(Error::MissingInput),
            PhysicalExprKind::Input(_) | PhysicalExprKind::Parameter { .. } | PhysicalExprKind::Constant(_) =>
                Ok(self.operand(input, parameters, context, memo)?.into_owned()),
            PhysicalExprKind::InvalidAttribute { number, current } => {
                use sql_error::{Diagnostic, SqlState};
                let diagnostic = if let Some(actual) = current {
                    let mut report = Diagnostic::error(SqlState::DATATYPE_MISMATCH,
                        format!("attribute {number} of type record has wrong type"));
                    report.detail = Some(format!("Table has type {}, but query expects {}.",
                        actual.display_name(), self.result_type.oid().display_name()));
                    report
                } else {
                    Diagnostic::error(SqlState::UNDEFINED_COLUMN,
                        format!("attribute {number} of type record has been dropped"))
                };
                Err(Error::Function(Box::new(diagnostic)))
            }
            PhysicalExprKind::Like { input, pattern, escape, cache, insensitive } => {
                let (input, pattern, escape) = (child(input)?, child(pattern)?, child(escape)?);
                if pattern.is_null() || escape.is_null() { return Ok(ScalarValue::NULL); }
                let pattern = sql_function::like_pattern(&pattern, &escape)?;
                let Some(input) = input.as_bytes()? else { return Ok(ScalarValue::NULL) };
                let input = std::str::from_utf8(input).map_err(|_| Error::InvalidText)?;
                let compiled;
                let regex = if let Some(re) = cache.get().filter(|re| re.as_str() == pattern) {
                    re
                } else {
                    compiled = regex::RegexBuilder::new(&pattern).case_insensitive(*insensitive).dot_matches_new_line(true)
                        .build().map_err(|_| FunctionError::InvalidRegularExpression)?;
                    cache.get_or_init(|| compiled.clone());
                    &compiled
                };
                Ok(ScalarValue::boolean(regex.is_match(input)))
            }
            PhysicalExprKind::ArrayComparison { input, array, function, all } => {
                let mut arguments = [child(input)?, ScalarValue::NULL];
                let enum_type = array.result_type().enum_element();
                let record = array.result_type().record_element().is_some();
                let element_type = array.result_type().base_type().oid().array_element();
                let array = child(array)?;
                let Some(bytes) = array.as_bytes()? else { return Ok(ScalarValue::NULL) };
                let literal = std::str::from_utf8(bytes).map_err(|_| Error::InvalidText)?;
                let array = sql_types::postgres::Array::parse(literal, Oid::TEXT_ARRAY).ok_or(Error::InvalidText)?;
                let mut result = Truth::from(*all);
                for (index, element) in array.elements.into_iter().enumerate() {
                    context.check_iteration(index)?;
                    arguments[1] = match (enum_type, element) {
                        (_, None) => ScalarValue::NULL,
                        (None, Some(text)) if record => postgres::text(text),
                        (None, Some(text)) => match element_type.ok_or(Error::InvalidProgram)? {
                            Oid::TEXT => postgres::text(text),
                            ty => postgres::input(text, ty, -1)?,
                        },
                        (Some(ty), Some(id)) => ScalarValue::named_enum(ty,
                            Oid(id.parse().map_err(|_| Error::InvalidText)?))?,
                    };
                    let matched = function.invoke(&arguments, &context.functions)?.truth()?;
                    if matched == Truth::Unknown {
                        result = Truth::Unknown;
                    } else if matched != Truth::from(*all) {
                        return Ok(matched.into());
                    }
                }
                Ok(result.into())
            }
            PhysicalExprKind::SqlCall { arguments, body, strict, assertions, notices, function, plpgsql, .. } => {
                let inputs = arguments.iter().map(child).collect::<Result<Vec<_>, _>>()?;
                if *strict && inputs.iter().any(|v| v.is_null()) {
                    return Ok(ScalarValue::NULL);
                }
                for check in assertions {
                    check.check(&inputs, context)?;
                }
                if let Some(emit) = context.notice {
                    for notice in notices {
                        emit(notice.render(&inputs, Some(context.functions))?);
                    }
                }
                body.evaluate_with_context(&inputs, context).map_err(|error| {
                    if !*plpgsql || matches!(error, Error::Interrupted(_)) { return error; }
                    let Some(site) = context.functions.services.pl_return_context(*function)
                        else { return error };
                    let mut report = diagnostic::diagnostic(error);
                    report.context = Some(match report.context {
                        Some(inner) => format!("{inner}\n{site}"),
                        None => site,
                    });
                    Error::Function(Box::new(report))
                })
            }
            PhysicalExprKind::SessionCall {
                function: SessionFunction::SqlJson(sql_types::postgres::sql_json::SqlJson::Path(spec), _),
                arguments, ..
            } => {
                use sql_function::JsonPathOutput;
                let services = context.functions.services;
                let inputs = arguments.get(..spec.inputs()).ok_or(Error::InvalidProgram)?;
                let values = inputs.iter().map(|arg| child(arg).map(|v| (v,arg.result_type().base_type().oid())))
                    .collect::<Result<Vec<_>,_>>()?;
                match services.json_path(*spec, &values, self.result_type(), context.functions, None)? {
                    JsonPathOutput::Value(value) => Ok(value),
                    JsonPathOutput::Default(index) => {
                        let arg = arguments.get(index).ok_or(Error::InvalidProgram)?;
                        let value = child(arg).map_err(diagnostic::diagnostic);
                        Ok(services.json_default(*spec,index,value,arg.result_type(),self.result_type())?)
                    }
                }
            }
            PhysicalExprKind::SessionCall { function, arguments, .. } => {
                let values = arguments.iter().map(child).collect::<Result<Vec<_>, _>>()?;
                if function.strict() && values.iter().any(ScalarValue::is_null) {
                    return Ok(ScalarValue::NULL);
                }
                Ok(context.functions.services.call_typed(*function, &values, self.result_type())?)
            }
            PhysicalExprKind::Subscript { array, bounds, spec } => {
                let value = child(array)?;
                if value.is_null() { return Ok(ScalarValue::NULL); }
                if array.result_type().base_type().oid() == Oid::JSONB {
                    let [key] = bounds.as_ref() else { return Err(Error::InvalidProgram) };
                    return json_subscript::read(&value, &child(key)?);
                }
                let mut keys = Vec::with_capacity(bounds.len());
                for bound in bounds {
                    let Some(index) = child(bound)?.as_i64()? else { return Ok(ScalarValue::NULL); };
                    keys.push(index);
                }
                let ty = array.result_type().base_type().clone();
                let storage = if ty.record_element().is_some() {
                    self.result_type().base_type().builtin().and_then(Oid::array_type).unwrap_or(Oid::TEXT_ARRAY)
                } else { ty.oid() };
                subscript::read(&value, storage, spec, &keys)
            }
            PhysicalExprKind::ArrayAccess { array, key, ty, membership } => {
                let value = child(array)?;
                let item = child(key)?;
                if let Some(element) = array.result_type().enum_element() {
                    let (Some(raw), Some(n)) = (value.as_bytes()?, item.as_i64()?) else {
                        return Ok(ScalarValue::NULL);
                    };
                    let literal = std::str::from_utf8(raw).map_err(|_| Error::InvalidText)?;
                    let parsed = sql_types::postgres::Array::parse(literal, Oid::TEXT_ARRAY)
                        .ok_or(Error::InvalidText)?;
                    if parsed.dimensions.len() != 1 { return Ok(ScalarValue::NULL); }
                    let Some(id) = n.checked_sub(i64::from(parsed.lower()))
                        .and_then(|offset| usize::try_from(offset).ok())
                        .and_then(|i| parsed.elements.get(i)).and_then(Option::as_ref)
                    else { return Ok(ScalarValue::NULL) };
                    return Ok(ScalarValue::named_enum(element, Oid(id.parse().map_err(|_| Error::InvalidText)?))?);
                }
                match (*membership, array.kind()) {
                    (true, PhysicalExprKind::Parameter { slot }) =>
                        context.state.array_membership.lookup(*slot, *ty, &value, &item),
                    // ScalarApply supplies array subplans as additional input
                    // slots. The cache rechecks the type and source bytes on
                    // each invocation, including correlated rescans.
                    (true, PhysicalExprKind::Input(slot)) =>
                        context.state.array_membership.lookup(!slot.0, *ty, &value, &item),
                    _ => postgres::array_access(*ty, &value, &item, *membership),
                }
            }
            PhysicalExprKind::StatementTimestamp { utc, precision, .. } => {
                let timestamp = context.statement_timestamp.ok_or(Error::MissingInput)?;
                let offset=if *utc {0} else {context.functions.services.time_zone().map(|zone|zone.offset_at_utc(timestamp.div_euclid(1_000_000))).transpose()?.unwrap_or(0)};
                let micros=timestamp.checked_add(i64::from(offset)*1_000_000).ok_or(Error::TemporalFieldOverflow)?;
                sql_types::postgres::timestamp::from_unix(micros)
                    .and_then(|n| sql_types::postgres::timestamp::round(n, i32::from(precision.digits())))
                    .map(ScalarValue::bigint).ok_or(Error::TemporalFieldOverflow)
            }
            PhysicalExprKind::MinMax { inputs, greatest, collation } => {
                let prefer = if *greatest { Ordering::Greater } else { Ordering::Less };
                let mut best: Option<EvalValue<'_>> = None;
                for (index, id) in inputs.iter().enumerate() {
                    context.check_iteration(index)?;
                    let current = operand(id)?;
                    let value = current.view()?;
                    if value.is_null() {
                        continue;
                    }
                    if let Some(prior) = &best {
                        let order = if self.result_type().oid() == Oid::RECORD_ARRAY {
                            record::array_order(current.record_array_key()?, prior.record_array_key()?)
                                .map_err(|e| match e {
                                    Error::TypeMismatch => Error::Function(Box::new(sql_error::Diagnostic::error(
                                        sql_error::SqlState::DATATYPE_MISMATCH,
                                        "cannot compare record arrays with incompatible element types",
                                    ))),
                                    other => other,
                                })?
                        } else {
                            compare_choice(value, prior.view()?, *collation)?
                        };
                        if order != prefer {
                            continue;
                        }
                    }
                    best = Some(current);
                }
                Ok(best.map_or(ScalarValue::NULL, EvalValue::into_owned))
            }
            PhysicalExprKind::Field { input, slot, ty } => record::field(child(input)?, *slot, ty.clone()),
            PhysicalExprKind::Array { inputs, element } => {
                if element.is_true_array() {
                    use sql_types::postgres::{Array, ArrayDimension};
                    let mut elements = Vec::new();
                    let mut dimensions = Vec::new();
                    for (i, expr) in inputs.iter().enumerate() {
                        let value = child(expr)?;
                        let bytes = value.as_bytes()?.ok_or(Error::InvalidText)?;
                        let part = Array::parse(std::str::from_utf8(bytes).map_err(|_| Error::InvalidText)?, *element)
                            .ok_or(Error::InvalidText)?;
                        if i == 0 {
                            dimensions = part.dimensions;
                        } else if dimensions != part.dimensions {
                            return Err(Error::Function(Box::new(sql_error::Diagnostic::error(
                                sql_error::SqlState::ARRAY_SUBSCRIPT_ERROR,
                                "multidimensional arrays must have array expressions with matching dimensions",
                            ))));
                        }
                        elements.extend(part.elements);
                    }
                    if dimensions.len() >= Array::MAX_DIMENSIONS { return Err(Error::ProgramLimit); }
                    if !elements.is_empty() {
                        dimensions.insert(0, ArrayDimension { lower: 1, len: inputs.len() as i32 });
                    }
                    return Ok(postgres::text(Array { dimensions, elements }.to_string()));
                }
                // Object identity arrays store OIDs. Resolve display names only at output.
                let stored = match *element {
                    Oid::REGTYPE | Oid::REGCLASS => Oid::OID,
                    ty => ty,
                };
                let elements = inputs.iter().map(|expr| {
                    let value = child(expr).map_err(|error| {
                        let base = expr.result_type().base_type();
                        if matches!(error, Error::StringTooLong | Error::ValueTooLong) {
                            if let Some(width) = base.max_chars() {
                                return Error::Function(Box::new(sql_error::Diagnostic::error(
                                    sql_error::SqlState::STRING_DATA_RIGHT_TRUNCATION,
                                    format!("value too long for type {}({width})", base.oid().display_name()),
                                )));
                            }
                        }
                        error
                    })?;
                    (!value.is_null()).then(|| postgres::type_output(&value, stored)).transpose()
                }).collect::<Result<Vec<_>, _>>()?;
                let target = self.result_type().oid();
                if matches!(target, Oid::INT2_VECTOR | Oid::OID_VECTOR) {
                    if elements.is_empty() || elements.iter().any(Option::is_none) {
                        return Err(Error::Function(Box::new(sql_error::Diagnostic::error(
                            sql_error::SqlState::DATATYPE_MISMATCH,
                            format!("array is not a valid {}", target.name()),
                        ))));
                    }
                    return Ok(postgres::text(elements.into_iter().flatten().collect::<Vec<_>>().join(" ")));
                }
                let text = sql_types::postgres::Array::vector(1, elements).to_string();
                if target == Oid::RECORD_ARRAY {
                    let layouts = inputs.iter().map(|expr| expr.result_type().clone()).collect();
                    return Ok(ScalarValue::record_array(text.into_bytes().into(), layouts));
                }
                Ok(postgres::text(text))
            }
            PhysicalExprKind::Range { inputs } => {
                let arguments = inputs.iter().map(child).collect::<Result<Vec<_>, _>>()?;
                let (lo, hi, bounds) = match arguments.as_slice() {
                    [] => return Ok(postgres::text("empty".into())),
                    [lo, hi] => (lo, hi, &b"[)"[..]),
                    [lo, hi, flags] => (lo, hi, flags.as_bytes()?.ok_or(Error::InvalidText)?),
                    _ => return Err(Error::InvalidText),
                };
                // Query execution can check a domain before constructing even an
                // empty range. Standalone row programs use the relation's checks.
                if let Some(domain) = self.result_type().range_subtype().filter(|id| *id != Oid::INT4) {
                    let function = sql_types::postgres::routines::SessionFunction::DomainInput(domain, None);
                    for value in [lo, hi] {
                        context.functions.services.session_value(function, std::slice::from_ref(value)).transpose()?;
                    }
                }
                let text = sql_types::postgres::make_integer_range(lo.as_i64()?, hi.as_i64()?, bounds)
                    .map_err(|message| Error::Function(Box::new(sql_error::Diagnostic::error(
                        sql_error::SqlState::INVALID_PARAMETER_VALUE, message))))?;
                Ok(postgres::text(text))
            }
            PhysicalExprKind::Record { inputs, types } => record::construct(
                inputs.iter().map(child).collect::<Result<Vec<_>, _>>()?,
                types,
            ),
            PhysicalExprKind::Call { function, arguments, site, .. } => {
                context.state.invoke(*site, function, arguments, child, context)
            }
            PhysicalExprKind::NativeCompare(operation, collation, left, right) => {
                if let (PhysicalExprKind::Record { inputs: a, .. }, PhysicalExprKind::Record { inputs: b, .. }) =
                    (left.kind(), right.kind())
                {
                    if left.result_type().record_fields().is_some() && right.result_type().record_fields().is_some() {
                        return record::compare(*operation, a, b, operand);
                    }
                    // Named composites compare fields by value, with two
                    // null fields considered equal (unlike anonymous ROW).
                    if left.result_type().is_composite() && left.result_type() == right.result_type()
                        && matches!(operation, Comparison::Eq | Comparison::Ne)
                    {
                        let equal = record::compare(Comparison::NullSafeEq, a, b, operand)?;
                        return Ok(ScalarValue::boolean((equal.truth()? == Truth::True) == (*operation == Comparison::Eq)));
                    }
                }
                let comparison = PreparedComparison::Native(*operation, *collation);
                let value = child(left)?;
                if value.is_null() && *operation != Comparison::NullSafeEq {
                    return Ok(ScalarValue::NULL);
                }
                Ok(comparison.test(&value, child(right)?, left.result_type(), right.result_type(), context)?.into())
            }
            PhysicalExprKind::NullIf(comparison, left, right) => {
                let value = child(left)?;
                // Both operands run, but even a non-strict equality operator
                // must not be called when either operand is NULL.
                let other = child(right)?;
                if value.is_null() || other.is_null() { return Ok(value); }
                let equal = comparison.test(&value, other, left.result_type(), right.result_type(), context)?;
                Ok(if equal == Truth::True { ScalarValue::NULL } else { value })
            }
            PhysicalExprKind::And(children) | PhysicalExprKind::Or(children) => {
                let conjunction = matches!(kind, PhysicalExprKind::And(_));
                let decisive = Truth::from(!conjunction);
                let mut unknown = false;
                for (index, id) in children.iter().enumerate() {
                    context.check_iteration(index)?;
                    match operand(id)?.view()?.truth()? {
                        value if value == decisive => return Ok(value.into()),
                        Truth::Unknown => unknown = true,
                        _ => {}
                    }
                }
                Ok(if unknown {
                    Truth::Unknown
                } else {
                    Truth::from(conjunction)
                }
                .into())
            }
            PhysicalExprKind::Xor(children) => {
                let mut parity = false;
                for (index, id) in children.iter().enumerate() {
                    context.check_iteration(index)?;
                    match operand(id)?.view()?.truth()? {
                        Truth::Unknown => return Ok(Truth::Unknown.into()),
                        Truth::True => parity = !parity,
                        Truth::False => {}
                    }
                }
                Ok(Truth::from(parity).into())
            }
            PhysicalExprKind::Not(id) => Ok(operand(id)?.view()?.truth()?.negated().into()),
            PhysicalExprKind::Truth(id) => Ok(operand(id)?.view()?.truth()?.into()),
            PhysicalExprKind::IsNull(id) => Ok(Truth::from(operand(id)?.view()?.is_null()).into()),
            PhysicalExprKind::IsNotNull(id) => Ok(Truth::from(!operand(id)?.view()?.is_null()).into()),
            PhysicalExprKind::RecordNull { input, negated, row_width } => {
                let value = operand(input)?;
                Ok(Truth::from(record::null_test(value.view()?.as_bytes()?, *negated, *row_width)?).into())
            }
            PhysicalExprKind::IsTruth { input, expected, negated } => {
                let matches = operand(input)?.view()?.truth()? == *expected;
                Ok(Truth::from(matches ^ *negated).into())
            }
            PhysicalExprKind::Between {
                operators,
                input,
                lower,
                upper,
                negated,
            } => {
                let value = child(input)?;
                let compare = |index: usize, bound: &'a Arc<Self>| {
                    operators[index].test(&value, || child(bound), input.result_type(), bound.result_type(), context)
                };
                // BETWEEN uses >= AND <=, NOT BETWEEN uses < OR >. NULL is
                // undecided until the other bound has been evaluated.
                let decisive = Truth::from(*negated);
                let first = compare(0, lower)?;
                if first == decisive {
                    return Ok(first.into());
                }
                let second = compare(1, upper)?;
                Ok(if second == decisive || first != Truth::Unknown {
                    second
                } else {
                    Truth::Unknown
                }.into())
            }
            PhysicalExprKind::In { index, operator, input, members, all } => {
                let value = child(input)?;
                // User operators need not be strict. Let the resolved
                // function decide which null arguments it accepts.
                if value.is_null() && !matches!(operator, PreparedComparison::UserComparison(_)) {
                    return Ok(Truth::Unknown.into());
                }
                // A non-strict equality can match a null subject to any key.
                // For other subjects probe one bucket, then the null key.
                let probe = match index {
                    Some(table) if !value.is_null() => {
                        let word = i32::try_from(value.as_i64()?.ok_or(Error::TypeMismatch)?)
                            .map_err(|_| Error::TypeMismatch)?;
                        let hash = sql_types::postgres::hash_int4(word);
                        Some((table.buckets.get(&hash), table.null))
                    }
                    _ => None,
                };
                let linear = if probe.is_none() { 0..members.len() } else { 0..0 };
                let (bucket, null) = probe.unwrap_or_default();
                let candidates = linear.chain(bucket.into_iter().flatten().copied()).chain(null);
                let mut result = Truth::from(*all);
                for (step, offset) in candidates.enumerate() {
                    context.check_iteration(step)?;
                    let member = &members[offset];
                    let test = |op: &PreparedComparison| op.test(
                        &value, child(member)?, input.result_type(), member.result_type(), context);
                    let matched = if let Some(table) = index {
                        let equal = test(&PreparedComparison::UserComparison(table.equality))?;
                        if *all { equal.negated() } else { equal }
                    } else {
                        test(operator)?
                    };
                    if matched == Truth::Unknown {
                        result = Truth::Unknown;
                    } else if matched != Truth::from(*all) {
                        return Ok(matched.into());
                    }
                }
                Ok(result.into())
            }
            PhysicalExprKind::FirstNonNull { inputs, text_type } => {
                for (index, id) in inputs.iter().enumerate() {
                    context.check_iteration(index)?;
                    let value = child(id)?;
                    if !value.is_null() {
                        return text_result(value, id.result_type(), *text_type);
                    }
                }
                Ok(ScalarValue::NULL)
            }
            PhysicalExprKind::BinaryCast { input } => {
                let value = child(input)?;
                let source = input.result_type().base_type();
                let target = self.result_type.base_type().oid();
                if value.is_null() || source.oid() == target {
                    return Ok(value);
                }
                use sql_types::Oid;
                match (value.view(source)?, target) {
                    (ScalarValueView::Signed { value, .. }, Oid::FLOAT4) if source.oid() == Oid::INT4 =>
                        Ok(ScalarValue::float(f32::from_bits(value as u32))),
                    (ScalarValueView::Signed { value, .. }, Oid::FLOAT8) if source.oid() == Oid::INT8 =>
                        Ok(ScalarValue::double(f64::from_bits(value as u64))),
                    (ScalarValueView::Float32 { value, .. }, Oid::INT4) =>
                        Ok(ScalarValue::integer(value.to_bits() as i32)),
                    (ScalarValueView::Float64 { value, .. }, Oid::INT8) =>
                        Ok(ScalarValue::bigint(value.to_bits() as i64)),
                    _ => Err(Error::TypeMismatch),
                }
            }
            PhysicalExprKind::Convert { input } if self.result_type.record_fields() == Some(&[])
                && input.result_type().record_fields().is_some() =>
                Ok(child(input)?.with_record_type(input.result_type())?),
            PhysicalExprKind::Convert { input } => Ok(conversion::convert_value(
                &context.functions, child(input)?, input.result_type(), &self.result_type,
            )?),
            PhysicalExprKind::Collate { input, target } => {
                let value = child(input)?;
                if !value.is_null() && input.result_type().text_collation() != target.text_collation() {
                    return Err(Error::TypeMismatch);
                }
                value.validate_type(target)?;
                Ok(value)
            }
            PhysicalExprKind::AssignFloating {
                input,
                target,
                overflow,
            } => assign_floating(operand(input)?.view()?, target, *overflow),
            PhysicalExprKind::AssignCharacter { input, target, overflow } => {
                let value = child(input)?;
                match value.view(input.result_type())? {
                    ScalarValueView::Null(_) => Ok(value),
                    ScalarValueView::Text { collation, .. }
                        if target.text_collation().is_some_and(|r| r.charset() == collation.charset()) => {
                        assign_character(value.into_bytes()?, target, *overflow)
                    }
                    _ => Err(Error::TypeMismatch),
                }
            }
            PhysicalExprKind::AssignText { input, target, overflow } => match operand(input)?.view()? {
                value @ ScalarValueView::Null(_) => Ok(value.into_owned()),
                value @ ScalarValueView::Text { collation, .. }
                    if target.text_collation().is_some_and(|r| r.charset() == collation.charset()) =>
                        assign_text(value, target, *overflow),
                _ => Err(Error::TypeMismatch),
            },
            PhysicalExprKind::AssignBinary {
                input,
                max_bytes,
                overflow,
            } => match operand(input)?.view()? {
                value @ ScalarValueView::Null(_) => Ok(value.into_owned()),
                ScalarValueView::Binary { bytes, .. } if bytes.len() <= *max_bytes as usize => {
                    Ok(ScalarValue::binary(bytes.into()))
                }
                ScalarValueView::Binary { .. } if *overflow == OverflowPolicy::Error => {
                    Err(Error::ValueTooLong)
                }
                ScalarValueView::Binary { bytes, .. } => {
                    Ok(ScalarValue::binary(Arc::from(&bytes[..*max_bytes as usize])))
                }
                _ => Err(Error::TypeMismatch),
            },
            PhysicalExprKind::ToBinary(input) => {
                let value = operand(input)?;
                match value.view()? {
                    ScalarValueView::Null(_) | ScalarValueView::Binary { .. } | ScalarValueView::Text { .. } => {
                        Ok(value.into_owned())
                    }
                    ScalarValueView::Signed { value, .. } => Ok(ScalarValue::binary(Arc::from(
                        value.to_string().into_bytes(),
                    ))),
                    ScalarValueView::Decimal { value, .. } => Ok(ScalarValue::binary(Arc::from(
                        value.to_sql_text().into_bytes(),
                    ))),
                    _ => Err(Error::TypeMismatch),
                }
            }
            PhysicalExprKind::ConvertCharset { input, target } => {
                convert_charset(child(input)?, input.result_type(), *target, context)
            }
            PhysicalExprKind::CastInteger {
                input,
                target,
                overflow,
            } => cast_integer(*target, operand(input)?.view()?, *overflow),
            PhysicalExprKind::AssignSqlValue { input, target } => {
                assignment::apply(child(input)?, input.result_type(), target, context)
            }
            PhysicalExprKind::AssignDecimal {
                input,
                target,
                overflow,
            } => {
                let value = child(input)?;
                let mode = match overflow {
                    OverflowPolicy::Error => values::decimal::AssignmentMode::Strict,
                    OverflowPolicy::Clamp => values::decimal::AssignmentMode::Clamp,
                };
                if mode == values::decimal::AssignmentMode::Strict && target.numeric_spec().is_some() {
                    return Ok(conversion::convert_value(&context.functions, value, input.result_type(), target)?);
                }
                let view = value.view(input.result_type())?;
                let source = match view {
                    ScalarValueView::Null(_) => None,
                    ScalarValueView::Text { .. } | ScalarValueView::Float32 { .. }
                    | ScalarValueView::Float64 { .. } if target.is_dynamic_numeric() => {
                        return Ok(conversion::convert_value(&context.functions, value, input.result_type(), target)?);
                    }
                    ScalarValueView::Float32 { .. } | ScalarValueView::Float64 { .. } => {
                        return values::decimal::assign_floating_decimal(
                            view.to_double()?,
                            target,
                            mode,
                        )
                        .map_err(Error::Decimal)
                        .and_then(|value| Ok(ScalarValue::decimal_with_type(target, value)?));
                    }
                    _ => Some(decimal_operand(view)?),
                };
                let context = values::decimal::AssignmentContext {
                    mode,
                    warn_on_truncation: false,
                };
                let assignment = values::decimal::assign_decimal(source.as_deref(), target, context);
                match assignment.value.map_err(Error::Decimal)? {
                    Some(value) => Ok(ScalarValue::decimal_with_type(target, value)?),
                    None => Ok(ScalarValue::NULL),
                }
            }
            PhysicalExprKind::Case { selector, arms, otherwise, text_type } => {
                let subject = selector.as_ref().map(|selector| child(&selector.input)).transpose()?;
                let mut selected = otherwise.as_ref();
                for (index, (condition, value)) in arms.iter().enumerate() {
                    context.check_iteration(index)?;
                    let matches = match selector.as_ref().zip(subject.as_ref()) {
                        None => operand(condition)?.view()?.truth()? == Truth::True,
                        Some((selector, subject)) => {
                            let comparison = selector.comparisons.get(index).ok_or(Error::InvalidProgram)?;
                            comparison.test(subject, || child(condition), selector.input.result_type(),
                                condition.result_type(), context)? == Truth::True
                        }
                    };
                    if matches {
                        selected = Some(value);
                        break;
                    }
                }
                match selected {
                    Some(result) => text_result(child(result)?, result.result_type(), *text_type),
                    None => Ok(ScalarValue::NULL),
                }
            }
        }
    }
}

pub fn matches_filter(
    filter: &[Arc<PhysicalExpr>],
    row: &(impl RowAccess + ?Sized),
    parameters: &[ScalarValue],
    context: EvalContext<'_>,
) -> Result<bool, Error> {
    for expression in filter {
        if expression.evaluate_row_with_parameters(row, parameters, context)?.truth()? != Truth::True {
            return Ok(false);
        }
    }
    Ok(true)
}

#[cfg(test)]
mod tests;

/// Rows are evaluated on demand; the next value can fail after startup.
pub type SetRows = Box<dyn Iterator<Item = Result<Vec<ScalarValue>, Error>> + Send>;
