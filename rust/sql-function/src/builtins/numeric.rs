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
use values::{Decimal, DecimalError, ScalarValue, ScalarValueView};

fn magnitudes(call: &FunctionCall<'_>) -> Result<(i128, i128), FunctionError> {
    // The absolute value of INT64_MIN and the product of any two signed
    // 64-bit magnitudes both fit in i128.
    let magnitude = |i| {
        let value = call.value(i)?.as_i64()?.ok_or(FunctionError::TypeMismatch)?;
        Ok::<_, FunctionError>(i128::from(value).abs())
    };
    Ok((magnitude(0)?, magnitude(1)?))
}

fn common_divisor(mut a: i128, mut b: i128) -> i128 {
    while b != 0 {
        (a, b) = (b, a % b);
    }
    a
}

fn integer_result(target: &SqlType, value: i128) -> Result<ScalarValue, FunctionError> {
    let width = target.integer_width().ok_or(FunctionError::TypeMismatch)?;
    super::cast::exact_to_integer(width, value, values::OverflowPolicy::Error)
}

pub(crate) fn gcd(call: &FunctionCall<'_>) -> Result<ScalarValue, FunctionError> {
    let (a, b) = magnitudes(call)?;
    integer_result(call.return_type(), common_divisor(a, b))
}

pub(crate) fn lcm(call: &FunctionCall<'_>) -> Result<ScalarValue, FunctionError> {
    let (a, b) = magnitudes(call)?;
    let value = if a == 0 || b == 0 { 0 } else { a / common_divisor(a, b) * b };
    integer_result(call.return_type(), value)
}

fn checked_signed(operation: Arithmetic, left: i64, right: i64) -> Option<i64> {
    match operation {
        Arithmetic::Add => left.checked_add(right),
        Arithmetic::Subtract => left.checked_sub(right),
        Arithmetic::Multiply => left.checked_mul(right),
        Arithmetic::Divide => left.checked_div(right),
        Arithmetic::Modulo if right == -1 => Some(0),
        Arithmetic::Modulo => left.checked_rem(right),
    }
}

fn floating(
    operation: Arithmetic,
    left: ScalarValueView<'_>,
    right: ScalarValueView<'_>,
) -> Result<ScalarValue, FunctionError> {
    macro_rules! calculate {
        ($left:ident, $right:ident) => {{
            let result = match operation {
                Arithmetic::Add => $left + $right,
                Arithmetic::Subtract => $left - $right,
                Arithmetic::Multiply => $left * $right,
                Arithmetic::Divide if $right == 0.0 && !$left.is_nan() => return Err(FunctionError::DivisionByZero),
                Arithmetic::Divide => $left / $right,
                Arithmetic::Modulo => return Err(FunctionError::TypeMismatch),
            };
            if result == 0.0 && $left != 0.0 && match operation {
                Arithmetic::Multiply => $right != 0.0,
                Arithmetic::Divide => $right.is_finite(),
                _ => false,
            } {
                return Err(super::float::range("underflow"));
            }
            result
        }};
    }
    let (single_precision, left_bits, right_bits) = match (left, right) {
        (
            ScalarValueView::Float32 { value: left, .. },
            ScalarValueView::Float32 { value: right, .. },
        ) => {
            let value = calculate!(left, right);
            if !value.is_infinite() || left.is_infinite() || right.is_infinite() {
                return Ok(ScalarValue::float(value));
            }
            (true, f64::from(left).to_bits(), f64::from(right).to_bits())
        }
        (
            ScalarValueView::Float64 { value: left, .. },
            ScalarValueView::Float64 { value: right, .. },
        ) => {
            let value = calculate!(left, right);
            if !value.is_infinite() || left.is_infinite() || right.is_infinite() {
                return Ok(ScalarValue::double(value));
            }
            (false, left.to_bits(), right.to_bits())
        }
        _ => return Err(FunctionError::TypeMismatch),
    };
    Err(FunctionError::FloatingOverflow {
        operation,
        single_precision,
        left_bits,
        right_bits,
    })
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
            if right == 0 && matches!(operation, Arithmetic::Divide | Arithmetic::Modulo) {
                return Err(FunctionError::DivisionByZero);
            }
            // int2/int4 arithmetic must fail at this operation even if an
            // outer cast could hold the mathematical result.
            let width = call
                .return_type()
                .integer_width()
                .ok_or(FunctionError::TypeMismatch)?;
            let value = checked_signed(operation, left, right).ok_or(FunctionError::Overflow {
                operation,
                left,
                right,
            })?;
            ScalarValue::signed_integer(width, value).map_err(|_| FunctionError::SignedOutOfRange {
                width,
                value: value.into(),
            })
        }
        (Float32 { .. } | Float64 { .. }, Float32 { .. } | Float64 { .. }) => {
            // Mixed float48/float84 procedures compute in double precision.
            // Keep the original slot types and widen only inside the kernel.
            if call.return_type().is_f64() {
                floating(
                    operation,
                    ScalarValueView::float64(left.to_double()?),
                    ScalarValueView::float64(right.to_double()?),
                )
            } else {
                floating(operation, left, right)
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
                    value: negative.into(),
                }
            })
        }
        ScalarValueView::Float32 { value, .. } => Ok(ScalarValue::float(-value)),
        ScalarValueView::Float64 { value, .. } => Ok(ScalarValue::double(-value)),
        ScalarValueView::Decimal { value, .. } => {
            let number = value.negated();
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
        ScalarValueView::Signed { value, .. } => integer_result(target, i128::from(value).abs()),
        _ => Err(FunctionError::TypeMismatch),
    }
}

fn trigonometric(call: &FunctionCall<'_>, function: fn(f64) -> f64) -> Result<ScalarValue, FunctionError> {
    let ScalarValueView::Float64 { value, .. } = call.view(0)? else {
        return Err(FunctionError::TypeMismatch);
    };
    if value.is_infinite() { return Err(FunctionError::InputOutOfRange); }
    Ok(ScalarValue::double(function(value)))
}

pub(crate) fn sine(call: &FunctionCall<'_>) -> Result<ScalarValue, FunctionError> {
    trigonometric(call, f64::sin)
}

pub(crate) fn cosine(call: &FunctionCall<'_>) -> Result<ScalarValue, FunctionError> {
    trigonometric(call, f64::cos)
}

pub(crate) fn cube_root(call: &FunctionCall<'_>) -> Result<ScalarValue, FunctionError> {
    let ScalarValueView::Float64 { value, .. } = call.view(0)? else {
        return Err(FunctionError::TypeMismatch);
    };
    Ok(ScalarValue::double(value.cbrt()))
}

pub(crate) fn square_root(call: &FunctionCall<'_>) -> Result<ScalarValue, FunctionError> {
    match call.view(0)? {
        ScalarValueView::Float64 { value, .. } if value < 0.0 => {
            Err(FunctionError::NegativeSquareRoot)
        }
        ScalarValueView::Float64 { value, .. } => Ok(ScalarValue::double(value.sqrt())),
        ScalarValueView::Decimal { value, .. } => {
            if !value.is_finite() {
                return if value.is_negative() {
                    Err(FunctionError::NegativeSquareRoot)
                } else {
                    Ok(ScalarValue::decimal(value.clone())?)
                };
            }
            // PostgreSQL estimates the root's digits before the decimal
            // point from the base-10000 weight, retaining the input scale.
            let (weight, _) = leading_group(value);
            let scale = numeric_scale(2 * weight + 1, value.scale());
            let target = decimal_type(1000, scale)?;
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
        ScalarValueView::Decimal { value, .. } => numeric_result(value.rescale(0, true)),
        _ => Err(FunctionError::TypeMismatch),
    }
}

pub(crate) fn round_scale(call: &FunctionCall<'_>) -> Result<ScalarValue, FunctionError> {
    let ScalarValueView::Decimal { value, .. } = call.view(0)? else {
        return Err(FunctionError::TypeMismatch);
    };
    numeric_result(value.rescale(call.int4(1)?, true))
}

pub(crate) fn trunc(call: &FunctionCall<'_>) -> Result<ScalarValue, FunctionError> {
    match call.view(0)? {
        ScalarValueView::Float64 { value, .. } => Ok(ScalarValue::double(value.trunc())),
        ScalarValueView::Decimal { value, .. } => numeric_result(value.rescale(0, false)),
        _ => Err(FunctionError::TypeMismatch),
    }
}

pub(crate) fn trunc_scale(call: &FunctionCall<'_>) -> Result<ScalarValue, FunctionError> {
    let ScalarValueView::Decimal { value, .. } = call.view(0)? else {
        return Err(FunctionError::TypeMismatch);
    };
    numeric_result(value.rescale(call.int4(1)?, false))
}

fn numeric_range(message: &str) -> FunctionError {
    FunctionError::Function(Box::new(sql_error::Diagnostic::error(
        sql_error::SqlState::NUMERIC_VALUE_OUT_OF_RANGE, message.to_owned())))
}

fn numeric_result(value: Result<Decimal, DecimalError>) -> Result<ScalarValue, FunctionError> {
    Ok(ScalarValue::decimal(value.map_err(|error| match error {
        DecimalError::DivisionByZero => FunctionError::DivisionByZero,
        DecimalError::OutOfRange => numeric_range("value overflows numeric format"),
        other => FunctionError::Decimal(other),
    })?)?)
}

fn operand<'a>(call: &FunctionCall<'a>, index: usize) -> Result<&'a Decimal, FunctionError> {
    match call.view(index)? {
        ScalarValueView::Decimal { value, .. } => Ok(value),
        _ => Err(FunctionError::TypeMismatch),
    }
}

pub(crate) fn width_bucket(call: &FunctionCall<'_>) -> Result<ScalarValue, FunctionError> {
    use std::cmp::Ordering;
    let invalid = |message: &str| FunctionError::Function(Box::new(sql_error::Diagnostic::error(
        sql_error::SqlState::INVALID_ARGUMENT_FOR_WIDTH_BUCKET_FUNCTION, message.to_owned())));
    let count = call.int4(3)?;
    if count <= 0 { return Err(invalid("count must be greater than zero")); }
    let exterior = |direction: Ordering, first: Ordering, last: Ordering| {
        if direction.is_eq() { return Err(invalid("lower bound cannot equal upper bound")); }
        if first == direction { return Ok(Some(0)); }
        if last != direction {
            return count.checked_add(1).map(Some).ok_or_else(|| numeric_range("integer out of range"));
        }
        Ok(None)
    };
    let bucket = match call.view(0)? {
        ScalarValueView::Decimal { value, .. } => {
            let (a,b) = (operand(call,1)?,operand(call,2)?);
            if a.is_nan() || b.is_nan() { return Err(invalid("lower and upper bounds cannot be NaN")); }
            if !a.is_finite() || !b.is_finite() { return Err(invalid("lower and upper bounds must be finite")); }
            match exterior(a.compare(b),value.compare(a),value.compare(b))? {
                Some(index) => index,
                None => value.bucket_index(a,b,count).map_err(FunctionError::Decimal)? + 1,
            }
        }
        ScalarValueView::Float64 { value, .. } => {
            let (a,b) = (call.view(1)?.to_double()?,call.view(2)?.to_double()?);
            if a.is_nan() || b.is_nan() { return Err(invalid("lower and upper bounds cannot be NaN")); }
            if !a.is_finite() || !b.is_finite() { return Err(invalid("lower and upper bounds must be finite")); }
            let cmp = |x:f64,y:f64| x.partial_cmp(&y).unwrap_or(Ordering::Greater);
            match exterior(cmp(a,b),cmp(value,a),cmp(value,b))? {
                Some(index) => index,
                None => {
                    let span = b-a;
                    let ratio = if span.is_infinite() { (value*0.5-a*0.5)/(b*0.5-a*0.5) } else { (value-a)/span };
                    ((ratio * f64::from(count)) as i32).min(count-1)+1
                }
            }
        }
        _ => return Err(FunctionError::TypeMismatch),
    };
    Ok(ScalarValue::integer(bucket))
}

pub(crate) fn display_scale(call: &FunctionCall<'_>) -> Result<ScalarValue, FunctionError> {
    let n = operand(call, 0)?;
    Ok(if n.is_finite() { ScalarValue::integer(n.scale().into()) } else { ScalarValue::NULL })
}

pub(crate) fn minimum_scale(call: &FunctionCall<'_>) -> Result<ScalarValue, FunctionError> {
    let n = operand(call, 0)?;
    Ok(if n.is_finite() { ScalarValue::integer(n.minimum_scale().into()) } else { ScalarValue::NULL })
}

pub(crate) fn trim_scale(call: &FunctionCall<'_>) -> Result<ScalarValue, FunctionError> {
    Ok(ScalarValue::decimal(operand(call, 0)?.trimmed())?)
}

pub(crate) fn factorial(call: &FunctionCall<'_>) -> Result<ScalarValue, FunctionError> {
    let n = call.value(0)?.as_i64()?.ok_or(FunctionError::TypeMismatch)?;
    if n < 0 { return Err(numeric_range("factorial of a negative number is undefined")); }
    numeric_result(Decimal::factorial(n.try_into().unwrap_or(u32::MAX)))
}

pub(crate) fn div_trunc(call: &FunctionCall<'_>) -> Result<ScalarValue, FunctionError> {
    numeric_result(operand(call, 0)?.quotient(operand(call, 1)?, 0, true))
}

pub(crate) fn numeric_gcd(call: &FunctionCall<'_>) -> Result<ScalarValue, FunctionError> {
    numeric_result(operand(call, 0)?.common_factor(operand(call, 1)?, false))
}

pub(crate) fn numeric_lcm(call: &FunctionCall<'_>) -> Result<ScalarValue, FunctionError> {
    numeric_result(operand(call, 0)?.common_factor(operand(call, 1)?, true))
}

pub(crate) fn sign(call: &FunctionCall<'_>) -> Result<ScalarValue, FunctionError> {
    match call.view(0)? {
        ScalarValueView::Float64 { value, .. } => Ok(ScalarValue::double(if value == 0.0 {
            0.0
        } else {
            value.signum()
        })),
        ScalarValueView::Decimal { value, .. } => {
            if value.is_nan() {
                return Ok(ScalarValue::decimal(value.clone())?);
            }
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
    let target = Oid::NUMERIC.sql_type();
    if !value.is_finite() {
        return Ok(ScalarValue::decimal(value.clone())?);
    }
    let mut whole = value.rescale(0, false).map_err(FunctionError::Decimal)?;
    if value.compare(&whole).is_ne() && value.is_negative() == (direction < 0) {
        whole = whole
            .add(&Decimal::from_integer(direction), &target)
            .map_err(FunctionError::Decimal)?;
    }
    Ok(ScalarValue::decimal(whole)?)
}

fn decimal_type(precision: u16, scale: u16) -> Result<SqlType, FunctionError> {
    SqlType::numeric(precision, scale as i16).ok_or(FunctionError::Decimal(DecimalError::OutOfRange))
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

fn numeric_scale(integer_digits: i32, input_scale: u16) -> u16 {
    // Aim for PostgreSQL's 16 significant digits within the local decimal limits.
    (16 - integer_digits).max(i32::from(input_scale)).min(1000) as u16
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
    if l.is_nan() || r.is_nan() {
        return Ok(ScalarValue::decimal(Decimal::nan())?);
    }
    if matches!(op, Divide | Modulo) && r.is_zero() {
        return Err(FunctionError::DivisionByZero);
    }
    let ty = &Oid::NUMERIC.sql_type();
    numeric_result(match op {
        Add => l.add(r, ty),
        Subtract => l.sub(r, ty),
        Multiply => l.mul(r, ty),
        Modulo => l.remainder(r),
        Divide => {
            // Equal leading groups need one more output group.
            let (lw, ld) = leading_group(l);
            let (rw, rd) = leading_group(r);
            let weight = lw - rw - i32::from(ld <= rd);
            let scale = numeric_scale(4 * weight, l.scale().max(r.scale()));
            l.quotient(r, scale, false)
        }
    })
}

pub(crate) fn numeric_math(call: &FunctionCall<'_>) -> Result<ScalarValue, FunctionError> {
    use sql_error::{Diagnostic, SqlState};
    use sql_types::postgres::builtins::procedure::*;
    let op = call.info.description.function_oid;
    let first = operand(call, 0)?;
    let result = match op {
        EXP_NUMERIC | NUMERIC_EXP => first.exponential(),
        LN_NUMERIC | NUMERIC_LN => first.logarithm(None),
        LOG_NUMERIC | LOG10_NUMERIC => first.logarithm(Some(&Decimal::from_integer(10))),
        LOG_NUMERIC2 | NUMERIC_LOG => operand(call, 1)?.logarithm(Some(first)),
        POW_NUMERIC | POWER_NUMERIC | NUMERIC_POWER => first.raised_to(operand(call, 1)?),
        NUMERIC_INC => first.add(&Decimal::from_integer(1), call.return_type()),
        _ => return Err(FunctionError::TypeMismatch),
    };
    if matches!(op, LOG_NUMERIC | LOG10_NUMERIC) {
        let message = match result {
            Err(DecimalError::LogNegative) => "cannot take logarithm of a negative number",
            Err(DecimalError::LogZero) => "cannot take logarithm of zero",
            _ => return numeric_result(result),
        };
        let mut error = Diagnostic::error(SqlState::INVALID_ARGUMENT_FOR_LOG, message);
        let name = if op == LOG_NUMERIC { "log" } else { "log10" };
        error.context = Some(format!(r#"SQL function "{name}" statement 1"#).into());
        return Err(FunctionError::Function(Box::new(error)));
    }
    numeric_result(result)
}

pub fn numeric_series(arguments: &[ScalarValue]) -> Result<crate::SetRows, FunctionError> {
    let invalid = |message: String| {
        FunctionError::Function(Box::new(sql_error::Diagnostic::error(
            sql_error::SqlState::INVALID_PARAMETER_VALUE, message,
        )))
    };
    let finite = |value: &ScalarValue, name: &str| {
        let value = value.as_decimal()?.ok_or(FunctionError::TypeMismatch)?;
        if !value.is_finite() {
            let kind = if value.is_nan() { "NaN" } else { "infinity" };
            return Err(invalid(format!("{name} cannot be {kind}")));
        }
        Ok(value.clone())
    };
    let [start, end, rest @ ..] = arguments else {
        return Err(FunctionError::InvalidProgram);
    };
    let start = finite(start, "start value")?;
    let end = finite(end, "stop value")?;
    let step = match rest {
        [] => Decimal::from_integer(1),
        [value] => finite(value, "step size")?,
        _ => return Err(FunctionError::InvalidProgram),
    };
    if step.is_zero() {
        return Err(invalid("step size cannot equal zero".into()));
    }
    let descending = step.is_negative();
    let ty = Oid::NUMERIC.sql_type();
    // Overflow on the next step necessarily crosses the finite stop value.
    let rows = std::iter::successors(Some(start), move |x| x.add(&step, &ty).ok())
        .take_while(move |x| if descending { x.compare(&end).is_ge() } else { x.compare(&end).is_le() })
        .map(|x| Ok(vec![ScalarValue::decimal(x)?]));
    Ok(Box::new(rows))
}
