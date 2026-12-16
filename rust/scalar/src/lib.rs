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

//! Resolved scalar operations shared by stored programs and SQL execution.

use std::cmp::Ordering;
use std::sync::Arc;

mod postgres;
pub mod record;
pub use postgres::{diagnostic_value, input as postgres_input, render as postgres_text, text_array};
mod diagnostic;
mod assignment;
mod diagnostics;
pub use assignment::{AssignmentDiagnostic, AssignmentIssue, AssignmentMode, AssignmentSite};
pub use diagnostics::overflow_details;
use row_data::TemporalInputs;
use sql_types::collation;

mod enumset;
mod control;
pub use control::{ExecControl, ExecutionInterruption};
pub use row_data::{
    CalendarDate, CalendarDateTime, ColumnDesc, DateRepresentation, EnumSetInner, FractionalSecondsMode,
    NullOrder, OverflowPolicy, OwnedRow, Row, RowLayout, Temporal, TimestampTimeZone,
    Truth, Value, ValueRef,
};
pub use sql_decimal::{Decimal, DecimalDisplay, DecimalError};
pub use sql_types::{
    BinaryStringType, BitType, CharacterType, CollationCoercibility, DecimalType, EnumSetId, EnumSetKind, EnumSetType, FloatingDeclarationError,
    FloatingType, FloatingWidth, FractionalSecondsPrecision, IntegerType, IntegerWidth, SqlCollation,
    SqlType, TemporalType, TextCollation, LobKind, TextLobType, TextType,
};

use sql_types::postgres::routines::SessionFunction;

/// Only the runtime implementation sees the session. Plans retain no session references.
pub trait SessionFunctions {
    fn call_set(
        &self,
        _function: SessionFunction,
        _arguments: &[Value],
    ) -> Result<Box<dyn Iterator<Item = Vec<Value>>>, Error> {
        Err(Error::InvalidProgram)
    }
    fn call(&self, function: SessionFunction, arguments: &[Value]) -> Result<Value, Error>;
}

/// The session semantics used by every scalar expression in one execution.
#[derive(Clone, Copy, Default)]
pub struct EvalContext<'a> {
    pub serial_sequence: Option<&'a dyn Fn(&str, &str) -> Result<Value, Error>>,
    pub next_value: Option<&'a dyn Fn(sql_types::postgres::Oid) -> Result<i64, Error>>,
    pub relation_reference: Option<&'a dyn Fn(&Value) -> Result<Value, Error>>,
    pub view_definition: Option<&'a dyn Fn(&Value, bool) -> Result<Value, Error>>,
    pub outer: Option<&'a [Value]>,
    pub functions: Option<&'a dyn SessionFunctions>,
    pub time_zone: Option<&'a dyn TimestampTimeZone>,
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
    InvalidUtf8(&'a [u8]),
    Assignment(AssignmentDiagnostic),
}

impl<'a> EvalContext<'a> {
    pub fn check_iteration(self, index: usize) -> Result<(), Error> {
        if index.is_multiple_of(64) {
            self.control.check().map_err(Error::Interrupted)?;
        }
        Ok(())
    }

    fn temporal(self) -> TemporalInputs<'a> {
        TemporalInputs {
            time_zone: self.time_zone,
            statement_timestamp: self.statement_timestamp,
        }
    }
}

fn compare_with_collation(
    left: ValueRef<'_>,
    right: ValueRef<'_>,
    collation: Option<TextCollation>,
) -> Result<Ordering, Error> {
    match collation {
        None => Ok(left.compare(right)?),
        Some(collation) => match (left, right) {
            (ValueRef::Text(left, _), ValueRef::Text(right, _)) => Ok(collation::compare(collation, left, right)),
            _ => Err(Error::TypeMismatch),
        },
    }
}

fn compare_choice(
    left: ValueRef<'_>,
    right: ValueRef<'_>,
    collation: Option<TextCollation>,
    fixed_scale: Option<u8>,
    zone: Option<&dyn TimestampTimeZone>,
) -> Result<Ordering, Error> {
    if let Some(scale) = fixed_scale {
        return Ok(compare_fixed_double(left, right, scale)?);
    }
    use ValueRef::{Bit, Decimal as DecimalValue, Float32, Float64, Signed, Unsigned};
    Ok(match (left, right) {
        (Float32(_) | Float64(_), _) | (_, Float32(_) | Float64(_)) => {
            ValueRef::Float64(left.to_double()?).compare(ValueRef::Float64(right.to_double()?))?
        }
        (Signed(value), DecimalValue(decimal)) | (DecimalValue(decimal), Signed(value)) => {
            Decimal::from_integer(i128::from(value)).compare(decimal)
        }
        (Unsigned(value) | Bit(value), DecimalValue(decimal))
        | (DecimalValue(decimal), Unsigned(value) | Bit(value)) => {
            Decimal::from_integer(i128::from(value)).compare(decimal)
        }
        (ValueRef::Temporal(left), ValueRef::Temporal(right)) => compare_temporal_in_choice(left, right, zone)?,
        _ => compare_with_collation(left, right, collation)?,
    })
}

fn compare_fixed_double(left: ValueRef<'_>, right: ValueRef<'_>, scale: u8) -> Result<Ordering, Error> {
    const POWERS: [f64; 31] = [
        1e1, 1e2, 1e3, 1e4, 1e5, 1e6, 1e7, 1e8, 1e9, 1e10, 1e11, 1e12, 1e13,
        1e14, 1e15, 1e16, 1e17, 1e18, 1e19, 1e20, 1e21, 1e22, 1e23, 1e24, 1e25,
        1e26, 1e27, 1e28, 1e29, 1e30, 1e31,
    ];
    let tolerance = 5.0 / POWERS.get(usize::from(scale)).ok_or(Error::TypeMismatch)?;
    let left = left.to_double()?;
    let right = right.to_double()?;
    Ok(if (left - right).abs() < tolerance { Ordering::Equal } else { ValueRef::Float64(left).compare(ValueRef::Float64(right))? })
}

fn compare_bound(
    left: ValueRef<'_>,
    bound: ValueRef<'_>,
    collation: Option<TextCollation>,
    fixed_scale: Option<u8>,
) -> Result<Ordering, Error> {
    match fixed_scale {
        Some(scale) => compare_fixed_double(left, bound, scale),
        None => compare_with_collation(left, bound, collation),
    }
}

fn compare_temporal_in_choice(
    left: Temporal,
    right: Temporal,
    zone: Option<&dyn TimestampTimeZone>,
) -> Result<Ordering, Error> {
    // Two distinct UTC instants can have the same local time after a clock change.
    if let Some(ordering) = left.compare(right) {
        return Ok(ordering);
    }
    let dates = match (left, right) {
        (Temporal::CalendarDate(_) | Temporal::CalendarDateTime(_), _)
        | (_, Temporal::CalendarDate(_) | Temporal::CalendarDateTime(_)) => DateRepresentation::Calendar,
        _ => DateRepresentation::Epoch,
    };
    let precision = FractionalSecondsPrecision::new(u64::from(FractionalSecondsPrecision::MAX))
        .expect("maximum fractional precision is valid");
    let as_datetime = |value: Temporal| {
        value.assign(
            TemporalType::DateTime(precision),
            FractionalSecondsMode::Round,
            dates,
            TemporalInputs { time_zone: zone, ..TemporalInputs::default() },
            OverflowPolicy::Error,
        )?.ok_or(Error::InvalidTemporal)
    };
    as_datetime(left)?.compare(as_datetime(right)?).ok_or(Error::TypeMismatch)
}

fn canonical_datetime(
    bytes: &[u8], precision: FractionalSecondsPrecision, mode: FractionalSecondsMode,
) -> Option<Temporal> {
    if matches!(bytes, b"0000-00-00" | b"0000-00-00 00:00:00") {
        return Some(Temporal::DateTime(None));
    }
    Temporal::parse_canonical_literal(bytes, TemporalType::DateTime(precision), DateRepresentation::Epoch, mode)
        .or_else(|| Temporal::parse_canonical_literal(bytes, TemporalType::Date, DateRepresentation::Epoch, mode))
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
    InvalidIntegerLiteral(IntegerType, String),
    InvalidRandomBounds,
    InvalidTemporal,
    TemporalFieldOverflow,
    Assignment(AssignmentDiagnostic),
    SpillMemory,
    SpillLimit,
    SpillIo(std::io::ErrorKind),
    UnexpectedTimeZoneTransition,
    Overflow {
        operation: IntegerOperation,
        left: i64,
        right: i64,
    },
    UnsignedOverflow {
        operation: IntegerOperation,
        left: u64,
        right: u64,
    },
    SignedSubtractOverflow { left: i128, right: i128 },
    MixedIntegerOverflow {
        operation: IntegerOperation,
        signed: i64,
        unsigned: u64,
        signed_left: bool,
    },
    FloatingOverflow {
        operation: FloatingOperation,
        single_precision: bool,
        left_bits: u64,
        right_bits: u64,
    },
    DivisionByZero,
    StringTooLong,
    ValueTooLong,
    DataTruncated,
    SubqueryCardinality,
    Interrupted(ExecutionInterruption),
    NegationOverflow,
    NumericFunctionOverflow,
    BitDivisionOutOfRange,
    FloatOutOfRange,
    IntegerDomainOutOfRange,
    Decimal(DecimalError),
    SignedOutOfRange {
        width: IntegerWidth,
        value: i64,
    },
    UnsignedOutOfRange {
        width: IntegerWidth,
        value: u64,
    },
}

impl From<row_data::Error> for Error {
    fn from(error: row_data::Error) -> Self {
        match error {
            row_data::Error::InvalidRow => Self::InvalidRow,
            row_data::Error::MissingInput => Self::MissingInput,
            row_data::Error::TypeMismatch => Self::TypeMismatch,
            row_data::Error::FloatOutOfRange => Self::FloatOutOfRange,
            row_data::Error::InvalidTemporal => Self::InvalidTemporal,
            row_data::Error::MissingStatementTimestamp => Self::InvalidProgram,
            row_data::Error::UnexpectedTimeZoneTransition => Self::UnexpectedTimeZoneTransition,
        }
    }
}

pub fn cast_integer(target: IntegerType, value: &Value, overflow: OverflowPolicy) -> Result<Value, Error> {
    match value {
        Value::Null => Ok(Value::Null),
        Value::Text(bytes, _) => {
            let input = std::str::from_utf8(bytes).map_err(|_| Error::InvalidIntegerText)?;
            let text = input.trim_ascii();
            let value = text.parse::<i128>().map_err(|e| match e.kind() {
                std::num::IntErrorKind::PosOverflow | std::num::IntErrorKind::NegOverflow => Error::IntegerDomainOutOfRange,
                _ => Error::InvalidIntegerLiteral(target, input.into()),
            })?;
            exact_to_integer(target, value, overflow)
        }
        Value::Signed(value) => exact_to_integer(target, i128::from(*value), overflow),
        Value::Unsigned(value) => exact_to_integer(target, i128::from(*value), overflow),
        Value::Bit(value) => {
            let value = match target {
                IntegerType::Signed(_) => i128::from(*value as i64),
                IntegerType::Unsigned(_) => i128::from(*value),
            };
            exact_to_integer(target, value, overflow)
        }
        Value::Decimal(value) => {
            let rounded = if matches!(target, IntegerType::Unsigned(_)) && value.is_negative() {
                // A negative DECIMAL is outside the unsigned domain even when it rounds to zero.
                -1
            } else {
                value.round_to_i128_saturating()
            };
            exact_to_integer(target, rounded, overflow)
        }
        Value::Float32(value) => floating_to_integer(target, f64::from(*value), overflow),
        Value::Float64(value) => floating_to_integer(target, *value, overflow),
        _ => Err(Error::TypeMismatch),
    }
}

fn cast_bit(target: BitType, value: &Value, overflow: OverflowPolicy) -> Result<Value, Error> {
    let bits = match value {
        Value::Null => return Ok(Value::Null),
        Value::Binary(bytes) if bytes.len() <= 8 => {
            bytes.iter().fold(0, |bits, &byte| (bits << 8) | u64::from(byte))
        }
        Value::Decimal(_) => {
            cast_integer(IntegerType::Unsigned(IntegerWidth::Bits64), value, overflow)?
                .as_ref().integer_bits()?
        }
        _ => value.as_ref().integer_bits()?,
    };
    let max = target.max_value();
    if bits > max && overflow == OverflowPolicy::Error {
        return Err(Error::ValueTooLong);
    }
    Ok(Value::Bit(bits.min(max)))
}

fn exact_to_integer(
    target: IntegerType,
    value: i128,
    overflow: OverflowPolicy,
) -> Result<Value, Error> {
    match target {
        IntegerType::Signed(width) => {
            let max = i128::from(width.unsigned_max() >> 1);
            let clamped = value.clamp(-max - 1, max);
            if clamped != value && overflow == OverflowPolicy::Error {
                return Err(i64::try_from(value).map_or(
                    Error::IntegerDomainOutOfRange,
                    |value| Error::SignedOutOfRange { width, value },
                ));
            }
            Ok(Value::Signed(clamped as i64))
        }
        IntegerType::Unsigned(width) => {
            let clamped = value.clamp(0, i128::from(width.unsigned_max()));
            if clamped != value && overflow == OverflowPolicy::Error {
                return Err(u64::try_from(value).map_or(
                    Error::IntegerDomainOutOfRange,
                    |value| Error::UnsignedOutOfRange { width, value },
                ));
            }
            Ok(Value::Unsigned(clamped as u64))
        }
    }
}

fn floating_to_integer(
    target: IntegerType,
    value: f64,
    overflow: OverflowPolicy,
) -> Result<Value, Error> {
    const I64_BOUND: f64 = 9_223_372_036_854_775_808.0;
    const U64_BOUND: f64 = 18_446_744_073_709_551_616.0;
    let rounded = value.round_ties_even();
    let (value, in_range) = match target {
        IntegerType::Signed(_) => {
            // A floating-point representation of INT64_MAX is exactly 2^63.
            (Value::Signed(rounded as i64), (-I64_BOUND..=I64_BOUND).contains(&rounded))
        }
        IntegerType::Unsigned(_) => {
            (Value::Unsigned(rounded as u64), (0.0..U64_BOUND).contains(&rounded))
        }
    };
    if !in_range && overflow == OverflowPolicy::Error {
        return Err(Error::FloatOutOfRange);
    }
    cast_integer(target, &value, overflow)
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

    pub fn checked_unsigned(self, left: u64, right: u64) -> Option<u64> {
        match self {
            Self::Add => left.checked_add(right),
            Self::Sub => left.checked_sub(right),
            Self::Mul => left.checked_mul(right),
            Self::Div => left.checked_div(right),
            Self::Mod => left.checked_rem(right),
        }
    }

    pub fn checked_mixed_unsigned(self, signed: i64, unsigned: u64, signed_left: bool) -> Option<u64> {
        let signed = i128::from(signed);
        let unsigned = i128::from(unsigned);
        let result = match self {
            Self::Add => signed + unsigned,
            Self::Sub if signed_left => signed - unsigned,
            Self::Sub => unsigned - signed,
            Self::Mul => signed * unsigned,
            Self::Div if signed_left => signed.checked_div(unsigned)?,
            Self::Div => unsigned.checked_div(signed)?,
            Self::Mod if !signed_left => unsigned.checked_rem(signed)?,
            Self::Mod => return None,
        };
        u64::try_from(result).ok()
    }
}

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub enum DivisionByZero {
    Null,
    Error,
    Statement,
}

impl DivisionByZero {
    fn result(self) -> Result<Value, Error> {
        match self {
            Self::Null | Self::Statement => Ok(Value::Null),
            Self::Error => Err(Error::DivisionByZero),
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub enum BinaryOp {
    RandomInteger,
    LikePattern,
    ArrayElement(sql_types::postgres::Builtin),
    ArrayConcat(sql_types::postgres::Builtin),
    ArrayPredicate(sql_types::postgres::Builtin, sql_types::postgres::routines::ArrayPredicate),
    ArrayMember(sql_types::postgres::Builtin),
    FormatInteger,
    ArrayToString(sql_types::postgres::Builtin),
    ArrayUpper(sql_types::postgres::Builtin),
    ArrayLength(sql_types::postgres::Builtin),
    AddSigned,
    SubSigned,
    MulSigned,
    DivSigned(DivisionByZero),
    ModSigned(DivisionByZero),
    Unsigned(IntegerOperation, DivisionByZero),
    BitDivision(DivisionByZero),
    Floating(FloatingOperation, DivisionByZero),
    RoundDecimal,
    TruncateDecimal,
    NullIf(Comparison),
    Numeric(sql_types::postgres::routines::Arithmetic),
    Decimal(DecimalOp, DecimalType),
    Bitwise(BitwiseOp),
    Compare(Comparison),
    CompareText(Comparison, TextCollation),
    CompareFixedDouble(Comparison, u8),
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

    fn apply(self, left: &Value, right: &Value, zero: DivisionByZero) -> Result<Value, Error> {
        let (single_precision, left_bits, right_bits) = match (left, right) {
            (&Value::Float32(left), &Value::Float32(right)) => {
                let value = match self {
                    Self::Add => left + right,
                    Self::Sub => left - right,
                    Self::Mul => left * right,
                    Self::Div => left / right,
                };
                if !value.is_infinite() {
                    return Ok(Value::Float32(value));
                }
                (true, f64::from(left).to_bits(), f64::from(right).to_bits())
            }
            (&Value::Float64(left), &Value::Float64(right)) => {
                let value = match self {
                    Self::Add => left + right,
                    Self::Sub => left - right,
                    Self::Mul => left * right,
                    Self::Div if right == 0.0 => {
                        return match zero {
                            DivisionByZero::Null | DivisionByZero::Statement => Ok(Value::Null),
                            DivisionByZero::Error => Err(Error::DivisionByZero),
                        };
                    }
                    Self::Div => left / right,
                };
                if !value.is_infinite() {
                    return Ok(Value::Float64(value));
                }
                (false, left.to_bits(), right.to_bits())
            }
            _ => return Err(Error::TypeMismatch),
        };
        Err(Error::FloatingOverflow { operation: self, single_precision, left_bits, right_bits })
    }
}

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub enum BitwiseOp {
    And,
    Or,
    Xor,
    LeftShift,
    RightShift,
}

fn decimal_operand(value: &Value) -> Result<std::borrow::Cow<'_, Decimal>, Error> {
    use std::borrow::Cow;
    match value {
        Value::Decimal(value) => Ok(Cow::Borrowed(value)),
        Value::Signed(value) => Ok(Cow::Owned(Decimal::from_integer(i128::from(*value)))),
        Value::Unsigned(value) | Value::Bit(value) => Ok(Cow::Owned(Decimal::from_integer(i128::from(*value)))),
        _ => Err(Error::TypeMismatch),
    }
}

impl BinaryOp {
    fn skips_null_right(self) -> bool {
        match self {
            Self::Compare(op) | Self::CompareText(op, _) | Self::CompareFixedDouble(op, _) => op != Comparison::NullSafeEq,
            Self::Bitwise(_) => true,
            _ => false,
        }
    }

    fn compare(self, left: ValueRef<'_>, right: ValueRef<'_>) -> Result<Value, Error> {
        let operator = match self {
            Self::Compare(operator) | Self::CompareText(operator, _) | Self::CompareFixedDouble(operator, _) => operator,
            _ => return Err(Error::TypeMismatch),
        };
        if left.is_null() || right.is_null() {
            return Ok(if operator == Comparison::NullSafeEq {
                Truth::from(left.is_null() && right.is_null()).into()
            } else {
                Value::Null
            });
        }
        let order = match self {
            Self::CompareText(_, collation) => compare_with_collation(left, right, Some(collation))?,
            Self::CompareFixedDouble(_, scale) => compare_fixed_double(left, right, scale)?,
            _ => left.compare(right)?,
        };
        Ok(Truth::from(operator.test(order)).into())
    }

    pub fn apply(self, left: &Value, right: &Value) -> Result<Value, Error> {
        use BinaryOp::*;

        match self {
            Compare(_) | CompareText(..) | CompareFixedDouble(..) => self.compare(left.as_ref(), right.as_ref()),
            NullIf(op) => {
                // A literal can carry a different coercibility and collation
                // than the typed left operand. Use the bound text comparison.
                let comparison = match left {
                    Value::Text(_, TextType { collation: SqlCollation::Supported(c), .. }) => CompareText(op, *c),
                    _ => Compare(op),
                };
                match comparison.compare(left.as_ref(), right.as_ref())? {
                    Value::Signed(1) => Ok(Value::Null),
                    _ => Ok(left.clone()),
                }
            }
            ArrayConcat(_) if left.is_null() => Ok(right.clone()),
            ArrayConcat(_) if right.is_null() => Ok(left.clone()),
            ArrayConcat(_) => postgres::array(self, left, right),
            ArrayMember(_) => if left.is_null() { Ok(Value::Null) } else { postgres::array(self, left, right) },
            _ if left.is_null() || right.is_null() => Ok(Value::Null),
            RandomInteger => match (left, right) {
                (Value::Signed(min), Value::Signed(max)) if min <= max => {
                    Ok(Value::Signed(fastrand::i64(*min..=*max)))
                }
                (Value::Signed(_), Value::Signed(_)) => Err(Error::InvalidRandomBounds),
                _ => Err(Error::TypeMismatch),
            },
            LikePattern => postgres::like_pattern(left, right),
            FormatInteger => postgres::format_integer(left, right),
            ArrayPredicate(..) | ArrayElement(_) | ArrayToString(_) | ArrayUpper(_) | ArrayLength(_) =>
                postgres::array(self, left, right),
            RoundDecimal | TruncateDecimal => {
                use sql_types::postgres::routines::Implementation;
                let op = if self == RoundDecimal { Implementation::Round } else { Implementation::Trunc };
                let (Value::Decimal(n), Value::Signed(places)) = (left, right) else {
                    return Err(Error::TypeMismatch);
                };
                postgres::quantize(op, n, *places)
            }
            Floating(operation, zero) => operation.apply(left, right, zero),
            BitDivision(zero) => {
                Unsigned(IntegerOperation::Div, zero).apply(left, right).map_err(|error| {
                    match error {
                        Error::MixedIntegerOverflow { .. } => Error::BitDivisionOutOfRange,
                        error => error,
                    }
                })
            }
            Bitwise(op) => {
                let left = left.as_ref().integer_bits()?;
                let right = right.as_ref().integer_bits()?;
                let bits = match op {
                    BitwiseOp::And => left & right,
                    BitwiseOp::Or => left | right,
                    BitwiseOp::Xor => left ^ right,
                    BitwiseOp::LeftShift if right < 64 => left << right,
                    BitwiseOp::RightShift if right < 64 => left >> right,
                    BitwiseOp::LeftShift | BitwiseOp::RightShift => 0,
                };
                Ok(Value::Unsigned(bits))
            }
            Numeric(operation) => postgres::numeric(operation, left, right),
            Decimal(operation, ty) => {
                let left = decimal_operand(left)?;
                let right = decimal_operand(right)?;
                let result = match operation {
                    DecimalOp::Add => left.add(&right, ty),
                    DecimalOp::Sub => left.sub(&right, ty),
                    DecimalOp::Mul => left.mul(&right, ty),
                    DecimalOp::Div(zero) | DecimalOp::DivTruncate(zero) if right.is_zero() => {
                        return zero.result();
                    }
                    DecimalOp::Div(_) => left.div(&right, ty),
                    DecimalOp::DivTruncate(_) => left.div_truncate(&right, ty),
                };
                match result {
                    Ok(value) => Ok(Value::Decimal(Arc::new(value))),
                    Err(DecimalError::DivisionByZero) => Err(Error::DivisionByZero),
                    Err(error) => Err(Error::Decimal(error)),
                }
            }
            SubSigned if matches!(left, Value::Unsigned(_)) || matches!(right, Value::Unsigned(_)) => {
                let as_integer = |value: &Value| match value {
                    Value::Signed(value) => Ok(i128::from(*value)),
                    Value::Unsigned(value) => Ok(i128::from(*value)),
                    _ => Err(Error::TypeMismatch),
                };
                let (left, right) = (as_integer(left)?, as_integer(right)?);
                i64::try_from(left - right)
                    .map(Value::Signed)
                    .map_err(|_| Error::SignedSubtractOverflow { left, right })
            }
            AddSigned | SubSigned | MulSigned | DivSigned(_) | ModSigned(_) => {
                if let (ModSigned(policy), Value::Signed(left), Value::Unsigned(right)) = (self, left, right) {
                    return if *right == 0 {
                        policy.result()
                    } else {
                        Ok(Value::Signed((i128::from(*left) % i128::from(*right)) as i64))
                    };
                }
                let (Value::Signed(left), Value::Signed(right)) = (left, right) else {
                    return Err(Error::TypeMismatch);
                };
                let operation = match self {
                    AddSigned => IntegerOperation::Add,
                    SubSigned => IntegerOperation::Sub,
                    MulSigned => IntegerOperation::Mul,
                    DivSigned(policy) | ModSigned(policy) if *right == 0 => {
                        return policy.result();
                    }
                    DivSigned(_) => IntegerOperation::Div,
                    ModSigned(_) => IntegerOperation::Mod,
                    _ => unreachable!(),
                };
                operation
                    .checked_signed(*left, *right)
                    .map(Value::Signed)
                    .ok_or(Error::Overflow { operation, left: *left, right: *right })
            }
            Unsigned(operation, policy) => {
                let mixed = match (left, right) {
                    (Value::Signed(signed), Value::Unsigned(unsigned)) => Some((*signed, *unsigned, true)),
                    (Value::Unsigned(unsigned), Value::Signed(signed)) => Some((*signed, *unsigned, false)),
                    _ => None,
                };
                if let Some((signed, unsigned, signed_left)) = mixed {
                    if matches!(operation, IntegerOperation::Mod) && signed_left {
                        return Err(Error::TypeMismatch);
                    }
                    if matches!(operation, IntegerOperation::Div | IntegerOperation::Mod)
                        && (if signed_left { unsigned == 0 } else { signed == 0 })
                    {
                        return policy.result();
                    }
                    return operation
                        .checked_mixed_unsigned(signed, unsigned, signed_left)
                        .map(Value::Unsigned)
                        .ok_or(Error::MixedIntegerOverflow { operation, signed, unsigned, signed_left });
                }
                let (Value::Unsigned(left), Value::Unsigned(right)) = (left, right) else {
                    return Err(Error::TypeMismatch);
                };
                if *right == 0 && matches!(operation, IntegerOperation::Div | IntegerOperation::Mod) {
                    return policy.result();
                }
                operation
                    .checked_unsigned(*left, *right)
                    .map(Value::Unsigned)
                    .ok_or(Error::UnsignedOverflow { operation, left: *left, right: *right })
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

fn assign_floating(value: Value, target: FloatingType, overflow: OverflowPolicy) -> Result<Value, Error> {
    if value.is_null() {
        return Ok(value);
    }
    let number = value.as_ref().to_double()?;
    let single = target.width == FloatingWidth::Single;
    let at_target_width = |number: f64| if single { f64::from(number as f32) } else { number };
    let max = if single { f64::from(f32::MAX) } else { f64::MAX };
    let min = if target.unsigned { 0.0 } else { -max };
    let mut number = at_target_width(checked_floating_range(number, min, max, overflow)?);
    if let Some((digits, scale)) = target.fixed_digits() {
        // Range and rounding use the value after conversion to the target's binary width.
        let factor = at_target_width(10.0_f64.powf(f64::from(scale)));
        let units = at_target_width(10.0_f64.powf(f64::from(digits - scale)));
        let bound = at_target_width(units - at_target_width(1.0 / factor));
        if number < -bound || number > bound {
            number = checked_floating_range(number, -bound, bound, overflow)?;
        } else {
            let whole = number.floor();
            number = ((number - whole) * factor).round_ties_even() / factor + whole;
        }
    }
    Ok(if single { Value::Float32(number as f32) } else { Value::Float64(number) })
}

fn numeric_function(value: Value, result: SqlType, places: Option<i64>) -> Result<Value, Error> {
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
    match (value, result) {
        (Value::Null, _) => Ok(Value::Null),
        (Value::Signed(value), SqlType::Integer(IntegerType::Signed(_))) => {
            let magnitude = i128::from(rounded(value.unsigned_abs())?);
            let value = if places.is_some() && value < 0 { -magnitude } else { magnitude };
            Ok(Value::Signed(i64::try_from(value).map_err(|_| Error::NumericFunctionOverflow)?))
        }
        (Value::Unsigned(value), SqlType::Integer(IntegerType::Unsigned(_))) => {
            Ok(Value::Unsigned(rounded(value)?))
        }
        (Value::Decimal(value), SqlType::Decimal(ty)) => {
            let result = match places {
                Some(places) => value.round(places, ty),
                None => value.absolute(ty),
            };
            let result = result.map_err(|error| match error {
                DecimalError::OutOfRange => Error::NumericFunctionOverflow,
                other => Error::Decimal(other),
            })?;
            Ok(Value::Decimal(Arc::new(result)))
        }
        _ => Err(Error::TypeMismatch),
    }
}

fn utf8_character_widths(mut bytes: &[u8]) -> impl Iterator<Item = usize> + '_ {
    std::iter::from_fn(move || {
        if bytes.is_empty() {
            return None;
        }
        let width = collation::decode_utf8(bytes).map_or(1, |(_, width)| width);
        bytes = &bytes[width..];
        Some(width)
    })
}

fn assign_character(
    bytes: Arc<[u8]>,
    target: CharacterType,
    overflow: OverflowPolicy,
    assignment: CharacterAssignment,
) -> Result<Value, Error> {
    let width = target.max_chars as usize;
    let pad = matches!(assignment, CharacterAssignment::Fixed { pad: true });
    if !pad && bytes.len() <= width {
        return Ok(Value::Text(bytes, target.text));
    }

    let (mut chars, mut end) = utf8_character_widths(&bytes)
        .take(width)
        .fold((0, 0), |(chars, end), size| (chars + 1, end + size));
    if end < bytes.len() {
        if overflow == OverflowPolicy::Error
            && (width == 0 || bytes[end..].iter().any(|&byte| byte != b' '))
        {
            return Err(Error::ValueTooLong);
        }
        if matches!(assignment, CharacterAssignment::Fixed { .. }) {
            let trimmed = bytes[..end]
                .iter()
                .rposition(|&byte| byte != b' ')
                .map_or(0, |index| index + 1);
            chars -= end - trimmed;
            end = trimmed;
        }
    }
    let padding = if pad { width - chars } else { 0 };
    let bytes = if padding != 0 {
        let mut padded = Vec::with_capacity(end + padding);
        padded.extend_from_slice(&bytes[..end]);
        padded.resize(end + padding, b' ');
        Arc::from(padded)
    } else if end != bytes.len() {
        Arc::from(&bytes[..end])
    } else {
        bytes
    };
    Ok(Value::Text(bytes, target.text))
}

fn substring(bytes: &[u8], position: i64, length: i64, multibyte: bool) -> &[u8] {
    if position == 0 || length <= 0 || position.unsigned_abs() > bytes.len() as u64 {
        return &[];
    }
    let length = usize::try_from(length).unwrap_or(usize::MAX);
    if !multibyte {
        let start = if position > 0 {
            position as usize - 1
        } else {
            bytes.len() - position.unsigned_abs() as usize
        };
        return &bytes[start..start.saturating_add(length).min(bytes.len())];
    }
    let start = if position > 0 {
        position as usize - 1
    } else {
        let Some(start) = utf8_character_widths(bytes).count().checked_sub(position.unsigned_abs() as usize)
        else {
            return &[];
        };
        start
    };
    let offset: usize = utf8_character_widths(bytes).take(start).sum();
    let size: usize = utf8_character_widths(&bytes[offset..]).take(length).sum();
    &bytes[offset..offset + size]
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
    pub arguments: Vec<(usize, sql_types::postgres::Builtin)>,
}

impl FunctionNotice {
    pub fn render(&self, inputs: &[Value]) -> Result<String, Error> {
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

#[derive(Clone, Debug)]
pub enum PhysicalExprKind<T = Arc<PhysicalExpr>> {
    Input(InputSlot),
    Parameter { slot: usize, expected: Option<SqlType> },
    Constant(Value),
    Random,
    Regex {
        input: T,
        pattern: T,
        insensitive: bool,
        negate: bool,
        cache: std::sync::OnceLock<regex::Regex>,
    },
    /// The body has its own input slots and projection scope. Only the
    /// arguments are children in the caller's expression tree.
    SqlCall {
        arguments: Vec<T>, body: Arc<PhysicalExpr>, returns_set: bool,
        strict: bool, notices: Vec<FunctionNotice>,
    },
    SessionCall { function: SessionFunction, arguments: Vec<T> },
    StatementTimestamp { utc: bool, precision: FractionalSecondsPrecision, dates: DateRepresentation },
    FromUnixTime { seconds: T, precision: FractionalSecondsPrecision },
    UnixTimestamp { local: Option<T>, decimal: Option<DecimalType> },
    Binary(BinaryOp, T, T),
    /// A reached procedural WHEN evaluates its expression even for a NULL selector.
    CaseWhenEqual {
        selector: T,
        candidate: T,
        operator: BinaryOp,
    },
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
        fixed_scales: [Option<u8>; 2],
        negated: bool,
    },
    In {
        operator: Comparison,
        input: T,
        members: Vec<T>,
        collation: Option<TextCollation>,
        fixed_scales: Vec<Option<u8>>,
        /// NOT IN uses <> ALL, IN uses = ANY.
        all: bool,
    },
    FirstNonNull {
        inputs: Vec<T>,
        text_type: Option<TextType>,
    },
    Field {
        input: T,
        slot: usize,
        ty: sql_types::postgres::TypeRef,
    },
    Record {
        inputs: Vec<T>,
        types: Vec<sql_types::postgres::TypeRef>,
    },
    SerialSequence { table: T, column: T },
    ViewDefinition {
        input: T,
        pretty: Option<T>,
    },
    Unary {
        input: T,
        function: sql_types::postgres::routines::Implementation,
        source: sql_types::postgres::Builtin,
        result: sql_types::postgres::TypeRef,
    },
    Absolute { input: T, result: SqlType },
    Round { input: T, places: Option<T>, result: SqlType },
    ByteLength(T),
    CharacterLength(T),
    ToDouble(T),
    ToFloat { input: T, overflow: OverflowPolicy },
    AssignFloating { input: T, target: FloatingType, overflow: OverflowPolicy },
    NegateDouble(T),
    Sqrt(T),
    Substring {
        standard: bool,
        input: T,
        position: T,
        length: Option<T>,
        text_type: Option<TextType>,
    },
    Concat {
        inputs: Vec<T>,
        text_type: Option<TextType>,
        max_bytes: usize,
    },
    AssignCharacter {
        input: T,
        target: CharacterType,
        overflow: OverflowPolicy,
        assignment: CharacterAssignment,
    },
    AssignText {
        input: T,
        target: TextLobType,
        overflow: OverflowPolicy,
    },
    AssignBinary {
        input: T,
        max_bytes: u32,
        overflow: OverflowPolicy,
    },
    AssignJson(T),
    AssignGeometry(T),
    ToBinary(T),
    ToUtf8Text {
        input: T,
        target: TextType,
    },
    ConvertUtf8 { input: T, target: TextType },
    CastDateTime { input: T, precision: FractionalSecondsPrecision },
    CastInteger {
        input: T,
        target: IntegerType,
        overflow: OverflowPolicy,
    },
    CastBit {
        input: T,
        target: BitType,
        overflow: OverflowPolicy,
    },
    AssignTemporal {
        input: T,
        target: TemporalType,
        mode: FractionalSecondsMode,
        dates: DateRepresentation,
        overflow: OverflowPolicy,
    },
    AssignSqlValue { input: T, target: SqlType },
    TryInteger(T),
    ReinterpretInteger {
        input: T,
        signed: bool,
    },
    NegateInteger(T),
    InvertBits(T),
    IntegerToDecimal(T),
    AssignDecimal {
        input: T,
        target: DecimalType,
        overflow: OverflowPolicy,
    },
    CastEnumSet {
        input: T,
        target: EnumSetType,
        overflow: OverflowPolicy,
    },
    EnumSetToText {
        input: T,
        source: EnumSetType,
        text_type: TextType,
    },
    EnumSetToInner {
        input: T,
        source: EnumSetType,
    },
    Case {
        selector: Option<CaseSelector<T>>,
        arms: Vec<(T, T)>,
        otherwise: Option<T>,
        text_type: Option<TextType>,
        fixed_scales: Vec<Option<u8>>,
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
            Self::Parameter { slot, expected } => PhysicalExprKind::Parameter { slot, expected },
            Self::Constant(value) => PhysicalExprKind::Constant(value),
            Self::Random => PhysicalExprKind::Random,
            Self::Regex { input, pattern, insensitive, negate, cache } => PhysicalExprKind::Regex {
                input: map(input)?, pattern: map(pattern)?, insensitive, negate, cache,
            },
            Self::SqlCall { arguments, body, returns_set, strict, notices } => PhysicalExprKind::SqlCall {
                arguments: arguments.into_iter().map(&mut map).collect::<Result<_, _>>()?,
                body, returns_set, strict, notices,
            },
            Self::SessionCall { function, arguments } => PhysicalExprKind::SessionCall {
                function, arguments: arguments.into_iter().map(&mut map).collect::<Result<_, _>>()?,
            },
            Self::StatementTimestamp { utc, precision, dates } => PhysicalExprKind::StatementTimestamp { utc, precision, dates },
            Self::FromUnixTime { seconds, precision } => PhysicalExprKind::FromUnixTime {
                seconds: map(seconds)?, precision,
            },
            Self::UnixTimestamp { local, decimal } => PhysicalExprKind::UnixTimestamp {
                local: local.map(&mut map).transpose()?,
                decimal,
            },
            Self::Binary(op, left, right) => PhysicalExprKind::Binary(op, map(left)?, map(right)?),
            Self::CaseWhenEqual { selector, candidate, operator } => PhysicalExprKind::CaseWhenEqual {
                selector: map(selector)?,
                candidate: map(candidate)?,
                operator,
            },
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
            Self::Between { operators, input, lower, upper, collations, fixed_scales, negated } => PhysicalExprKind::Between {
                operators,
                input: map(input)?,
                lower: map(lower)?,
                upper: map(upper)?,
                collations,
                fixed_scales,
                negated,
            },
            Self::In { operator, input, members, collation, fixed_scales, all } => PhysicalExprKind::In {
                operator,
                input: map(input)?,
                members: members.into_iter().map(&mut map).collect::<Result<_, _>>()?,
                collation,
                fixed_scales,
                all,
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
            Self::Round { input, places, result } => PhysicalExprKind::Round {
                input: map(input)?,
                places: places.map(&mut map).transpose()?,
                result,
            },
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
            Self::AssignJson(value) => PhysicalExprKind::AssignJson(map(value)?),
            Self::AssignGeometry(value) => PhysicalExprKind::AssignGeometry(map(value)?),
            Self::ToBinary(value) => PhysicalExprKind::ToBinary(map(value)?),
            Self::ToUtf8Text { input, target } => PhysicalExprKind::ToUtf8Text { input: map(input)?, target },
            Self::ConvertUtf8 { input, target } => PhysicalExprKind::ConvertUtf8 { input: map(input)?, target },
            Self::CastDateTime { input, precision } => PhysicalExprKind::CastDateTime { input: map(input)?, precision },
            Self::CastInteger { input, target, overflow } => PhysicalExprKind::CastInteger {
                input: map(input)?,
                target,
                overflow,
            },
            Self::CastBit { input, target, overflow } => PhysicalExprKind::CastBit { input: map(input)?, target, overflow },
            Self::AssignTemporal { input, target, mode, dates, overflow } => PhysicalExprKind::AssignTemporal {
                input: map(input)?,
                target,
                mode,
                dates,
                overflow,
            },
            Self::AssignSqlValue { input, target } => PhysicalExprKind::AssignSqlValue {
                input: map(input)?, target,
            },
            Self::TryInteger(value) => PhysicalExprKind::TryInteger(map(value)?),
            Self::ReinterpretInteger { input, signed } => PhysicalExprKind::ReinterpretInteger {
                input: map(input)?,
                signed,
            },
            Self::NegateInteger(value) => PhysicalExprKind::NegateInteger(map(value)?),
            Self::InvertBits(value) => PhysicalExprKind::InvertBits(map(value)?),
            Self::IntegerToDecimal(value) => PhysicalExprKind::IntegerToDecimal(map(value)?),
            Self::AssignDecimal { input, target, overflow } => PhysicalExprKind::AssignDecimal {
                input: map(input)?,
                target,
                overflow,
            },
            Self::CastEnumSet { input, target, overflow } => PhysicalExprKind::CastEnumSet {
                input: map(input)?,
                target,
                overflow,
            },
            Self::EnumSetToText { input, source, text_type } => PhysicalExprKind::EnumSetToText {
                input: map(input)?,
                source,
                text_type,
            },
            Self::EnumSetToInner { input, source } => PhysicalExprKind::EnumSetToInner { input: map(input)?, source },
            Self::Case { selector, arms, otherwise, text_type, fixed_scales } => PhysicalExprKind::Case {
                selector: selector.map(|selector| Ok(CaseSelector { input: map(selector.input)?, collation: selector.collation })).transpose()?,
                arms: arms.into_iter().map(|(condition, value)| Ok((map(condition)?, map(value)?))).collect::<Result<_, _>>()?,
                otherwise: otherwise.map(&mut map).transpose()?,
                text_type,
                fixed_scales,
            },
        })
    }

    fn visit_children(&self, mut visit: impl FnMut(&T)) {
        match self {
            Self::UnixTimestamp { local, .. } => {
                if let Some(value) = local {
                    visit(value);
                }
            }
            Self::Input(_)
            | Self::Parameter { .. }
            | Self::Random
            | Self::StatementTimestamp { .. }
            | Self::Constant(_) => {}
            Self::Regex { input: left, pattern: right, .. } | Self::Binary(_, left, right) => {
                visit(left);
                visit(right);
            }
            Self::CaseWhenEqual { selector, candidate, .. } => {
                visit(selector);
                visit(candidate);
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
            | Self::ByteLength(value)
            | Self::CharacterLength(value)
            | Self::ToDouble(value)
            | Self::NegateDouble(value)
            | Self::Sqrt(value)
            | Self::AssignJson(value)
            | Self::AssignGeometry(value)
            | Self::ToBinary(value)
            | Self::TryInteger(value)
            | Self::NegateInteger(value)
            | Self::InvertBits(value)
            | Self::IntegerToDecimal(value) => {
                visit(value);
            }
            Self::IsTruth { input, .. }
            | Self::Field { input, .. }
            | Self::Unary { input, .. }
            | Self::Absolute { input, .. }
            | Self::ToFloat { input, .. }
            | Self::AssignFloating { input, .. }
            | Self::AssignCharacter { input, .. }
            | Self::AssignText { input, .. }
            | Self::AssignBinary { input, .. }
            | Self::ToUtf8Text { input, .. }
            | Self::ConvertUtf8 { input, .. }
            | Self::CastDateTime { input, .. }
            | Self::FromUnixTime { seconds: input, .. }
            | Self::CastInteger { input, .. }
            | Self::CastBit { input, .. }
            | Self::AssignTemporal { input, .. }
            | Self::AssignSqlValue { input, .. }
            | Self::ReinterpretInteger { input, .. }
            | Self::AssignDecimal { input, .. }
            | Self::CastEnumSet { input, .. }
            | Self::EnumSetToText { input, .. }
            | Self::EnumSetToInner { input, .. } => {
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

    pub fn assignment(input: T, target: SqlType, overflow: OverflowPolicy) -> Option<Self> {
        Some(match target {
            SqlType::Integer(target) => Self::CastInteger { input, target, overflow },
            SqlType::Bit(target) => Self::CastBit { input, target, overflow },
            SqlType::Decimal(target) => Self::AssignDecimal { input, target, overflow },
            SqlType::Temporal(target) => Self::AssignTemporal {
                input, target, mode: FractionalSecondsMode::Round, dates: DateRepresentation::Epoch, overflow,
            },
            SqlType::Floating(target) => Self::AssignFloating { input, target, overflow },
            SqlType::Varchar(target) => Self::AssignCharacter {
                input, target, overflow, assignment: CharacterAssignment::Varying,
            },
            SqlType::Char(target) => Self::AssignCharacter {
                input, target, overflow, assignment: CharacterAssignment::Fixed { pad: false },
            },
            SqlType::Text(target) => Self::AssignText { input, target, overflow },
            SqlType::Blob(kind) => Self::AssignBinary { input, max_bytes: kind.max_bytes(), overflow },
            SqlType::Json => Self::AssignJson(input),
            SqlType::Geometry => Self::AssignGeometry(input),
            SqlType::Null | SqlType::EnumSet(_) | SqlType::EnumSetInner(..) => return None,
            SqlType::Varbinary(target) | SqlType::Binary(target) => {
                Self::AssignBinary { input, max_bytes: target.max_bytes, overflow }
            }
        })
    }
}

const MAX_DEPTH: usize = 64;
const MAX_EVALUATION_NODES: usize = 65_536;

/// An immutable executable expression. Each child is independently owned.
#[derive(Debug)]
pub struct PhysicalExpr {
    kind: PhysicalExprKind,
    projection_slot: Option<usize>,
    depth: usize,
    size: usize,
}

type ProjectionMemo = std::cell::RefCell<Vec<Option<Value>>>;

enum EvalValue<'a> {
    Borrowed(ValueRef<'a>),
    Shared(&'a Value),
    Owned(Value),
}

impl EvalValue<'_> {
    fn as_ref(&self) -> ValueRef<'_> {
        match self {
            Self::Borrowed(value) => *value,
            Self::Shared(value) => value.as_ref(),
            Self::Owned(value) => value.as_ref(),
        }
    }

    fn into_owned(self) -> Value {
        match self {
            Self::Borrowed(value) => value.into_owned(),
            Self::Shared(value) => value.clone(),
            Self::Owned(value) => value,
        }
    }
}

impl PhysicalExpr {
    pub fn try_new(kind: PhysicalExprKind) -> Result<Arc<Self>, Error> {
        Self::with_projection_slot(kind, None)
    }

    pub fn with_projection_slot(kind: PhysicalExprKind, projection_slot: Option<usize>) -> Result<Arc<Self>, Error> {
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
        Ok(Arc::new(Self { kind, projection_slot, depth, size }))
    }

    pub fn input(slot: InputSlot) -> Arc<Self> {
        Arc::new(Self { kind: PhysicalExprKind::Input(slot), projection_slot: None, depth: 1, size: 1 })
    }

    pub fn constant(value: Value) -> Arc<Self> {
        Arc::new(Self { kind: PhysicalExprKind::Constant(value), projection_slot: None, depth: 1, size: 1 })
    }

    /// Charge the tree and retained literal buffers to its cache entry.
    /// Shared subtrees are conservatively counted at each reference.
    pub fn retained_bytes(&self) -> usize {
        let mut bytes = size_of::<Self>() + 2 * size_of::<usize>();
        if let PhysicalExprKind::Constant(value) = &self.kind {
            bytes += match value {
                Value::Text(v, _) | Value::Binary(v) | Value::Json(v) | Value::Geometry(v) => v.len(),
                Value::EnumSetInner(v) => v.label.len() + size_of_val(v.as_ref()),
                Value::Decimal(v) => size_of_val(v.as_ref()),
                _ => 0,
            };
        }
        if let PhysicalExprKind::SqlCall { body, notices, .. } = &self.kind {
            bytes += body.retained_bytes() + notices.capacity() * size_of::<FunctionNotice>();
            for n in notices {
                bytes += n.parts.capacity() * size_of::<String>() + n.parts.iter().map(String::capacity).sum::<usize>();
                bytes += n.arguments.capacity() * size_of::<(usize, sql_types::postgres::Builtin)>();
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
        input: impl Fn(InputSlot) -> Result<ValueRef<'a>, Error>,
        parameters: &'a [Value],
        context: EvalContext<'_>,
    ) -> Result<Vec<Value>, Error> {
        let memo = (slots != 0).then(|| std::cell::RefCell::new(vec![None; slots]));
        let input = |slot| input(slot).map(EvalValue::Borrowed);
        expressions.iter().enumerate().map(|(index, expression)| {
            context.check_iteration(index)?;
            expression.eval(&input, parameters, context, memo.as_ref())
        }).collect()
    }

    pub fn evaluate(&self, inputs: &[Value]) -> Result<Value, Error> {
        self.evaluate_with_context(inputs, EvalContext::default())
    }

    pub fn evaluate_with_context(
        &self,
        inputs: &[Value],
        context: EvalContext<'_>,
    ) -> Result<Value, Error> {
        self.evaluate_with_values(inputs, &[], context)
    }

    pub fn evaluate_with_values(&self, inputs: &[Value], parameters: &[Value], context: EvalContext<'_>) -> Result<Value, Error> {
        self.eval(&|slot| inputs.get(slot.0).map(EvalValue::Shared).ok_or(Error::MissingInput), parameters, context, None)
    }

    pub fn evaluate_row(&self, row: &(impl Row + ?Sized)) -> Result<Value, Error> {
        self.evaluate_row_with_parameters(row, &[], EvalContext::default())
    }

    pub fn evaluate_row_with_parameters(
        &self,
        row: &(impl Row + ?Sized),
        parameters: &[Value],
        context: EvalContext<'_>,
    ) -> Result<Value, Error> {
        self.evaluate_with_borrowed_input(|slot| Ok(row.value(slot.0)?), parameters, context)
    }

    pub fn evaluate_with_input(
        &self,
        input: impl Fn(InputSlot) -> Result<Value, Error>,
        parameters: &[Value],
        context: EvalContext<'_>,
    ) -> Result<Value, Error> {
        self.eval(&|slot| input(slot).map(EvalValue::Owned), parameters, context, None)
    }

    pub fn evaluate_with_borrowed_input<'a>(
        &'a self,
        input: impl Fn(InputSlot) -> Result<ValueRef<'a>, Error>,
        parameters: &'a [Value],
        context: EvalContext<'_>,
    ) -> Result<Value, Error> {
        self.eval(&|slot| input(slot).map(EvalValue::Borrowed), parameters, context, None)
    }

    pub fn evaluate_set(
        &self,
        parameters: &[Value],
        context: EvalContext<'_>,
    ) -> Result<Box<dyn Iterator<Item = Vec<Value>>>, Error> {
        if !matches!(self.kind(), PhysicalExprKind::SessionCall { function, .. } if function.returns_set()) {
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
        if function.strict() && args.iter().any(Value::is_null) {
            return Ok(Box::new(std::iter::empty()));
        }
        context.functions.ok_or(Error::MissingInput)?.call_set(*function, &args)
    }

    pub fn evaluate_without_row(&self, parameters: &[Value], context: EvalContext<'_>) -> Result<Value, Error> {
        self.eval(&|_| Err(Error::MissingInput), parameters, context, None)
    }

    fn operand<'a>(
        &'a self,
        input: &impl Fn(InputSlot) -> Result<EvalValue<'a>, Error>,
        parameters: &'a [Value],
        context: EvalContext<'_>,
        memo: Option<&ProjectionMemo>,
    ) -> Result<EvalValue<'a>, Error> {
        match &self.kind {
            PhysicalExprKind::Input(slot) => input(*slot),
            PhysicalExprKind::Parameter { slot, .. } => parameters.get(*slot).map(EvalValue::Shared).ok_or(Error::MissingInput),
            PhysicalExprKind::Constant(value) => Ok(EvalValue::Shared(value)),
            _ => self.eval(input, parameters, context, memo).map(EvalValue::Owned),
        }
    }

    fn eval<'a>(
        &'a self,
        input: &impl Fn(InputSlot) -> Result<EvalValue<'a>, Error>,
        parameters: &'a [Value],
        context: EvalContext<'_>,
        memo: Option<&ProjectionMemo>,
    ) -> Result<Value, Error> {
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
        input: &impl Fn(InputSlot) -> Result<EvalValue<'a>, Error>,
        parameters: &'a [Value],
        context: EvalContext<'_>,
        memo: Option<&ProjectionMemo>,
    ) -> Result<Value, Error> {
        let child = |expr: &'a Arc<Self>| expr.eval(input, parameters, context, memo);
        let operand = |expr: &'a Arc<Self>| expr.operand(input, parameters, context, memo);
        let kind = &self.kind;
        match kind {
            PhysicalExprKind::Input(_) | PhysicalExprKind::Parameter { .. } | PhysicalExprKind::Constant(_) =>
                Ok(self.operand(input, parameters, context, memo)?.into_owned()),
            PhysicalExprKind::Regex { input, pattern, insensitive, negate, cache } => {
                let (input, pattern) = (operand(input)?, operand(pattern)?);
                let (input, pattern) = match (input.as_ref(), pattern.as_ref()) {
                    (ValueRef::Null, _) | (_, ValueRef::Null) => return Ok(Value::Null),
                    (ValueRef::Text(s, _), ValueRef::Text(p, _)) => (s, p),
                    _ => return Err(Error::TypeMismatch),
                };
                let input = std::str::from_utf8(input).map_err(|_| Error::InvalidText)?;
                let pattern = std::str::from_utf8(pattern).map_err(|_| Error::InvalidText)?;
                // Keep one compiled pattern per expression, even for a column of patterns.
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
                Ok(Value::Signed((regex.is_match(input) != *negate).into()))
            }
            PhysicalExprKind::SqlCall { arguments, body, strict, notices, .. } => {
                let inputs = arguments.iter().map(child).collect::<Result<Vec<_>, _>>()?;
                if *strict && inputs.iter().any(|v| v.is_null()) {
                    return Ok(Value::Null);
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
                if function.strict() && values.iter().any(|v| matches!(v, Value::Null)) {
                    return Ok(Value::Null);
                }
                functions.call(*function, &values)
            }
            PhysicalExprKind::FromUnixTime { seconds, precision } => {
                const MICROS_PER_SECOND: i64 = 1_000_000;
                let seconds = operand(seconds)?;
                let micros = match seconds.as_ref() {
                    ValueRef::Signed(seconds) => seconds.checked_mul(MICROS_PER_SECOND),
                    ValueRef::Unsigned(seconds) => i64::try_from(seconds).ok()
                        .and_then(|seconds| seconds.checked_mul(MICROS_PER_SECOND)),
                    ValueRef::Decimal(seconds) => seconds.truncated_coefficient_i64(6),
                    ValueRef::Null => None,
                    _ => return Err(Error::TypeMismatch),
                };
                let Some(micros) = micros.filter(|micros| *micros >= 0) else {
                    return Ok(Value::Null);
                };
                Ok(Temporal::Timestamp(Some(micros)).assign(
                    TemporalType::DateTime(*precision), FractionalSecondsMode::Truncate,
                    DateRepresentation::Epoch, context.temporal(), OverflowPolicy::Error,
                )?.map_or(Value::Null, Value::Temporal))
            }
            PhysicalExprKind::UnixTimestamp { local, decimal } => {
                const MICROS_PER_SECOND: i64 = 1_000_000;
                let micros = if let Some(local) = local {
                    let local = operand(local)?;
                    let value = match local.as_ref() {
                        ValueRef::Null => return Ok(Value::Null),
                        ValueRef::Temporal(value) => value,
                        _ => return Err(Error::TypeMismatch),
                    };
                    let precision = FractionalSecondsPrecision::new(6).unwrap();
                    let converted = value.assign(
                        TemporalType::Timestamp(precision), FractionalSecondsMode::Truncate,
                        DateRepresentation::Epoch, context.temporal(), OverflowPolicy::Clamp,
                    );
                    match (value, converted) {
                        (_, Ok(Some(Temporal::Timestamp(value)))) => value.unwrap_or(0),
                        // UNIX_TIMESTAMP preserves the local value in a clock gap.
                        (Temporal::DateTime(Some(local)), Err(row_data::Error::InvalidTemporal)) => local,
                        (_, Ok(None)) => return Ok(Value::Null),
                        (_, Ok(Some(_))) => return Err(Error::TypeMismatch),
                        (_, Err(error)) => return Err(error.into()),
                    }
                } else {
                    context.statement_timestamp.ok_or(Error::MissingInput)?
                }.max(0);
                match decimal {
                    Some(target) => {
                        let scale = FractionalSecondsPrecision::MAX.checked_sub(target.scale())
                            .ok_or(Error::TypeMismatch)?;
                        let unit = 10_i64.pow(u32::from(scale));
                        Decimal::from_coefficient((micros / unit).into(), *target)
                            .map(|value| Value::Decimal(Arc::new(value)))
                            .map_err(Error::Decimal)
                    }
                    None => Ok(Value::Signed(micros / MICROS_PER_SECOND)),
                }
            }
            PhysicalExprKind::Random => Ok(Value::Float64(fastrand::f64())),
            PhysicalExprKind::StatementTimestamp { utc, precision, dates } => {
                let timestamp = context.statement_timestamp.ok_or(Error::MissingInput)?;
                let mut temporal = context.temporal();
                if *utc {
                    temporal.time_zone = None;
                }
                Temporal::Timestamp(Some(timestamp)).assign(
                    TemporalType::DateTime(*precision), FractionalSecondsMode::Truncate,
                    *dates, temporal, OverflowPolicy::Error,
                )?.map(Value::Temporal).ok_or(Error::InvalidTemporal)
            }
            PhysicalExprKind::Binary(op @ (BinaryOp::Compare(_) | BinaryOp::CompareText(..) | BinaryOp::CompareFixedDouble(..)), left, right) => {
                let left = operand(left)?;
                if left.as_ref().is_null() && op.skips_null_right() {
                    return Ok(Value::Null);
                }
                op.compare(left.as_ref(), operand(right)?.as_ref())
            }
            PhysicalExprKind::Binary(op, left, right) => {
                let left = child(left)?;
                if left.is_null() && op.skips_null_right() {
                    return Ok(Value::Null);
                }
                let operator = match (op, context.division_by_zero_is_error) {
                    (BinaryOp::DivSigned(DivisionByZero::Statement), true) => BinaryOp::DivSigned(DivisionByZero::Error),
                    (BinaryOp::ModSigned(DivisionByZero::Statement), true) => BinaryOp::ModSigned(DivisionByZero::Error),
                    _ => *op,
                };
                operator.apply(&left, &child(right)?)
            }
            PhysicalExprKind::CaseWhenEqual { selector, candidate, operator } => {
                operator.apply(&child(selector)?, &child(candidate)?)
            }
            PhysicalExprKind::And(children) | PhysicalExprKind::Or(children) => {
                let conjunction = matches!(kind, PhysicalExprKind::And(_));
                let decisive = Truth::from(!conjunction);
                let mut unknown = false;
                for (index, id) in children.iter().enumerate() {
                    context.check_iteration(index)?;
                    match operand(id)?.as_ref().truth()? {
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
                    match operand(id)?.as_ref().truth()? {
                        Truth::Unknown => return Ok(Value::Null),
                        Truth::True => parity = !parity,
                        Truth::False => {}
                    }
                }
                Ok(Truth::from(parity).into())
            }
            PhysicalExprKind::Not(id) => Ok(operand(id)?.as_ref().truth()?.negated().into()),
            PhysicalExprKind::Truth(id) => Ok(operand(id)?.as_ref().truth()?.into()),
            PhysicalExprKind::IsNull(id) => Ok(Truth::from(operand(id)?.as_ref().is_null()).into()),
            PhysicalExprKind::IsNotNull(id) => Ok(Truth::from(!operand(id)?.as_ref().is_null()).into()),
            PhysicalExprKind::IsTruth { input, expected, negated } => {
                let matches = operand(input)?.as_ref().truth()? == *expected;
                Ok(Truth::from(matches ^ *negated).into())
            }
            PhysicalExprKind::Between { operators, input, lower, upper, collations, fixed_scales, negated } => {
                let value = operand(input)?;
                let value = value.as_ref();
                if value.is_null() {
                    return Ok(Value::Null);
                }
                // Both bounds are evaluated for a non-NULL value.
                let lower = operand(lower)?;
                let lower = lower.as_ref();
                let upper = operand(upper)?;
                let upper = upper.as_ref();
                let result = if (!lower.is_null()
                    && !operators[0].test(compare_bound(value, lower, collations[0], fixed_scales[0])?))
                    || (!upper.is_null()
                        && !operators[1].test(compare_bound(value, upper, collations[1], fixed_scales[1])?))
                {
                    Truth::False
                } else if lower.is_null() || upper.is_null() {
                    Truth::Unknown
                } else {
                    Truth::True
                };
                Ok(if *negated { result.negated() } else { result }.into())
            }
            PhysicalExprKind::In { operator, input, members, collation, fixed_scales, all } => {
                let value = operand(input)?;
                let value = value.as_ref();
                if value.is_null() {
                    return Ok(Value::Null);
                }
                let mut contains_null = false;
                for (index, id) in members.iter().enumerate() {
                    context.check_iteration(index)?;
                    let member = operand(id)?;
                    let member = member.as_ref();
                    if member.is_null() {
                        contains_null = true;
                    } else {
                        let ordering = compare_choice(
                            value, member, *collation, fixed_scales.get(index).copied().flatten(), context.time_zone,
                        )?;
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
                    let mut value = child(id)?;
                    if !value.is_null() {
                        if let (Value::Text(_, actual), Some(text_type)) = (&mut value, text_type) {
                            *actual = *text_type;
                        }
                        return Ok(value);
                    }
                }
                Ok(Value::Null)
            }
            PhysicalExprKind::Field { input, slot, ty } => record::field(child(input)?, *slot, *ty),
            PhysicalExprKind::Record { inputs, types } => record::construct(
                inputs.iter().map(child).collect::<Result<Vec<_>, _>>()?,
                types,
            ),
            PhysicalExprKind::SerialSequence { table, column } => {
                match (child(table)?, child(column)?) {
                    (Value::Null, _) | (_, Value::Null) => Ok(Value::Null),
                    (Value::Text(name, _), Value::Text(attr, _)) => {
                        context.serial_sequence.ok_or(Error::MissingInput)?(
                            std::str::from_utf8(&name).map_err(|_| Error::InvalidText)?,
                            std::str::from_utf8(&attr).map_err(|_| Error::InvalidText)?,
                        )
                    }
                    _ => Err(Error::TypeMismatch),
                }
            }
            PhysicalExprKind::ViewDefinition { input, pretty } => {
                let key = child(input)?;
                if matches!(key, Value::Null) {
                    return Ok(Value::Null);
                }
                let pretty = match pretty.as_ref().map(child).transpose()? {
                    None => false,
                    Some(Value::Null) => return Ok(Value::Null),
                    Some(Value::Signed(v)) => v != 0,
                    _ => return Err(Error::TypeMismatch),
                };
                context.view_definition.ok_or(Error::MissingInput)?(&key, pretty)
            }
            PhysicalExprKind::Unary { input, function, source, result } => {
                postgres::unary(*function, *source, *result, child(input)?, context)
            }
            PhysicalExprKind::Absolute { input, result } => {
                let value = child(input)?;
                numeric_function(value, *result, None)
            }
            PhysicalExprKind::Round { input, places, result } => {
                let value = child(input)?;
                let places = match places.as_ref().map(child).transpose()? {
                    None => 0,
                    Some(Value::Null) => return Ok(Value::Null),
                    Some(Value::Signed(places)) => places,
                    Some(Value::Unsigned(places)) => i64::try_from(places).unwrap_or(i64::MAX),
                    _ => return Err(Error::TypeMismatch),
                };
                numeric_function(value, *result, Some(places))
            }
            PhysicalExprKind::ByteLength(id) | PhysicalExprKind::CharacterLength(id) => {
                let digits = |value: u64| value.checked_ilog10().unwrap_or(0) as usize + 1;
                let length = match operand(id)?.as_ref() {
                    ValueRef::Null => return Ok(Value::Null),
                    ValueRef::Text(bytes, text) if matches!(kind, PhysicalExprKind::CharacterLength(_)) =>
                        match text.collation {
                            SqlCollation::Supported(_) => {
                                let mut count = 0;
                                for _ in utf8_character_widths(bytes) {
                                    if count % 1024 == 0 {
                                        context.control.check().map_err(Error::Interrupted)?;
                                    }
                                    count += 1;
                                }
                                count
                            }
                            SqlCollation::Other(_) => return Err(Error::TypeMismatch),
                        },
                    ValueRef::Binary(bytes) | ValueRef::Text(bytes, _) => bytes.len(),
                    ValueRef::Signed(value) => digits(value.unsigned_abs()) + usize::from(value < 0),
                    ValueRef::Unsigned(value) => digits(value),
                    ValueRef::Decimal(value) => value.to_sql_text().len(),
                    _ => return Err(Error::TypeMismatch),
                };
                Ok(Value::Signed(i64::try_from(length).map_err(|_| Error::StringTooLong)?))
            }
            PhysicalExprKind::ToDouble(id) => match child(id)? {
                Value::Null => Ok(Value::Null),
                value => Ok(Value::Float64(value.as_ref().to_double()?)),
            },
            PhysicalExprKind::ToFloat { input, overflow } => {
                assign_floating(child(input)?, FloatingType::SINGLE, *overflow)
            }
            PhysicalExprKind::AssignFloating { input, target, overflow } => {
                assign_floating(child(input)?, *target, *overflow)
            }
            PhysicalExprKind::NegateDouble(input) => match child(input)? {
                Value::Null => Ok(Value::Null),
                Value::Float64(value) => Ok(Value::Float64(-value)),
                _ => Err(Error::TypeMismatch),
            },
            PhysicalExprKind::Sqrt(id) => match child(id)? {
                Value::Null => Ok(Value::Null),
                Value::Float64(value) if value < 0.0 => Ok(Value::Null),
                Value::Float64(value) => Ok(Value::Float64(value.sqrt())),
                _ => Err(Error::TypeMismatch),
            },
            PhysicalExprKind::Substring { input, position, length, text_type, standard } => {
                let input = child(input)?;
                let position = child(position)?;
                let length = length.as_ref().map(child).transpose()?.unwrap_or(Value::Signed(i64::MAX));
                if input.is_null() || position.is_null() || length.is_null() {
                    return Ok(Value::Null);
                }
                let (Value::Signed(position), Value::Signed(length)) = (position, length) else {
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
                match (input, text_type) {
                    (Value::Binary(bytes), None) => {
                        Ok(Value::Binary(Arc::from(substring(&bytes, position, length, false))))
                    }
                    (Value::Text(bytes, _), Some(text_type)) => Ok(Value::Text(
                        Arc::from(substring(&bytes, position, length, true)),
                        *text_type,
                    )),
                    _ => Err(Error::TypeMismatch),
                }
            }
            PhysicalExprKind::Concat { inputs, text_type, max_bytes } => {
                let mut bytes = Vec::new();
                let mut length = 0_usize;
                let mut null = false;
                for (index, id) in inputs.iter().enumerate() {
                    context.check_iteration(index)?;
                    let value = child(id)?;
                    let input = match &value {
                        Value::Null => {
                            null = true;
                            continue;
                        }
                        Value::Binary(input) if text_type.is_none() => input,
                        Value::Text(input, _) if text_type.is_some() => input,
                        _ => return Err(Error::TypeMismatch),
                    };
                    length = length.saturating_add(input.len());
                    if length <= *max_bytes && !null {
                        bytes.extend_from_slice(input);
                    }
                }
                if length > *max_bytes {
                    Err(Error::StringTooLong)
                } else if null {
                    Ok(Value::Null)
                } else if let Some(text_type) = text_type {
                    Ok(Value::Text(Arc::from(bytes), *text_type))
                } else {
                    Ok(Value::Binary(Arc::from(bytes)))
                }
            }
            PhysicalExprKind::AssignCharacter { input, target, overflow, assignment } => {
                match child(input)? {
                    value @ Value::Null => Ok(value),
                    Value::Text(bytes, source)
                        if matches!((target.text.collation, source.collation),
                            (SqlCollation::Supported(_), SqlCollation::Supported(_))) =>
                    {
                        assign_character(bytes, *target, *overflow, *assignment)
                    }
                    _ => Err(Error::TypeMismatch),
                }
            }
            PhysicalExprKind::AssignText { input, target, overflow } => match child(input)? {
                value @ Value::Null => Ok(value),
                Value::Text(bytes, source)
                    if matches!((target.text.collation, source.collation),
                        (SqlCollation::Supported(_), SqlCollation::Supported(_))) =>
                {
                    let limit = target.kind.max_bytes() as usize;
                    if bytes.len() <= limit {
                        Ok(Value::Text(bytes, target.text))
                    } else if *overflow == OverflowPolicy::Error && bytes[limit..].iter().any(|&byte| byte != b' ') {
                        Err(Error::ValueTooLong)
                    } else {
                        let mut end = limit;
                        while end > 0 && bytes[end] & 0b1100_0000 == 0b1000_0000 {
                            end -= 1;
                        }
                        Ok(Value::Text(Arc::from(&bytes[..end]), target.text))
                    }
                }
                _ => Err(Error::TypeMismatch),
            },
            PhysicalExprKind::AssignBinary { input, max_bytes, overflow } => match child(input)? {
                value @ Value::Null => Ok(value),
                Value::Binary(bytes) if bytes.len() <= *max_bytes as usize => Ok(Value::Binary(bytes)),
                Value::Binary(_) if *overflow == OverflowPolicy::Error => Err(Error::ValueTooLong),
                Value::Binary(bytes) => Ok(Value::Binary(Arc::from(&bytes[..*max_bytes as usize]))),
                _ => Err(Error::TypeMismatch),
            },
            PhysicalExprKind::AssignJson(input) => match child(input)? {
                value @ (Value::Null | Value::Json(_)) => Ok(value),
                _ => Err(Error::TypeMismatch),
            },
            PhysicalExprKind::AssignGeometry(input) => match child(input)? {
                value @ (Value::Null | Value::Geometry(_)) => Ok(value),
                _ => Err(Error::TypeMismatch),
            },
            PhysicalExprKind::ToBinary(input) => match child(input)? {
                value @ (Value::Null | Value::Binary(_)) => Ok(value),
                Value::Text(bytes, _) => Ok(Value::Binary(bytes)),
                Value::Signed(value) => Ok(Value::Binary(Arc::from(value.to_string().into_bytes()))),
                Value::Unsigned(value) => Ok(Value::Binary(Arc::from(value.to_string().into_bytes()))),
                Value::Decimal(value) => Ok(Value::Binary(Arc::from(value.to_sql_text().into_bytes()))),
                _ => Err(Error::TypeMismatch),
            },
            PhysicalExprKind::ToUtf8Text { input, target } | PhysicalExprKind::ConvertUtf8 { input, target } => {
                let convert = matches!(kind, PhysicalExprKind::ConvertUtf8 { .. });
                let bytes = match child(input)? {
                    Value::Null => return Ok(Value::Null),
                    Value::Signed(value) => Arc::from(value.to_string().into_bytes()),
                    Value::Unsigned(value) => Arc::from(value.to_string().into_bytes()),
                    Value::Decimal(value) => Arc::from(value.to_sql_text().into_bytes()),
                    Value::Text(bytes, _) => bytes,
                    Value::Binary(bytes) if convert || std::str::from_utf8(&bytes).is_ok() => bytes,
                    _ => return Err(Error::TypeMismatch),
                };
                if convert {
                    if let Err(error) = std::str::from_utf8(&bytes) {
                        if let Some(warning) = context.warning {
                            warning(Warning::InvalidUtf8(&bytes[error.valid_up_to()..]));
                        }
                        return Ok(Value::Null);
                    }
                }
                Ok(Value::Text(bytes, *target))
            }
            PhysicalExprKind::CastInteger {
                input,
                target,
                overflow,
            } => cast_integer(*target, &child(input)?, *overflow),
            PhysicalExprKind::CastDateTime { input, precision } => {
                let input = operand(input)?;
                let target = TemporalType::DateTime(*precision);
                let temporal = match input.as_ref() {
                    ValueRef::Temporal(value) => Some(value),
                    ValueRef::Binary(bytes) | ValueRef::Text(bytes, _) =>
                        canonical_datetime(bytes, *precision, FractionalSecondsMode::Round),
                    ValueRef::Null => None,
                    _ => return Err(Error::TypeMismatch),
                };
                if let Some(temporal) = temporal {
                    return Ok(temporal.assign(target, FractionalSecondsMode::Round, DateRepresentation::Epoch,
                        context.temporal(), OverflowPolicy::Error)?.map_or(Value::Null, Value::Temporal));
                }
                Ok(Value::Null)
            }
            PhysicalExprKind::CastBit { input, target, overflow } => cast_bit(*target, &child(input)?, *overflow),
            PhysicalExprKind::AssignTemporal { input, target, mode, dates, overflow } => match child(input)? {
                Value::Null => Ok(Value::Null),
                Value::Temporal(value) => Ok(value.assign(*target, *mode, *dates, context.temporal(), *overflow)?.map_or(Value::Null, Value::Temporal)),
                _ => Err(Error::TypeMismatch),
            },
            PhysicalExprKind::AssignSqlValue { input, target } => {
                assignment::apply(child(input)?, *target, context)
            }
            PhysicalExprKind::TryInteger(input) => match child(input) {
                Err(Error::Overflow { .. } | Error::SignedOutOfRange { .. }) => Ok(Value::Null),
                result => result,
            },
            PhysicalExprKind::ReinterpretInteger { input, signed } => {
                let value = child(input)?;
                if value.is_null() {
                    return Ok(Value::Null);
                }
                let bits = value.as_ref().integer_bits()?;
                Ok(if *signed { Value::Signed(bits as i64) } else { Value::Unsigned(bits) })
            }
            PhysicalExprKind::NegateInteger(input) => match child(input)? {
                Value::Null => Ok(Value::Null),
                Value::Signed(value) => value.checked_neg().map(Value::Signed).ok_or(Error::NegationOverflow),
                Value::Unsigned(value) | Value::Bit(value) => i64::try_from(-i128::from(value))
                    .map(Value::Signed)
                    .map_err(|_| Error::NegationOverflow),
                _ => Err(Error::TypeMismatch),
            },
            PhysicalExprKind::InvertBits(input) => {
                let value = child(input)?;
                if value.is_null() {
                    Ok(Value::Null)
                } else {
                    Ok(Value::Unsigned(!value.as_ref().integer_bits()?))
                }
            }
            PhysicalExprKind::IntegerToDecimal(input) => match child(input)? {
                Value::Null => Ok(Value::Null),
                Value::Signed(value) => Ok(Value::Decimal(Arc::new(Decimal::from_integer(i128::from(value))))),
                Value::Unsigned(value) | Value::Bit(value) => {
                    Ok(Value::Decimal(Arc::new(Decimal::from_integer(i128::from(value)))))
                }
                _ => Err(Error::TypeMismatch),
            },
            PhysicalExprKind::AssignDecimal { input, target, overflow } => {
                let value = child(input)?;
                let mode = match overflow {
                    OverflowPolicy::Error => sql_decimal::AssignmentMode::Strict,
                    OverflowPolicy::Clamp => sql_decimal::AssignmentMode::Clamp,
                };
                let source = match &value {
                    Value::Null => None,
                    Value::Float32(_) | Value::Float64(_) => {
                        return sql_decimal::assign_floating_decimal(value.as_ref().to_double()?, *target, mode)
                            .map(|decimal| Value::Decimal(Arc::new(decimal)))
                            .map_err(Error::Decimal);
                    }
                    value => Some(decimal_operand(value)?),
                };
                let context = sql_decimal::AssignmentContext { mode, warn_on_truncation: false };
                let assignment = sql_decimal::assign_decimal(source.as_deref(), *target, context);
                assignment.value
                    .map(|value| value.map_or(Value::Null, |decimal| Value::Decimal(Arc::new(decimal))))
                    .map_err(Error::Decimal)
            }
            PhysicalExprKind::CastEnumSet { input, target, overflow } => enumset::cast(target, child(input)?.as_ref(), *overflow),
            PhysicalExprKind::EnumSetToText { input, source, text_type } => enumset::to_text(source, child(input)?.as_ref(), *text_type),
            PhysicalExprKind::EnumSetToInner { input, source } => enumset::to_inner(source, child(input)?.as_ref()),
            PhysicalExprKind::Case { selector, arms, otherwise, text_type, fixed_scales } => {
                let selector = selector.as_ref().map(|selector| {
                    operand(&selector.input).map(|value| (value, selector.collation))
                }).transpose()?;
                let mut selected = otherwise.as_ref();
                let candidates = if selector.as_ref().is_some_and(|(value, _)| value.as_ref().is_null()) {
                    &[][..]
                } else {
                    arms.as_slice()
                };
                for (index, (condition, value)) in candidates.iter().enumerate() {
                    context.check_iteration(index)?;
                    let condition = operand(condition)?;
                    let condition = condition.as_ref();
                    let matches = match &selector {
                        None => condition.truth()? == Truth::True,
                        Some(_) if condition.is_null() => false,
                        Some((selector, collation)) => compare_choice(
                            selector.as_ref(), condition, *collation, fixed_scales.get(index).copied().flatten(), context.time_zone)?.is_eq(),
                    };
                    if matches {
                        selected = Some(value);
                        break;
                    }
                }
                match (selected.map_or(Ok(Value::Null), child)?, text_type) {
                    (Value::Text(bytes, _), Some(text_type)) => Ok(Value::Text(bytes, *text_type)),
                    (value, _) => Ok(value),
                }
            }
        }
    }
}

pub fn matches_filter(
    filter: &[Arc<PhysicalExpr>],
    row: &(impl Row + ?Sized),
    parameters: &[Value],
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
