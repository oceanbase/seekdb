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

use num_bigint::{BigInt, Sign};
use std::cmp::Ordering;

pub const MAX_PRECISION: u8 = 65;
pub const MAX_SCALE: u8 = 30;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum DecimalError {
    InvalidType,
    InvalidLiteral,
    OutOfRange,
    FloatingSourceOutOfRange,
    DivisionByZero,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum DeclarationError {
    PrecisionTooLarge,
    ScaleTooLarge,
    ScaleExceedsPrecision,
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

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum DecimalDisplay {
    #[default]
    Inferred,
    UnknownScale,
    FixedScale(u8),
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash)]
pub struct DecimalType {
    precision: u8,
    scale: u8,
}

impl DecimalType {
    /// Resolve an explicit SQL declaration. The parser supplies omitted defaults.
    pub fn declare(precision: u64, scale: u64) -> Result<Self, DeclarationError> {
        if precision > u64::from(MAX_PRECISION) {
            return Err(DeclarationError::PrecisionTooLarge);
        }
        if scale > u64::from(MAX_SCALE) {
            return Err(DeclarationError::ScaleTooLarge);
        }
        if scale > precision {
            return Err(DeclarationError::ScaleExceedsPrecision);
        }
        Ok(Self {
            precision: if precision == 0 { 10 } else { precision as u8 },
            scale: scale as u8,
        })
    }

    pub fn new(precision: u8, scale: u8) -> Result<Self, DecimalError> {
        if precision == 0 {
            return Err(DecimalError::InvalidType);
        }
        Self::declare(precision.into(), scale.into()).map_err(|_| DecimalError::InvalidType)
    }

    /// Result of addition or subtraction when the full result fits a DECIMAL.
    pub fn exact_add_sub_type(self, rhs: Self) -> Result<Self, DecimalError> {
        let scale = self.scale.max(rhs.scale);
        let integral = (self.precision - self.scale).max(rhs.precision - rhs.scale);
        Self::new(integral + 1 + scale, scale)
    }

    /// Result of multiplication when no rounding or precision reduction is needed.
    pub fn exact_product_type(self, rhs: Self) -> Result<Self, DecimalError> {
        Self::new(self.precision + rhs.precision, self.scale + rhs.scale)
    }

    pub fn precision(self) -> u8 {
        self.precision
    }

    pub fn scale(self) -> u8 {
        self.scale
    }
}

/// A DECIMAL expression carries the SQL scale used for subsequent type
/// deduction and the full calculation type used for evaluation.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct DecimalArithmeticType {
    calculation: DecimalType,
    sql_scale: u8,
}

impl From<DecimalType> for DecimalArithmeticType {
    fn from(ty: DecimalType) -> Self {
        Self { calculation: ty, sql_scale: ty.scale }
    }
}

impl DecimalArithmeticType {
    pub fn calculation_type(self) -> DecimalType {
        self.calculation
    }

    pub fn sql_scale(self) -> u8 {
        self.sql_scale
    }

    pub fn choice(self, rhs: Self) -> Result<Self, DecimalError> {
        let left = self.calculation;
        let right = rhs.calculation;
        let scale = left.scale.max(right.scale);
        let integral = (left.precision - left.scale).max(right.precision - right.scale);
        Ok(Self {
            calculation: DecimalType::new(integral + scale, scale)?,
            sql_scale: self.sql_scale.max(rhs.sql_scale),
        })
    }

    pub fn add_sub(self, rhs: Self) -> Result<Self, DecimalError> {
        Ok(Self {
            calculation: self.calculation.exact_add_sub_type(rhs.calculation)?,
            sql_scale: self.sql_scale.max(rhs.sql_scale),
        })
    }

    pub fn multiply(self, rhs: Self) -> Result<Self, DecimalError> {
        Ok(Self {
            calculation: self.calculation.exact_product_type(rhs.calculation)?,
            sql_scale: self.sql_scale + rhs.sql_scale,
        })
    }

    pub fn divide(self, rhs: Self, increment: u8) -> Result<Self, DecimalError> {
        if increment > MAX_SCALE {
            return Err(DecimalError::InvalidType);
        }
        let round_up = |scale: u8| scale.div_ceil(9) * 9;
        let scale = (round_up(self.sql_scale) + round_up(rhs.sql_scale))
            .max(round_up(self.sql_scale + rhs.sql_scale + increment));
        let integral = self.calculation.precision - self.calculation.scale + rhs.calculation.scale;
        Ok(Self {
            calculation: DecimalType::new((integral + scale).max(1), scale)?,
            sql_scale: (self.sql_scale + increment).min(MAX_SCALE),
        })
    }
}

/// An exact coefficient and its base-ten scale. Result types are supplied by
/// the binder so arithmetic does not re-derive a context-dependent SQL type.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Decimal {
    coefficient: BigInt,
    scale: u8,
    display: DecimalDisplay,
}

impl Decimal {
    pub fn from_sql_text(input: &[u8]) -> Result<Self, DecimalError> {
        let scale = input
            .iter()
            .position(|&byte| byte == b'.')
            .map_or(0, |point| input.len() - point - 1);
        let scale = u8::try_from(scale).map_err(|_| DecimalError::OutOfRange)?;
        Self::parse_literal(input, DecimalType::new(MAX_PRECISION, scale)?)
    }

    pub fn to_sql_text(&self) -> String {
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

    pub fn from_coefficient(coefficient: BigInt, ty: DecimalType) -> Result<Self, DecimalError> {
        if coefficient.magnitude() >= power(ty.precision).magnitude() {
            return Err(DecimalError::OutOfRange);
        }
        Ok(Self {
            coefficient,
            scale: ty.scale,
            display: DecimalDisplay::Inferred,
        })
    }

    pub fn parse_literal(input: &[u8], ty: DecimalType) -> Result<Self, DecimalError> {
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
        Self::quantize(coefficient, scale as u8, ty)
    }

    pub fn from_integer(value: i128) -> Self {
        Self { coefficient: BigInt::from(value), scale: 0, display: DecimalDisplay::Inferred }
    }

    /// Smallest DECIMAL type that holds this value at its current scale.
    pub fn exact_type(&self) -> DecimalType {
        let digits = self.coefficient.magnitude().to_str_radix(10).len() as u8;
        DecimalType { precision: digits.max(self.scale), scale: self.scale }
    }

    pub fn coefficient(&self) -> &BigInt {
        &self.coefficient
    }

    pub fn from_signed_bytes(bytes: &[u8], scale: u8) -> Result<Self, DecimalError> {
        if bytes.len() > 28 {
            return Err(DecimalError::OutOfRange);
        }
        Self::from_coefficient(
            BigInt::from_signed_bytes_be(bytes),
            DecimalType::new(MAX_PRECISION, scale)?,
        )
    }

    /// Decode a physical coefficient before the assignment imposes target precision.
    pub fn from_storage_coefficient(bytes: &[u8], scale: u8) -> Self {
        Self {
            coefficient: BigInt::from_signed_bytes_le(bytes),
            scale,
            display: DecimalDisplay::Inferred,
        }
    }

    pub fn storage_coefficient(&self) -> Vec<u8> {
        self.coefficient.to_signed_bytes_le()
    }

    pub fn signed_bytes(&self) -> Vec<u8> {
        self.coefficient.to_signed_bytes_be()
    }

    pub fn scale(&self) -> u8 {
        self.scale
    }

    /// The producing SQL operation can specify display precision independently
    /// of the exact coefficient used in arithmetic and comparisons.
    pub fn with_display(mut self, display: DecimalDisplay) -> Self {
        self.display = display;
        self
    }

    pub fn display(&self) -> DecimalDisplay {
        self.display
    }

    pub fn is_zero(&self) -> bool {
        self.coefficient.sign() == Sign::NoSign
    }

    pub fn is_negative(&self) -> bool {
        self.coefficient.sign() == Sign::Minus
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
        let coefficient = if scale >= self.scale {
            self.coefficient_at(scale)
        } else {
            &self.coefficient / power(self.scale - scale)
        };
        i64::try_from(coefficient).ok()
    }

    pub fn compare(&self, rhs: &Self) -> Ordering {
        let scale = self.scale.max(rhs.scale);
        self.coefficient_at(scale).cmp(&rhs.coefficient_at(scale))
    }

    pub fn absolute(&self, ty: DecimalType) -> Result<Self, DecimalError> {
        let coefficient = if self.is_negative() {
            -&self.coefficient
        } else {
            self.coefficient.clone()
        };
        Self::quantize(coefficient, self.scale, ty)
    }

    /// Discard digits toward zero at a signed position without rounding twice.
    pub fn truncate(&self, places: i64, ty: DecimalType) -> Result<Self, DecimalError> {
        if places >= i64::from(self.scale) {
            return self.cast(ty);
        }
        if places < -i64::from(MAX_PRECISION) {
            return Self::from_coefficient(BigInt::from(0), ty);
        }
        let divisor = power((i64::from(self.scale) - places) as u8);
        Self::quantize(&self.coefficient / &divisor * divisor, self.scale, ty)
    }

    /// Round at a signed decimal position and preserve the declared output scale.
    pub fn round(&self, places: i64, ty: DecimalType) -> Result<Self, DecimalError> {
        if places >= i64::from(ty.scale()) {
            return self.cast(ty);
        }
        if places < -i64::from(MAX_PRECISION) {
            return Self::from_coefficient(BigInt::from(0), ty);
        }
        if places >= 0 {
            let intermediate = DecimalType::new(ty.precision(), places as u8)?;
            return self.cast(intermediate)?.cast(ty);
        }
        let exponent = places.unsigned_abs() as u8;
        let integral = round_quotient(self.coefficient.clone(), &power(self.scale + exponent))
            * power(exponent);
        Self::quantize(integral, 0, ty)
    }

    pub fn cast(&self, ty: DecimalType) -> Result<Self, DecimalError> {
        Self::quantize(self.coefficient.clone(), self.scale, ty)
    }

    pub fn add(&self, rhs: &Self, ty: DecimalType) -> Result<Self, DecimalError> {
        let scale = self.scale.max(rhs.scale);
        Self::quantize(
            self.coefficient_at(scale) + rhs.coefficient_at(scale),
            scale,
            ty,
        )
    }

    pub fn sub(&self, rhs: &Self, ty: DecimalType) -> Result<Self, DecimalError> {
        let scale = self.scale.max(rhs.scale);
        Self::quantize(
            self.coefficient_at(scale) - rhs.coefficient_at(scale),
            scale,
            ty,
        )
    }

    pub fn mul(&self, rhs: &Self, ty: DecimalType) -> Result<Self, DecimalError> {
        Self::quantize(
            &self.coefficient * &rhs.coefficient,
            self.scale + rhs.scale,
            ty,
        )
    }

    pub fn div(&self, rhs: &Self, ty: DecimalType) -> Result<Self, DecimalError> {
        self.divide_with(rhs, ty, round_quotient)
    }

    pub fn div_truncate(&self, rhs: &Self, ty: DecimalType) -> Result<Self, DecimalError> {
        self.divide_with(rhs, ty, |numerator, denominator| numerator / denominator)
    }

    fn divide_with(
        &self,
        rhs: &Self,
        ty: DecimalType,
        quotient: impl FnOnce(BigInt, &BigInt) -> BigInt,
    ) -> Result<Self, DecimalError> {
        if rhs.is_zero() {
            return Err(DecimalError::DivisionByZero);
        }
        let numerator_scale = ty.scale + rhs.scale;
        let coefficient = if numerator_scale >= self.scale {
            quotient(self.coefficient_at(numerator_scale), &rhs.coefficient)
        } else {
            quotient(
                self.coefficient.clone(),
                &rhs.coefficient_at(self.scale - ty.scale),
            )
        };
        Self::from_coefficient(coefficient, ty)
    }

    fn coefficient_at(&self, scale: u8) -> BigInt {
        debug_assert!(scale >= self.scale);
        &self.coefficient * power(scale - self.scale)
    }

    fn quantize(coefficient: BigInt, scale: u8, ty: DecimalType) -> Result<Self, DecimalError> {
        let adjusted = match ty.scale.cmp(&scale) {
            Ordering::Equal => coefficient,
            Ordering::Greater => coefficient * power(ty.scale - scale),
            Ordering::Less => round_quotient(coefficient, &power(scale - ty.scale)),
        };
        Self::from_coefficient(adjusted, ty)
    }
}

/// Assign an already resolved exact numeric source to a nullable DECIMAL.
/// Check the range after rounding. A truncation warning can accompany an error.
pub fn assign_decimal(
    input: Option<&Decimal>,
    target: DecimalType,
    context: AssignmentContext,
) -> Assignment {
    let Some(input) = input else {
        return Assignment {
            value: Ok(None),
            warning: None,
        };
    };
    let warning = (context.warn_on_truncation
        && input.scale > target.scale
        && (&input.coefficient % power(input.scale - target.scale)).sign() != Sign::NoSign)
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
    target: DecimalType,
    mode: AssignmentMode,
) -> Result<Decimal, DecimalError> {
    // A normalized scientific exponent above 125 overflows the SQL number
    // conversion before the target DECIMAL applies its range policy.
    const MAX_NUMBER_EXPONENT: i16 = 125;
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
    if exponent >= i16::from(target.precision - target.scale) {
        return apply_assignment_mode(Err(DecimalError::OutOfRange), sign, target, mode);
    }
    let places = mantissa.len().saturating_sub(2) as i16;
    let shift = exponent - places + i16::from(target.scale);
    let adjusted = if shift < -places - 1 {
        BigInt::from(0)
    } else {
        let digits = mantissa.bytes().filter(|&byte| byte != b'.')
            .fold(0_u64, |digits, byte| digits * 10 + u64::from(byte - b'0'));
        let coefficient = BigInt::from_biguint(sign, digits.into());
        if shift >= 0 {
            coefficient * power(shift as u8)
        } else {
            round_quotient(coefficient, &power((-shift) as u8))
        }
    };
    apply_assignment_mode(Decimal::from_coefficient(adjusted, target), sign, target, mode)
}

fn apply_assignment_mode(
    result: Result<Decimal, DecimalError>,
    sign: Sign,
    target: DecimalType,
    mode: AssignmentMode,
) -> Result<Decimal, DecimalError> {
    match result {
        Err(DecimalError::OutOfRange) if mode == AssignmentMode::Clamp => {
            let limit = power(target.precision) - 1u8;
            let coefficient = if sign == Sign::Minus { -limit } else { limit };
            Decimal::from_coefficient(coefficient, target)
        }
        result => result,
    }
}

#[cfg(test)]
mod tests;

fn power(scale: u8) -> BigInt {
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
