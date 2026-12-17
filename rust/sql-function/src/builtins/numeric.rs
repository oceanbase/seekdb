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

use crate::{FunctionCall, FunctionError};
use sql_types::{postgres::routines::Arithmetic, Oid, SqlType};
use values::{
    decimal::{MAX_PRECISION, MAX_SCALE},
    Decimal, DecimalError, ScalarValue, ScalarValueView,
};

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
    ) -> Result<ScalarValue, FunctionError> {
        let (single_precision, left_bits, right_bits) = match (left, right) {
            (
                ScalarValueView::Float32 { value: left, .. },
                ScalarValueView::Float32 { value: right, .. },
            ) => {
                let value = match self {
                    Self::Add => left + right,
                    Self::Sub => left - right,
                    Self::Mul => left * right,
                    Self::Div if right == 0.0 => return Err(FunctionError::DivisionByZero),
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
                    Self::Div if right == 0.0 => return Err(FunctionError::DivisionByZero),
                    Self::Div => left / right,
                };
                if !value.is_infinite() {
                    return Ok(ScalarValue::double(value));
                }
                (false, left.to_bits(), right.to_bits())
            }
            _ => return Err(FunctionError::TypeMismatch),
        };
        Err(FunctionError::FloatingOverflow {
            operation: self,
            single_precision,
            left_bits,
            right_bits,
        })
    }
}

macro_rules! arithmetic_functions {
    ($($name:ident => $operation:ident),+ $(,)?) => {
        $(
            pub(crate) fn $name(call: &FunctionCall<'_>) -> Result<ScalarValue, FunctionError> {
                arithmetic(call, Arithmetic::$operation)
            }
        )+
    };
}

arithmetic_functions!(add => Add, subtract => Subtract, multiply => Multiply, divide => Divide, modulo => Modulo);

fn arithmetic(
    call: &FunctionCall<'_>,
    operation: Arithmetic,
) -> Result<ScalarValue, FunctionError> {
    use ScalarValueView::{Float32, Float64, Signed};
    let left = call.view(0)?;
    let right = call.view(1)?;
    match (left, right) {
        (Signed { value: left, .. }, Signed { value: right, .. }) => {
            let operation = match operation {
                Arithmetic::Add => IntegerOperation::Add,
                Arithmetic::Subtract => IntegerOperation::Sub,
                Arithmetic::Multiply => IntegerOperation::Mul,
                Arithmetic::Divide | Arithmetic::Modulo if right == 0 => {
                    return Err(FunctionError::DivisionByZero)
                }
                Arithmetic::Divide => IntegerOperation::Div,
                Arithmetic::Modulo => IntegerOperation::Mod,
            };
            // int2/int4 arithmetic must fail at this operation even if an
            // outer cast could hold the mathematical result.
            let width = call
                .return_type()
                .integer_width()
                .ok_or(FunctionError::TypeMismatch)?;
            let value = operation
                .checked_signed(left, right)
                .ok_or(FunctionError::Overflow {
                    operation,
                    left,
                    right,
                })?;
            ScalarValue::signed_integer(width, value)
                .map_err(|_| FunctionError::SignedOutOfRange { width, value })
        }
        (Float32 { .. } | Float64 { .. }, Float32 { .. } | Float64 { .. }) => {
            let operation = match operation {
                Arithmetic::Add => FloatingOperation::Add,
                Arithmetic::Subtract => FloatingOperation::Sub,
                Arithmetic::Multiply => FloatingOperation::Mul,
                Arithmetic::Divide => FloatingOperation::Div,
                Arithmetic::Modulo => return Err(FunctionError::TypeMismatch),
            };
            // Mixed float48/float84 procedures compute in double precision.
            // Keep the original slot types and widen only inside the kernel.
            if call.return_type().is_f64() {
                operation.apply(
                    ScalarValueView::float64(left.to_double()?),
                    ScalarValueView::float64(right.to_double()?),
                )
            } else {
                operation.apply(left, right)
            }
        }
        _ => numeric(operation, left, right),
    }
}

pub(crate) fn identity(call: &FunctionCall<'_>) -> Result<ScalarValue, FunctionError> {
    Ok(call.value(0)?.clone().with_type(call.return_type())?)
}

pub(crate) fn negate(call: &FunctionCall<'_>) -> Result<ScalarValue, FunctionError> {
    let target = call.return_type();
    match call.view(0)? {
        ScalarValueView::Signed { value, .. } => {
            let width = target.integer_width().ok_or(FunctionError::TypeMismatch)?;
            let negative = value.checked_neg().ok_or(FunctionError::NegationOverflow)?;
            ScalarValue::signed_integer(width, negative).map_err(|_| {
                FunctionError::SignedOutOfRange {
                    width,
                    value: negative,
                }
            })
        }
        ScalarValueView::Float32 { value, .. } => Ok(ScalarValue::float(-value)),
        ScalarValueView::Float64 { value, .. } => Ok(ScalarValue::double(-value)),
        ScalarValueView::Decimal { value, .. } => {
            let number = Decimal::from_coefficient(
                -value.coefficient(),
                &decimal_type(MAX_PRECISION, value.scale())?,
            )
            .map_err(FunctionError::Decimal)?;
            Ok(ScalarValue::decimal_with_type(target, number)?)
        }
        _ => Err(FunctionError::TypeMismatch),
    }
}

pub(crate) fn abs(call: &FunctionCall<'_>) -> Result<ScalarValue, FunctionError> {
    let target = call.return_type();
    match call.view(0)? {
        ScalarValueView::Float32 { value, .. } => Ok(ScalarValue::float(value.abs())),
        ScalarValueView::Float64 { value, .. } => Ok(ScalarValue::double(value.abs())),
        ScalarValueView::Decimal { value, .. } => {
            let number = value.absolute(target).map_err(FunctionError::Decimal)?;
            Ok(ScalarValue::decimal_with_type(target, number)?)
        }
        ScalarValueView::Signed { value, .. } => {
            let width = target.integer_width().ok_or(FunctionError::TypeMismatch)?;
            let absolute = value
                .checked_abs()
                .ok_or(FunctionError::NumericFunctionOverflow)?;
            ScalarValue::signed_integer(width, absolute)
                .map_err(|_| FunctionError::NumericFunctionOverflow)
        }
        _ => Err(FunctionError::TypeMismatch),
    }
}

pub(crate) fn square_root(call: &FunctionCall<'_>) -> Result<ScalarValue, FunctionError> {
    match call.view(0)? {
        ScalarValueView::Float64 { value, .. } if value < 0.0 => {
            Err(FunctionError::NegativeSquareRoot)
        }
        ScalarValueView::Float64 { value, .. } => Ok(ScalarValue::double(value.sqrt())),
        ScalarValueView::Decimal { value, .. } => {
            // PostgreSQL estimates the root's digits before the decimal
            // point from the base-10000 weight, retaining the input scale.
            let (weight, _) = leading_group(value);
            let scale = numeric_scale(2 * weight + 1, value.scale());
            let target = decimal_type(MAX_PRECISION, scale)?;
            Ok(ScalarValue::decimal(
                value.square_root(&target).map_err(FunctionError::Decimal)?,
            )?)
        }
        _ => Err(FunctionError::TypeMismatch),
    }
}

pub(crate) fn round(call: &FunctionCall<'_>) -> Result<ScalarValue, FunctionError> {
    match call.view(0)? {
        ScalarValueView::Float64 { value, .. } => Ok(ScalarValue::double(value.round_ties_even())),
        ScalarValueView::Decimal { value, .. } => quantize(value, 0, Decimal::round),
        _ => Err(FunctionError::TypeMismatch),
    }
}

pub(crate) fn round_scale(call: &FunctionCall<'_>) -> Result<ScalarValue, FunctionError> {
    let ScalarValueView::Decimal { value, .. } = call.view(0)? else {
        return Err(FunctionError::TypeMismatch);
    };
    quantize(value, call.int4(1)?, Decimal::round)
}

pub(crate) fn trunc(call: &FunctionCall<'_>) -> Result<ScalarValue, FunctionError> {
    match call.view(0)? {
        ScalarValueView::Float64 { value, .. } => Ok(ScalarValue::double(value.trunc())),
        ScalarValueView::Decimal { value, .. } => quantize(value, 0, Decimal::truncate),
        _ => Err(FunctionError::TypeMismatch),
    }
}

pub(crate) fn trunc_scale(call: &FunctionCall<'_>) -> Result<ScalarValue, FunctionError> {
    let ScalarValueView::Decimal { value, .. } = call.view(0)? else {
        return Err(FunctionError::TypeMismatch);
    };
    quantize(value, call.int4(1)?, Decimal::truncate)
}

fn quantize(
    number: &Decimal,
    places: i32,
    apply: fn(&Decimal, i64, &SqlType) -> Result<Decimal, DecimalError>,
) -> Result<ScalarValue, FunctionError> {
    let scale = u8::try_from(places.max(0)).map_err(|_| FunctionError::IntegerDomainOutOfRange)?;
    let target = decimal_type(MAX_PRECISION, scale)?;
    let value = apply(number, i64::from(places), &target).map_err(FunctionError::Decimal)?;
    Ok(ScalarValue::decimal(value)?)
}

pub(crate) fn sign(call: &FunctionCall<'_>) -> Result<ScalarValue, FunctionError> {
    match call.view(0)? {
        ScalarValueView::Float64 { value, .. } => Ok(ScalarValue::double(if value == 0.0 {
            0.0
        } else {
            value.signum()
        })),
        ScalarValueView::Decimal { value, .. } => {
            let sign = if value.is_zero() {
                0
            } else if value.is_negative() {
                -1
            } else {
                1
            };
            Ok(ScalarValue::decimal(Decimal::from_integer(sign))?)
        }
        _ => Err(FunctionError::TypeMismatch),
    }
}

pub(crate) fn ceil(call: &FunctionCall<'_>) -> Result<ScalarValue, FunctionError> {
    match call.view(0)? {
        ScalarValueView::Float64 { value, .. } => Ok(ScalarValue::double(value.ceil())),
        ScalarValueView::Decimal { value, .. } => integer_bound(value, 1),
        _ => Err(FunctionError::TypeMismatch),
    }
}

pub(crate) fn floor(call: &FunctionCall<'_>) -> Result<ScalarValue, FunctionError> {
    match call.view(0)? {
        ScalarValueView::Float64 { value, .. } => Ok(ScalarValue::double(value.floor())),
        ScalarValueView::Decimal { value, .. } => integer_bound(value, -1),
        _ => Err(FunctionError::TypeMismatch),
    }
}

fn integer_bound(value: &Decimal, direction: i128) -> Result<ScalarValue, FunctionError> {
    let target = decimal_type(MAX_PRECISION, 0)?;
    let mut whole = value.truncate(0, &target).map_err(FunctionError::Decimal)?;
    if value.compare(&whole).is_ne() && value.is_negative() == (direction < 0) {
        whole = whole
            .add(&Decimal::from_integer(direction), &target)
            .map_err(FunctionError::Decimal)?;
    }
    Ok(ScalarValue::decimal(whole)?)
}

fn decimal_type(precision: u8, scale: u8) -> Result<SqlType, FunctionError> {
    SqlType::decimal(precision, scale).map_err(|_| FunctionError::Decimal(DecimalError::OutOfRange))
}

/// Weight and value of the first nonzero base-10000 digit.
fn leading_group(value: &Decimal) -> (i32, i32) {
    if value.is_zero() {
        return (0, 0);
    }
    let digits = value.coefficient().magnitude().to_str_radix(10);
    let power = digits.len() as i32 - i32::from(value.scale()) - 1;
    let width = power.rem_euclid(4) as usize + 1;
    let group = digits
        .bytes()
        .chain(std::iter::repeat(b'0'))
        .take(width)
        .fold(0, |group, digit| group * 10 + i32::from(digit - b'0'));
    (power.div_euclid(4), group)
}

fn numeric_scale(integer_digits: i32, input_scale: u8) -> u8 {
    // Aim for PostgreSQL's 16 significant digits within the local decimal limits.
    (16 - integer_digits).clamp(input_scale.into(), MAX_SCALE.into()) as u8
}

fn numeric(
    op: Arithmetic,
    left: ScalarValueView<'_>,
    right: ScalarValueView<'_>,
) -> Result<ScalarValue, FunctionError> {
    use Arithmetic::*;
    let (ScalarValueView::Decimal { value: l, .. }, ScalarValueView::Decimal { value: r, .. }) =
        (left, right)
    else {
        return Err(FunctionError::TypeMismatch);
    };
    if matches!(op, Divide | Modulo) && r.is_zero() {
        return Err(FunctionError::DivisionByZero);
    }
    let target = match op {
        Add | Subtract | Multiply => Oid::NUMERIC.sql_type(),
        Modulo => decimal_type(MAX_PRECISION, l.scale().max(r.scale()))?,
        Divide => {
            // PG estimates the quotient using the first nonzero group of
            // four digits. Equal leading groups need one more output group.
            let (lw, ld) = leading_group(l);
            let (rw, rd) = leading_group(r);
            let weight = lw - rw - i32::from(ld <= rd);
            decimal_type(
                MAX_PRECISION,
                numeric_scale(4 * weight, l.scale().max(r.scale())),
            )?
        }
    };
    let ty = &target;
    let n = match op {
        Add => l.add(r, ty),
        Subtract => l.sub(r, ty),
        Multiply => l.mul(r, ty),
        Divide => l.div(r, ty),
        Modulo => {
            let lhs = l.cast(ty).map_err(FunctionError::Decimal)?;
            let rhs = r.cast(ty).map_err(FunctionError::Decimal)?;
            Decimal::from_coefficient(lhs.coefficient() % rhs.coefficient(), ty)
        }
    };
    Ok(ScalarValue::decimal(n.map_err(FunctionError::Decimal)?)?)
}
