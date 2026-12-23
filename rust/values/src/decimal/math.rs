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

use super::{BigInt, Class, Decimal, DecimalError, Sign, power, round_quotient};
use std::f64::consts::{LN_10, LOG10_E};

// Floating estimates choose the display scale only. All series, products and
// final rounding use integer coefficients with extra working digits.
const GUARD: i32 = 28;
const MAX_DISPLAY: i32 = 1000;

fn display_scale(weight: i32, input: u16) -> u16 {
    (16 - weight).max(i32::from(input)).min(MAX_DISPLAY) as u16
}

fn ten(n: i32) -> BigInt {
    debug_assert!(n >= 0);
    BigInt::from(10).pow(n as u32)
}

fn shift(value: BigInt, places: i32) -> BigInt {
    if places < 0 {
        round_quotient(value, &ten(-places))
    } else {
        value * ten(places)
    }
}

// ln(x) = 2 atanh((x-1)/(x+1)). Square roots reduce the argument when
// necessary. Near one, avoid subtracting two rounded square roots.
fn log_mantissa(mut x: BigInt, unit: &BigInt) -> BigInt {
    let mut multiplier = 2;
    if (&x - unit).magnitude() * 10u32 > *unit.magnitude() {
        for _ in 0..7 {
            x = (x * unit).sqrt();
            multiplier *= 2;
        }
    }
    let z = (&x - unit) * unit / (&x + unit);
    let square = &z * &z / unit;
    let mut term = z;
    let mut sum = term.clone();
    for divisor in (3u32..).step_by(2) {
        term = term * &square / unit;
        let add = &term / divisor;
        if add.sign() == Sign::NoSign {
            break;
        }
        sum += add;
    }
    sum * multiplier
}

// Binary range reduction bounds the Taylor argument by 0.006. Each
// squaring doubles the relative error, costing about six guard digits.
fn exp_fixed(value: BigInt, places: i32, scale: u16) -> Result<Decimal, DecimalError> {
    let unit = ten(places);
    if value >= &unit * 6000 {
        return Err(DecimalError::OutOfRange);
    }
    if value <= &unit * -2400 {
        return Decimal::numeric(0.into(), scale);
    }
    let x = value / (1u32 << 20);
    let mut term = unit.clone();
    let mut sum = unit.clone();
    for divisor in 1u32.. {
        term = term * &x / &unit / divisor;
        if term.sign() == Sign::NoSign {
            break;
        }
        sum += &term;
    }
    for _ in 0..20 {
        sum = &sum * &sum / &unit;
    }
    Decimal::numeric(shift(sum, i32::from(scale) - places), scale)
}

impl Decimal {
    // Leading complete base-10000 groups and their decimal exponent.
    fn leading(&self, groups: usize) -> (f64, i32) {
        let digits = self.coefficient.magnitude().to_str_radix(10);
        let before = digits.len() as i32 - i32::from(self.scale);
        let count = (groups * 4 - (-before).rem_euclid(4) as usize).min(digits.len());
        let lead = digits[..count]
            .bytes()
            .fold(0., |n, d| n * 10. + f64::from(d - b'0'));
        (lead, before - count as i32)
    }

    fn ln_weight(&self) -> i32 {
        let unit = power(self.scale);
        let delta = (&self.coefficient - &unit).into_parts().1;
        if &delta * 10u32 <= *unit.magnitude() {
            return if delta.bits() == 0 {
                0
            } else {
                delta.to_str_radix(10).len() as i32 - i32::from(self.scale) - 1
            };
        }
        let (lead, exponent) = self.leading(2);
        (lead.ln() + f64::from(exponent) * LN_10).abs().log10() as i32
    }

    fn ln_fixed(&self, places: i32) -> BigInt {
        let unit = ten(places);
        let mut weight =
            self.coefficient.magnitude().to_str_radix(10).len() as i32 - i32::from(self.scale) - 1;
        if weight == -1 {
            weight = 0;
        }
        let x = shift(
            self.coefficient.clone(),
            places - i32::from(self.scale) - weight,
        );
        let result = log_mantissa(x, &unit);
        if weight == 0 {
            result
        } else {
            result + log_mantissa(&unit * 10, &unit) * weight
        }
    }

    pub fn logarithm(&self, base: Option<&Self>) -> Result<Self, DecimalError> {
        if self.is_nan() || base.is_some_and(Self::is_nan) {
            return Ok(Self::nan());
        }
        if self.is_negative() || base.is_some_and(Self::is_negative) {
            return Err(DecimalError::LogNegative);
        }
        if self.is_zero() || base.is_some_and(Self::is_zero) {
            return Err(DecimalError::LogZero);
        }
        if base.is_some_and(|b| !b.is_finite()) {
            return Ok(if self.is_finite() {
                Self::from_integer(0)
            } else {
                Self::nan()
            });
        }
        if !self.is_finite() {
            return Ok(self.clone());
        }
        let weight = self.ln_weight();
        let Some(base) = base else {
            let scale = display_scale(weight, self.scale);
            return Self::numeric(
                shift(self.ln_fixed(i32::from(scale) + GUARD), -GUARD),
                scale,
            );
        };
        let base_weight = base.ln_weight();
        let scale = display_scale(weight - base_weight, self.scale.max(base.scale));
        let significant = (i32::from(scale) + weight - base_weight).max(0) + GUARD;
        let denominator = base.ln_fixed(significant - base_weight);
        if denominator.sign() == Sign::NoSign {
            return Err(DecimalError::DivisionByZero);
        }
        let numerator = self.ln_fixed(significant - weight);
        let shift = i32::from(scale) + weight - base_weight;
        if shift < -1 {
            return Self::numeric(0.into(), scale);
        }
        Self::numeric(
            round_quotient(
                numerator * ten(shift.max(0)),
                &(denominator * ten((-shift).max(0))),
            ),
            scale,
        )
    }

    pub fn exponential(&self) -> Result<Self, DecimalError> {
        if !self.is_finite() {
            return Ok(if self.is_negative() {
                Self::from_integer(0)
            } else {
                self.clone()
            });
        }
        let (lead, exponent) = self.leading(4);
        let sign = if self.is_negative() { -1. } else { 1. };
        let weight = (lead * sign * 10f64.powi(exponent) * LOG10_E).clamp(-2000., 2000.) as i32;
        let scale = display_scale(weight, self.scale);
        let places = i32::from(scale) + weight.max(0) + GUARD;
        exp_fixed(
            shift(self.coefficient.clone(), places - i32::from(self.scale)),
            places,
            scale,
        )
    }

    pub fn raised_to(&self, exponent: &Self) -> Result<Self, DecimalError> {
        let one = Self::from_integer(1);
        let zero = Self::from_integer(0);
        if self.is_nan() || exponent.is_nan() {
            return Ok(if exponent.is_zero() || self.compare(&one).is_eq() {
                one
            } else {
                Self::nan()
            });
        }
        if self.is_zero() && exponent.is_negative() {
            return Err(DecimalError::ZeroToNegativePower);
        }
        let integer = exponent.trimmed();
        if self.is_negative() && integer.scale != 0 {
            return Err(DecimalError::ComplexPower);
        }
        let negative = self.is_negative() && integer.coefficient.bit(0);
        let base = if self.is_negative() {
            self.negated()
        } else {
            self.clone()
        };
        if !base.is_finite() || !exponent.is_finite() {
            let cmp = base.compare(&one);
            return Ok(if exponent.is_zero() || cmp.is_eq() {
                one
            } else if cmp.is_gt() == exponent.is_negative() {
                zero
            } else {
                Self::special(if negative {
                    Class::NegativeInfinity
                } else {
                    Class::Infinity
                })
            });
        }
        let input = self.scale.max(exponent.scale);
        let result = if let Some(n) = i32::try_from(&integer.coefficient)
            .ok()
            .filter(|_| integer.scale == 0)
        {
            base.integer_power(n, input)?
        } else if base.is_zero() {
            Self::numeric(0.into(), 16)?
        } else {
            // Extra places for ln(x) protect cancellation for x close to 1
            // before multiplication by a potentially very large exponent.
            let extra = (-base.ln_weight()).max(0);
            let product = |places: i32| {
                let logarithm = base.ln_fixed(places + extra);
                shift(
                    logarithm * &exponent.coefficient,
                    -extra - i32::from(exponent.scale),
                )
            };
            let estimate = product(12);
            let approximate = match i64::try_from(&estimate) {
                Ok(n) => n as f64 / 1e12,
                Err(_) if estimate.sign() == Sign::Minus => return Self::numeric(0.into(), 1000),
                Err(_) => return Err(DecimalError::OutOfRange),
            };
            let weight = (approximate * LOG10_E).clamp(-3000., 3000.) as i32;
            let scale = display_scale(weight, input);
            let places = i32::from(scale) + weight.max(0) + GUARD;
            exp_fixed(product(places), places, scale)?
        };
        Ok(if negative { result.negated() } else { result })
    }

    fn integer_power(&self, n: i32, input: u16) -> Result<Self, DecimalError> {
        let weight = if self.is_zero() {
            0.
        } else {
            let (lead, exponent) = self.leading(4);
            f64::from(n) * (lead.log10() + f64::from(exponent))
        };
        if weight > Self::MAX_INTEGER_DIGITS as f64 {
            return Err(DecimalError::OutOfRange);
        }
        if weight < -1001. {
            return Self::numeric(0.into(), 1000);
        }
        let scale = display_scale(weight as i32, input);
        let mut count = n.unsigned_abs();
        let base = self.trimmed();
        let places = i32::from(scale);
        if count == 0 {
            return Self::numeric(power(scale), scale);
        }
        // Prefer a single exact product when both numerator and denominator
        // fit within the numeric digit budget.
        if base.coefficient.bits().max(u64::from(base.scale) * 4) * u64::from(count) <= 600_000 {
            let product = base.coefficient.pow(count);
            let decimals = (u32::from(base.scale) * count) as i32;
            let result = if n < 0 {
                round_quotient(ten(places + decimals), &product)
            } else {
                shift(product, places - decimals)
            };
            return Self::numeric(result, scale);
        }
        // Large exponents near unity need bounded intermediates. Work on
        // the reciprocal for negative powers to avoid losing small results.
        let working = places + (weight as i32).max(0) + GUARD;
        let unit = ten(working);
        let mut factor = if n < 0 {
            round_quotient(ten(working + i32::from(base.scale)), &base.coefficient)
        } else {
            shift(base.coefficient, working - i32::from(base.scale))
        };
        let mut result = unit.clone();
        while count != 0 {
            if count & 1 != 0 {
                result = result * &factor / &unit;
            }
            count >>= 1;
            if count != 0 {
                factor = &factor * &factor / &unit;
            }
        }
        Self::numeric(shift(result, places - working), scale)
    }
}
