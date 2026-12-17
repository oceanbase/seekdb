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

mod postgres;
pub mod record;
pub use postgres::{assign_array, diagnostic_value, input as postgres_input, render as postgres_text, text_array};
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

use sql_types::postgres::routines::SessionFunction;

/// Only the runtime implementation sees the session. Plans retain no session references.
pub trait SessionFunctions {
    fn call_set(
        &self,
        _function: SessionFunction,
        _arguments: &[ScalarValue],
    ) -> Result<Box<dyn Iterator<Item = Vec<ScalarValue>>>, Error> {
        Err(Error::InvalidProgram)
    }
    fn call(&self, function: SessionFunction, arguments: &[ScalarValue]) -> Result<ScalarValue, Error>;
}

/// The session semantics used by every scalar expression in one execution.
#[derive(Clone, Copy, Default)]
pub struct EvalContext<'a> {
    pub serial_sequence: Option<&'a dyn Fn(&str, &str) -> Result<ScalarValue, Error>>,
    pub next_value: Option<&'a dyn Fn(sql_types::postgres::Oid) -> Result<i64, Error>>,
    pub relation_reference: Option<&'a dyn Fn(&ScalarValue) -> Result<ScalarValue, Error>>,
    pub view_definition: Option<&'a dyn Fn(&ScalarValue, bool) -> Result<ScalarValue, Error>>,
    pub outer: Option<&'a [ScalarValue]>,
    pub functions: Option<&'a dyn SessionFunctions>,
    pub time_zone: Option<&'a dyn values::TimestampTimeZone>,
    /// Statement start in UTC microseconds since the Unix epoch.
    pub statement_timestamp: Option<i64>,
    pub warning: Option<&'a dyn Fn(Warning<'_>)>,
    pub notice: Option<&'a dyn Fn(String)>,
    pub division_by_zero_is_error: bool,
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

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum Error {
    Function(Box<sql_error::Diagnostic>),
    InvalidProgram,
    ProgramLimit,
    MissingInput,
    InvalidRow,
    TypeMismatch,
    InvalidText,
    UndefinedRelation,
    InvalidIntegerText,
    InvalidIntegerLiteral(IntegerWidth, String),
    InvalidRandomBounds,
    InvalidTemporal,
    TemporalFieldOverflow,
    Assignment(AssignmentDiagnostic),
    SpillMemory,
    SpillLimit,
    SpillIo(std::io::ErrorKind),
    Overflow { operation: IntegerOperation, left: i64, right: i64 },
    FloatingOverflow { operation: FloatingOperation, single_precision: bool, left_bits: u64, right_bits: u64 },
    DivisionByZero,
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
    SignedOutOfRange { width: IntegerWidth, value: i128 },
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

pub fn cast_integer(
    target: IntegerWidth,
    value: ScalarValueView<'_>,
    overflow: OverflowPolicy,
) -> Result<ScalarValue, Error> {
    SqlType::integer(target).ok_or(Error::TypeMismatch)?;
    match value {
        ScalarValueView::Null(_) => Ok(ScalarValue::NULL),
        ScalarValueView::Text { bytes, .. } => {
            let input = std::str::from_utf8(bytes).map_err(|_| Error::InvalidIntegerText)?;let text=input.trim_ascii();
            let value = text.parse::<i128>().map_err(|e| match e.kind() {
                std::num::IntErrorKind::PosOverflow | std::num::IntErrorKind::NegOverflow => Error::IntegerDomainOutOfRange,
                _ => Error::InvalidIntegerLiteral(target, input.into()),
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
        return Err(Error::SignedOutOfRange { width: target, value });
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
pub enum DivisionByZero {
    Null,
    Error,
    Statement,
}

impl DivisionByZero {
    fn result(self) -> Result<ScalarValue, Error> {
        match self {
            Self::Null | Self::Statement => Ok(ScalarValue::NULL),
            Self::Error => Err(Error::DivisionByZero),
        }
    }
}

#[derive(Clone, Debug, Eq, Hash, PartialEq)]
pub enum BinaryOp {
    RandomInteger,
    LikePattern,
    ArrayElement(sql_types::Oid),
    ArrayConcat(sql_types::Oid),
    ArrayRemove(sql_types::Oid),
    ArrayPredicate(sql_types::Oid, sql_types::postgres::routines::ArrayPredicate),
    ArrayMember(sql_types::Oid),
    FormatInteger,
    ArrayToString(sql_types::Oid),
    ArrayUpper(sql_types::Oid),
    ArrayLength(sql_types::Oid),
    AddSigned,
    SubSigned,
    MulSigned,
    DivSigned(DivisionByZero),
    ModSigned(DivisionByZero),
    BitAndSigned,
    BitOrSigned,
    Floating(FloatingOperation, DivisionByZero),
    RoundDecimal,
    TruncateDecimal,
    NullIf(Comparison),
    Numeric(sql_types::postgres::routines::Arithmetic),
    Decimal(DecimalOp, SqlType),
    Compare(Comparison),
    CompareText(Comparison, TextCollation),
}

pub use sql_types::postgres::Comparison;

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub enum DecimalOp {
    Add,
    Sub,
    Mul,
    Div(DivisionByZero),
    DivTruncate(DivisionByZero),
}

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
        zero: DivisionByZero,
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
                    Self::Div if right == 0.0 => {
                        return match zero {
                            DivisionByZero::Null | DivisionByZero::Statement => Ok(ScalarValue::NULL),
                            DivisionByZero::Error => Err(Error::DivisionByZero),
                        };
                    }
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
            ArrayConcat(_) | ArrayRemove(_) | ArrayMember(_) | ArrayPredicate(..) | ArrayElement(_) | ArrayToString(_) | ArrayUpper(_) | ArrayLength(_) | RandomInteger | FormatInteger | LikePattern => {
                let (left,right)=(left.into_owned(),right.into_owned());
                return match *self {
                    ArrayConcat(_) if left.is_null()=>Ok(right),
                    ArrayConcat(_) if right.is_null()=>Ok(left),
                    ArrayMember(_) | ArrayRemove(_) if !left.is_null()=>postgres::array(self.clone(),&left,&right),
                    _ if left.is_null() || right.is_null()=>Ok(ScalarValue::NULL),
                    RandomInteger=>match (left.as_i64()?,right.as_i64()?) {
                        (Some(min),Some(max)) if min<=max=>Ok(ScalarValue::bigint(fastrand::i64(min..=max))),
                        _=>Err(Error::InvalidRandomBounds),
                    },
                    LikePattern=>postgres::like_pattern(&left,&right),
                    FormatInteger=>postgres::format_integer(&left,&right),
                    _=>postgres::array(self.clone(),&left,&right)
                }
            }
            Compare(_) | CompareText(..) => self.compare(left_view, right),
            NullIf(op) => match Compare(op).compare(left_view, right)?.truth()? {
                Truth::True => Ok(ScalarValue::NULL),
                _ => Ok(left.into_owned()),
            },
            _ if left_view.is_null() || right.is_null() => Ok(ScalarValue::NULL),
            RoundDecimal | TruncateDecimal => {
                use sql_types::postgres::routines::Implementation;
                let op = if matches!(self, RoundDecimal) { Implementation::Round } else { Implementation::Trunc };
                let (ScalarValueView::Decimal { value: n, .. }, ScalarValueView::Signed { value: places, .. }) = (left_view, right) else {
                    return Err(Error::TypeMismatch);
                };
                postgres::quantize(op, n, places)
            }
            Floating(operation, zero) => operation.apply(left_view, right, zero),
            Numeric(operation) => postgres::numeric(operation, left_view, right),
            Decimal(operation, ref result_type) => {
                let left = decimal_operand(left_view)?;
                let right = decimal_operand(right)?;
                let result = match operation {
                    DecimalOp::Add => left.add(&right, result_type),
                    DecimalOp::Sub => left.sub(&right, result_type),
                    DecimalOp::Mul => left.mul(&right, result_type),
                    DecimalOp::Div(zero) | DecimalOp::DivTruncate(zero) if right.is_zero() => {
                        return zero.result();
                    }
                    DecimalOp::Div(_) => left.div(&right, result_type),
                    DecimalOp::DivTruncate(_) => left.div_truncate(&right, result_type),
                };
                match result {
                    Ok(value) => Ok(ScalarValue::decimal_with_type(result_type, value)?),
                    Err(DecimalError::DivisionByZero) => Err(Error::DivisionByZero),
                    Err(error) => Err(Error::Decimal(error)),
                }
            }
            AddSigned | SubSigned | MulSigned | DivSigned(_) | ModSigned(_) | BitAndSigned | BitOrSigned => {
                let (
                    ScalarValueView::Signed { value: left, .. },
                    ScalarValueView::Signed { value: right, .. },
                ) = (left_view, right)
                else {
                    return Err(Error::TypeMismatch);
                };
                let operation = match self {
                    BitAndSigned => return Ok(ScalarValue::bigint(left & right)),
                    BitOrSigned => return Ok(ScalarValue::bigint(left | right)),
                    AddSigned => IntegerOperation::Add,
                    SubSigned => IntegerOperation::Sub,
                    MulSigned => IntegerOperation::Mul,
                    DivSigned(policy) | ModSigned(policy) if right == 0 => {
                        return policy.result();
                    }
                    DivSigned(_) => IntegerOperation::Div,
                    ModSigned(_) => IntegerOperation::Mod,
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

fn numeric_function(value: ScalarValueView<'_>, result: &SqlType, places: Option<i64>) -> Result<ScalarValue, Error> {
    let rounded = |magnitude: u64| -> Result<u64, Error> {
        let places = places.unwrap_or(0);
        if places >= 0 {
            return Ok(magnitude);
        }
        if places <= -20 {
            return Ok(0);
        }
        let unit = 10_u64.pow(places.unsigned_abs() as u32);
        let base = magnitude - magnitude % unit;
        if magnitude % unit >= unit / 2 {
            base.checked_add(unit).ok_or(Error::NumericFunctionOverflow)
        } else {
            Ok(base)
        }
    };
    if value.is_null() {
        return Ok(ScalarValue::NULL);
    }
    match (result.oid(), value) {
        (Oid::INT2 | Oid::INT4 | Oid::INT8, ScalarValueView::Signed { value, .. }) => {
            let magnitude = i128::from(rounded(value.unsigned_abs())?);
            let value = if places.is_some() && value < 0 {
                -magnitude
            } else {
                magnitude
            };
            let width = result.integer_width().ok_or(Error::TypeMismatch)?;
            exact_to_integer(width, value, OverflowPolicy::Error)
                .map_err(|_| Error::NumericFunctionOverflow)
        }
        (Oid::NUMERIC, ScalarValueView::Decimal { value, .. }) => {
            let result_type = result;
            let result = match places {
                Some(places) => value.round(places, result_type),
                None => value.absolute(result_type),
            };
            let result = result.map_err(|error| match error {
                DecimalError::OutOfRange => Error::NumericFunctionOverflow,
                other => Error::Decimal(other),
            })?;
            Ok(ScalarValue::decimal_with_type(result_type, result)?)
        }
        _ => Err(Error::TypeMismatch),
    }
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
/// must be interpreted using the requested one, including for CONVERT.
fn to_text(
    value: ScalarValue,
    source_type: &SqlType,
    target: TextCollation,
    explicit: bool,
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
        Err(EncodingError::InvalidInput { valid_up_to }) if explicit => {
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

#[derive(Clone, Debug)]
pub struct FunctionNotice {
    pub parts: Vec<String>,
    pub arguments: Vec<(usize, sql_types::Oid)>,
}

impl FunctionNotice {
    pub fn render(&self, inputs: &[ScalarValue]) -> Result<String, Error> {
        let mut text = self.parts[0].clone();
        for ((i, ty), suffix) in self.arguments.iter().zip(&self.parts[1..]) {
            let value = inputs.get(*i).ok_or(Error::MissingInput)?;
            if value.is_null() {
                text.push_str("<NULL>");
            } else {
                text.push_str(&diagnostic_value(value, *ty)?);
            }
            text.push_str(suffix);
        }
        Ok(text)
    }
}

/// Position in the input row of a physical operator.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct InputSlot(pub usize);

#[derive(Clone, Copy, Debug)]
pub enum PatternMode {
    Single,
    Any,
    All,
}

#[derive(Clone, Debug)]
pub enum PhysicalExprKind<T = Arc<PhysicalExpr>> {
    Input(InputSlot),
    Parameter {
        slot: usize,
    },
    Random,
    Regex {
        input: T,
        pattern: T,
        insensitive: bool,
        negate: bool,
        mode: PatternMode,
        cache: std::sync::OnceLock<regex::Regex>,
    },
    /// The body has its own input slots and projection scope. Only the
    /// arguments are children in the caller's expression tree.
    SqlCall {
        arguments: Vec<T>, body: Arc<PhysicalExpr>, returns_set: bool,
        strict: bool, notices: Vec<FunctionNotice>,
    },
    SessionCall { function: SessionFunction, arguments: Vec<T> },
    StatementTimestamp { utc: bool, precision: sql_types::FractionalSecondsPrecision },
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
    MinMax {
        inputs: Vec<T>,
        greatest: bool,
        collation: Option<TextCollation>,
    },
    FirstNonNull {
        inputs: Vec<T>,
        text_type: Option<TextCollation>,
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
    Record {
        inputs: Vec<T>,
        types: Vec<SqlType>,
    },
    SerialSequence { table: T, column: T },
    ViewDefinition {
        input: T,
        pretty: Option<T>,
    },
    Unary {
        input: T,
        function: sql_types::postgres::routines::Implementation,
        source: Oid,
        result: SqlType,
    },
    Absolute { input: T, result: SqlType },
    /// COLLATE preserves the source type and typmod, changing only its collation.
    Collate { input: T, target: SqlType },
    Round { input: T, places: Option<T>, result: SqlType },
    ByteLength(T),
    CharacterLength(T),
    /// CHARSET/COLLATION evaluate the input, then return its bound type's name (also for NULL).
    CollationLabel {
        input: T,
        label: ScalarValue,
    },
    ToDouble(T),
    ToFloat {
        input: T,
        overflow: OverflowPolicy,
    },
    AssignFloating {
        input: T,
        target: SqlType,
        overflow: OverflowPolicy,
    },
    NegateDouble(T),
    Sqrt(T),
    Substring {
        standard: bool,
        input: T,
        position: T,
        length: Option<T>,
        text_type: Option<TextCollation>,
    },
    Concat {
        inputs: Vec<T>,
        text_type: Option<TextCollation>,
        max_bytes: usize,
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
    ToText {
        input: T,
        target: TextCollation,
    },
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
    TryInteger(T),
    NegateInteger(T),
    IntegerToDecimal(T),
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
            Self::Random => PhysicalExprKind::Random,
            Self::Regex { input, pattern, insensitive, negate, mode, cache } => PhysicalExprKind::Regex {
                input: map(input)?, pattern: map(pattern)?, insensitive, negate, mode, cache,
            },
            Self::SqlCall { arguments, body, returns_set, strict, notices } => PhysicalExprKind::SqlCall {
                arguments: arguments.into_iter().map(&mut map).collect::<Result<_, _>>()?,
                body, returns_set, strict, notices,
            },
            Self::SessionCall { function, arguments } => PhysicalExprKind::SessionCall {
                function, arguments: arguments.into_iter().map(&mut map).collect::<Result<_, _>>()?,
            },
            Self::StatementTimestamp { utc, precision } => PhysicalExprKind::StatementTimestamp { utc, precision },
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
            Self::MinMax { inputs, greatest, collation } => PhysicalExprKind::MinMax {
                inputs: inputs.into_iter().map(&mut map).collect::<Result<_, _>>()?,
                greatest,
                collation,
            },
            Self::FirstNonNull { inputs, text_type } => PhysicalExprKind::FirstNonNull {
                inputs: inputs.into_iter().map(&mut map).collect::<Result<_, _>>()?,
                text_type,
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
            Self::Record { inputs, types } => PhysicalExprKind::Record {
                inputs: inputs.into_iter().map(&mut map).collect::<Result<_, _>>()?,
                types,
            },
            Self::SerialSequence { table, column } => PhysicalExprKind::SerialSequence {
                table: map(table)?, column: map(column)?,
            },
            Self::ViewDefinition { input, pretty } => PhysicalExprKind::ViewDefinition {
                input: map(input)?,
                pretty: pretty.map(&mut map).transpose()?,
            },
            Self::Unary { input, function, source, result } => PhysicalExprKind::Unary {
                input: map(input)?, function, source, result,
            },
            Self::Absolute { input, result } => PhysicalExprKind::Absolute { input: map(input)?, result },
            Self::Collate { input, target } => PhysicalExprKind::Collate { input: map(input)?, target },
            Self::Round { input, places, result } => PhysicalExprKind::Round {
                input: map(input)?,
                places: places.map(&mut map).transpose()?,
                result,
            },
            Self::CollationLabel { input, label } => PhysicalExprKind::CollationLabel { input: map(input)?, label },
            Self::ByteLength(value) => PhysicalExprKind::ByteLength(map(value)?),
            Self::CharacterLength(value) => PhysicalExprKind::CharacterLength(map(value)?),
            Self::ToDouble(value) => PhysicalExprKind::ToDouble(map(value)?),
            Self::ToFloat { input, overflow } => PhysicalExprKind::ToFloat { input: map(input)?, overflow },
            Self::AssignFloating { input, target, overflow } => PhysicalExprKind::AssignFloating {
                input: map(input)?,
                target,
                overflow,
            },
            Self::NegateDouble(value) => PhysicalExprKind::NegateDouble(map(value)?),
            Self::Sqrt(value) => PhysicalExprKind::Sqrt(map(value)?),
            Self::Substring { input, position, length, text_type, standard } => PhysicalExprKind::Substring {
                input: map(input)?,
                position: map(position)?,
                length: length.map(&mut map).transpose()?,
                text_type,
                standard,
            },
            Self::Concat { inputs, text_type, max_bytes } => PhysicalExprKind::Concat {
                inputs: inputs.into_iter().map(&mut map).collect::<Result<_, _>>()?,
                text_type,
                max_bytes,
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
            Self::ToText { input, target } => PhysicalExprKind::ToText { input: map(input)?, target },
            Self::ConvertCharset { input, target } => PhysicalExprKind::ConvertCharset { input: map(input)?, target },
            Self::CastInteger { input, target, overflow } => PhysicalExprKind::CastInteger {
                input: map(input)?,
                target,
                overflow,
            },
            Self::AssignSqlValue { input, target } => PhysicalExprKind::AssignSqlValue {
                input: map(input)?, target,
            },
            Self::TryInteger(value) => PhysicalExprKind::TryInteger(map(value)?),
            Self::NegateInteger(value) => PhysicalExprKind::NegateInteger(map(value)?),
            Self::IntegerToDecimal(value) => PhysicalExprKind::IntegerToDecimal(map(value)?),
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
            | Self::Random
            | Self::StatementTimestamp { .. }
            | Self::Constant(_) => {}
            Self::Regex { input: left, pattern: right, .. } | Self::Binary(_, left, right) => {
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
            | Self::CollationLabel { input: value, .. }
            | Self::ByteLength(value)
            | Self::CharacterLength(value)
            | Self::ToDouble(value)
            | Self::NegateDouble(value)
            | Self::Sqrt(value)
            | Self::ToBinary(value)
            | Self::TryInteger(value)
            | Self::NegateInteger(value)
            | Self::IntegerToDecimal(value) => {
                visit(value);
            }
            Self::IsTruth { input, .. }
            | Self::Field { input, .. }
            | Self::Unary { input, .. }
            | Self::Absolute { input, .. }
            | Self::Collate { input, .. }
            | Self::ToFloat { input, .. }
            | Self::AssignFloating { input, .. }
            | Self::AssignCharacter { input, .. }
            | Self::AssignText { input, .. }
            | Self::AssignBinary { input, .. }
            | Self::ToText { input, .. }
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
            | Self::FirstNonNull { inputs, .. }
            | Self::Array { inputs, .. }
            | Self::Record { inputs, .. }
            | Self::Concat { inputs, .. } => {
                inputs.iter().for_each(&mut visit);
            }
            Self::SerialSequence { table, column } => {
                visit(table);
                visit(column);
            }
            Self::ViewDefinition {
                input,
                pretty: places,
            }
            | Self::Round { input, places, .. } => {
                visit(input);
                places.iter().for_each(&mut visit);
            }
            Self::Substring { input, position, length, .. } => {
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
        if let PhysicalExprKind::SqlCall { body, notices, .. } = &self.kind {
            bytes += body.retained_bytes() + notices.capacity() * size_of::<FunctionNotice>();
            for n in notices {
                bytes += n.parts.capacity() * size_of::<String>() + n.parts.iter().map(String::capacity).sum::<usize>();
                bytes += n.arguments.capacity() * size_of::<(usize, sql_types::Oid)>();
            }
        }
        self.kind.visit_children(|child| bytes += size_of::<Arc<Self>>() + child.retained_bytes());
        bytes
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

    pub fn evaluate_set(
        &self,
        parameters: &[ScalarValue],
        context: EvalContext<'_>,
    ) -> Result<Box<dyn Iterator<Item = Vec<ScalarValue>>>, Error> {
        if !matches!(self.kind(), PhysicalExprKind::SessionCall { function, .. }
            if function.returns_set() || !function.output_fields().is_empty()) {
            // A scalar function in FROM, like a one-expression SQL function,
            // produces one row even when the expression evaluates to NULL.
            let value = self.evaluate_with_values(context.outer.unwrap_or_default(), parameters, context)?;
            return Ok(Box::new(std::iter::once(vec![value])));
        }
        let PhysicalExprKind::SessionCall { function, arguments } = self.kind() else {
            return Err(Error::InvalidProgram);
        };
        let args = arguments
            .iter()
            .map(|a| a.evaluate_with_values(context.outer.unwrap_or_default(), parameters, context))
            .collect::<Result<Vec<_>, _>>()?;
        if function.strict() && args.iter().any(ScalarValue::is_null) {
            if function.returns_set() {
                return Ok(Box::new(std::iter::empty()));
            }
            let row = vec![ScalarValue::NULL; function.output_fields().len()];
            return Ok(Box::new(std::iter::once(row)));
        }
        context.functions.ok_or(Error::MissingInput)?.call_set(*function, &args)
    }

    pub fn evaluate_without_row(
        &self,
        parameters: &[ScalarValue],
        context: EvalContext<'_>,
    ) -> Result<ScalarValue, Error> {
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
            PhysicalExprKind::Regex { input, pattern, insensitive, negate, mode, cache } => {
                let (input, pattern) = (child(input)?, child(pattern)?);
                let Some(bytes) = pattern.as_bytes()? else { return Ok(ScalarValue::NULL) };
                let pattern = std::str::from_utf8(bytes).map_err(|_| Error::InvalidText)?;
                let input = input.as_bytes()?.map(std::str::from_utf8).transpose().map_err(|_| Error::InvalidText)?;
                let test = |input: &str, pattern: &str| -> Result<bool, Error> {
                    // Bound memory to one cached pattern per expression, even for dynamic arrays.
                    let compiled;
                    let regex = if let Some(re) = cache.get().filter(|re| re.as_str() == pattern) {
                        re
                    } else {
                        compiled = regex::RegexBuilder::new(pattern).case_insensitive(*insensitive)
                            .dot_matches_new_line(true).build().map_err(|_| Error::Function(Box::new(
                                sql_error::Diagnostic::error(sql_error::SqlState::INVALID_REGULAR_EXPRESSION,
                                    "invalid regular expression")
                            )))?;
                        cache.get_or_init(|| compiled.clone());
                        &compiled
                    };
                    Ok(regex.is_match(input) != *negate)
                };
                let all = match mode {
                    PatternMode::Single => return match input {
                        Some(input) => Ok(ScalarValue::bigint(test(input, pattern)?.into())),
                        None => Ok(ScalarValue::NULL),
                    },
                    PatternMode::Any => false,
                    PatternMode::All => true,
                };
                let array = sql_types::postgres::Array::parse(pattern, Oid::TEXT_ARRAY).ok_or(Error::InvalidText)?;
                let mut result = ScalarValue::bigint(all.into());
                for pattern in array.elements {
                    match (input, pattern) {
                        (Some(input), Some(pattern)) => {
                            if test(input, &pattern)? != all {
                                return Ok(ScalarValue::bigint((!all).into()));
                            }
                        }
                        _ => result = ScalarValue::NULL,
                    }
                }
                Ok(result)
            }
            PhysicalExprKind::SqlCall { arguments, body, strict, notices, .. } => {
                let inputs = arguments.iter().map(child).collect::<Result<Vec<_>, _>>()?;
                if *strict && inputs.iter().any(|v| v.is_null()) {
                    return Ok(ScalarValue::NULL);
                }
                if let Some(emit) = context.notice {
                    for notice in notices {
                        emit(notice.render(&inputs)?);
                    }
                }
                body.evaluate_with_context(&inputs, context)
            }
            PhysicalExprKind::SessionCall { function, arguments } => {
                let functions = context.functions.ok_or(Error::MissingInput)?;
                let values = arguments.iter().map(child).collect::<Result<Vec<_>, _>>()?;
                if function.strict() && values.iter().any(|v| v.is_null()) {
                    return Ok(ScalarValue::NULL);
                }
                functions.call(*function, &values)
            }
            PhysicalExprKind::Random => Ok(ScalarValue::double(fastrand::f64())),
            PhysicalExprKind::StatementTimestamp { utc, precision } => {
                let timestamp = context.statement_timestamp.ok_or(Error::MissingInput)?;
                let offset=if *utc {0} else {context.time_zone.map(|zone|zone.offset_at_utc(timestamp.div_euclid(1_000_000))).transpose()?.unwrap_or(0)};
                let micros=timestamp.checked_add(i64::from(offset)*1_000_000).ok_or(Error::TemporalFieldOverflow)?;
                let unit=10_i64.pow(6-u32::from(precision.digits()));
                Ok(ScalarValue::bigint(micros.div_euclid(unit)*unit))
            }
            PhysicalExprKind::Binary(
                op @ (BinaryOp::Compare(_) | BinaryOp::CompareText(..)),
                left,
                right,
            ) => {
                if let (PhysicalExprKind::Record { inputs: a, .. }, PhysicalExprKind::Record { inputs: b, .. }) =
                    (left.kind(), right.kind())
                {
                    if left.result_type().builtin() == Some(Oid::TEXT) && right.result_type().builtin() == Some(Oid::TEXT) {
                        let (BinaryOp::Compare(operator) | BinaryOp::CompareText(operator, _)) = *op else { unreachable!() };
                        return record::compare(operator, a, b, operand);
                    }
                }
                let left = operand(left)?;
                let left = left.view()?;
                if left.is_null() && op.skips_null_right() {
                    return Ok(Truth::Unknown.into());
                }
                op.compare(left, operand(right)?.view()?)
            }
            PhysicalExprKind::Binary(op, left, right) => {
                let left = operand(left)?;
                let operator = match (op, context.division_by_zero_is_error) {
                    (BinaryOp::DivSigned(DivisionByZero::Statement), true) => {
                        &BinaryOp::DivSigned(DivisionByZero::Error)
                    }
                    (BinaryOp::ModSigned(DivisionByZero::Statement), true) => {
                        &BinaryOp::ModSigned(DivisionByZero::Error)
                    }
                    _ => op,
                };
                operator.apply(left, operand(right)?)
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
                        if compare_choice(value, prior.view()?, *collation)? != prefer {
                            continue;
                        }
                    }
                    best = Some(current);
                }
                Ok(best.map_or(ScalarValue::NULL, EvalValue::into_owned))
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
            PhysicalExprKind::Field { input, slot, ty } => record::field(child(input)?, *slot, ty.clone()),
            PhysicalExprKind::Array { inputs, element } => {
                let elements = inputs.iter().map(|expr| {
                    let value = child(expr)?;
                    (!value.is_null()).then(|| postgres::render(&value, *element)).transpose()
                }).collect::<Result<_, _>>()?;
                Ok(postgres::text(sql_types::postgres::Array { lower: 1, elements }.to_string()))
            }
            PhysicalExprKind::Record { inputs, types } => record::construct(
                inputs.iter().map(child).collect::<Result<Vec<_>, _>>()?,
                types,
            ),
            PhysicalExprKind::SerialSequence { table, column } => {
                let (name,attr)=(child(table)?,child(column)?);
                let (Some(name),Some(attr))=(name.as_bytes()?,attr.as_bytes()?) else {return Ok(ScalarValue::NULL)};
                context.serial_sequence.ok_or(Error::MissingInput)?(
                  std::str::from_utf8(name).map_err(|_|Error::InvalidText)?,
                  std::str::from_utf8(attr).map_err(|_|Error::InvalidText)?)
            }
            PhysicalExprKind::ViewDefinition { input, pretty } => {
                let key = child(input)?;
                if key.is_null() {
                    return Ok(ScalarValue::NULL);
                }
                let pretty = match pretty.as_ref().map(child).transpose()? {
                    None => false,
                    Some(v) => match v.as_i64()? {None=>return Ok(ScalarValue::NULL),Some(v)=>v!=0},
                };
                context.view_definition.ok_or(Error::MissingInput)?(&key, pretty)
            }
            PhysicalExprKind::Unary { input, function, source, result } => {
                postgres::unary(*function, *source, result, child(input)?, input.result_type(),context)
            }
            PhysicalExprKind::Absolute { input, result } => {
                numeric_function(operand(input)?.view()?, result, None)
            }
            PhysicalExprKind::Collate { input, target } => {
                let value = child(input)?;
                if !value.is_null() && input.result_type().text_collation() != target.text_collation() {
                    return Err(Error::TypeMismatch);
                }
                value.validate_type(target)?;
                Ok(value)
            }
            PhysicalExprKind::Round { input, places, result } => {
                let value = operand(input)?;
                let places = places.as_ref().map(operand).transpose()?;
                let places = match places.as_ref().map(EvalValue::view).transpose()? {
                    None => 0,
                    Some(ScalarValueView::Null(_)) => return Ok(ScalarValue::NULL),
                    Some(ScalarValueView::Signed { value: places, .. }) => places,
                    _ => return Err(Error::TypeMismatch),
                };
                numeric_function(value.view()?, result, Some(places))
            }
            PhysicalExprKind::CollationLabel { input, label } => {
                operand(input)?;
                Ok(label.clone())
            }
            PhysicalExprKind::ByteLength(id) | PhysicalExprKind::CharacterLength(id) => {
                let digits = |value: u64| value.checked_ilog10().unwrap_or(0) as usize + 1;
                let length = match operand(id)?.view()? {
                    ScalarValueView::Null(_) => return Ok(ScalarValue::NULL),
                    ScalarValueView::Text { bytes, collation, .. }
                        if matches!(kind, PhysicalExprKind::CharacterLength(_)) =>
                    {
                        let mut count = 0;
                        for width in collation.charset().char_widths(bytes) {
                            if count % 1024 == 0 {
                                context.control.check().map_err(Error::Interrupted)?;
                            }
                            width.map_err(|_| Error::TypeMismatch)?;
                            count += 1;
                        }
                        count
                    }
                    ScalarValueView::Binary { bytes, .. } | ScalarValueView::Text { bytes, .. } => {
                        bytes.len()
                    }
                    ScalarValueView::Signed { value, .. } => {
                        digits(value.unsigned_abs()) + usize::from(value < 0)
                    }
                    ScalarValueView::Decimal { value, .. } => value.to_sql_text().len(),
                    _ => return Err(Error::TypeMismatch),
                };
                Ok(ScalarValue::bigint(i64::try_from(length).map_err(|_| Error::StringTooLong)?))
            }
            PhysicalExprKind::ToDouble(id) => match operand(id)?.view()? {
                ScalarValueView::Null(_) => Ok(ScalarValue::NULL),
                value => Ok(ScalarValue::double(value.to_double()?)),
            },
            PhysicalExprKind::ToFloat { input, overflow } => {
                assign_floating(operand(input)?.view()?, &Oid::FLOAT4.sql_type(), *overflow)
            }
            PhysicalExprKind::AssignFloating {
                input,
                target,
                overflow,
            } => assign_floating(operand(input)?.view()?, target, *overflow),
            PhysicalExprKind::NegateDouble(input) => match operand(input)?.view()? {
                ScalarValueView::Null(_) => Ok(ScalarValue::NULL),
                ScalarValueView::Float64 { value, .. } => Ok(ScalarValue::double(-value)),
                _ => Err(Error::TypeMismatch),
            },
            PhysicalExprKind::Sqrt(id) => match operand(id)?.view()? {
                ScalarValueView::Null(_) => Ok(ScalarValue::NULL),
                ScalarValueView::Float64 { value, .. } if value < 0.0 => Ok(ScalarValue::NULL),
                ScalarValueView::Float64 { value, .. } => Ok(ScalarValue::double(value.sqrt())),
                _ => Err(Error::TypeMismatch),
            },
            PhysicalExprKind::Substring { input, position, length, text_type, standard } => {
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
                let (position, length) = if *standard {
                    if length < 0 {
                        return Err(Error::Function(Box::new(sql_error::Diagnostic::error(
                            sql_error::SqlState::SUBSTRING_ERROR, "negative substring length not allowed",
                        ))));
                    }
                    // SQL counts positions from one. Clip the requested interval
                    // at the first character without moving its right endpoint.
                    (position.max(1), length.saturating_add(position.saturating_sub(1).min(0)))
                } else {
                    (position, length)
                };
                use charset::substring::Unit;
                let (bytes, unit) = match (input, text_type) {
                    (ScalarValueView::Binary { bytes, .. }, None) => (bytes, Unit::Bytes),
                    (ScalarValueView::Text { bytes, collation, .. }, Some(rule))
                        if collation.charset() == rule.charset() =>
                            (bytes, Unit::Characters(collation.charset())),
                    _ => return Err(Error::TypeMismatch),
                };
                let range = unit.range(bytes, position, length).map_err(|_| Error::TypeMismatch)?;
                let result = Arc::from(&bytes[range]);
                match text_type {
                    Some(rule) => ScalarValue::text(result, *rule).map_err(|_| Error::TypeMismatch),
                    None => Ok(ScalarValue::binary(result)),
                }
            }
            PhysicalExprKind::Concat { inputs, text_type, max_bytes } => {
                let mut bytes = Vec::new();
                let mut length = 0_usize;
                let mut null = false;
                for (index, id) in inputs.iter().enumerate() {
                    context.check_iteration(index)?;
                    let value = operand(id)?;
                    let input = match value.view()? {
                        ScalarValueView::Null(_) => {
                            null = true;
                            continue;
                        }
                        ScalarValueView::Binary { bytes: input, .. } if text_type.is_none() => input,
                        ScalarValueView::Text { bytes: input, collation, .. }
                            if text_type.is_some_and(|r| r.charset() == collation.charset()) => input,
                        _ => return Err(Error::TypeMismatch),
                    };
                    length = length.checked_add(input.len()).ok_or(Error::StringTooLong)?;
                    if length <= *max_bytes && !null {
                        bytes.extend_from_slice(input);
                    }
                }
                if length > *max_bytes {
                    Err(Error::StringTooLong)
                } else if null {
                    Ok(ScalarValue::NULL)
                } else if let Some(text_type) = text_type {
                    ScalarValue::text(Arc::from(bytes), *text_type).map_err(|_| Error::TypeMismatch)
                } else {
                    Ok(ScalarValue::binary(Arc::from(bytes)))
                }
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
            PhysicalExprKind::ToText { input, target }
            | PhysicalExprKind::ConvertCharset { input, target } => {
                let explicit = matches!(kind, PhysicalExprKind::ConvertCharset { .. });
                to_text(child(input)?, input.result_type(), *target, explicit, context)
            }
            PhysicalExprKind::CastInteger {
                input,
                target,
                overflow,
            } => cast_integer(*target, operand(input)?.view()?, *overflow),
            PhysicalExprKind::AssignSqlValue { input, target } => {
                assignment::apply(child(input)?, input.result_type(), target, context)
            }
            PhysicalExprKind::TryInteger(input) => match child(input) {
                Err(Error::Overflow { .. } | Error::SignedOutOfRange { .. }) => Ok(ScalarValue::NULL),
                result => result,
            },
            PhysicalExprKind::NegateInteger(input) => match operand(input)?.view()? {
                ScalarValueView::Null(_) => Ok(ScalarValue::NULL),
                ScalarValueView::Signed { value, .. } => value
                    .checked_neg()
                    .map(ScalarValue::bigint)
                    .ok_or(Error::NegationOverflow),
                _ => Err(Error::TypeMismatch),
            },
            PhysicalExprKind::IntegerToDecimal(input) => match operand(input)?.view()? {
                ScalarValueView::Null(_) => Ok(ScalarValue::NULL),
                ScalarValueView::Signed { value, .. } => Ok(ScalarValue::decimal(
                    Decimal::from_integer(i128::from(value)),
                )?),
                _ => Err(Error::TypeMismatch),
            },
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
                        return postgres::unary(Implementation::Convert, Oid::TEXT, target, value, input.result_type(),context);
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
