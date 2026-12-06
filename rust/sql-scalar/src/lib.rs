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

#[cfg(feature = "cxx")]
mod bridge;
use sql_types::collation;

/// Compare identifiers or other text whose trailing bytes are significant.
pub fn compare_text_no_pad(collation: sql_types::TextCollation, left: &[u8], right: &[u8]) -> std::cmp::Ordering {
    collation::compare_no_pad(collation, left, right)
}

mod enumset;
mod row;
mod temporal;
pub use row::{ColumnDesc, OwnedRow, Row, RowLayout};
pub use sql_decimal::{Decimal, DecimalDisplay, DecimalError};
pub use sql_types::{
    BinaryStringType, BitType, CharacterType, CollationCoercibility, DecimalType, EnumSetId, EnumSetKind, EnumSetType, FloatingDeclarationError,
    FloatingType, FloatingWidth, FractionalSecondsPrecision, IntegerType, IntegerWidth, SqlCollation,
    SqlType, TemporalType, TextCollation, LobKind, TextLobType, TextType,
};
pub use enumset::EnumSetInner;
pub use temporal::{
    CalendarDate, CalendarDateTime, DateRepresentation, FractionalSecondsMode, Temporal,
    TemporalContext, TimestampTimeZone,
};

/// An owned scalar payload for evaluation or as input to a typed write.
/// The slot's logical type carries width and nullability, even for NULL.
#[derive(Clone, Debug, PartialEq)]
pub enum Value {
    Null,
    Signed(i64),
    Unsigned(u64),
    Bit(u64),
    Float32(f32),
    Float64(f64),
    Temporal(Temporal),
    Decimal(Arc<Decimal>),
    Enum(u16),
    Set(u64),
    EnumSetInner(Arc<EnumSetInner>),
    Binary(Arc<[u8]>),
    Text(Arc<[u8]>, TextType),
    /// A document in SeekDB's binary JSON format.
    Json(Arc<[u8]>),
    /// Spatial well-known binary, including its spatial reference header.
    Geometry(Arc<[u8]>),
}

impl Value {
    pub fn as_ref(&self) -> ValueRef<'_> {
        match self {
            Self::Null => ValueRef::Null,
            Self::Signed(value) => ValueRef::Signed(*value),
            Self::Unsigned(value) => ValueRef::Unsigned(*value),
            Self::Bit(value) => ValueRef::Bit(*value),
            Self::Float32(value) => ValueRef::Float32(*value),
            Self::Float64(value) => ValueRef::Float64(*value),
            Self::Temporal(value) => ValueRef::Temporal(*value),
            Self::Decimal(value) => ValueRef::Decimal(value),
            Self::Enum(value) => ValueRef::Enum(*value),
            Self::Set(value) => ValueRef::Set(*value),
            Self::EnumSetInner(value) => ValueRef::EnumSetInner(value),
            Self::Binary(value) => ValueRef::Binary(value),
            Self::Text(value, collation) => ValueRef::Text(value, *collation),
            Self::Json(value) => ValueRef::Json(value),
            Self::Geometry(value) => ValueRef::Geometry(value),
        }
    }

    pub fn truth(&self) -> Result<Truth, Error> {
        self.as_ref().truth()
    }

    pub fn is_null(&self) -> bool {
        matches!(self, Self::Null)
    }
}

/// A scalar value whose variable-width data borrows its input buffer.
/// Use [`Self::into_owned`] to retain it after that buffer is released.
/// A scalar borrowed from its row or from an owned value. Turn it into a
/// `Value` before retaining it beyond that borrow.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum ValueRef<'a> {
    Null,
    Signed(i64),
    Unsigned(u64),
    Bit(u64),
    Float32(f32),
    Float64(f64),
    Temporal(Temporal),
    Decimal(&'a Decimal),
    Enum(u16),
    Set(u64),
    EnumSetInner(&'a EnumSetInner),
    Binary(&'a [u8]),
    Text(&'a [u8], TextType),
    Json(&'a [u8]),
    Geometry(&'a [u8]),
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum NullOrder {
    First,
    Last,
}

impl ValueRef<'_> {
    pub fn into_owned(self) -> Value {
        match self {
            Self::Null => Value::Null,
            Self::Signed(value) => Value::Signed(value),
            Self::Unsigned(value) => Value::Unsigned(value),
            Self::Bit(value) => Value::Bit(value),
            Self::Float32(value) => Value::Float32(value),
            Self::Float64(value) => Value::Float64(value),
            Self::Temporal(value) => Value::Temporal(value),
            Self::Decimal(value) => Value::Decimal(Arc::new(value.clone())),
            Self::Enum(value) => Value::Enum(value),
            Self::Set(value) => Value::Set(value),
            Self::EnumSetInner(value) => Value::EnumSetInner(Arc::new(value.clone())),
            Self::Binary(value) => Value::Binary(Arc::from(value)),
            Self::Text(value, collation) => Value::Text(Arc::from(value), collation),
            Self::Json(value) => Value::Json(Arc::from(value)),
            Self::Geometry(value) => Value::Geometry(Arc::from(value)),
        }
    }

    pub fn truth(self) -> Result<Truth, Error> {
        match self {
            Self::Null => Ok(Truth::Unknown),
            Self::Signed(value) => Ok(Truth::from(value != 0)),
            Self::Unsigned(value) | Self::Bit(value) => Ok(Truth::from(value != 0)),
            Self::Float32(value) => Ok(Truth::from(value != 0.0)),
            Self::Float64(value) => Ok(Truth::from(value != 0.0)),
            Self::Decimal(value) => Ok(Truth::from(!value.is_zero())),
            _ => Err(Error::TypeMismatch),
        }
    }

    /// Compare resolved non-NULL values. Arithmetic coercion and NULL placement
    /// belong to the consuming operator.
    pub fn compare(self, right: ValueRef<'_>) -> Result<Ordering, Error> {
        Ok(match (self, right) {
            (Self::Signed(left), ValueRef::Signed(right)) => left.cmp(&right),
            (Self::Unsigned(left) | Self::Bit(left), ValueRef::Unsigned(right) | ValueRef::Bit(right)) => {
                left.cmp(&right)
            }
            (Self::Signed(left), ValueRef::Unsigned(right) | ValueRef::Bit(right)) => {
                compare_signed_unsigned(left, right)
            }
            (Self::Unsigned(left) | Self::Bit(left), ValueRef::Signed(right)) => {
                compare_signed_unsigned(right, left).reverse()
            }
            (Self::Float32(left), ValueRef::Float32(right)) => {
                compare_float(f64::from(left), f64::from(right))
            }
            (Self::Float64(left), ValueRef::Float64(right)) => compare_float(left, right),
            (Self::Temporal(left), ValueRef::Temporal(right)) => left.compare(right).ok_or(Error::TypeMismatch)?,
            (Self::Decimal(left), ValueRef::Decimal(right)) => left.compare(right),
            (Self::Binary(left), ValueRef::Binary(right)) => left.cmp(right),
            (Self::Text(left, ty), ValueRef::Text(right, right_ty)) if ty.collation == right_ty.collation => {
                match ty.collation {
                    SqlCollation::Native(collation) => collation::compare(collation, left, right),
                    SqlCollation::Other(_) => return Err(Error::TypeMismatch),
                }
            }
            _ => return Err(Error::TypeMismatch),
        })
    }

    /// Compare SQL sort keys with explicit NULL placement. Text collation can
    /// order two different byte sequences as equal.
    pub fn compare_for_ordering(
        self,
        right: ValueRef<'_>,
        nulls: NullOrder,
    ) -> Result<Ordering, Error> {
        let null_order = match nulls {
            NullOrder::First => Ordering::Less,
            NullOrder::Last => Ordering::Greater,
        };
        match (self, right) {
            (Self::Null, ValueRef::Null) => Ok(Ordering::Equal),
            (Self::Null, _) => Ok(null_order),
            (_, ValueRef::Null) => Ok(null_order.reverse()),
            _ => self.compare(right),
        }
    }

    fn compare_with_collation(
        self,
        right: ValueRef<'_>,
        collation: Option<TextCollation>,
    ) -> Result<Ordering, Error> {
        match collation {
            None => self.compare(right),
            Some(collation) => match (self, right) {
                (Self::Text(left, _), ValueRef::Text(right, _)) => Ok(collation::compare(collation, left, right)),
                _ => Err(Error::TypeMismatch),
            },
        }
    }

    fn to_double(self) -> Result<f64, Error> {
        match self {
            Self::Signed(value) => Ok(value as f64),
            Self::Unsigned(value) | Self::Bit(value) | Self::Set(value) => Ok(value as f64),
            Self::Enum(value) => Ok(f64::from(value)),
            Self::Float32(value) => Ok(f64::from(value)),
            Self::Float64(value) => Ok(value),
            Self::Decimal(value) => value.to_sql_text().parse().map_err(|_| Error::FloatOutOfRange),
            _ => Err(Error::TypeMismatch),
        }
    }

    fn equals_in_choice(
        self,
        right: ValueRef<'_>,
        collation: Option<TextCollation>,
        fixed_scale: Option<u8>,
        zone: Option<&dyn TimestampTimeZone>,
    ) -> Result<bool, Error> {
        if let Some(scale) = fixed_scale {
            return Ok(self.compare_fixed_double(right, scale)?.is_eq());
        }
        use ValueRef::{Bit, Decimal as DecimalValue, Float32, Float64, Signed, Unsigned};
        Ok(match (self, right) {
            (Float32(_) | Float64(_), _) | (_, Float32(_) | Float64(_)) => {
                compare_float(self.to_double()?, right.to_double()?).is_eq()
            }
            (Signed(value), DecimalValue(decimal)) | (DecimalValue(decimal), Signed(value)) => {
                Decimal::from_integer(i128::from(value)).compare(decimal).is_eq()
            }
            (Unsigned(value) | Bit(value), DecimalValue(decimal))
            | (DecimalValue(decimal), Unsigned(value) | Bit(value)) => {
                Decimal::from_integer(i128::from(value)).compare(decimal).is_eq()
            }
            (Self::Temporal(left), ValueRef::Temporal(right)) => left.compare_in_choice(right, zone)?.is_eq(),
            _ => self.compare_with_collation(right, collation)?.is_eq(),
        })
    }

    fn compare_fixed_double(self, right: ValueRef<'_>, scale: u8) -> Result<Ordering, Error> {
        const POWERS: [f64; 31] = [
            1e1, 1e2, 1e3, 1e4, 1e5, 1e6, 1e7, 1e8, 1e9, 1e10, 1e11, 1e12, 1e13,
            1e14, 1e15, 1e16, 1e17, 1e18, 1e19, 1e20, 1e21, 1e22, 1e23, 1e24, 1e25,
            1e26, 1e27, 1e28, 1e29, 1e30, 1e31,
        ];
        let tolerance = 5.0 / POWERS.get(usize::from(scale)).ok_or(Error::TypeMismatch)?;
        let left = self.to_double()?;
        let right = right.to_double()?;
        Ok(if (left - right).abs() < tolerance { Ordering::Equal } else { compare_float(left, right) })
    }

    fn compare_bound(
        self,
        bound: ValueRef<'_>,
        collation: Option<TextCollation>,
        fixed_scale: Option<u8>,
    ) -> Result<Ordering, Error> {
        match fixed_scale {
            Some(scale) => self.compare_fixed_double(bound, scale),
            None => self.compare_with_collation(bound, collation),
        }
    }

    fn integer_bits(self) -> Result<u64, Error> {
        match self {
            Self::Signed(value) => Ok(value as u64),
            Self::Unsigned(value) | Self::Bit(value) => Ok(value),
            _ => Err(Error::TypeMismatch),
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Truth {
    False,
    True,
    Unknown,
}

impl Truth {
    fn negated(self) -> Self {
        match self {
            Self::False => Self::True,
            Self::True => Self::False,
            Self::Unknown => Self::Unknown,
        }
    }
}

impl From<bool> for Truth {
    fn from(value: bool) -> Self {
        if value {
            Self::True
        } else {
            Self::False
        }
    }
}

impl From<Truth> for Value {
    fn from(truth: Truth) -> Self {
        match truth {
            Truth::False => Self::Signed(0),
            Truth::True => Self::Signed(1),
            Truth::Unknown => Self::Null,
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Error {
    InvalidProgram,
    ProgramLimit,
    MissingInput,
    InvalidRow,
    TypeMismatch,
    InvalidTemporal,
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
    NegationOverflow,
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

pub fn cast_integer(target: IntegerType, value: &Value, overflow: OverflowPolicy) -> Result<Value, Error> {
    match value {
        Value::Null => Ok(Value::Null),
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

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum OverflowPolicy {
    Clamp,
    Error,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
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

#[derive(Clone, Copy, Debug)]
pub enum DivisionByZero {
    Null,
    Error,
}

impl DivisionByZero {
    fn result(self) -> Result<Value, Error> {
        match self {
            Self::Null => Ok(Value::Null),
            Self::Error => Err(Error::DivisionByZero),
        }
    }
}

#[derive(Clone, Copy, Debug)]
pub enum BinaryOp {
    AddSigned,
    SubSigned,
    MulSigned,
    DivSigned(DivisionByZero),
    ModSigned(DivisionByZero),
    Unsigned(IntegerOperation, DivisionByZero),
    BitDivision(DivisionByZero),
    Floating(FloatingOperation, DivisionByZero),
    Decimal(DecimalOp, DecimalType),
    Bitwise(BitwiseOp),
    Compare(Comparison),
    CompareText(Comparison, TextCollation),
    CompareFixedDouble(Comparison, u8),
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Comparison {
    Eq,
    Ne,
    Lt,
    Le,
    Gt,
    Ge,
    NullSafeEq,
}

impl Comparison {
    fn test(self, ordering: Ordering) -> bool {
        match self {
            Self::Eq | Self::NullSafeEq => ordering.is_eq(),
            Self::Ne => ordering.is_ne(),
            Self::Lt => ordering.is_lt(),
            Self::Le => ordering.is_le(),
            Self::Gt => ordering.is_gt(),
            Self::Ge => ordering.is_ge(),
        }
    }
}

#[derive(Clone, Copy, Debug)]
pub enum DecimalOp {
    Add,
    Sub,
    Mul,
    Div(DivisionByZero),
    DivTruncate(DivisionByZero),
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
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
                            DivisionByZero::Null => Ok(Value::Null),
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

#[derive(Clone, Copy, Debug)]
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

    pub fn apply(self, left: &Value, right: &Value) -> Result<Value, Error> {
        use BinaryOp::*;

        if left.is_null() || right.is_null() {
            return Ok(if matches!(
                self,
                Compare(Comparison::NullSafeEq) | CompareText(Comparison::NullSafeEq, _)
                    | CompareFixedDouble(Comparison::NullSafeEq, _)
            ) {
                Truth::from(left.is_null() && right.is_null()).into()
            } else {
                Value::Null
            });
        }

        let predicate = match self {
            Floating(operation, zero) => return operation.apply(left, right, zero),
            BitDivision(zero) => {
                return Unsigned(IntegerOperation::Div, zero).apply(left, right).map_err(|error| {
                    match error {
                        Error::MixedIntegerOverflow { .. } => Error::BitDivisionOutOfRange,
                        error => error,
                    }
                });
            }
            Compare(op) => op.test(left.as_ref().compare(right.as_ref())?),
            CompareText(op, collation) => {
                op.test(left.as_ref().compare_with_collation(right.as_ref(), Some(collation))?)
            }
            CompareFixedDouble(op, scale) => op.test(left.as_ref().compare_fixed_double(right.as_ref(), scale)?),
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
                return Ok(Value::Unsigned(bits));
            }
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
                return match result {
                    Ok(value) => Ok(Value::Decimal(Arc::new(value))),
                    Err(DecimalError::DivisionByZero) => Err(Error::DivisionByZero),
                    Err(error) => Err(Error::Decimal(error)),
                };
            }
            SubSigned if matches!(left, Value::Unsigned(_)) || matches!(right, Value::Unsigned(_)) => {
                let as_integer = |value: &Value| match value {
                    Value::Signed(value) => Ok(i128::from(*value)),
                    Value::Unsigned(value) => Ok(i128::from(*value)),
                    _ => Err(Error::TypeMismatch),
                };
                let (left, right) = (as_integer(left)?, as_integer(right)?);
                return i64::try_from(left - right)
                    .map(Value::Signed)
                    .map_err(|_| Error::SignedSubtractOverflow { left, right });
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
                return operation
                    .checked_signed(*left, *right)
                    .map(Value::Signed)
                    .ok_or(Error::Overflow { operation, left: *left, right: *right });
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
                return operation
                    .checked_unsigned(*left, *right)
                    .map(Value::Unsigned)
                    .ok_or(Error::UnsignedOverflow { operation, left: *left, right: *right });
            }
        };
        Ok(Truth::from(predicate).into())
    }
}

fn compare_signed_unsigned(left: i64, right: u64) -> Ordering {
    match u64::try_from(left) {
        Ok(left) => left.cmp(&right),
        Err(_) => Ordering::Less,
    }
}

fn compare_float(left: f64, right: f64) -> Ordering {
    left.partial_cmp(&right)
        .unwrap_or_else(|| left.is_nan().cmp(&right.is_nan()))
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

pub type NodeId = usize;

#[derive(Clone, Copy, Debug)]
pub struct CaseSelector {
    pub input: NodeId,
    pub collation: Option<TextCollation>,
}

#[derive(Clone, Copy, Debug)]
pub enum CharacterAssignment {
    Varying,
    Fixed { pad: bool },
}

#[derive(Clone, Debug)]
pub enum Node {
    Input(usize),
    Constant(Value),
    Binary(BinaryOp, NodeId, NodeId),
    /// A reached procedural WHEN evaluates its expression even for a NULL selector.
    CaseWhenEqual {
        selector: NodeId,
        candidate: NodeId,
        operator: BinaryOp,
    },
    And(Vec<NodeId>),
    Or(Vec<NodeId>),
    Xor(Vec<NodeId>),
    Not(NodeId),
    Truth(NodeId),
    IsNull(NodeId),
    IsNotNull(NodeId),
    IsTruth {
        input: NodeId,
        expected: Truth,
        negated: bool,
    },
    Between {
        input: NodeId,
        lower: NodeId,
        upper: NodeId,
        collation: Option<TextCollation>,
        fixed_scales: [Option<u8>; 2],
        negated: bool,
    },
    In {
        input: NodeId,
        members: Vec<NodeId>,
        collation: Option<TextCollation>,
        fixed_scales: Vec<Option<u8>>,
        negated: bool,
    },
    FirstNonNull {
        inputs: Vec<NodeId>,
        text_type: Option<TextType>,
    },
    ByteLength(NodeId),
    CharacterLength(NodeId),
    ToDouble(NodeId),
    ToFloat { input: NodeId, overflow: OverflowPolicy },
    AssignFloating { input: NodeId, target: FloatingType, overflow: OverflowPolicy },
    NegateDouble(NodeId),
    Sqrt(NodeId),
    Substring {
        input: NodeId,
        position: NodeId,
        length: Option<NodeId>,
        text_type: Option<TextType>,
    },
    Concat {
        inputs: Vec<NodeId>,
        text_type: Option<TextType>,
        max_bytes: usize,
    },
    AssignCharacter {
        input: NodeId,
        target: CharacterType,
        overflow: OverflowPolicy,
        assignment: CharacterAssignment,
    },
    AssignText {
        input: NodeId,
        target: TextLobType,
        overflow: OverflowPolicy,
    },
    AssignBinary {
        input: NodeId,
        max_bytes: u32,
        overflow: OverflowPolicy,
    },
    AssignJson(NodeId),
    AssignGeometry(NodeId),
    ToBinary(NodeId),
    ToUtf8Text {
        input: NodeId,
        target: TextType,
    },
    CastInteger {
        input: NodeId,
        target: IntegerType,
        overflow: OverflowPolicy,
    },
    CastBit {
        input: NodeId,
        target: BitType,
        overflow: OverflowPolicy,
    },
    AssignTemporal {
        input: NodeId,
        target: TemporalType,
        mode: FractionalSecondsMode,
        dates: DateRepresentation,
        overflow: OverflowPolicy,
    },
    TryInteger(NodeId),
    ReinterpretInteger {
        input: NodeId,
        signed: bool,
    },
    NegateInteger(NodeId),
    InvertBits(NodeId),
    IntegerToDecimal(NodeId),
    AssignDecimal {
        input: NodeId,
        target: DecimalType,
        overflow: OverflowPolicy,
    },
    CastEnumSet {
        input: NodeId,
        target: EnumSetType,
        overflow: OverflowPolicy,
    },
    EnumSetToText {
        input: NodeId,
        source: EnumSetType,
        text_type: TextType,
    },
    EnumSetToInner {
        input: NodeId,
        source: EnumSetType,
    },
    Case {
        selector: Option<CaseSelector>,
        arms: Vec<(NodeId, NodeId)>,
        otherwise: Option<NodeId>,
        text_type: Option<TextType>,
        fixed_scales: Vec<Option<u8>>,
    },
}

const MAX_DEPTH: usize = 64;
const MAX_EVALUATION_NODES: usize = 65_536;

impl Node {
    pub fn assignment(input: NodeId, target: SqlType, overflow: OverflowPolicy) -> Option<Self> {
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

#[derive(Debug)]
pub struct Program {
    nodes: Box<[Node]>,
}

impl Program {
    pub fn contains(&self, root: NodeId) -> bool {
        root < self.nodes.len()
    }

    /// Operands precede their consumers. Each root has bounded stack use and work,
    /// including when operand nodes are reused.
    pub fn prepare(nodes: Vec<Node>) -> Result<Self, Error> {
        let mut costs = Vec::with_capacity(nodes.len());
        for node in &nodes {
            let mut depth = 1;
            let mut size = 1;
            let mut visit = |child| {
                let (child_depth, child_size) = *costs.get(child).ok_or(Error::InvalidProgram)?;
                depth = depth.max(child_depth + 1);
                size += child_size;
                if depth > MAX_DEPTH || size > MAX_EVALUATION_NODES {
                    return Err(Error::ProgramLimit);
                }
                Ok(())
            };
            match node {
                Node::Input(_) | Node::Constant(_) => {}
                Node::Binary(_, left, right)
                | Node::CaseWhenEqual { selector: left, candidate: right, .. } => {
                    visit(*left)?;
                    visit(*right)?;
                }
                Node::And(children)
                | Node::Or(children)
                | Node::Xor(children)
                | Node::FirstNonNull { inputs: children, .. }
                | Node::Concat { inputs: children, .. } => {
                    for &child in children {
                        visit(child)?;
                    }
                }
                Node::Not(child)
                | Node::Truth(child)
                | Node::IsNull(child)
                | Node::IsNotNull(child)
                | Node::NegateInteger(child)
                | Node::InvertBits(child)
                | Node::IntegerToDecimal(child)
                | Node::TryInteger(child)
                | Node::ByteLength(child)
                | Node::CharacterLength(child)
                | Node::ToDouble(child)
                | Node::NegateDouble(child)
                | Node::Sqrt(child) => {
                    visit(*child)?;
                }
                Node::IsTruth { input, .. } => visit(*input)?,
                Node::Substring { input, position, length, .. } => {
                    visit(*input)?;
                    visit(*position)?;
                    if let Some(length) = length {
                        visit(*length)?;
                    }
                }
                Node::Between { input, lower, upper, .. } => {
                    visit(*input)?;
                    visit(*lower)?;
                    visit(*upper)?;
                }
                Node::In { input, members, .. } => {
                    visit(*input)?;
                    for &member in members {
                        visit(member)?;
                    }
                }
                Node::Case { selector, arms, otherwise, .. } => {
                    if let Some(selector) = selector {
                        visit(selector.input)?;
                    }
                    for &(condition, value) in arms {
                        visit(condition)?;
                        visit(value)?;
                    }
                    if let Some(child) = otherwise {
                        visit(*child)?;
                    }
                }
                Node::CastInteger { input, .. }
                | Node::CastBit { input, .. }
                | Node::AssignTemporal { input, .. }
                | Node::ReinterpretInteger { input, .. }
                | Node::AssignDecimal { input, .. }
                | Node::CastEnumSet { input, .. }
                | Node::EnumSetToText { input, .. }
                | Node::EnumSetToInner { input, .. }
                | Node::AssignCharacter { input, .. }
                | Node::AssignText { input, .. }
                | Node::AssignBinary { input, .. }
                | Node::AssignJson(input)
                | Node::AssignGeometry(input)
                | Node::ToBinary(input)
                | Node::ToUtf8Text { input, .. }
                | Node::ToFloat { input, .. }
                | Node::AssignFloating { input, .. } => visit(*input)?,
            }
            costs.push((depth, size));
        }
        Ok(Self {
            nodes: nodes.into_boxed_slice(),
        })
    }

    pub fn evaluate(&self, root: NodeId, inputs: &[Value]) -> Result<Value, Error> {
        self.evaluate_with_context(root, inputs, TemporalContext::default())
    }

    pub fn evaluate_with_context(
        &self,
        root: NodeId,
        inputs: &[Value],
        context: TemporalContext<'_>,
    ) -> Result<Value, Error> {
        self.evaluate_input(root, &|slot| inputs.get(slot).cloned().ok_or(Error::MissingInput), context)
    }

    pub fn evaluate_row(&self, root: NodeId, row: &impl Row) -> Result<Value, Error> {
        self.evaluate_input(root, &|slot| row.value(slot).map(ValueRef::into_owned), TemporalContext::default())
    }

    fn evaluate_input(
        &self, root: NodeId, input: &impl Fn(usize) -> Result<Value, Error>, context: TemporalContext<'_>,
    ) -> Result<Value, Error> {
        if !self.contains(root) {
            return Err(Error::InvalidProgram);
        }
        self.eval(root, input, context)
    }

    fn eval(&self, root: NodeId, input: &impl Fn(usize) -> Result<Value, Error>, context: TemporalContext<'_>) -> Result<Value, Error> {
        let child = |id| self.eval(id, input, context);
        match &self.nodes[root] {
            Node::Input(slot) => input(*slot),
            Node::Constant(value) => Ok(value.clone()),
            Node::Binary(op, left, right) => {
                let left = child(*left)?;
                if left.is_null() && op.skips_null_right() {
                    return Ok(Value::Null);
                }
                op.apply(&left, &child(*right)?)
            }
            Node::CaseWhenEqual { selector, candidate, operator } => {
                operator.apply(&child(*selector)?, &child(*candidate)?)
            }
            Node::And(children) | Node::Or(children) => {
                let conjunction = matches!(&self.nodes[root], Node::And(_));
                let decisive = Truth::from(!conjunction);
                let mut unknown = false;
                for &id in children {
                    match child(id)?.truth()? {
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
            Node::Xor(children) => {
                let mut parity = false;
                for &id in children {
                    match child(id)?.truth()? {
                        Truth::Unknown => return Ok(Value::Null),
                        Truth::True => parity = !parity,
                        Truth::False => {}
                    }
                }
                Ok(Truth::from(parity).into())
            }
            Node::Not(id) => Ok(child(*id)?.truth()?.negated().into()),
            Node::Truth(id) => Ok(child(*id)?.truth()?.into()),
            Node::IsNull(id) => Ok(Truth::from(child(*id)?.is_null()).into()),
            Node::IsNotNull(id) => Ok(Truth::from(!child(*id)?.is_null()).into()),
            Node::IsTruth { input, expected, negated } => {
                let matches = child(*input)?.truth()? == *expected;
                Ok(Truth::from(matches ^ *negated).into())
            }
            Node::Between { input, lower, upper, collation, fixed_scales, negated } => {
                let value = child(*input)?;
                if value.is_null() {
                    return Ok(Value::Null);
                }
                // Both bounds are evaluated for a non-NULL value.
                let lower = child(*lower)?;
                let upper = child(*upper)?;
                let value = value.as_ref();
                let result = if (!lower.is_null()
                    && value.compare_bound(lower.as_ref(), *collation, fixed_scales[0])?.is_lt())
                    || (!upper.is_null()
                        && value.compare_bound(upper.as_ref(), *collation, fixed_scales[1])?.is_gt())
                {
                    Truth::False
                } else if lower.is_null() || upper.is_null() {
                    Truth::Unknown
                } else {
                    Truth::True
                };
                Ok(if *negated { result.negated() } else { result }.into())
            }
            Node::In { input, members, collation, fixed_scales, negated } => {
                let value = child(*input)?;
                if value.is_null() {
                    return Ok(Value::Null);
                }
                let mut contains_null = false;
                for (index, &id) in members.iter().enumerate() {
                    let member = child(id)?;
                    if member.is_null() {
                        contains_null = true;
                    } else if value.as_ref().equals_in_choice(
                        member.as_ref(), *collation, fixed_scales.get(index).copied().flatten(), context.time_zone,
                    )? {
                        return Ok(Truth::from(!*negated).into());
                    }
                }
                Ok(if contains_null { Truth::Unknown } else { Truth::from(*negated) }.into())
            }
            Node::FirstNonNull { inputs, text_type } => {
                for &id in inputs {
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
            Node::ByteLength(id) | Node::CharacterLength(id) => {
                let length = match child(*id)? {
                    Value::Null => return Ok(Value::Null),
                    Value::Text(bytes, text) if matches!(&self.nodes[root], Node::CharacterLength(_)) =>
                        match text.collation {
                            SqlCollation::Native(_) => utf8_character_widths(&bytes).count(),
                            SqlCollation::Other(_) => return Err(Error::TypeMismatch),
                        },
                    Value::Binary(bytes) | Value::Text(bytes, _) => bytes.len(),
                    _ => return Err(Error::TypeMismatch),
                };
                Ok(Value::Signed(i64::try_from(length).map_err(|_| Error::StringTooLong)?))
            }
            Node::ToDouble(id) => match child(*id)? {
                Value::Null => Ok(Value::Null),
                value => value.as_ref().to_double().map(Value::Float64),
            },
            Node::ToFloat { input, overflow } => {
                assign_floating(child(*input)?, FloatingType::SINGLE, *overflow)
            }
            Node::AssignFloating { input, target, overflow } => {
                assign_floating(child(*input)?, *target, *overflow)
            }
            Node::NegateDouble(input) => match child(*input)? {
                Value::Null => Ok(Value::Null),
                Value::Float64(value) => Ok(Value::Float64(-value)),
                _ => Err(Error::TypeMismatch),
            },
            Node::Sqrt(id) => match child(*id)? {
                Value::Null => Ok(Value::Null),
                Value::Float64(value) if value < 0.0 => Ok(Value::Null),
                Value::Float64(value) => Ok(Value::Float64(value.sqrt())),
                _ => Err(Error::TypeMismatch),
            },
            Node::Substring { input, position, length, text_type } => {
                let input = child(*input)?;
                let position = child(*position)?;
                let length = length.map(child).transpose()?.unwrap_or(Value::Signed(i64::MAX));
                if input.is_null() || position.is_null() || length.is_null() {
                    return Ok(Value::Null);
                }
                let (Value::Signed(position), Value::Signed(length)) = (position, length) else {
                    return Err(Error::TypeMismatch);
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
            Node::Concat { inputs, text_type, max_bytes } => {
                let mut bytes = Vec::new();
                let mut length = 0_usize;
                let mut null = false;
                for &id in inputs {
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
            Node::AssignCharacter { input, target, overflow, assignment } => {
                match child(*input)? {
                    value @ Value::Null => Ok(value),
                    Value::Text(bytes, source)
                        if matches!((target.text.collation, source.collation),
                            (SqlCollation::Native(_), SqlCollation::Native(_))) =>
                    {
                        assign_character(bytes, *target, *overflow, *assignment)
                    }
                    _ => Err(Error::TypeMismatch),
                }
            }
            Node::AssignText { input, target, overflow } => match child(*input)? {
                value @ Value::Null => Ok(value),
                Value::Text(bytes, source)
                    if matches!((target.text.collation, source.collation),
                        (SqlCollation::Native(_), SqlCollation::Native(_))) =>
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
            Node::AssignBinary { input, max_bytes, overflow } => match child(*input)? {
                value @ Value::Null => Ok(value),
                Value::Binary(bytes) if bytes.len() <= *max_bytes as usize => Ok(Value::Binary(bytes)),
                Value::Binary(_) if *overflow == OverflowPolicy::Error => Err(Error::ValueTooLong),
                Value::Binary(bytes) => Ok(Value::Binary(Arc::from(&bytes[..*max_bytes as usize]))),
                _ => Err(Error::TypeMismatch),
            },
            Node::AssignJson(input) => match child(*input)? {
                value @ (Value::Null | Value::Json(_)) => Ok(value),
                _ => Err(Error::TypeMismatch),
            },
            Node::AssignGeometry(input) => match child(*input)? {
                value @ (Value::Null | Value::Geometry(_)) => Ok(value),
                _ => Err(Error::TypeMismatch),
            },
            Node::ToBinary(input) => match child(*input)? {
                value @ (Value::Null | Value::Binary(_)) => Ok(value),
                Value::Text(bytes, _) => Ok(Value::Binary(bytes)),
                Value::Signed(value) => Ok(Value::Binary(Arc::from(value.to_string().into_bytes()))),
                Value::Unsigned(value) => Ok(Value::Binary(Arc::from(value.to_string().into_bytes()))),
                _ => Err(Error::TypeMismatch),
            },
            Node::ToUtf8Text { input, target } => {
                let bytes = match child(*input)? {
                    Value::Null => return Ok(Value::Null),
                    Value::Signed(value) => Arc::from(value.to_string().into_bytes()),
                    Value::Unsigned(value) => Arc::from(value.to_string().into_bytes()),
                    Value::Text(bytes, _) => bytes,
                    _ => return Err(Error::TypeMismatch),
                };
                Ok(Value::Text(bytes, *target))
            }
            Node::CastInteger {
                input,
                target,
                overflow,
            } => cast_integer(*target, &child(*input)?, *overflow),
            Node::CastBit { input, target, overflow } => cast_bit(*target, &child(*input)?, *overflow),
            Node::AssignTemporal { input, target, mode, dates, overflow } => match child(*input)? {
                Value::Null => Ok(Value::Null),
                Value::Temporal(value) => Ok(value.assign(*target, *mode, *dates, context, *overflow)?.map_or(Value::Null, Value::Temporal)),
                _ => Err(Error::TypeMismatch),
            },
            Node::TryInteger(input) => match child(*input) {
                Err(Error::Overflow { .. } | Error::SignedOutOfRange { .. }) => Ok(Value::Null),
                result => result,
            },
            Node::ReinterpretInteger { input, signed } => {
                let value = child(*input)?;
                if value.is_null() {
                    return Ok(Value::Null);
                }
                let bits = value.as_ref().integer_bits()?;
                Ok(if *signed { Value::Signed(bits as i64) } else { Value::Unsigned(bits) })
            }
            Node::NegateInteger(input) => match child(*input)? {
                Value::Null => Ok(Value::Null),
                Value::Signed(value) => value.checked_neg().map(Value::Signed).ok_or(Error::NegationOverflow),
                Value::Unsigned(value) | Value::Bit(value) => i64::try_from(-i128::from(value))
                    .map(Value::Signed)
                    .map_err(|_| Error::NegationOverflow),
                _ => Err(Error::TypeMismatch),
            },
            Node::InvertBits(input) => {
                let value = child(*input)?;
                if value.is_null() {
                    Ok(Value::Null)
                } else {
                    Ok(Value::Unsigned(!value.as_ref().integer_bits()?))
                }
            }
            Node::IntegerToDecimal(input) => match child(*input)? {
                Value::Null => Ok(Value::Null),
                Value::Signed(value) => Ok(Value::Decimal(Arc::new(Decimal::from_integer(i128::from(value))))),
                Value::Unsigned(value) | Value::Bit(value) => {
                    Ok(Value::Decimal(Arc::new(Decimal::from_integer(i128::from(value)))))
                }
                _ => Err(Error::TypeMismatch),
            },
            Node::AssignDecimal { input, target, overflow } => {
                let value = child(*input)?;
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
            Node::CastEnumSet { input, target, overflow } => enumset::cast(target, child(*input)?.as_ref(), *overflow),
            Node::EnumSetToText { input, source, text_type } => enumset::to_text(source, child(*input)?.as_ref(), *text_type),
            Node::EnumSetToInner { input, source } => enumset::to_inner(source, child(*input)?.as_ref()),
            Node::Case { selector, arms, otherwise, text_type, fixed_scales } => {
                let selector = selector.map(|selector| {
                    child(selector.input).map(|value| (value, selector.collation))
                }).transpose()?;
                let mut selected = *otherwise;
                let candidates = if selector.as_ref().is_some_and(|(value, _)| value.is_null()) {
                    &[][..]
                } else {
                    arms.as_slice()
                };
                for (index, &(condition, value)) in candidates.iter().enumerate() {
                    let condition = child(condition)?;
                    let matches = match &selector {
                        None => condition.truth()? == Truth::True,
                        Some(_) if condition.is_null() => false,
                        Some((selector, collation)) => selector.as_ref()
                            .equals_in_choice(condition.as_ref(), *collation, fixed_scales.get(index).copied().flatten(), context.time_zone)?,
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

#[cfg(test)]
mod tests;
