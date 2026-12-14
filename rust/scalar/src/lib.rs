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

use charset::utf8_character_widths;
use std::cmp::Ordering;
use std::sync::Arc;

mod assignment;
mod batch;
mod diagnostics;
pub use assignment::{AssignmentDiagnostic, AssignmentIssue, AssignmentMode, AssignmentSite};
pub use diagnostics::overflow_details;
use values::TemporalInputs;

mod enumset;
mod control;
pub use control::{ExecControl, ExecutionInterruption};
pub use values::{CalendarDate, CalendarDateTime, DateRepresentation, FractionalSecondsMode, NullOrder, OverflowPolicy, Row, RowAccess, Temporal, TimestampTimeZone, Truth, ScalarValue, ScalarValueView};
pub use types::{ColumnDesc, RowLayout};
pub use values::{Decimal, DecimalDisplay, DecimalError};
pub use types::{CollationCoercibility, FloatingDeclarationError, LogicalType, LogicalTypeId, PhysicalType};
pub use charset::TextCollation;

/// The session semantics used by every scalar expression in one execution.
#[derive(Clone, Copy, Default)]
pub struct EvalContext<'a> {
    pub time_zone: Option<&'a dyn TimestampTimeZone>,
    /// Statement start in UTC microseconds since the Unix epoch.
    pub statement_timestamp: Option<i64>,
    pub warning: Option<&'a dyn Fn(Warning<'_>)>,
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
    left: ScalarValueView<'_>,
    right: ScalarValueView<'_>,
    collation: Option<TextCollation>,
) -> Result<Ordering, Error> {
    match collation {
        None => Ok(left.compare(right)?),
        Some(collation) => match (left, right) {
            (ScalarValueView::Text { bytes: left, .. }, ScalarValueView::Text { bytes: right, .. }) => {
                Ok(collation.compare(left, right))
            }
            _ => Err(Error::TypeMismatch),
        },
    }
}

fn equals_in_choice(
    left: ScalarValueView<'_>,
    right: ScalarValueView<'_>,
    collation: Option<TextCollation>,
    fixed_scale: Option<u8>,
    zone: Option<&dyn TimestampTimeZone>,
) -> Result<bool, Error> {
    if let Some(scale) = fixed_scale {
        return Ok(compare_fixed_double(left, right, scale)?.is_eq());
    }
    use ScalarValueView::{Bit, Decimal as DecimalValue, Float32, Float64, Signed, Unsigned};
    Ok(match (left, right) {
        (Float32 { .. } | Float64 { .. }, _) | (_, Float32 { .. } | Float64 { .. }) => {
            ScalarValue::double(left.to_double()?)
                .view()
                .compare(ScalarValue::double(right.to_double()?).view())?
                .is_eq()
        }
        (Signed { value, .. }, DecimalValue { value: decimal, .. })
        | (DecimalValue { value: decimal, .. }, Signed { value, .. }) => {
            Decimal::from_integer(i128::from(value))
                .compare(&decimal.as_decimal())
                .is_eq()
        }
        (Unsigned { value, .. } | Bit { value, .. }, DecimalValue { value: decimal, .. })
        | (DecimalValue { value: decimal, .. }, Unsigned { value, .. } | Bit { value, .. }) => {
            Decimal::from_integer(i128::from(value))
                .compare(&decimal.as_decimal())
                .is_eq()
        }
        (ScalarValueView::Temporal { value: left, .. }, ScalarValueView::Temporal { value: right, .. }) => {
            compare_temporal_in_choice(left, right, zone)?.is_eq()
        }
        _ => compare_with_collation(left, right, collation)?.is_eq(),
    })
}

fn compare_fixed_double(left: ScalarValueView<'_>, right: ScalarValueView<'_>, scale: u8) -> Result<Ordering, Error> {
    const POWERS: [f64; 31] = [
        1e1, 1e2, 1e3, 1e4, 1e5, 1e6, 1e7, 1e8, 1e9, 1e10, 1e11, 1e12, 1e13,
        1e14, 1e15, 1e16, 1e17, 1e18, 1e19, 1e20, 1e21, 1e22, 1e23, 1e24, 1e25,
        1e26, 1e27, 1e28, 1e29, 1e30, 1e31,
    ];
    let tolerance = 5.0 / POWERS.get(usize::from(scale)).ok_or(Error::TypeMismatch)?;
    let left = left.to_double()?;
    let right = right.to_double()?;
    Ok(if (left - right).abs() < tolerance { Ordering::Equal } else { ScalarValue::double(left).view().compare(ScalarValue::double(right).view())? })
}

fn compare_bound(
    left: ScalarValueView<'_>,
    bound: ScalarValueView<'_>,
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
        | (_, Temporal::CalendarDate(_) | Temporal::CalendarDateTime(_)) => {
            DateRepresentation::Calendar
        }
        _ => DateRepresentation::Epoch,
    };
    let precision = types::LogicalType::check_fractional_seconds(u64::from(
        types::LogicalType::MAX_FRACTIONAL_SECONDS,
    ))
    .expect("maximum fractional precision is valid");
    let as_datetime = |value: Temporal| {
        value
            .assign(
                LogicalTypeId::DateTime,
                precision,
                FractionalSecondsMode::Round,
                dates,
                TemporalInputs {
                    time_zone: zone,
                    ..TemporalInputs::default()
                },
                OverflowPolicy::Error,
            )?
            .ok_or(Error::InvalidTemporal)
    };
    as_datetime(left)?
        .compare(as_datetime(right)?)
        .ok_or(Error::TypeMismatch)
}

fn canonical_datetime(
    bytes: &[u8],
    precision: u8,
    mode: FractionalSecondsMode,
) -> Option<Temporal> {
    if matches!(bytes, b"0000-00-00" | b"0000-00-00 00:00:00") {
        return Some(Temporal::DateTime(None));
    }
    Temporal::parse_canonical_literal(
        bytes,
        LogicalTypeId::DateTime,
        precision,
        DateRepresentation::Epoch,
        mode,
    )
    .or_else(|| {
        Temporal::parse_canonical_literal(
            bytes,
            LogicalTypeId::Date,
            0,
            DateRepresentation::Epoch,
            mode,
        )
    })
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Error {
    InvalidProgram,
    ProgramLimit,
    MissingInput,
    InvalidRow,
    TypeMismatch,
    InvalidTemporal,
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
        width: LogicalTypeId,
        value: i64,
    },
    UnsignedOutOfRange {
        width: LogicalTypeId,
        value: u64,
    },
}

impl From<values::Error> for Error {
    fn from(error: values::Error) -> Self {
        match error {
            values::Error::InvalidRow => Self::InvalidRow,
            values::Error::MissingInput => Self::MissingInput,
            values::Error::TypeMismatch => Self::TypeMismatch,
            values::Error::FloatOutOfRange => Self::FloatOutOfRange,
            values::Error::InvalidTemporal => Self::InvalidTemporal,
            values::Error::MissingStatementTimestamp => Self::InvalidProgram,
            values::Error::UnexpectedTimeZoneTransition => Self::UnexpectedTimeZoneTransition,
        }
    }
}

pub fn cast_integer(
    target: LogicalTypeId,
    value: &ScalarValue,
    overflow: OverflowPolicy,
) -> Result<ScalarValue, Error> {
    if target.integer_bits().is_none() {
        return Err(Error::TypeMismatch);
    }
    match &value.view() {
        ScalarValueView::Null(_) => Ok(ScalarValue::NULL),
        ScalarValueView::Signed { value, .. } => exact_to_integer(target, i128::from(*value), overflow),
        ScalarValueView::Unsigned { value, .. } => {
            exact_to_integer(target, i128::from(*value), overflow)
        }
        ScalarValueView::Bit { value, .. } => {
            let value = match target {
                id if id.is_signed_integer() => i128::from(*value as i64),
                _ => i128::from(*value),
            };
            exact_to_integer(target, value, overflow)
        }
        ScalarValueView::Decimal { value, .. } => {
            let value = value.as_decimal();
            let rounded = if target.is_unsigned_integer() && value.is_negative() {
                // A negative DECIMAL is outside the unsigned domain even when it rounds to zero.
                -1
            } else {
                value.round_to_i128_saturating()
            };
            exact_to_integer(target, rounded, overflow)
        }
        ScalarValueView::Float32 { value, .. } => {
            floating_to_integer(target, f64::from(*value), overflow)
        }
        ScalarValueView::Float64 { value, .. } => floating_to_integer(target, *value, overflow),
        _ => Err(Error::TypeMismatch),
    }
}

fn cast_bit(target: u8, value: &ScalarValue, overflow: OverflowPolicy) -> Result<ScalarValue, Error> {
    let bits = match &value.view() {
        ScalarValueView::Null(_) => return Ok(ScalarValue::NULL),
        ScalarValueView::Binary { bytes, .. } if bytes.len() <= 8 => bytes
            .iter()
            .fold(0, |bits, &byte| (bits << 8) | u64::from(byte)),
        ScalarValueView::Decimal { .. } => cast_integer(LogicalTypeId::U64, value, overflow)?
            .view()
            .integer_bits()?,
        _ => value.view().integer_bits()?,
    };
    let max = LogicalType::bit_max(target).ok_or(Error::TypeMismatch)?;
    if bits > max && overflow == OverflowPolicy::Error {
        return Err(Error::ValueTooLong);
    }
    Ok(ScalarValue::bit_value(target,bits.min(max))?)
}

fn exact_to_integer(
    target: LogicalTypeId,
    value: i128,
    overflow: OverflowPolicy,
) -> Result<ScalarValue, Error> {
    match target {
        width if width.is_signed_integer() => {
            let (min, max) = width.integer_bounds().ok_or(Error::TypeMismatch)?;
            let clamped = value.clamp(min, max);
            if clamped != value && overflow == OverflowPolicy::Error {
                return Err(i64::try_from(value).map_or(
                    Error::IntegerDomainOutOfRange,
                    |value| Error::SignedOutOfRange { width, value },
                ));
            }
            Ok(ScalarValue::bigint(clamped as i64))
        }
        width => {
            let clamped = value.clamp(0, width.integer_bounds().ok_or(Error::TypeMismatch)?.1);
            if clamped != value && overflow == OverflowPolicy::Error {
                return Err(u64::try_from(value).map_or(
                    Error::IntegerDomainOutOfRange,
                    |value| Error::UnsignedOutOfRange { width, value },
                ));
            }
            Ok(ScalarValue::unsigned(clamped as u64))
        }
    }
}

fn floating_to_integer(
    target: LogicalTypeId,
    value: f64,
    overflow: OverflowPolicy,
) -> Result<ScalarValue, Error> {
    const I64_BOUND: f64 = 9_223_372_036_854_775_808.0;
    const U64_BOUND: f64 = 18_446_744_073_709_551_616.0;
    let rounded = value.round_ties_even();
    let (value, in_range) = match target {
        id if id.is_signed_integer() => {
            // A floating-point representation of INT64_MAX is exactly 2^63.
            (
                ScalarValue::bigint(rounded as i64),
                (-I64_BOUND..=I64_BOUND).contains(&rounded),
            )
        }
        _ => (
            ScalarValue::unsigned(rounded as u64),
            (0.0..U64_BOUND).contains(&rounded),
        ),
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
    fn result(self) -> Result<ScalarValue, Error> {
        match self {
            Self::Null | Self::Statement => Ok(ScalarValue::NULL),
            Self::Error => Err(Error::DivisionByZero),
        }
    }
}

#[derive(Clone, Debug, Eq, Hash, PartialEq)]
pub enum BinaryOp {
    AddSigned,
    SubSigned,
    MulSigned,
    DivSigned(DivisionByZero),
    ModSigned(DivisionByZero),
    Unsigned(IntegerOperation, DivisionByZero),
    BitDivision(DivisionByZero),
    Floating(FloatingOperation, DivisionByZero),
    Decimal(DecimalOp, LogicalType),
    Bitwise(BitwiseOp),
    Compare(Comparison),
    CompareText(Comparison, TextCollation),
    CompareFixedDouble(Comparison, u8),
}

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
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
        left: &ScalarValue,
        right: &ScalarValue,
        zero: DivisionByZero,
    ) -> Result<ScalarValue, Error> {
        let (single_precision, left_bits, right_bits) = match (&left.view(), &right.view()) {
            (
                &ScalarValueView::Float32 { value: left, .. },
                &ScalarValueView::Float32 { value: right, .. },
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
                &ScalarValueView::Float64 { value: left, .. },
                &ScalarValueView::Float64 { value: right, .. },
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

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub enum BitwiseOp {
    And,
    Or,
    Xor,
    LeftShift,
    RightShift,
}

fn decimal_operand(value: &ScalarValue) -> Result<std::borrow::Cow<'_, Decimal>, Error> {
    use std::borrow::Cow;
    match &value.view() {
        ScalarValueView::Decimal { value, .. } => Ok(value.as_decimal()),
        ScalarValueView::Signed { value, .. } => {
            Ok(Cow::Owned(Decimal::from_integer(i128::from(*value))))
        }
        ScalarValueView::Unsigned { value, .. } | ScalarValueView::Bit { value, .. } => {
            Ok(Cow::Owned(Decimal::from_integer(i128::from(*value))))
        }
        _ => Err(Error::TypeMismatch),
    }
}

impl BinaryOp {
    fn skips_null_right(&self) -> bool {
        match self {
            Self::Compare(op) | Self::CompareText(op, _) | Self::CompareFixedDouble(op, _) => {
                *op != Comparison::NullSafeEq
            }
            Self::Bitwise(_) => true,
            _ => false,
        }
    }

    fn compare(&self, left: ScalarValueView<'_>, right: ScalarValueView<'_>) -> Result<ScalarValue, Error> {
        let operator = match *self {
            Self::Compare(operator)
            | Self::CompareText(operator, _)
            | Self::CompareFixedDouble(operator, _) => operator,
            _ => return Err(Error::TypeMismatch),
        };
        if left.is_null() || right.is_null() {
            return Ok(if operator == Comparison::NullSafeEq {
                Truth::from(left.is_null() && right.is_null()).into()
            } else {
                ScalarValue::NULL
            });
        }
        let order = match *self {
            Self::CompareText(_, collation) => {
                compare_with_collation(left, right, Some(collation))?
            }
            Self::CompareFixedDouble(_, scale) => compare_fixed_double(left, right, scale)?,
            _ => left.compare(right)?,
        };
        Ok(Truth::from(operator.test(order)).into())
    }

    pub fn apply(&self, left: &ScalarValue, right: &ScalarValue) -> Result<ScalarValue, Error> {
        use BinaryOp::*;

        match *self {
            Compare(_) | CompareText(..) | CompareFixedDouble(..) => {
                self.compare(left.view(), right.view())
            }
            _ if left.is_null() || right.is_null() => Ok(ScalarValue::NULL),
            Floating(operation, zero) => operation.apply(left, right, zero),
            BitDivision(zero) => Unsigned(IntegerOperation::Div, zero)
                .apply(left, right)
                .map_err(|error| match error {
                    Error::MixedIntegerOverflow { .. } => Error::BitDivisionOutOfRange,
                    error => error,
                }),
            Bitwise(op) => {
                let left = left.view().integer_bits()?;
                let right = right.view().integer_bits()?;
                let bits = match op {
                    BitwiseOp::And => left & right,
                    BitwiseOp::Or => left | right,
                    BitwiseOp::Xor => left ^ right,
                    BitwiseOp::LeftShift if right < 64 => left << right,
                    BitwiseOp::RightShift if right < 64 => left >> right,
                    BitwiseOp::LeftShift | BitwiseOp::RightShift => 0,
                };
                Ok(ScalarValue::unsigned(bits))
            }
            Decimal(operation, ref result_type) => {
                let left = decimal_operand(left)?;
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
            SubSigned
                if matches!(left.view(), ScalarValueView::Unsigned { .. })
                    || matches!(right.view(), ScalarValueView::Unsigned { .. }) =>
            {
                let as_integer = |value: &ScalarValue| match &value.view() {
                    ScalarValueView::Signed { value, .. } => Ok(i128::from(*value)),
                    ScalarValueView::Unsigned { value, .. } => Ok(i128::from(*value)),
                    _ => Err(Error::TypeMismatch),
                };
                let (left, right) = (as_integer(left)?, as_integer(right)?);
                i64::try_from(left - right)
                    .map(ScalarValue::bigint)
                    .map_err(|_| Error::SignedSubtractOverflow { left, right })
            }
            AddSigned | SubSigned | MulSigned | DivSigned(_) | ModSigned(_) => {
                if let (
                    ModSigned(policy),
                    ScalarValueView::Signed { value: left, .. },
                    ScalarValueView::Unsigned { value: right, .. },
                ) = (self, &left.view(), &right.view())
                {
                    return if *right == 0 {
                        policy.result()
                    } else {
                        Ok(ScalarValue::bigint(
                            (i128::from(*left) % i128::from(*right)) as i64,
                        ))
                    };
                }
                let (
                    ScalarValueView::Signed { value: left, .. },
                    ScalarValueView::Signed { value: right, .. },
                ) = (&left.view(), &right.view())
                else {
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
                    .map(ScalarValue::bigint)
                    .ok_or(Error::Overflow { operation, left: *left, right: *right })
            }
            Unsigned(operation, policy) => {
                let mixed = match (&left.view(), &right.view()) {
                    (
                        ScalarValueView::Signed { value: signed, .. },
                        ScalarValueView::Unsigned {
                            value: unsigned, ..
                        },
                    ) => Some((*signed, *unsigned, true)),
                    (
                        ScalarValueView::Unsigned {
                            value: unsigned, ..
                        },
                        ScalarValueView::Signed { value: signed, .. },
                    ) => Some((*signed, *unsigned, false)),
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
                        .map(ScalarValue::unsigned)
                        .ok_or(Error::MixedIntegerOverflow {
                            operation,
                            signed,
                            unsigned,
                            signed_left,
                        });
                }
                let (
                    ScalarValueView::Unsigned { value: left, .. },
                    ScalarValueView::Unsigned { value: right, .. },
                ) = (&left.view(), &right.view())
                else {
                    return Err(Error::TypeMismatch);
                };
                if *right == 0 && matches!(operation, IntegerOperation::Div | IntegerOperation::Mod)
                {
                    return policy.result();
                }
                operation
                    .checked_unsigned(*left, *right)
                    .map(ScalarValue::unsigned)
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

fn assign_floating(
    value: ScalarValue,
    target: &LogicalType,
    overflow: OverflowPolicy,
) -> Result<ScalarValue, Error> {
    if value.is_null() {
        return Ok(value);
    }
    let number = value.view().to_double()?;
    let single = target.physical_type() == PhysicalType::F32;
    let at_target_width = |number: f64| {
        if single {
            f64::from(number as f32)
        } else {
            number
        }
    };
    let max = if single {
        f64::from(f32::MAX)
    } else {
        f64::MAX
    };
    let min = if matches!(
        target.id(),
        LogicalTypeId::UnsignedF32 | LogicalTypeId::UnsignedF64
    ) {
        0.0
    } else {
        -max
    };
    let mut number = at_target_width(checked_floating_range(number, min, max, overflow)?);
    if let Some((digits, scale)) = target.floating_fixed_digits().zip(target.floating_scale()) {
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
    let result = if single {
        ScalarValue::float(number as f32)
    } else {
        ScalarValue::double(number)
    };
    Ok(result.with_type(target)?)
}

fn numeric_function(value: ScalarValue, result: &LogicalType, places: Option<i64>) -> Result<ScalarValue, Error> {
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
        return Ok(value);
    }
    // Exclude TIME, BIT and SET before selecting the numeric implementation.
    if !result.id().is_numeric() {
        return Err(Error::TypeMismatch);
    }
    match (result.physical_type(), value.view()) {
        (PhysicalType::I64, ScalarValueView::Signed { value, .. })
            if result.id().is_signed_integer() =>
        {
            let magnitude = i128::from(rounded(value.unsigned_abs())?);
            let value = if places.is_some() && value < 0 {
                -magnitude
            } else {
                magnitude
            };
            Ok(ScalarValue::bigint(
                i64::try_from(value).map_err(|_| Error::NumericFunctionOverflow)?,
            ))
        }
        (PhysicalType::U64, ScalarValueView::Unsigned { value, .. }) => {
            Ok(ScalarValue::unsigned(rounded(value)?))
        }
        (_, ScalarValueView::Decimal { value, .. }) => {
            let result_type = result;
            let value = value.as_decimal();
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
    target: &LogicalType,
    overflow: OverflowPolicy,
    assignment: CharacterAssignment,
) -> Result<ScalarValue, Error> {
    let width = target.max_chars().ok_or(Error::TypeMismatch)? as usize;
    let pad = matches!(assignment, CharacterAssignment::Fixed { pad: true });
    if !pad && bytes.len() <= width {
        return Ok(ScalarValue::bytes(target, bytes)?);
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
    Ok(ScalarValue::bytes(target, bytes)?)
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

/// Position in the input row of a physical operator.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct InputSlot(pub usize);

#[derive(Clone, Debug)]
pub enum PhysicalExprKind<T = Arc<PhysicalExpr>> {
    Input(InputSlot),
    Parameter {
        slot: usize,
        expected: Option<LogicalType>,
    },
    Constant(ScalarValue),
    StatementTimestamp {
        utc: bool,
        precision: u8,
        dates: DateRepresentation,
    },
    FromUnixTime {
        seconds: T,
        precision: u8,
    },
    UnixTimestamp {
        local: Option<T>,
        decimal: Option<LogicalType>,
    },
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
        input: T,
        lower: T,
        upper: T,
        collations: [Option<TextCollation>; 2],
        fixed_scales: [Option<u8>; 2],
        negated: bool,
    },
    In {
        input: T,
        members: Vec<T>,
        collation: Option<TextCollation>,
        fixed_scales: Vec<Option<u8>>,
        negated: bool,
    },
    FirstNonNull {
        inputs: Vec<T>,
        text_type: Option<TextCollation>,
    },
    Absolute { input: T, result: LogicalType },
    Round { input: T, places: Option<T>, result: LogicalType },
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
        target: LogicalType,
        overflow: OverflowPolicy,
    },
    NegateDouble(T),
    Sqrt(T),
    Substring {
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
        target: LogicalType,
        overflow: OverflowPolicy,
        assignment: CharacterAssignment,
    },
    AssignText {
        input: T,
        target: LogicalType,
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
        target: TextCollation,
    },
    ConvertUtf8 {
        input: T,
        target: TextCollation,
    },
    CastDateTime {
        input: T,
        precision: u8,
    },
    CastInteger {
        input: T,
        target: LogicalTypeId,
        overflow: OverflowPolicy,
    },
    CastBit {
        input: T,
        target: u8,
        overflow: OverflowPolicy,
    },
    AssignTemporal {
        input: T,
        target: LogicalType,
        mode: FractionalSecondsMode,
        dates: DateRepresentation,
        overflow: OverflowPolicy,
    },
    AssignSqlValue { input: T, target: LogicalType },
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
        target: LogicalType,
        overflow: OverflowPolicy,
    },
    CastEnumSet {
        input: T,
        target: LogicalType,
        overflow: OverflowPolicy,
    },
    EnumSetToText {
        input: T,
        source: LogicalType,
        text_type: TextCollation,
    },
    Case {
        selector: Option<CaseSelector<T>>,
        arms: Vec<(T, T)>,
        otherwise: Option<T>,
        text_type: Option<TextCollation>,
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
            Self::StatementTimestamp { utc, precision, dates } => PhysicalExprKind::StatementTimestamp { utc, precision, dates },
            Self::FromUnixTime { seconds, precision } => PhysicalExprKind::FromUnixTime {
                seconds: map(seconds)?, precision,
            },
            Self::UnixTimestamp { local, decimal } => PhysicalExprKind::UnixTimestamp {
                local: local.map(&mut map).transpose()?,
                decimal,
            },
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
            Self::Between { input, lower, upper, collations, fixed_scales, negated } => PhysicalExprKind::Between {
                input: map(input)?,
                lower: map(lower)?,
                upper: map(upper)?,
                collations,
                fixed_scales,
                negated,
            },
            Self::In { input, members, collation, fixed_scales, negated } => PhysicalExprKind::In {
                input: map(input)?,
                members: members.into_iter().map(&mut map).collect::<Result<_, _>>()?,
                collation,
                fixed_scales,
                negated,
            },
            Self::FirstNonNull { inputs, text_type } => PhysicalExprKind::FirstNonNull {
                inputs: inputs.into_iter().map(&mut map).collect::<Result<_, _>>()?,
                text_type,
            },
            Self::Absolute { input, result } => PhysicalExprKind::Absolute { input: map(input)?, result },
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
            Self::Substring { input, position, length, text_type } => PhysicalExprKind::Substring {
                input: map(input)?,
                position: map(position)?,
                length: length.map(&mut map).transpose()?,
                text_type,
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
            | Self::StatementTimestamp { .. }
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
            | Self::EnumSetToText { input, .. } => {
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
            | Self::Concat { inputs, .. } => {
                inputs.iter().for_each(&mut visit);
            }
            Self::Round { input, places, .. } => {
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

    pub fn assignment(input: T, target: &LogicalType, overflow: OverflowPolicy) -> Option<Self> {
        use PhysicalType::*;
        Some(match target.physical_type() {
            I64 | U64 if let Some(target) = target.integer_id() => Self::CastInteger {
                input,
                target,
                overflow,
            },
            U64 => Self::CastBit {
                input,
                target: target.bit_width()?,
                overflow,
            },
            I32 | I64 | I128 | I256 if target.decimal_parts().is_some() => Self::AssignDecimal {
                input,
                target: target.clone(),
                overflow,
            },
            I32 | I64 | U16 if target.is_temporal() => Self::AssignTemporal {
                input,
                target: target.clone(),
                mode: FractionalSecondsMode::Round,
                dates: DateRepresentation::Epoch,
                overflow,
            },
            F32 | F64 => Self::AssignFloating {
                input,
                target: target.clone(),
                overflow,
            },
            Bytes if target.max_chars().is_some() => Self::AssignCharacter {
                input,
                target: target.clone(),
                overflow,
                assignment: if target.id() == LogicalTypeId::Char {
                    CharacterAssignment::Fixed { pad: false }
                } else {
                    CharacterAssignment::Varying
                },
            },
            Bytes if target.id().is_text_lob() => Self::AssignText {
                input,
                target: target.clone(),
                overflow,
            },
            Bytes => match target.id() {
                LogicalTypeId::Json => Self::AssignJson(input),
                LogicalTypeId::Geometry => Self::AssignGeometry(input),
                _ => {
                    let max_bytes = target.max_bytes().filter(|_| target.is_binary_string())?;
                    Self::AssignBinary {
                        input,
                        max_bytes,
                        overflow,
                    }
                }
            },
            Null | I32 | I64 | U16 | I128 | I256 => return None,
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

type ProjectionMemo = std::cell::RefCell<Vec<Option<ScalarValue>>>;

enum EvalValue<'a> {
    Borrowed(ScalarValueView<'a>),
    Shared(&'a ScalarValue),
    Owned(ScalarValue),
}

impl EvalValue<'_> {
    fn as_ref(&self) -> ScalarValueView<'_> {
        match self {
            Self::Borrowed(value) => *value,
            Self::Shared(value) => value.view(),
            Self::Owned(value) => value.view(),
        }
    }

    fn into_owned(self) -> ScalarValue {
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
        if depth > MAX_DEPTH || size > MAX_EVALUATION_NODES {
            return Err(Error::ProgramLimit);
        }
        Ok(Arc::new(Self { kind, projection_slot, depth, size }))
    }

    pub fn input(slot: InputSlot) -> Arc<Self> {
        Arc::new(Self { kind: PhysicalExprKind::Input(slot), projection_slot: None, depth: 1, size: 1 })
    }

    pub fn constant(value: ScalarValue) -> Arc<Self> {
        Arc::new(Self { kind: PhysicalExprKind::Constant(value), projection_slot: None, depth: 1, size: 1 })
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
        input: impl Fn(InputSlot) -> Result<ScalarValueView<'a>, Error>,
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
        input: impl Fn(InputSlot) -> Result<ScalarValueView<'a>, Error>,
        parameters: &'a [ScalarValue],
        context: EvalContext<'_>,
        mut write: impl FnMut(usize, ScalarValue) -> Result<(), Error>,
    ) -> Result<(), Error> {
        let memo = (slots != 0).then(|| std::cell::RefCell::new(vec![None; slots]));
        let input = |slot| input(slot).map(EvalValue::Borrowed);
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
        self.eval(&|slot| inputs.get(slot.0).map(EvalValue::Shared).ok_or(Error::MissingInput), parameters, context, None)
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
        self.evaluate_with_borrowed_input(|slot| Ok(row.value(slot.0)?), parameters, context)
    }

    pub fn evaluate_with_input(
        &self,
        input: impl Fn(InputSlot) -> Result<ScalarValue, Error>,
        parameters: &[ScalarValue],
        context: EvalContext<'_>,
    ) -> Result<ScalarValue, Error> {
        self.eval(&|slot| input(slot).map(EvalValue::Owned), parameters, context, None)
    }

    pub fn evaluate_with_borrowed_input<'a>(
        &'a self,
        input: impl Fn(InputSlot) -> Result<ScalarValueView<'a>, Error>,
        parameters: &'a [ScalarValue],
        context: EvalContext<'_>,
    ) -> Result<ScalarValue, Error> {
        self.eval(&|slot| input(slot).map(EvalValue::Borrowed), parameters, context, None)
    }

    pub fn evaluate_without_row(&self, parameters: &[ScalarValue], context: EvalContext<'_>) -> Result<ScalarValue, Error> {
        self.eval(&|_| Err(Error::MissingInput), parameters, context, None)
    }

    fn operand<'a>(
        &'a self,
        input: &impl Fn(InputSlot) -> Result<EvalValue<'a>, Error>,
        parameters: &'a [ScalarValue],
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
        input: &impl Fn(InputSlot) -> Result<EvalValue<'a>, Error>,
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
            PhysicalExprKind::FromUnixTime { seconds, precision } => {
                const MICROS_PER_SECOND: i64 = 1_000_000;
                let seconds = operand(seconds)?;
                let micros = match seconds.as_ref() {
                    ScalarValueView::Signed { value: seconds, .. } => {
                        seconds.checked_mul(MICROS_PER_SECOND)
                    }
                    ScalarValueView::Unsigned { value: seconds, .. } => i64::try_from(seconds)
                        .ok()
                        .and_then(|seconds| seconds.checked_mul(MICROS_PER_SECOND)),
                    ScalarValueView::Decimal { value: seconds, .. } => {
                        seconds.as_decimal().truncated_coefficient_i64(6)
                    }
                    ScalarValueView::Null(_) => None,
                    _ => return Err(Error::TypeMismatch),
                };
                let Some(micros) = micros.filter(|micros| *micros >= 0) else {
                    return Ok(ScalarValue::NULL);
                };
                Ok(Temporal::Timestamp(Some(micros))
                    .assign(
                        LogicalTypeId::DateTime,
                        *precision,
                        FractionalSecondsMode::Truncate,
                        DateRepresentation::Epoch,
                        context.temporal(),
                        OverflowPolicy::Error,
                    )?
                    .map_or(ScalarValue::NULL, ScalarValue::temporal))
            }
            PhysicalExprKind::UnixTimestamp { local, decimal } => {
                const MICROS_PER_SECOND: i64 = 1_000_000;
                let micros = if let Some(local) = local {
                    let local = operand(local)?;
                    let value = match local.as_ref() {
                        ScalarValueView::Null(_) => return Ok(ScalarValue::NULL),
                        ScalarValueView::Temporal { value, .. } => value,
                        _ => return Err(Error::TypeMismatch),
                    };
                    let precision = types::LogicalType::check_fractional_seconds(6).unwrap();
                    let converted = value.assign(
                        LogicalTypeId::Timestamp,
                        precision,
                        FractionalSecondsMode::Truncate,
                        DateRepresentation::Epoch,
                        context.temporal(),
                        OverflowPolicy::Clamp,
                    );
                    match (value, converted) {
                        (_, Ok(Some(Temporal::Timestamp(value)))) => value.unwrap_or(0),
                        // UNIX_TIMESTAMP preserves the local value in a clock gap.
                        (Temporal::DateTime(Some(local)), Err(values::Error::InvalidTemporal)) => local,
                        (_, Ok(None)) => return Ok(ScalarValue::NULL),
                        (_, Ok(Some(_))) => return Err(Error::TypeMismatch),
                        (_, Err(error)) => return Err(error.into()),
                    }
                } else {
                    context.statement_timestamp.ok_or(Error::MissingInput)?
                }
                .max(0);
                match decimal {
                    Some(target) => {
                        let scale = types::LogicalType::MAX_FRACTIONAL_SECONDS
                            .checked_sub(target.decimal_scale().ok_or(Error::TypeMismatch)?)
                            .ok_or(Error::TypeMismatch)?;
                        let unit = 10_i64.pow(u32::from(scale));
                        Decimal::from_coefficient((micros / unit).into(), target)
                            .map_err(Error::Decimal)
                            .and_then(|value| Ok(ScalarValue::decimal_with_type(target, value)?))
                    }
                    None => Ok(ScalarValue::bigint(micros / MICROS_PER_SECOND)),
                }
            }
            PhysicalExprKind::StatementTimestamp { utc, precision, dates } => {
                let timestamp = context.statement_timestamp.ok_or(Error::MissingInput)?;
                let mut temporal = context.temporal();
                if *utc {
                    temporal.time_zone = None;
                }
                Temporal::Timestamp(Some(timestamp))
                    .assign(
                        LogicalTypeId::DateTime,
                        *precision,
                        FractionalSecondsMode::Truncate,
                        *dates,
                        temporal,
                        OverflowPolicy::Error,
                    )?
                    .map(ScalarValue::temporal)
                    .ok_or(Error::InvalidTemporal)
            }
            PhysicalExprKind::Binary(
                op @ (BinaryOp::Compare(_)
                | BinaryOp::CompareText(..)
                | BinaryOp::CompareFixedDouble(..)),
                left,
                right,
            ) => {
                let left = operand(left)?;
                if left.as_ref().is_null() && op.skips_null_right() {
                    return Ok(ScalarValue::NULL);
                }
                op.compare(left.as_ref(), operand(right)?.as_ref())
            }
            PhysicalExprKind::Binary(op, left, right) => {
                let left = child(left)?;
                if left.is_null() && op.skips_null_right() {
                    return Ok(ScalarValue::NULL);
                }
                let operator = match (op, context.division_by_zero_is_error) {
                    (BinaryOp::DivSigned(DivisionByZero::Statement), true) => {
                        &BinaryOp::DivSigned(DivisionByZero::Error)
                    }
                    (BinaryOp::ModSigned(DivisionByZero::Statement), true) => {
                        &BinaryOp::ModSigned(DivisionByZero::Error)
                    }
                    _ => op,
                };
                operator.apply(&left, &child(right)?)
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
                        Truth::Unknown => return Ok(ScalarValue::NULL),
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
            PhysicalExprKind::Between { input, lower, upper, collations, fixed_scales, negated } => {
                let value = operand(input)?;
                let value = value.as_ref();
                if value.is_null() {
                    return Ok(ScalarValue::NULL);
                }
                // Both bounds are evaluated for a non-NULL value.
                let lower = operand(lower)?;
                let lower = lower.as_ref();
                let upper = operand(upper)?;
                let upper = upper.as_ref();
                let result = if (!lower.is_null()
                    && compare_bound(value, lower, collations[0], fixed_scales[0])?.is_lt())
                    || (!upper.is_null()
                        && compare_bound(value, upper, collations[1], fixed_scales[1])?.is_gt())
                {
                    Truth::False
                } else if lower.is_null() || upper.is_null() {
                    Truth::Unknown
                } else {
                    Truth::True
                };
                Ok(if *negated { result.negated() } else { result }.into())
            }
            PhysicalExprKind::In { input, members, collation, fixed_scales, negated } => {
                let value = operand(input)?;
                let value = value.as_ref();
                if value.is_null() {
                    return Ok(ScalarValue::NULL);
                }
                let mut contains_null = false;
                for (index, id) in members.iter().enumerate() {
                    context.check_iteration(index)?;
                    let member = operand(id)?;
                    let member = member.as_ref();
                    if member.is_null() {
                        contains_null = true;
                    } else if equals_in_choice(
                        value, member, *collation, fixed_scales.get(index).copied().flatten(), context.time_zone,
                    )? {
                        return Ok(Truth::from(!*negated).into());
                    }
                }
                Ok(if contains_null { Truth::Unknown } else { Truth::from(*negated) }.into())
            }
            PhysicalExprKind::FirstNonNull { inputs, text_type } => {
                for (index, id) in inputs.iter().enumerate() {
                    context.check_iteration(index)?;
                    let value = child(id)?;
                    if !value.is_null() {
                        return Ok(value.with_text_type(*text_type));
                    }
                }
                Ok(ScalarValue::NULL)
            }
            PhysicalExprKind::Absolute { input, result } => {
                let value = child(input)?;
                numeric_function(value, result, None)
            }
            PhysicalExprKind::Round { input, places, result } => {
                let value = child(input)?;
                let places = match places.as_ref().map(child).transpose()?.as_ref().map(ScalarValue::view) {
                    None => 0,
                    Some(ScalarValueView::Null(_)) => return Ok(ScalarValue::NULL),
                    Some(ScalarValueView::Signed { value: places, .. }) => places,
                    Some(ScalarValueView::Unsigned { value: places, .. }) => {
                        i64::try_from(places).unwrap_or(i64::MAX)
                    }
                    _ => return Err(Error::TypeMismatch),
                };
                numeric_function(value, result, Some(places))
            }
            PhysicalExprKind::CollationLabel { input, label } => {
                operand(input)?;
                Ok(label.clone())
            }
            PhysicalExprKind::ByteLength(id) | PhysicalExprKind::CharacterLength(id) => {
                let digits = |value: u64| value.checked_ilog10().unwrap_or(0) as usize + 1;
                let length = match operand(id)?.as_ref() {
                    ScalarValueView::Null(_) => return Ok(ScalarValue::NULL),
                    ScalarValueView::Text { bytes, .. }
                        if matches!(kind, PhysicalExprKind::CharacterLength(_)) =>
                    {
                        let mut count = 0;
                        for _ in utf8_character_widths(bytes) {
                            if count % 1024 == 0 {
                                context.control.check().map_err(Error::Interrupted)?;
                            }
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
                    ScalarValueView::Unsigned { value, .. } => digits(value),
                    ScalarValueView::Decimal { value, .. } => value.as_decimal().to_sql_text().len(),
                    _ => return Err(Error::TypeMismatch),
                };
                Ok(ScalarValue::bigint(i64::try_from(length).map_err(|_| Error::StringTooLong)?))
            }
            PhysicalExprKind::ToDouble(id) => match child(id)?.view() {
                ScalarValueView::Null(_) => Ok(ScalarValue::NULL),
                value => Ok(ScalarValue::double(value.to_double()?)),
            },
            PhysicalExprKind::ToFloat { input, overflow } => {
                assign_floating(child(input)?, &LogicalType::F32, *overflow)
            }
            PhysicalExprKind::AssignFloating {
                input,
                target,
                overflow,
            } => assign_floating(child(input)?, target, *overflow),
            PhysicalExprKind::NegateDouble(input) => match child(input)?.view() {
                ScalarValueView::Null(_) => Ok(ScalarValue::NULL),
                ScalarValueView::Float64 { value, .. } => Ok(ScalarValue::double(-value)),
                _ => Err(Error::TypeMismatch),
            },
            PhysicalExprKind::Sqrt(id) => match child(id)?.view() {
                ScalarValueView::Null(_) => Ok(ScalarValue::NULL),
                ScalarValueView::Float64 { value, .. } if value < 0.0 => Ok(ScalarValue::NULL),
                ScalarValueView::Float64 { value, .. } => Ok(ScalarValue::double(value.sqrt())),
                _ => Err(Error::TypeMismatch),
            },
            PhysicalExprKind::Substring { input, position, length, text_type } => {
                let input = child(input)?;
                let position = child(position)?;
                let length = length.as_ref().map(child).transpose()?.unwrap_or(ScalarValue::bigint(i64::MAX));
                if input.is_null() || position.is_null() || length.is_null() {
                    return Ok(ScalarValue::NULL);
                }
                let (
                    ScalarValueView::Signed {
                        value: position, ..
                    },
                    ScalarValueView::Signed { value: length, .. },
                ) = (position.view(), length.view())
                else {
                    return Err(Error::TypeMismatch);
                };
                match (input.view(), text_type) {
                    (ScalarValueView::Binary { bytes, .. }, None) => Ok(ScalarValue::binary(Arc::from(
                        substring(bytes, position, length, false),
                    ))),
                    (ScalarValueView::Text { bytes, .. }, Some(text_type)) => Ok(ScalarValue::text(
                        Arc::from(substring(bytes, position, length, true)),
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
                    let input = match value.view() {
                        ScalarValueView::Null(_) => {
                            null = true;
                            continue;
                        }
                        ScalarValueView::Binary { bytes: input, .. } if text_type.is_none() => input,
                        ScalarValueView::Text { bytes: input, .. } if text_type.is_some() => input,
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
                    Ok(ScalarValue::NULL)
                } else if let Some(text_type) = text_type {
                    Ok(ScalarValue::text(Arc::from(bytes), *text_type))
                } else {
                    Ok(ScalarValue::binary(Arc::from(bytes)))
                }
            }
            PhysicalExprKind::AssignCharacter { input, target, overflow, assignment } => {
                let input = child(input)?;
                match input.view() {
                    ScalarValueView::Null(_) => Ok(input),
                    ScalarValueView::Text { .. } => {
                        assign_character(input.into_bytes()?, target, *overflow, *assignment)
                    }
                    _ => Err(Error::TypeMismatch),
                }
            }
            PhysicalExprKind::AssignText { input, target, overflow } => match child(input)?.view() {
                value @ ScalarValueView::Null(_) => Ok(value.into_owned()),
                ScalarValueView::Text { bytes, .. } => {
                    let limit = target.max_bytes().ok_or(Error::TypeMismatch)? as usize;
                    if bytes.len() <= limit {
                        Ok(ScalarValue::from_bytes(target, bytes)?)
                    } else if *overflow == OverflowPolicy::Error
                        && bytes[limit..].iter().any(|&byte| byte != b' ')
                    {
                        Err(Error::ValueTooLong)
                    } else {
                        let mut end = limit;
                        while end > 0 && bytes[end] & 0b1100_0000 == 0b1000_0000 {
                            end -= 1;
                        }
                        Ok(ScalarValue::from_bytes(target, &bytes[..end])?)
                    }
                }
                _ => Err(Error::TypeMismatch),
            },
            PhysicalExprKind::AssignBinary {
                input,
                max_bytes,
                overflow,
            } => match child(input)?.view() {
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
            PhysicalExprKind::AssignJson(input) => match child(input)?.view() {
                value @ (ScalarValueView::Null(_) | ScalarValueView::Json(_)) => Ok(value.into_owned()),
                _ => Err(Error::TypeMismatch),
            },
            PhysicalExprKind::AssignGeometry(input) => match child(input)?.view() {
                value @ (ScalarValueView::Null(_) | ScalarValueView::Geometry(_)) => Ok(value.into_owned()),
                _ => Err(Error::TypeMismatch),
            },
            PhysicalExprKind::ToBinary(input) => match child(input)?.view() {
                value @ (ScalarValueView::Null(_) | ScalarValueView::Binary { .. }) => Ok(value.into_owned()),
                ScalarValueView::Text { bytes, .. } => Ok(ScalarValue::binary(bytes.into())),
                ScalarValueView::Signed { value, .. } => Ok(ScalarValue::binary(Arc::from(
                    value.to_string().into_bytes(),
                ))),
                ScalarValueView::Unsigned { value, .. } => Ok(ScalarValue::binary(Arc::from(
                    value.to_string().into_bytes(),
                ))),
                ScalarValueView::Decimal { value, .. } => Ok(ScalarValue::binary(Arc::from(
                    value.as_decimal().to_sql_text().into_bytes(),
                ))),
                _ => Err(Error::TypeMismatch),
            },
            PhysicalExprKind::ToUtf8Text { input, target }
            | PhysicalExprKind::ConvertUtf8 { input, target } => {
                let convert = matches!(kind, PhysicalExprKind::ConvertUtf8 { .. });
                let bytes = match child(input)?.view() {
                    ScalarValueView::Null(_) => return Ok(ScalarValue::NULL),
                    ScalarValueView::Signed { value, .. } => Arc::from(value.to_string().into_bytes()),
                    ScalarValueView::Unsigned { value, .. } => Arc::from(value.to_string().into_bytes()),
                    ScalarValueView::Decimal { value, .. } => {
                        Arc::from(value.as_decimal().to_sql_text().into_bytes())
                    }
                    ScalarValueView::Text { bytes, .. } => Arc::from(bytes),
                    ScalarValueView::Binary { bytes, .. }
                        if convert || std::str::from_utf8(bytes).is_ok() =>
                    {
                        Arc::from(bytes)
                    }
                    _ => return Err(Error::TypeMismatch),
                };
                if convert {
                    if let Err(error) = std::str::from_utf8(&bytes) {
                        if let Some(warning) = context.warning {
                            warning(Warning::InvalidUtf8(&bytes[error.valid_up_to()..]));
                        }
                        return Ok(ScalarValue::NULL);
                    }
                }
                Ok(ScalarValue::text(bytes, *target))
            }
            PhysicalExprKind::CastInteger {
                input,
                target,
                overflow,
            } => cast_integer(*target, &child(input)?, *overflow),
            PhysicalExprKind::CastDateTime { input, precision } => {
                let input = operand(input)?;

                let temporal = match input.as_ref() {
                    ScalarValueView::Temporal { value, .. } => Some(value),
                    ScalarValueView::Binary { bytes, .. } | ScalarValueView::Text { bytes, .. } => {
                        canonical_datetime(bytes, *precision, FractionalSecondsMode::Round)
                    }
                    ScalarValueView::Null(_) => None,
                    _ => return Err(Error::TypeMismatch),
                };
                if let Some(temporal) = temporal {
                    return Ok(temporal
                        .assign(
                            LogicalTypeId::DateTime,
                            *precision,
                            FractionalSecondsMode::Round,
                            DateRepresentation::Epoch,
                            context.temporal(),
                            OverflowPolicy::Error,
                        )?
                        .map_or(ScalarValue::NULL, ScalarValue::temporal));
                }
                Ok(ScalarValue::NULL)
            }
            PhysicalExprKind::CastBit {
                input,
                target,
                overflow,
            } => cast_bit(*target, &child(input)?, *overflow),
            PhysicalExprKind::AssignTemporal {
                input,
                target,
                mode,
                dates,
                overflow,
            } => match child(input)?.view() {
                ScalarValueView::Null(_) => Ok(ScalarValue::NULL),
                ScalarValueView::Temporal { value, .. } => Ok(value
                    .assign(
                        target.id(),
                        target.fractional_seconds_precision().unwrap_or(0),
                        *mode,
                        *dates,
                        context.temporal(),
                        *overflow,
                    )?
                    .map_or(ScalarValue::NULL, ScalarValue::temporal)
                    .with_type(target)?),
                _ => Err(Error::TypeMismatch),
            },
            PhysicalExprKind::AssignSqlValue { input, target } => {
                assignment::apply(child(input)?, target, context)
            }
            PhysicalExprKind::TryInteger(input) => match child(input) {
                Err(Error::Overflow { .. } | Error::SignedOutOfRange { .. }) => Ok(ScalarValue::NULL),
                result => result,
            },
            PhysicalExprKind::ReinterpretInteger { input, signed } => {
                let value = child(input)?;
                if value.is_null() {
                    return Ok(ScalarValue::NULL);
                }
                let bits = value.view().integer_bits()?;
                Ok(if *signed { ScalarValue::bigint(bits as i64) } else { ScalarValue::unsigned(bits) })
            }
            PhysicalExprKind::NegateInteger(input) => match child(input)?.view() {
                ScalarValueView::Null(_) => Ok(ScalarValue::NULL),
                ScalarValueView::Signed { value, .. } => value
                    .checked_neg()
                    .map(ScalarValue::bigint)
                    .ok_or(Error::NegationOverflow),
                ScalarValueView::Unsigned { value, .. } | ScalarValueView::Bit { value, .. } => {
                    i64::try_from(-i128::from(value))
                        .map(ScalarValue::bigint)
                        .map_err(|_| Error::NegationOverflow)
                }
                _ => Err(Error::TypeMismatch),
            },
            PhysicalExprKind::InvertBits(input) => {
                let value = child(input)?;
                if value.is_null() {
                    Ok(ScalarValue::NULL)
                } else {
                    Ok(ScalarValue::unsigned(!value.view().integer_bits()?))
                }
            }
            PhysicalExprKind::IntegerToDecimal(input) => match child(input)?.view() {
                ScalarValueView::Null(_) => Ok(ScalarValue::NULL),
                ScalarValueView::Signed { value, .. } => Ok(ScalarValue::decimal(
                    Decimal::from_integer(i128::from(value)),
                )?),
                ScalarValueView::Unsigned { value, .. } | ScalarValueView::Bit { value, .. } => Ok(
                    ScalarValue::decimal(Decimal::from_integer(i128::from(value)))?,
                ),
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
                let source = match value.view() {
                    ScalarValueView::Null(_) => None,
                    ScalarValueView::Float32 { .. } | ScalarValueView::Float64 { .. } => {
                        return values::decimal::assign_floating_decimal(
                            value.view().to_double()?,
                            target,
                            mode,
                        )
                        .map_err(Error::Decimal)
                        .and_then(|value| Ok(ScalarValue::decimal_with_type(target, value)?));
                    }
                    _ => Some(decimal_operand(&value)?),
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
            PhysicalExprKind::CastEnumSet { input, target, overflow } => enumset::cast(target, child(input)?.view(), *overflow),
            PhysicalExprKind::EnumSetToText { input, source, text_type } => enumset::to_text(source, child(input)?.view(), *text_type),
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
                        Some((selector, collation)) => equals_in_choice(
                            selector.as_ref(), condition, *collation, fixed_scales.get(index).copied().flatten(), context.time_zone)?,
                    };
                    if matches {
                        selected = Some(value);
                        break;
                    }
                }
                Ok(selected.map_or(Ok(ScalarValue::NULL), child)?.with_text_type(*text_type))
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
