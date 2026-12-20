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

impl Decimal {
    /// Weight and value of the first nonzero base-10000 digit.
    fn leading_group(&self) -> (i32, i32) {
        if self.is_zero() {
            return (0, 0);
        }
        let digits = self.coefficient().magnitude().to_str_radix(10);
        let power = digits.len() as i32 - i32::from(self.scale()) - 1;
        let width = power.rem_euclid(4) as usize + 1;
        let group = digits
            .bytes()
            .chain(std::iter::repeat(b'0'))
            .take(width)
            .fold(0, |group, digit| group * 10 + i32::from(digit - b'0'));
        (power.div_euclid(4), group)
    }

    pub fn square_root_scale(&self) -> u16 {
        let (weight, _) = self.leading_group();
        (16 - (2 * weight + 1)).max(i32::from(self.scale)).min(1000) as u16
    }

    pub fn numeric_divide(&self, rhs: &Self) -> Result<Self, DecimalError> {
        // Equal leading groups need one more output group.
        let (lw, ld) = self.leading_group();
        let (rw, rd) = rhs.leading_group();
        let weight = lw - rw - i32::from(ld <= rd);
        let scale = (16 - 4 * weight)
            .max(i32::from(self.scale.max(rhs.scale)))
            .min(1000) as u16;
        self.quotient(rhs, scale, false)
    }
}

// Transition coefficients may exceed the range of an individual NUMERIC.
// Keep the sum at scale s and the sum of squares at 2s until finalization.
#[derive(Clone, Debug, Default)]
pub struct NumericAccumulator {
    count: u64,
    scale: u16,
    sum: BigInt,
    squares: BigInt,
    special: Option<Class>,
}

impl NumericAccumulator {
    pub fn retained_bytes(&self) -> usize {
        size_of::<Self>() + (self.sum.bits().div_ceil(8) + self.squares.bits().div_ceil(8)) as usize
    }

    pub fn add(&mut self, value: &Decimal, squares: bool) -> Result<(), DecimalError> {
        self.count = self.count.checked_add(1).ok_or(DecimalError::OutOfRange)?;
        if !value.is_finite() {
            self.special = Some(match self.special {
                Some(previous) if previous != value.class => Class::NaN,
                _ => value.class,
            });
        } else if self.special.is_none() {
            if value.scale > self.scale {
                let shift = value.scale - self.scale;
                self.sum *= power(shift);
                if squares {
                    self.squares *= power(2 * shift);
                }
                self.scale = value.scale;
            }
            let coefficient = value.coefficient_at(self.scale);
            if squares {
                self.squares += &coefficient * &coefficient;
            }
            self.sum += coefficient;
        }
        Ok(())
    }

    /// Internal worker state. Neither coefficient is bounded by the SQL
    /// result typmod. Keep both signed integers until the last division.
    pub fn partial_bytes(&self) -> Vec<u8> {
        let mut bytes = Vec::with_capacity(self.retained_bytes());
        bytes.push(match self.special {
            None | Some(Class::Finite) => 0,
            Some(Class::Infinity) => 1,
            Some(Class::NegativeInfinity) => 2,
            Some(Class::NaN) => 3,
        });
        bytes.extend(self.count.to_le_bytes());
        bytes.extend(self.scale.to_le_bytes());
        let sum = self.sum.to_signed_bytes_le();
        bytes.extend((sum.len() as u32).to_le_bytes());
        bytes.extend(sum);
        bytes.extend(self.squares.to_signed_bytes_le());
        bytes
    }

    pub fn merge_partial(&mut self, bytes: &[u8]) -> Result<(), DecimalError> {
        let Some((head, data)) = bytes.split_first_chunk::<15>() else {
            return Err(DecimalError::InvalidType);
        };
        let special = match head[0] {
            0 => None,
            1 => Some(Class::Infinity),
            2 => Some(Class::NegativeInfinity),
            3 => Some(Class::NaN),
            _ => return Err(DecimalError::InvalidType),
        };
        let count = u64::from_le_bytes(head[1..9].try_into().unwrap());
        let scale = u16::from_le_bytes(head[9..11].try_into().unwrap());
        let width = u32::from_le_bytes(head[11..].try_into().unwrap()) as usize;
        if scale > super::MAX_SCALE || width == 0 || width >= data.len() {
            return Err(DecimalError::InvalidType);
        }
        self.count = self.count.checked_add(count).ok_or(DecimalError::OutOfRange)?;
        self.special = match (self.special, special) {
            (Some(a), Some(b)) if a != b => Some(Class::NaN),
            (a, b) => a.or(b),
        };
        if self.special.is_none() {
            let target = scale.max(self.scale);
            let left = target - self.scale;
            let right = target - scale;
            self.sum *= power(left);
            self.sum += BigInt::from_signed_bytes_le(&data[..width]) * power(right);
            self.squares *= power(2 * left);
            self.squares += BigInt::from_signed_bytes_le(&data[width..]) * power(2 * right);
            self.scale = target;
        }
        Ok(())
    }

    pub fn total(self, average: bool) -> Result<Option<Decimal>, DecimalError> {
        if self.count == 0 {
            return Ok(None);
        }
        if let Some(class) = self.special {
            return Ok(Some(Decimal::special(class)));
        }
        if average {
            let sum = Decimal {
                coefficient: self.sum,
                scale: self.scale,
                class: Class::Finite,
            };
            sum.numeric_divide(&Decimal::from_integer(i128::from(self.count)))
                .map(Some)
        } else {
            Decimal::numeric(self.sum, self.scale).map(Some)
        }
    }

    pub fn variance(self, sample: bool, root: bool) -> Result<Option<Decimal>, DecimalError> {
        if self.count <= u64::from(sample) {
            return Ok(None);
        }
        if self.special.is_some() {
            return Ok(Some(Decimal::nan()));
        }
        let numerator = self.squares * self.count - &self.sum * &self.sum;
        if numerator.sign() == Sign::NoSign {
            return Ok(Some(Decimal::from_integer(0)));
        }
        let denominator = BigInt::from(self.count) * (self.count - u64::from(sample));
        let numerator = Decimal {
            coefficient: numerator,
            scale: 2 * self.scale,
            class: Class::Finite,
        };
        let divisor = Decimal::numeric(denominator, 0)?;
        // PostgreSQL rounds the variance first, then takes its root at
        // the same scale. A single guard digit decides nearest rounding.
        let variance = numerator.numeric_divide(&divisor)?;
        if root {
            let scaled = variance.coefficient_at(2 * (variance.scale + 1));
            Decimal::numeric(
                round_quotient(scaled.sqrt(), &BigInt::from(10)),
                variance.scale,
            )
            .map(Some)
        } else {
            Ok(Some(variance))
        }
    }
}
