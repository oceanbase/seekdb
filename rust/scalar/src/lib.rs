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
use sql_types::{Oid, postgres::routines::SessionFunction};

mod postgres;
mod diagnostic;
mod assignment;
mod diagnostics;
pub use assignment::{AssignmentDiagnostic, AssignmentIssue, AssignmentMode, AssignmentSite};
pub use diagnostics::overflow_details;

mod control;
pub use charset::TextCollation;
pub use control::{ExecControl, ExecutionInterruption};
pub use sql_types::{IntegerWidth, SqlType};
pub use sql_types::{ColumnDesc, RowLayout};
pub use values::{Decimal, DecimalError};
pub use values::{NullOrder, OverflowPolicy, Row, RowAccess, ScalarValue, ScalarValueView, Truth};

/// Resolved session calls and catalog output use the same statement snapshot.
pub trait SessionFunctions {
    fn call(&self, function: SessionFunction, arguments: &[ScalarValue]) -> Result<ScalarValue, Error>;
}

/// Names resolved on the binding snapshot. Evaluation performs no catalog I/O.
pub trait ProcedureLabels {
    fn label(&self, oid: Oid) -> std::borrow::Cow<'_, str>;
}

/// The session semantics used by every scalar expression in one execution.
#[derive(Clone, Copy, Default)]
pub struct EvalContext<'a> {
    pub session: Option<&'a dyn SessionFunctions>,
    pub procedure_labels: Option<&'a dyn ProcedureLabels>,
    pub warning: Option<&'a dyn Fn(Warning<'_>)>,
    pub assignment_mode: AssignmentMode,
    pub assignment_site: Option<AssignmentSite>,
    pub control: ExecControl<'a>,
}

pub enum Warning<'a> {
    InvalidEncoding { charset: CharacterSet, suffix: &'a [u8] },
    Assignment(AssignmentDiagnostic),
}

impl<'a> EvalContext<'a> {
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

pub fn cast_integer(
    target: IntegerWidth,
    value: ScalarValueView<'_>,
    overflow: OverflowPolicy,
) -> Result<ScalarValue, Error> {
    SqlType::integer(target).ok_or(Error::TypeMismatch)?;
    match value {
        ScalarValueView::Null(_) => Ok(ScalarValue::NULL),
        ScalarValueView::Text { bytes, .. } => {
            let text = std::str::from_utf8(bytes).map_err(|_| Error::InvalidIntegerText)?.trim_ascii();
            let value = text.parse::<i128>().map_err(|e| match e.kind() {
                std::num::IntErrorKind::PosOverflow | std::num::IntErrorKind::NegOverflow => Error::IntegerDomainOutOfRange,
                _ => Error::InvalidIntegerText,
            })?;
            exact_to_integer(target, value, overflow)
        }
        ScalarValueView::Signed { value, .. } => exact_to_integer(target, i128::from(value), overflow),
        ScalarValueView::Decimal { value, .. } => {
            exact_to_integer(target, value.round_to_i128_saturating(), overflow)
        }
        ScalarValueView::Float32 { value, .. } => {
            floating_to_integer(target, f64::from(value), overflow)
        }
        ScalarValueView::Float64 { value, .. } => floating_to_integer(target, value, overflow),
        _ => Err(Error::TypeMismatch),
    }
}

fn exact_to_integer(
    target: IntegerWidth,
    value: i128,
    overflow: OverflowPolicy,
) -> Result<ScalarValue, Error> {
    let (min, max) = target.bounds();
    let clamped = value.clamp(min, max);
    if clamped != value && overflow == OverflowPolicy::Error {
        return Err(
            i64::try_from(value).map_or(Error::IntegerDomainOutOfRange, |value| {
                Error::SignedOutOfRange {
                    width: target,
                    value,
                }
            }),
        );
    }
    Ok(ScalarValue::signed_integer(target, clamped as i64)?)
}

fn floating_to_integer(
    target: IntegerWidth,
    value: f64,
    overflow: OverflowPolicy,
) -> Result<ScalarValue, Error> {
    const I64_BOUND: f64 = 9_223_372_036_854_775_808.0;
    let rounded = value.round_ties_even();
    // A floating-point representation of INT64_MAX is exactly 2^63.
    if !(-I64_BOUND..=I64_BOUND).contains(&rounded) && overflow == OverflowPolicy::Error {
        return Err(Error::FloatOutOfRange);
    }
    exact_to_integer(target, i128::from(rounded as i64), overflow)
}

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub enum IntegerOperation {
    Add,
    Sub,
    Mul,
    Div,
    Mod,
}

impl IntegerOperation {
    pub fn sql_operator(self) -> &'static str {
        match self {
            Self::Add => "+",
            Self::Sub => "-",
            Self::Mul => "*",
            Self::Div => "div",
            Self::Mod => "mod",
        }
    }

    pub fn checked_signed(self, left: i64, right: i64) -> Option<i64> {
        match self {
            Self::Add => left.checked_add(right),
            Self::Sub => left.checked_sub(right),
            Self::Mul => left.checked_mul(right),
            Self::Div => left.checked_div(right),
            Self::Mod if right == -1 => Some(0),
            Self::Mod => left.checked_rem(right),
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub enum BinaryOp {
    AddSigned,
    SubSigned,
    MulSigned,
    DivSigned,
    ModSigned,
    Floating(FloatingOperation),
    TextConcat,
    RoundDecimal,
    TruncateDecimal,
    NullIf(Comparison),
    Numeric(sql_types::postgres::routines::Arithmetic),
    Compare(Comparison),
    CompareText(Comparison, TextCollation),
}

pub use sql_types::postgres::Comparison;

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub enum FloatingOperation {
    Add,
    Sub,
    Mul,
    Div,
}

impl FloatingOperation {
    pub fn sql_operator(self) -> char {
        match self {
            Self::Add => '+',
            Self::Sub => '-',
            Self::Mul => '*',
            Self::Div => '/',
        }
    }

    fn apply(
        self,
        left: ScalarValueView<'_>,
        right: ScalarValueView<'_>,
    ) -> Result<ScalarValue, Error> {
        let (single_precision, left_bits, right_bits) = match (left, right) {
            (
                ScalarValueView::Float32 { value: left, .. },
                ScalarValueView::Float32 { value: right, .. },
            ) => {
                let value = match self {
                    Self::Add => left + right,
                    Self::Sub => left - right,
                    Self::Mul => left * right,
                    Self::Div => left / right,
                };
                if !value.is_infinite() {
                    return Ok(ScalarValue::float(value));
                }
                (true, f64::from(left).to_bits(), f64::from(right).to_bits())
            }
            (
                ScalarValueView::Float64 { value: left, .. },
                ScalarValueView::Float64 { value: right, .. },
            ) => {
                let value = match self {
                    Self::Add => left + right,
                    Self::Sub => left - right,
                    Self::Mul => left * right,
                    Self::Div if right == 0.0 => return Err(Error::DivisionByZero),
                    Self::Div => left / right,
                };
                if !value.is_infinite() {
                    return Ok(ScalarValue::double(value));
                }
                (false, left.to_bits(), right.to_bits())
            }
            _ => return Err(Error::TypeMismatch),
        };
        Err(Error::FloatingOverflow { operation: self, single_precision, left_bits, right_bits })
    }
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

impl BinaryOp {
    fn skips_null_right(&self) -> bool {
        match self {
            Self::Compare(op) | Self::CompareText(op, _) => {
                *op != Comparison::NullSafeEq
            }
            _ => false,
        }
    }

    fn compare(&self, left: ScalarValueView<'_>, right: ScalarValueView<'_>) -> Result<ScalarValue, Error> {
        let operator = match *self {
            Self::Compare(operator) | Self::CompareText(operator, _) => operator,
            _ => return Err(Error::TypeMismatch),
        };
        if left.is_null() || right.is_null() {
            return Ok(if operator == Comparison::NullSafeEq {
                Truth::from(left.is_null() && right.is_null()).into()
            } else {
                Truth::Unknown.into()
            });
        }
        let order = match *self {
            Self::CompareText(_, collation) => {
                compare_with_collation(left, right, Some(collation))?
            }
            _ => left.compare(right)?,
        };
        Ok(Truth::from(operator.test(order)).into())
    }

    fn apply(&self, left: EvalValue<'_>, right: EvalValue<'_>) -> Result<ScalarValue, Error> {
        use BinaryOp::*;

        let left_view = left.view()?;
        let right = right.view()?;
        match *self {
            Compare(_) | CompareText(..) => self.compare(left_view, right),
            NullIf(op) => match Compare(op).compare(left_view, right)?.truth()? {
                Truth::True => Ok(ScalarValue::NULL),
                _ => Ok(left.into_owned()),
            },
            _ if left_view.is_null() || right.is_null() => Ok(ScalarValue::NULL),
            TextConcat => {
                let (
                    ScalarValueView::Text { bytes: left, .. },
                    ScalarValueView::Text { bytes: right, .. },
                ) = (left_view, right) else {
                    return Err(Error::TypeMismatch);
                };
                if left.len().saturating_add(right.len()) > i32::MAX as usize {
                    return Err(Error::StringTooLong);
                }
                ScalarValue::text([left, right].concat().into(), TextCollation::C)
                    .map_err(|_| Error::TypeMismatch)
            }
            RoundDecimal | TruncateDecimal => {
                use sql_types::postgres::routines::Implementation;
                let op = if matches!(self, RoundDecimal) { Implementation::Round } else { Implementation::Trunc };
                let (ScalarValueView::Decimal { value: n, .. }, ScalarValueView::Signed { value: places, .. }) = (left_view, right) else {
                    return Err(Error::TypeMismatch);
                };
                postgres::quantize(op, n, places)
            }
            Floating(operation) => operation.apply(left_view, right),
            Numeric(operation) => postgres::numeric(operation, left_view, right),
            AddSigned | SubSigned | MulSigned | DivSigned | ModSigned => {
                let (
                    ScalarValueView::Signed { value: left, .. },
                    ScalarValueView::Signed { value: right, .. },
                ) = (left_view, right)
                else {
                    return Err(Error::TypeMismatch);
                };
                let operation = match self {
                    AddSigned => IntegerOperation::Add,
                    SubSigned => IntegerOperation::Sub,
                    MulSigned => IntegerOperation::Mul,
                    DivSigned | ModSigned if right == 0 => return Err(Error::DivisionByZero),
                    DivSigned => IntegerOperation::Div,
                    ModSigned => IntegerOperation::Mod,
                    _ => unreachable!(),
                };
                operation
                    .checked_signed(left, right)
                    .map(ScalarValue::bigint)
                    .ok_or(Error::Overflow { operation, left, right })
            }
        }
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

#[derive(Clone, Copy, Debug)]
pub struct CaseSelector<T> {
    pub input: T,
    pub collation: Option<TextCollation>,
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
    Binary(BinaryOp, T, T),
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
        operators: [Comparison; 2],
        input: T,
        lower: T,
        upper: T,
        collations: [Option<TextCollation>; 2],
        negated: bool,
    },
    In {
        operator: Comparison,
        input: T,
        members: Vec<T>,
        collation: Option<TextCollation>,
        /// NOT IN uses <> ALL, IN uses = ANY.
        all: bool,
    },
    FirstNonNull {
        inputs: Vec<T>,
        text_type: Option<TextCollation>,
    },
    Unary {
        input: T,
        function: sql_types::postgres::routines::Implementation,
        source: Oid,
        result: SqlType,
    },
    /// COLLATE preserves the source type and typmod, changing only its collation.
    Collate { input: T, target: SqlType },
    /// CHARSET/COLLATION evaluate the input, then return its bound type's name (also for NULL).
    CollationLabel {
        input: T,
        label: ScalarValue,
    },
    AssignFloating {
        input: T,
        target: SqlType,
        overflow: OverflowPolicy,
    },
    Substring {
        input: T,
        position: T,
        length: Option<T>,
    },
    SessionCall { function: SessionFunction, inputs: Vec<T> },
    /// PostgreSQL concat(any, ...), distinct from strict text concatenation.
    ConcatValues(Vec<T>),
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
            Self::Binary(op, left, right) => PhysicalExprKind::Binary(op, map(left)?, map(right)?),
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
                collations,
                negated,
            } => PhysicalExprKind::Between {
                operators,
                input: map(input)?,
                lower: map(lower)?,
                upper: map(upper)?,
                collations,
                negated,
            },
            Self::In {
                operator,
                input,
                members,
                collation,
                all,
            } => PhysicalExprKind::In {
                operator,
                input: map(input)?,
                members: members.into_iter().map(&mut map).collect::<Result<_, _>>()?,
                collation,
                all,
            },
            Self::FirstNonNull { inputs, text_type } => PhysicalExprKind::FirstNonNull {
                inputs: inputs.into_iter().map(&mut map).collect::<Result<_, _>>()?,
                text_type,
            },
            Self::Unary { input, function, source, result } => PhysicalExprKind::Unary {
                input: map(input)?, function, source, result,
            },
            Self::Collate { input, target } => PhysicalExprKind::Collate { input: map(input)?, target },
            Self::CollationLabel { input, label } => PhysicalExprKind::CollationLabel { input: map(input)?, label },
            Self::AssignFloating { input, target, overflow } => PhysicalExprKind::AssignFloating {
                input: map(input)?,
                target,
                overflow,
            },
            Self::Substring { input, position, length } => PhysicalExprKind::Substring {
                input: map(input)?,
                position: map(position)?,
                length: length.map(&mut map).transpose()?,
            },
            Self::SessionCall { function, inputs } => PhysicalExprKind::SessionCall {
                function,
                inputs: inputs.into_iter().map(&mut map).collect::<Result<_, _>>()?,
            },
            Self::ConcatValues(inputs) => PhysicalExprKind::ConcatValues(
                inputs.into_iter().map(&mut map).collect::<Result<_, _>>()?,
            ),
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
                selector: selector.map(|selector| Ok(CaseSelector { input: map(selector.input)?, collation: selector.collation })).transpose()?,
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
            Self::Binary(_, left, right) => {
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
            | Self::CollationLabel { input: value, .. }
            | Self::ToBinary(value) => {
                visit(value);
            }
            Self::IsTruth { input, .. }
            | Self::Unary { input, .. }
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
            | Self::SessionCall { inputs, .. }
            | Self::ConcatValues(inputs) => {
                inputs.iter().for_each(&mut visit);
            }
            Self::Substring { input, position, length } => {
                visit(input);
                visit(position);
                length.iter().for_each(&mut visit);
            }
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

    pub fn evaluate(&self, inputs: &[ScalarValue]) -> Result<ScalarValue, Error> {
        self.evaluate_with_context(inputs, EvalContext::default())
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
        self.evaluate_row_with_parameters(row, &[], EvalContext::default())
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
            PhysicalExprKind::Binary(
                op @ (BinaryOp::Compare(_) | BinaryOp::CompareText(..)),
                left,
                right,
            ) => {
                let left = operand(left)?;
                let left = left.view()?;
                if left.is_null() && op.skips_null_right() {
                    return Ok(Truth::Unknown.into());
                }
                op.compare(left, operand(right)?.view()?)
            }
            PhysicalExprKind::Binary(op, left, right) => {
                if matches!(op, BinaryOp::TextConcat) {
                    context.control.check().map_err(Error::Interrupted)?;
                }
                op.apply(operand(left)?, operand(right)?)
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
                collations,
                negated,
            } => {
                let value = operand(input)?;
                let value = value.view()?;
                if value.is_null() {
                    return Ok(Truth::Unknown.into());
                }
                // Both bounds are evaluated for a non-NULL value.
                let lower = operand(lower)?;
                let lower = lower.view()?;
                let upper = operand(upper)?;
                let upper = upper.view()?;
                let result = if (!lower.is_null()
                    && !operators[0].test(compare_with_collation(value, lower, collations[0])?))
                    || (!upper.is_null()
                        && !operators[1].test(compare_with_collation(value, upper, collations[1])?))
                {
                    Truth::False
                } else if lower.is_null() || upper.is_null() {
                    Truth::Unknown
                } else {
                    Truth::True
                };
                Ok(if *negated { result.negated() } else { result }.into())
            }
            PhysicalExprKind::In {
                operator,
                input,
                members,
                collation,
                all,
            } => {
                let value = operand(input)?;
                let value = value.view()?;
                if value.is_null() {
                    return Ok(Truth::Unknown.into());
                }
                let mut contains_null = false;
                for (index, id) in members.iter().enumerate() {
                    context.check_iteration(index)?;
                    let member = operand(id)?;
                    let member = member.view()?;
                    if member.is_null() {
                        contains_null = true;
                    } else {
                        let ordering = compare_choice(value, member, *collation)?;
                        let matched = operator.test(ordering);
                        if matched != *all {
                            return Ok(Truth::from(matched).into());
                        }
                    }
                }
                Ok(if contains_null { Truth::Unknown } else { Truth::from(*all) }.into())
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
            PhysicalExprKind::Unary { input, function, source, result } => {
                postgres::unary(context, *function, *source, result, child(input)?, input.result_type())
            }
            PhysicalExprKind::Collate { input, target } => {
                let value = child(input)?;
                if !value.is_null() && input.result_type().text_collation() != target.text_collation() {
                    return Err(Error::TypeMismatch);
                }
                value.validate_type(target)?;
                Ok(value)
            }
            PhysicalExprKind::CollationLabel { input, label } => {
                operand(input)?;
                Ok(label.clone())
            }
            PhysicalExprKind::AssignFloating {
                input,
                target,
                overflow,
            } => assign_floating(operand(input)?.view()?, target, *overflow),
            PhysicalExprKind::Substring { input, position, length } => {
                let input = operand(input)?;
                let position = child(position)?;
                let length = length.as_ref().map(child).transpose()?.unwrap_or(ScalarValue::bigint(i64::MAX));
                let input = input.view()?;
                if input.is_null() || position.is_null() || length.is_null() {
                    return Ok(ScalarValue::NULL);
                }
                let (Some(position), Some(length)) = (position.as_i64()?, length.as_i64()?) else {
                    return Err(Error::TypeMismatch);
                };
                if length < 0 {
                    return Err(Error::NegativeSubstringLength);
                }
                let ScalarValueView::Text { bytes, collation, .. } = input else {
                    return Err(Error::TypeMismatch);
                };
                // PostgreSQL clips the original interval to the first character.
                let start = position.max(1);
                let end = position.saturating_add(length);
                let unit = charset::substring::Unit::Characters(collation.charset());
                let range = unit.range(bytes, start, end.saturating_sub(start))
                    .map_err(|_| Error::TypeMismatch)?;
                ScalarValue::text(Arc::from(&bytes[range]), TextCollation::C)
                    .map_err(|_| Error::TypeMismatch)
            }
            PhysicalExprKind::SessionCall { function, inputs } => {
                let session = context.session.ok_or(Error::InvalidProgram)?;
                let arguments = inputs.iter().map(child).collect::<Result<Vec<_>, _>>()?;
                session.call(*function, &arguments)
            }
            PhysicalExprKind::ConcatValues(inputs) => {
                let mut result = String::new();
                for (index, input) in inputs.iter().enumerate() {
                    context.check_iteration(index)?;
                    postgres::append_output(context, &mut result, operand(input)?.view()?, input.result_type().oid())?;
                    if result.len() > i32::MAX as usize {
                        return Err(Error::StringTooLong);
                    }
                }
                Ok(postgres::text(result))
            }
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
                        use sql_types::postgres::routines::Implementation;
                        return postgres::unary(context, Implementation::Convert, Oid::TEXT, target, value, input.result_type());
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
                let selector = selector.as_ref().map(|selector| {
                    operand(&selector.input).map(|value| (value, selector.collation))
                }).transpose()?;
                let selector = selector.as_ref().map(|(value, collation)| {
                    value.view().map(|view| (view, *collation))
                }).transpose()?;
                let mut selected = otherwise.as_ref();
                let candidates = if selector.is_some_and(|(value, _)| value.is_null()) {
                    &[][..]
                } else {
                    arms.as_slice()
                };
                for (index, (condition, value)) in candidates.iter().enumerate() {
                    context.check_iteration(index)?;
                    let condition = operand(condition)?;
                    let condition = condition.view()?;
                    let matches = match selector {
                        None => condition.truth()? == Truth::True,
                        Some(_) if condition.is_null() => false,
                        Some((selector, collation)) => compare_choice(selector, condition, collation)?.is_eq(),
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
