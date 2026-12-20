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

//! PostgreSQL unconstrained numeric operations. The result scale belongs
//! to the value, independently of any destination column's typmod.
use super::{BigInt, Decimal, DecimalError, MAX_SCALE, power, round_quotient};
use sql_types::Oid;

impl Decimal {
    /// SQL numeric input accepts digit separators and unsigned prefixed
    /// magnitudes after a single optional sign. Validate separators before
    /// removing them so offsets and malformed inputs retain their meaning.
    pub fn postgres_input(input: &str) -> Result<Self, DecimalError> {
        use DecimalError::{InvalidLiteral, OutOfRange};
        let magnitude = input.strip_prefix(['+', '-']).unwrap_or(input);
        let negative = input.starts_with('-');
        let radix = match magnitude.as_bytes() {
            [b'0', b'x' | b'X', ..] => Some((16, 4)),
            [b'0', b'o' | b'O', ..] => Some((8, 3)),
            [b'0', b'b' | b'B', ..] => Some((2, 1)),
            _ => None,
        };
        let digit = |byte: u8| (byte as char).is_digit(radix.map_or(10, |(r, _)| r));
        let raw = if radix.is_some() { &magnitude[2..] } else { magnitude };
        let raw = if radix.is_some() {
            raw.strip_prefix('_').unwrap_or(raw)
        } else {
            raw
        };
        let clean;
        let literal = if raw.contains('_') {
            let bytes = raw.as_bytes();
            for (i, c) in bytes.iter().enumerate() {
                if *c == b'_' && (i == 0 || !digit(bytes[i - 1]) || !bytes.get(i + 1).copied().is_some_and(digit)) {
                    return Err(InvalidLiteral);
                }
            }
            clean = raw.replace('_', "");
            clean.as_str()
        } else {
            raw
        };
        if let Some((radix, bits)) = radix {
            if literal.is_empty() || !literal.bytes().all(digit) {
                return Err(InvalidLiteral);
            }
            let digits = literal.trim_start_matches('0');
            if digits.is_empty() {
                return Ok(Self::from_integer(0));
            }
            // Four bits per decimal digit is an upper bound before conversion.
            if digits.len() > (4 * Self::MAX_INTEGER_DIGITS).div_ceil(bits) {
                return Err(OutOfRange);
            }
            let value = BigInt::parse_bytes(digits.as_bytes(), radix).ok_or(InvalidLiteral)?;
            return Self::numeric(if negative { -value } else { value }, 0);
        }
        if !literal.contains(['e', 'E']) && !raw.contains('_') {
            return Self::from_sql_text(input.as_bytes());
        }
        let (base, exponent) = literal.split_once(['e', 'E']).unwrap_or((literal, "0"));
        let (whole, fraction) = base.split_once('.').unwrap_or((base, ""));
        let exp = exponent.strip_prefix(['+', '-']).unwrap_or(exponent);
        if (whole.is_empty() && fraction.is_empty())
            || exp.is_empty()
            || !whole
                .bytes()
                .chain(fraction.bytes())
                .chain(exp.bytes())
                .all(|b| b.is_ascii_digit())
        {
            return Err(InvalidLiteral);
        }
        let shift = exponent.parse::<i32>().map_err(|_| OutOfRange)?;
        let scale = fraction.len() as i64 - i64::from(shift);
        if scale > i64::from(MAX_SCALE) {
            return Err(OutOfRange);
        }
        let digits = format!("{whole}{fraction}");
        let significant = digits.trim_start_matches('0');
        if significant.is_empty() {
            return Self::numeric(BigInt::from(0), scale.max(0) as u16);
        }
        if significant.len() as i64 - scale > Self::MAX_INTEGER_DIGITS as i64 {
            return Err(OutOfRange);
        }
        let mut value = BigInt::parse_bytes(significant.as_bytes(), 10).ok_or(InvalidLiteral)?;
        if scale < 0 {
            value *= BigInt::from(10).pow((-scale) as u32);
        }
        Self::numeric(if negative { -value } else { value }, scale.max(0) as u16)
    }

    pub fn numeric(coefficient: BigInt, scale: u16) -> Result<Self, DecimalError> {
        Self::quantize(coefficient, scale, &Oid::NUMERIC.sql_type())
    }

    pub fn minimum_scale(&self) -> u16 {
        if self.scale == 0 || self.is_zero() {
            return 0;
        }
        let digits = self.coefficient.magnitude().to_str_radix(10);
        let zeros = digits
            .bytes()
            .rev()
            .take(usize::from(self.scale))
            .take_while(|d| *d == b'0')
            .count();
        self.scale - zeros as u16
    }

    pub fn trimmed(&self) -> Self {
        let scale = self.minimum_scale();
        Self {
            class: self.class,
            coefficient: &self.coefficient / power(self.scale - scale),
            scale,
        }
    }

    pub fn rescale(&self, places: i32, round: bool) -> Result<Self, DecimalError> {
        if !self.is_finite() {
            return Ok(self.clone());
        }
        let scale = places.clamp(0, i32::from(MAX_SCALE)) as u16;
        if places >= i32::from(self.scale) {
            return Self::numeric(self.coefficient_at(scale), scale);
        }
        if places < -(Self::MAX_INTEGER_DIGITS as i32) {
            return Ok(Self::from_integer(0));
        }
        let discarded = (i32::from(self.scale) - places) as u32;
        let divisor = BigInt::from(10).pow(discarded);
        let mut value = if round {
            round_quotient(self.coefficient.clone(), &divisor)
        } else {
            &self.coefficient / divisor
        };
        if places < 0 && value.sign() != num_bigint::Sign::NoSign {
            value *= BigInt::from(10).pow(places.unsigned_abs());
        }
        Self::numeric(value, scale)
    }

    pub fn quotient(&self, rhs: &Self, scale: u16, truncate: bool) -> Result<Self, DecimalError> {
        if self.is_nan() || rhs.is_nan() || (!self.is_finite() && !rhs.is_finite()) {
            return Ok(Self::nan());
        }
        if rhs.is_zero() {
            return Err(DecimalError::DivisionByZero);
        }
        if !rhs.is_finite() {
            return Ok(Self::from_integer(0));
        }
        if !self.is_finite() {
            return Ok(if rhs.is_negative() {
                self.negated()
            } else {
                self.clone()
            });
        }
        if scale > MAX_SCALE {
            return Err(DecimalError::OutOfRange);
        }
        let shift = scale + rhs.scale;
        let (a, b) = if shift >= self.scale {
            (self.coefficient_at(shift), rhs.coefficient.clone())
        } else {
            (self.coefficient.clone(), rhs.coefficient_at(self.scale - scale))
        };
        Self::numeric(if truncate { a / b } else { round_quotient(a, &b) }, scale)
    }

    pub fn remainder(&self, rhs: &Self) -> Result<Self, DecimalError> {
        if self.is_nan() || rhs.is_nan() {
            return Ok(Self::nan());
        }
        if rhs.is_zero() {
            return Err(DecimalError::DivisionByZero);
        }
        if !self.is_finite() {
            return Ok(Self::nan());
        }
        if !rhs.is_finite() {
            return Ok(self.clone());
        }
        let scale = self.scale.max(rhs.scale);
        Self::numeric(self.coefficient_at(scale) % rhs.coefficient_at(scale), scale)
    }

    pub fn common_factor(&self, rhs: &Self, multiple: bool) -> Result<Self, DecimalError> {
        if !self.is_finite() || !rhs.is_finite() {
            return Ok(Self::nan());
        }
        let scale = self.scale.max(rhs.scale);
        let left = self.coefficient_at(scale).into_parts().1;
        let right = rhs.coefficient_at(scale).into_parts().1;
        let (mut a, mut b) = (left.clone(), right.clone());
        while b.bits() != 0 {
            (a, b) = (b.clone(), a % b);
        }
        if multiple && a.bits() != 0 {
            a = left / a * right;
        }
        Self::numeric(a.into(), scale)
    }

    /// The SQL caller has checked the interval and handles outliers.
    /// Compute the exact floor without rounding the fraction at a typmod.
    pub fn bucket_index(&self, start: &Self, end: &Self, count: i32) -> Result<i32, DecimalError> {
        let scale = self.scale.max(start.scale).max(end.scale);
        let a = start.coefficient_at(scale);
        let span = end.coefficient_at(scale) - &a;
        if span.sign() == num_bigint::Sign::NoSign {
            return Err(DecimalError::DivisionByZero);
        }
        let index = (self.coefficient_at(scale) - a) * count / span;
        index.try_into().map_err(|_| DecimalError::OutOfRange)
    }

    pub fn factorial(n: u32) -> Result<Self, DecimalError> {
        // 32177! is the last factorial within the signed numeric weight.
        if n > 32177 {
            return Err(DecimalError::OutOfRange);
        }
        fn product(lo: u32, hi: u32) -> BigInt {
            if hi.saturating_sub(lo) < 16 {
                return (lo..=hi).map(BigInt::from).product();
            }
            let mid = (lo + hi) / 2;
            product(lo, mid) * product(mid + 1, hi)
        }
        Self::numeric(product(2, n), 0)
    }
}
