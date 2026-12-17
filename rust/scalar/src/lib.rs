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
use sql_types::Oid;
use sql_function::{FunctionContext, FunctionInfo, FunctionError};
pub use sql_function::{ExecutionInterruption, IntegerOperation, FloatingOperation};
pub use diagnostic::interruption_diagnostic;
pub use sql_types::postgres::Comparison;

mod state;
pub use state::ExpressionState;
mod diagnostic;
mod assignment;
mod diagnostics;
pub use assignment::{AssignmentDiagnostic, AssignmentIssue, AssignmentMode, AssignmentSite};
pub use diagnostics::overflow_details;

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

#[cfg(any(test,feature = "test-support"))]
pub fn with_test_context<R>(run: impl FnOnce(EvalContext<'_>) -> R) -> R {
    sql_function::test_support::with_context(|functions| {
        run(EvalContext::new(functions, &ExpressionState::default(), ExecControl::default()))
    })
}

impl<'a> EvalContext<'a> {
    pub fn new(functions: FunctionContext<'a>, state: &'a ExpressionState, control: ExecControl<'a>) -> Self {
        Self { functions, state, control, warning: None, assignment_mode: AssignmentMode::default(), assignment_site: None }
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

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Error {
    InvalidProgram,
    ProgramLimit,
    MissingInput,
    InvalidRow,
    TypeMismatch,
    InvalidText,
    InvalidIntegerText,
    UnknownSetting,
    Assignment(AssignmentDiagnostic),
    SpillMemory,
    SpillLimit,
    SpillIo(std::io::ErrorKind),
    Overflow {
        operation: IntegerOperation,
        left: i64,
        right: i64,
    },
    FloatingOverflow {
        operation: FloatingOperation,
        single_precision: bool,
        left_bits: u64,
        right_bits: u64,
    },
    DivisionByZero,
    NegativeSquareRoot,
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
        value: i64,
    },
}

impl From<values::Error> for Error {
    fn from(error: values::Error) -> Self {
        match error {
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
            FunctionError::Service | FunctionError::InvalidProgram => Self::InvalidProgram,
            FunctionError::ProgramLimit => Self::ProgramLimit,
            FunctionError::MissingInput => Self::MissingInput,
            FunctionError::InvalidRow => Self::InvalidRow,
            FunctionError::TypeMismatch => Self::TypeMismatch,
            FunctionError::InvalidText => Self::InvalidText,
            FunctionError::InvalidIntegerText => Self::InvalidIntegerText,
            FunctionError::UnknownSetting => Self::UnknownSetting,
            FunctionError::DivisionByZero => Self::DivisionByZero,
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

pub fn cast_integer(
    target: IntegerWidth,
    value: ScalarValueView<'_>,
    overflow: OverflowPolicy,
) -> Result<ScalarValue, Error> {
    Ok(sql_function::cast_integer(target, value, overflow)?)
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

/// Control forms reuse the selected comparison without reevaluating the subject.
#[derive(Clone, Debug)]
pub enum PreparedComparison {
    Catalog(Arc<FunctionInfo>),
    Native(Comparison, Option<TextCollation>),
}

impl PreparedComparison {
    fn test(&self, left: &ScalarValue, right: ScalarValue, left_type: &SqlType, right_type: &SqlType, context: EvalContext<'_>) -> Result<Truth, Error> {
        match self {
            Self::Catalog(function) => Ok(function.invoke(&[left.clone(), right], &context.functions)?.truth()?),
            Self::Native(operation, collation) => {
                if left.is_null() || right.is_null() {
                    return Ok(if *operation == Comparison::NullSafeEq {
                        Truth::from(left.is_null() && right.is_null())
                    } else {
                        Truth::Unknown
                    });
                }
                let ordering = compare_choice(left.view(left_type)?, right.view(right_type)?, *collation)?;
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
            None => sql_function::convert_value(&context.functions, left.clone(), left_type, &cast.target)?,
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
    let number = checked_floating_range(number, -max, max, overflow)?;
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
    assignment: CharacterAssignment,
) -> Result<ScalarValue, Error> {
    let width = target.max_chars().ok_or(Error::TypeMismatch)? as usize;
    let cs = target.text_collation().ok_or(Error::TypeMismatch)?.charset();
    let pad = matches!(assignment, CharacterAssignment::Fixed { pad: true });
    if !pad && bytes.len() <= width {
        return Ok(ScalarValue::bytes(target, bytes)?);
    }
    let (mut end, mut chars) = cs.prefix_by_chars(&bytes, width).map_err(|_| Error::TypeMismatch)?;
    if end < bytes.len() {
        if overflow == OverflowPolicy::Error && (width == 0 || !cs.trim_end_spaces(&bytes[end..]).is_empty()) {
            return Err(Error::ValueTooLong);
        }
        if matches!(assignment, CharacterAssignment::Fixed { .. }) {
            let trimmed = cs.trim_end_spaces(&bytes[..end]);
            if trimmed.len() < end {
                end = trimmed.len();
                chars = cs.char_count(trimmed).map_err(|_| Error::TypeMismatch)?;
            }
        }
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
    bytes: &[u8],
    target: &SqlType,
    overflow: OverflowPolicy,
) -> Result<ScalarValue, Error> {
    let cs = target.text_collation().ok_or(Error::TypeMismatch)?.charset();
    let limit = target.max_bytes().ok_or(Error::TypeMismatch)? as usize;
    if bytes.len() <= limit {
        return Ok(ScalarValue::from_bytes(target, bytes)?);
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

#[derive(Clone, Copy, Debug)]
pub enum CharacterAssignment {
    Varying,
    Fixed { pad: bool },
}

/// Position in the input row of a physical operator.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct InputSlot(pub usize);

#[derive(Clone, Debug)]
pub enum PhysicalExprKind<T = Arc<PhysicalExpr>> {
    Input(InputSlot),
    Parameter {
        slot: usize,
    },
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
        assignment: CharacterAssignment,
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
            Self::Parameter { slot } => PhysicalExprKind::Parameter { slot },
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
                operator,
                input,
                members,
                all,
            } => PhysicalExprKind::In {
                operator,
                input: map(input)?,
                members: members.into_iter().map(&mut map).collect::<Result<_, _>>()?,
                all,
            },
            Self::FirstNonNull { inputs, text_type } => PhysicalExprKind::FirstNonNull {
                inputs: inputs.into_iter().map(&mut map).collect::<Result<_, _>>()?,
                text_type,
            },
            Self::Convert { input } => PhysicalExprKind::Convert { input: map(input)? },
            Self::Collate { input, target } => PhysicalExprKind::Collate { input: map(input)?, target },
            Self::AssignFloating { input, target, overflow } => PhysicalExprKind::AssignFloating {
                input: map(input)?,
                target,
                overflow,
            },
            Self::AssignCharacter { input, target, overflow, assignment } => PhysicalExprKind::AssignCharacter {
                input: map(input)?,
                target,
                overflow,
                assignment,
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
            Self::Input(_)
            | Self::Parameter { .. }
            | Self::Constant(_) => {}
            Self::Call { arguments, .. } => arguments.iter().for_each(&mut visit),
            Self::NativeCompare(_, _, left, right) | Self::NullIf(_, left, right) => {
                visit(left);
                visit(right);
            }
            Self::And(value)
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
            Self::FirstNonNull { inputs, .. }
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
            Oid::NUMERIC if target.decimal_parts().is_some() || target.is_dynamic_numeric() => {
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
                assignment: if target.is_char() {
                    CharacterAssignment::Fixed { pad: false }
                } else {
                    CharacterAssignment::Varying
                },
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

    pub fn visit_inputs(&self, visit: &mut impl FnMut(InputSlot)) {
        if let Some(slot) = self.input_slot() { visit(slot); }
        self.kind.visit_children(|child| child.visit_inputs(visit));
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
        Self::evaluate_projection_into(expressions.iter().enumerate().map(|(i, e)| (i, e.as_ref())),
            slots, input, parameters, context, |_, value| { values.push(value); Ok(()) })?;
        Ok(values)
    }

    /// Emit computed output slots in SQL order, sharing the memo only within this row.
    pub fn evaluate_projection_into<'a>(
        expressions: impl Iterator<Item = (usize, &'a Self)>,
        slots: usize,
        input: impl Fn(InputSlot, &'a SqlType) -> Result<ScalarValueView<'a>, Error>,
        parameters: &'a [ScalarValue],
        context: EvalContext<'_>,
        mut write: impl FnMut(usize, ScalarValue) -> Result<(), Error>,
    ) -> Result<(), Error> {
        let memo = (slots != 0).then(|| std::cell::RefCell::new(vec![None; slots]));
        let input = |slot, declaration| input(slot, declaration).map(EvalValue::Borrowed);
        for (index, expression) in expressions {
            context.check_iteration(index)?;
            write(index, expression.eval(&input, parameters, context, memo.as_ref())?)?;
        }
        Ok(())
    }

    #[cfg(test)]
    fn evaluate(&self, inputs: &[ScalarValue]) -> Result<ScalarValue, Error> {
        with_test_context(|context| self.evaluate_with_context(inputs, context))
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

    #[cfg(test)]
    fn evaluate_row(&self, row: &(impl RowAccess + ?Sized)) -> Result<ScalarValue, Error> {
        with_test_context(|context| self.evaluate_row_with_parameters(row, &[], context))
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
            PhysicalExprKind::Input(_) | PhysicalExprKind::Parameter { .. } | PhysicalExprKind::Constant(_) =>
                Ok(self.operand(input, parameters, context, memo)?.into_owned()),
            PhysicalExprKind::Call { function, arguments, site, .. } => {
                context.state.invoke(*site, function, arguments, child, context)
            }
            PhysicalExprKind::NativeCompare(operation, collation, left, right) => {
                let comparison = PreparedComparison::Native(*operation, *collation);
                let value = child(left)?;
                if value.is_null() && *operation != Comparison::NullSafeEq {
                    return Ok(ScalarValue::NULL);
                }
                Ok(comparison.test(&value, child(right)?, left.result_type(), right.result_type(), context)?.into())
            }
            PhysicalExprKind::NullIf(comparison, left, right) => {
                let value = child(left)?;
                let equal = comparison.test(&value, child(right)?, left.result_type(), right.result_type(), context)?;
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
            PhysicalExprKind::In { operator, input, members, all } => {
                let value = child(input)?;
                if value.is_null() {
                    return Ok(Truth::Unknown.into());
                }
                let mut result = Truth::from(*all);
                for (index, member) in members.iter().enumerate() {
                    context.check_iteration(index)?;
                    let matched = operator.test(&value, child(member)?, input.result_type(), member.result_type(), context)?;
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
            PhysicalExprKind::Convert { input } => Ok(sql_function::convert_value(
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
            PhysicalExprKind::AssignCharacter { input, target, overflow, assignment } => {
                let value = child(input)?;
                match value.view(input.result_type())? {
                    ScalarValueView::Null(_) => Ok(value),
                    ScalarValueView::Text { collation, .. }
                        if target.text_collation().is_some_and(|r| r.charset() == collation.charset()) => {
                        assign_character(value.into_bytes()?, target, *overflow, *assignment)
                    }
                    _ => Err(Error::TypeMismatch),
                }
            }
            PhysicalExprKind::AssignText { input, target, overflow } => match operand(input)?.view()? {
                value @ ScalarValueView::Null(_) => Ok(value.into_owned()),
                ScalarValueView::Text { bytes, collation, .. }
                    if target.text_collation().is_some_and(|r| r.charset() == collation.charset()) =>
                        assign_text(bytes, target, *overflow),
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
                let view = value.view(input.result_type())?;
                let source = match view {
                    ScalarValueView::Null(_) => None,
                    ScalarValueView::Text { .. } | ScalarValueView::Float32 { .. }
                    | ScalarValueView::Float64 { .. } if target.is_dynamic_numeric() => {
                        return Ok(sql_function::convert_value(&context.functions, value, input.result_type(), target)?);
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
