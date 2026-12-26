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

mod math;
mod random;
mod statistics;
pub use statistics::NumericAccumulator;
mod numeric;
use num_bigint::{BigInt, Sign};
use std::cmp::Ordering;

use sql_types::SqlType;

pub const MAX_PRECISION: u8 = SqlType::MAX_DECIMAL_PRECISION;
// NUMERIC stores the display scale in the low 14 bits of its header.
pub const MAX_SCALE: u16 = 0x3fff;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum DecimalError {
    InvalidType,
    InvalidLiteral,
    OutOfRange,
    FloatingSourceOutOfRange,
    DivisionByZero,
    NegativeSquareRoot,
    LogZero,
    LogNegative,
    ZeroToNegativePower,
    ComplexPower,
}

/// Range handling selected by the caller for the statement being executed.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum AssignmentMode {
    Strict,
    Clamp,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct AssignmentContext {
    pub mode: AssignmentMode,
    pub warn_on_truncation: bool,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum AssignmentWarning {
    DataTruncated,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Assignment {
    pub value: Result<Option<Decimal>, DecimalError>,
    pub warning: Option<AssignmentWarning>,
}

fn limits(target: &SqlType) -> Result<(u16, u16), DecimalError> {
    let spec = target.numeric_spec().ok_or(DecimalError::InvalidType)?;
    Ok((spec.precision, spec.scale.try_into().map_err(|_| DecimalError::InvalidType)?))
}

// Declaration order is PostgreSQL's total numeric order, including NaN = NaN.
#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
enum Class {
    NegativeInfinity,
    Finite,
    Infinity,
    NaN,
}

/// An exact coefficient and its base-ten scale. Result types are supplied by
/// the binder so arithmetic does not re-derive a context-dependent SQL type.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Decimal {
    class: Class,
    coefficient: BigInt,
    scale: u16,
}

impl Decimal {
    fn special(class: Class) -> Self {
        debug_assert_ne!(class, Class::Finite);
        Self { class, ..Self::from_integer(0) }
    }

    pub fn is_finite(&self) -> bool {
        self.class == Class::Finite
    }

    pub fn nan() -> Self {
        Self::special(Class::NaN)
    }

    pub fn is_nan(&self) -> bool {
        self.class == Class::NaN
    }

    pub fn negated(&self) -> Self {
        match self.class {
            Class::Finite => Self { coefficient: -&self.coefficient, ..*self },
            Class::Infinity => Self::special(Class::NegativeInfinity),
            Class::NegativeInfinity => Self::special(Class::Infinity),
            Class::NaN => self.clone(),
        }
    }

    fn parse_special(input: &[u8]) -> Option<Self> {
        if input.eq_ignore_ascii_case(b"nan") {
            return Some(Self::special(Class::NaN));
        }
        let word = input.strip_prefix(b"-").or_else(|| input.strip_prefix(b"+")).unwrap_or(input);
        if word.eq_ignore_ascii_case(b"inf") || word.eq_ignore_ascii_case(b"infinity") {
            return Some(Self::special(if input.starts_with(b"-") {
                Class::NegativeInfinity
            } else {
                Class::Infinity
            }));
        }
        None
    }

    /// PostgreSQL stores a signed 16-bit base-10000 weight.
    pub const MAX_INTEGER_DIGITS: usize = 131_072;

    pub fn from_sql_text(input: &[u8]) -> Result<Self, DecimalError> {
        if let Some(value) = Self::parse_special(input) {
            return Ok(value);
        }
        let scale = input
            .iter()
            .position(|&byte| byte == b'.')
            .map_or(0, |point| input.len() - point - 1);
        let scale = u16::try_from(scale).map_err(|_| DecimalError::OutOfRange)?;
        if input.len() <= usize::from(MAX_PRECISION) {
            return Self::parse_at(input, MAX_PRECISION.into(), scale);
        }
        let magnitude = input
            .strip_prefix(b"-")
            .or_else(|| input.strip_prefix(b"+"))
            .unwrap_or(input);
        let point = magnitude
            .iter()
            .position(|&b| b == b'.')
            .unwrap_or(magnitude.len());
        let whole = &magnitude[..point];
        let fraction = magnitude.get(point + 1..).unwrap_or_default();
        if (whole.is_empty() && fraction.is_empty())
            || !whole.iter().chain(fraction).all(u8::is_ascii_digit)
        {
            return Err(DecimalError::InvalidLiteral);
        }
        let start = whole.iter().position(|&b| b != b'0').unwrap_or(whole.len());
        if whole.len() - start > Self::MAX_INTEGER_DIGITS || scale > MAX_SCALE {
            return Err(DecimalError::OutOfRange);
        }
        let digits = [&whole[start..], fraction].concat();
        let mut coefficient = if digits.is_empty() {
            BigInt::from(0)
        } else {
            BigInt::parse_bytes(&digits, 10).ok_or(DecimalError::InvalidLiteral)?
        };
        if input.starts_with(b"-") {
            coefficient = -coefficient;
        }
        Ok(Self {
            class: Class::Finite,
            coefficient,
            scale,
        })
    }

    pub fn to_sql_text(&self) -> String {
        match self.class {
            Class::NaN => return "NaN".into(),
            Class::NegativeInfinity => return "-Infinity".into(),
            Class::Infinity => return "Infinity".into(),
            Class::Finite => (),
        }
        let mut digits = self.coefficient.to_str_radix(10);
        let scale = usize::from(self.scale);
        if scale > 0 {
            let sign = usize::from(digits.starts_with('-'));
            let digit_count = digits.len() - sign;
            if digit_count <= scale {
                digits.insert_str(sign, &"0".repeat(scale + 1 - digit_count));
            }
            digits.insert(digits.len() - scale, '.');
        }
        digits
    }

    pub fn from_coefficient(
        coefficient: BigInt,
        target: &SqlType,
    ) -> Result<Self, DecimalError> {
        let (precision, scale) = limits(target)?;
        Self::checked_coefficient(coefficient, precision, scale)
    }

    fn checked_coefficient(
        coefficient: BigInt,
        precision: u16,
        scale: u16,
    ) -> Result<Self, DecimalError> {
        if scale > MAX_SCALE {
            return Err(DecimalError::InvalidType);
        }
        if coefficient.magnitude() >= power(precision).magnitude() {
            return Err(DecimalError::OutOfRange);
        }
        Ok(Self {
            class: Class::Finite,
            coefficient,
            scale,
        })
    }

    pub fn parse_literal(input: &[u8], target: &SqlType) -> Result<Self, DecimalError> {
        if target.is_dynamic_numeric() {
            return Self::from_sql_text(input);
        }
        Self::from_sql_text(input)?.cast(target)
    }

    fn parse_at(input: &[u8], precision: u16, target_scale: u16) -> Result<Self, DecimalError> {
        if target_scale > MAX_SCALE {
            return Err(DecimalError::InvalidType);
        }
        // Carry at most one digit beyond the legal precision to detect
        // overflow without allocating in proportion to untrusted input.
        let (sign, magnitude) = match input {
            [b'-', rest @ ..] => (Sign::Minus, rest),
            [b'+', rest @ ..] => (Sign::Plus, rest),
            _ => (Sign::Plus, input),
        };
        let mut digits = [0; MAX_PRECISION as usize + 1];
        let mut count = 0;
        let mut scale = 0;
        let mut decimal_point = false;
        let mut any_digit = false;
        for &byte in magnitude {
            match byte {
                b'.' if !decimal_point => decimal_point = true,
                b'0'..=b'9' => {
                    any_digit = true;
                    if decimal_point {
                        scale += 1;
                    }
                    if count != 0 || byte != b'0' {
                        let digit = digits.get_mut(count).ok_or(DecimalError::OutOfRange)?;
                        *digit = byte - b'0';
                        count += 1;
                    }
                }
                _ => return Err(DecimalError::InvalidLiteral),
            }
        }
        if !any_digit {
            return Err(DecimalError::InvalidLiteral);
        }
        if scale > usize::from(MAX_SCALE) {
            return Err(DecimalError::OutOfRange);
        }
        let coefficient = if count == 0 {
            BigInt::from(0)
        } else {
            BigInt::from_radix_be(sign, &digits[..count], 10).ok_or(DecimalError::InvalidLiteral)?
        };
        Self::quantize_at(coefficient, scale as u16, precision, target_scale)
    }

    pub fn from_integer(value: i128) -> Self {
        Self { class: Class::Finite, coefficient: BigInt::from(value), scale: 0 }
    }

    pub(crate) fn fits(&self, ty: &SqlType) -> bool {
        let Some(spec) = ty.numeric_spec() else { return false };
        let places = spec.scale.min(0).unsigned_abs();
        self.scale == spec.scale.max(0) as u16
            && self.coefficient.magnitude() < power(spec.precision + places).magnitude()
            && (places == 0 || (&self.coefficient % power(places)).sign() == Sign::NoSign)
    }

    pub fn required_precision(&self) -> u8 {
        let digits =
            u8::try_from(self.coefficient.magnitude().to_str_radix(10).len()).unwrap_or(u8::MAX);
        digits.max(u8::try_from(self.scale).unwrap_or(u8::MAX))
    }

    pub fn coefficient(&self) -> &BigInt {
        &self.coefficient
    }

    pub fn from_signed_bytes(bytes: &[u8], scale: u16) -> Result<Self, DecimalError> {
        // Four bits per decimal digit bound the allocation before decoding.
        if scale > MAX_SCALE || bytes.len() > (Self::MAX_INTEGER_DIGITS + usize::from(scale)) / 2 + 1 {
            return Err(DecimalError::OutOfRange);
        }
        Self::numeric(BigInt::from_signed_bytes_be(bytes), scale)
    }

    pub fn signed_bytes(&self) -> Vec<u8> {
        self.coefficient.to_signed_bytes_be()
    }

    pub fn scale(&self) -> u16 {
        self.scale
    }

    pub fn is_zero(&self) -> bool {
        self.is_finite() && self.coefficient.sign() == Sign::NoSign
    }

    pub fn is_negative(&self) -> bool {
        self.class == Class::NegativeInfinity || self.coefficient.sign() == Sign::Minus
    }

    /// Add or subtract a fractional offset before rounding the entire sum.
    pub fn round_shifted(&self, base: i128, subtract: bool) -> Option<i128> {
        if !self.is_finite() {
            return None;
        }
        let denominator = power(self.scale);
        let scaled = BigInt::from(base) * &denominator;
        let sum = if subtract { scaled - &self.coefficient } else { scaled + &self.coefficient };
        i128::try_from(round_quotient(sum, &denominator)).ok()
    }

    /// Round ties away from zero, saturating at the bounds of the carrier.
    pub fn round_to_i128_saturating(&self) -> i128 {
        let rounded = if self.scale == 0 {
            self.coefficient.clone()
        } else {
            round_quotient(self.coefficient.clone(), &power(self.scale))
        };
        i128::try_from(rounded).unwrap_or(if self.is_negative() { i128::MIN } else { i128::MAX })
    }

    /// Return the coefficient at the requested scale, discarding extra fractional digits.
    pub fn truncated_coefficient_i64(&self, scale: u8) -> Option<i64> {
        let scale = u16::from(scale);
        if !self.is_finite() {
            return None;
        }
        let coefficient = if scale >= self.scale {
            self.coefficient_at(scale)
        } else {
            &self.coefficient / power(self.scale - scale)
        };
        i64::try_from(coefficient).ok()
    }

    pub fn compare(&self, rhs: &Self) -> Ordering {
        if !self.is_finite() || !rhs.is_finite() {
            return self.class.cmp(&rhs.class);
        }
        match self.scale.cmp(&rhs.scale) {
            Ordering::Equal => self.coefficient.cmp(&rhs.coefficient),
            Ordering::Less => self.coefficient_at(rhs.scale).cmp(&rhs.coefficient),
            Ordering::Greater => self.coefficient.cmp(&rhs.coefficient_at(self.scale)),
        }
    }

    pub fn absolute(&self, result_type: &SqlType) -> Result<Self, DecimalError> {
        if !self.is_finite() {
            return if self.is_negative() { self.negated().cast(result_type) } else { self.cast(result_type) };
        }
        let coefficient = if self.is_negative() {
            -&self.coefficient
        } else {
            self.coefficient.clone()
        };
        Self::quantize(coefficient, self.scale, result_type)
    }

    /// Discard digits toward zero at a signed position without rounding twice.
    pub fn truncate(&self, places: i64, target: &SqlType) -> Result<Self, DecimalError> {
        if !self.is_finite() || places >= i64::from(self.scale) {
            return self.cast(target);
        }
        if places < -i64::from(MAX_PRECISION) {
            return Self::from_coefficient(BigInt::from(0), target);
        }
        let divisor = power((i64::from(self.scale) - places) as u16);
        Self::quantize(&self.coefficient / &divisor * divisor, self.scale, target)
    }

    /// Round at a signed decimal position and preserve the declared output scale.
    pub fn round(&self, places: i64, result_type: &SqlType) -> Result<Self, DecimalError> {
        let (precision, scale) = limits(result_type)?;
        if !self.is_finite() || places >= i64::from(scale) {
            return self.cast(result_type);
        }
        if places < -i64::from(MAX_PRECISION) {
            return Self::from_coefficient(BigInt::from(0), result_type);
        }
        if places >= 0 {
            return Self::quantize_at(
                self.coefficient.clone(),
                self.scale,
                precision,
                places as u16,
            )?
            .cast(result_type);
        }
        let exponent = places.unsigned_abs() as u16;
        let integral = round_quotient(self.coefficient.clone(), &power(self.scale + exponent))
            * power(exponent);
        Self::quantize(integral, 0, result_type)
    }

    pub fn cast(&self, target_type: &SqlType) -> Result<Self, DecimalError> {
        if !self.is_finite() {
            if self.is_nan() || target_type.is_dynamic_numeric() {
                return Ok(self.clone());
            }
            return Err(DecimalError::OutOfRange);
        }
        Self::quantize(self.coefficient.clone(), self.scale, target_type)
    }

    pub fn add(&self, rhs: &Self, result_type: &SqlType) -> Result<Self, DecimalError> {
        if !self.is_finite() || !rhs.is_finite() {
            if self.is_finite() {
                return rhs.cast(result_type);
            }
            if !rhs.is_finite() && self.class != rhs.class {
                return Ok(Self::special(Class::NaN));
            }
            return self.cast(result_type);
        }
        let scale = self.scale.max(rhs.scale);
        Self::quantize(
            self.coefficient_at(scale) + rhs.coefficient_at(scale),
            scale,
            result_type,
        )
    }

    pub fn sub(&self, rhs: &Self, result_type: &SqlType) -> Result<Self, DecimalError> {
        if !self.is_finite() || !rhs.is_finite() {
            return self.add(&rhs.negated(), result_type);
        }
        let scale = self.scale.max(rhs.scale);
        Self::quantize(
            self.coefficient_at(scale) - rhs.coefficient_at(scale),
            scale,
            result_type,
        )
    }

    pub fn mul(&self, rhs: &Self, result_type: &SqlType) -> Result<Self, DecimalError> {
        if !self.is_finite() || !rhs.is_finite() {
            if self.is_nan() || rhs.is_nan() || self.is_zero() || rhs.is_zero() {
                return Ok(Self::special(Class::NaN));
            }
            return Self::special(if self.is_negative() != rhs.is_negative() {
                Class::NegativeInfinity
            } else {
                Class::Infinity
            }).cast(result_type);
        }
        let scale = self.scale + rhs.scale;
        let product = &self.coefficient * &rhs.coefficient;
        if result_type.is_dynamic_numeric() && scale > MAX_SCALE {
            Self::numeric(round_quotient(product, &power(scale - MAX_SCALE)), MAX_SCALE)
        } else {
            Self::quantize(product, scale, result_type)
        }
    }

    pub fn square_root(&self, result_type: &SqlType) -> Result<Self, DecimalError> {
        if self.is_negative() {
            return Err(DecimalError::NegativeSquareRoot);
        }
        let (precision, scale) = limits(result_type)?;
        if !self.is_finite() {
            return self.cast(result_type);
        }
        // Keep the radicand exact and at least one guard digit in its integer
        // square root. That digit decides rounding to the requested scale.
        let root_scale = self.scale.div_ceil(2).max(scale + 1);
        let root = self.coefficient_at(2 * root_scale).sqrt();
        Self::quantize_at(root, root_scale, precision, scale)
    }

    pub fn div(&self, rhs: &Self, result_type: &SqlType) -> Result<Self, DecimalError> {
        self.divide_with(rhs, result_type, round_quotient)
    }

    pub fn div_truncate(
        &self,
        rhs: &Self,
        result_type: &SqlType,
    ) -> Result<Self, DecimalError> {
        self.divide_with(rhs, result_type, |numerator, denominator| {
            numerator / denominator
        })
    }

    fn divide_with(
        &self,
        rhs: &Self,
        result_type: &SqlType,
        quotient: impl FnOnce(BigInt, &BigInt) -> BigInt,
    ) -> Result<Self, DecimalError> {
        if self.is_nan() || rhs.is_nan() || (!self.is_finite() && !rhs.is_finite()) {
            return Ok(Self::special(Class::NaN));
        }
        if !rhs.is_finite() {
            return Self::from_integer(0).cast(result_type);
        }
        if !self.is_finite() && !rhs.is_zero() {
            return self.mul(rhs, result_type);
        }
        let (_, scale) = limits(result_type)?;
        if rhs.is_zero() {
            return Err(DecimalError::DivisionByZero);
        }
        let numerator_scale = scale + rhs.scale;
        let coefficient = if numerator_scale >= self.scale {
            quotient(self.coefficient_at(numerator_scale), &rhs.coefficient)
        } else {
            quotient(
                self.coefficient.clone(),
                &rhs.coefficient_at(self.scale - scale),
            )
        };
        Self::from_coefficient(coefficient, result_type)
    }

    fn coefficient_at(&self, scale: u16) -> BigInt {
        debug_assert!(scale >= self.scale);
        &self.coefficient * power(scale - self.scale)
    }

    fn quantize(
        coefficient: BigInt,
        scale: u16,
        target_type: &SqlType,
    ) -> Result<Self, DecimalError> {
        // Unconstrained NUMERIC carries the actual result scale. The
        // finite carrier has limits but never rounds to make a value fit.
        if target_type.is_dynamic_numeric() {
            if scale > MAX_SCALE {
                return Err(DecimalError::OutOfRange);
            }
            // Avoid decimal conversion for coefficients that clearly fit.
            // The decimal limit applies before the point, independently of scale.
            if coefficient.bits() > (Self::MAX_INTEGER_DIGITS * 3) as u64
                && coefficient.magnitude().to_str_radix(10).len()
                    > Self::MAX_INTEGER_DIGITS + usize::from(scale)
            {
                return Err(DecimalError::OutOfRange);
            }
            return Ok(Self {
                class: Class::Finite,
                coefficient,
                scale,
            });
        }
        if let Some(spec) = target_type.numeric_spec().filter(|s| s.scale < 0) {
            let places = spec.scale.unsigned_abs();
            let rounded = round_quotient(coefficient, &power(scale + places));
            let mut value = Self::checked_coefficient(rounded, spec.precision, 0)?;
            value.coefficient *= power(places);
            return Ok(value);
        }
        let (precision, target_scale) = limits(target_type)?;
        Self::quantize_at(coefficient, scale, precision, target_scale)
    }

    fn quantize_at(
        coefficient: BigInt,
        scale: u16,
        precision: u16,
        target_scale: u16,
    ) -> Result<Self, DecimalError> {
        let adjusted = match target_scale.cmp(&scale) {
            Ordering::Equal => coefficient,
            Ordering::Greater => coefficient * power(target_scale - scale),
            Ordering::Less => round_quotient(coefficient, &power(scale - target_scale)),
        };
        Self::checked_coefficient(adjusted, precision, target_scale)
    }
}

/// Assign an already resolved exact numeric source to a nullable DECIMAL.
/// Check the range after rounding. A truncation warning can accompany an error.
pub fn assign_decimal(
    input: Option<&Decimal>,
    target: &SqlType,
    context: AssignmentContext,
) -> Assignment {
    if target.is_dynamic_numeric() || target.numeric_spec().is_some() && target.decimal_parts().is_none() {
        return Assignment {
            value: input.map(|value| value.cast(target)).transpose(),
            warning: None,
        };
    }
    let Some(scale) = target.decimal_scale() else {
        return Assignment {
            value: Err(DecimalError::InvalidType),
            warning: None,
        };
    };
    let Some(input) = input else {
        return Assignment {
            value: Ok(None),
            warning: None,
        };
    };
    let scale = u16::from(scale);
    let warning = (context.warn_on_truncation
        && input.scale > scale
        && (&input.coefficient % power(input.scale - scale)).sign() != Sign::NoSign)
        .then_some(AssignmentWarning::DataTruncated);
    let value = apply_assignment_mode(input.cast(target), input.coefficient.sign(), target, context.mode);
    Assignment {
        value: value.map(Some),
        warning,
    }
}

/// Assign a binary floating SQL value using its shortest round-tripping decimal.
/// Widen FLOAT exactly to DOUBLE before calling this function.
pub fn assign_floating_decimal(
    input: f64,
    target: &SqlType,
    mode: AssignmentMode,
) -> Result<Decimal, DecimalError> {
    // A normalized scientific exponent above 125 overflows the SQL number
    // conversion before the target DECIMAL applies its range policy.
    const MAX_NUMBER_EXPONENT: i16 = 125;
    let (precision, scale) = limits(target)?;
    if !input.is_finite() {
        return Err(DecimalError::FloatingSourceOutOfRange);
    }
    let sign = if input.is_sign_negative() { Sign::Minus } else { Sign::Plus };
    let value = input.abs();
    if value == 0.0 {
        return Decimal::from_coefficient(BigInt::from(0), target);
    }
    let shortest = format!("{value:e}");
    let (mantissa, _) = shortest.split_once('e').ok_or(DecimalError::InvalidLiteral)?;
    let places = mantissa.len().saturating_sub(2);
    // At an exact decimal midpoint, use the even significand if it still
    // round-trips. The shortest formatter can choose the other neighbor.
    let nearest_even = format!("{value:.places$e}");
    let text = if nearest_even.parse::<f64>().ok() == Some(value) { &nearest_even } else { &shortest };
    let (mantissa, exponent) = text.split_once('e').ok_or(DecimalError::InvalidLiteral)?;
    let exponent = exponent.parse::<i16>().map_err(|_| DecimalError::InvalidLiteral)?;
    if exponent > MAX_NUMBER_EXPONENT {
        return Err(DecimalError::FloatingSourceOutOfRange);
    }
    if exponent >= precision as i16 - scale as i16 {
        return apply_assignment_mode(Err(DecimalError::OutOfRange), sign, target, mode);
    }
    let places = mantissa.len().saturating_sub(2) as i16;
    let shift = exponent - places + scale as i16;
    let adjusted = if shift < -places - 1 {
        BigInt::from(0)
    } else {
        let digits = mantissa.bytes().filter(|&byte| byte != b'.')
            .fold(0_u64, |digits, byte| digits * 10 + u64::from(byte - b'0'));
        let coefficient = BigInt::from_biguint(sign, digits.into());
        if shift >= 0 {
            coefficient * power(shift as u16)
        } else {
            round_quotient(coefficient, &power((-shift) as u16))
        }
    };
    apply_assignment_mode(Decimal::from_coefficient(adjusted, target), sign, target, mode)
}

fn apply_assignment_mode(
    result: Result<Decimal, DecimalError>,
    sign: Sign,
    target: &SqlType,
    mode: AssignmentMode,
) -> Result<Decimal, DecimalError> {
    match result {
        Err(DecimalError::OutOfRange) if mode == AssignmentMode::Clamp => {
            let limit = power(limits(target)?.0) - 1u8;
            let coefficient = if sign == Sign::Minus { -limit } else { limit };
            Decimal::from_coefficient(coefficient, target)
        }
        result => result,
    }
}

#[cfg(test)]
mod tests;

fn power(scale: u16) -> BigInt {
    BigInt::from(10).pow(scale.into())
}

// Exact SQL DECIMAL rounds ties away from zero. BigInt division truncates
// toward zero, so adjust by one only if the remainder has reached a half.
fn round_quotient(numerator: BigInt, denominator: &BigInt) -> BigInt {
    let quotient = &numerator / denominator;
    let remainder = &numerator % denominator;
    if (remainder.magnitude() << 1usize) >= *denominator.magnitude() {
        if numerator.sign() == denominator.sign() {
            quotient + 1
        } else {
            quotient - 1
        }
    } else {
        quotient
    }
}
