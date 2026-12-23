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

use std::fmt;

/// PostgreSQL uses scientific notation at different thresholds for
/// single and double precision, with a signed exponent of at least two digits.
pub struct FloatText<T>(pub T);

// The exact absolute value is significand * 2^power. PostgreSQL avoids
// decimal strings exactly halfway between consecutive binary floats, so a
// reader that does not round ties to even will still recover the same bits.
struct Binary {
    significand: u64,
    power: i32,
    asymmetric: bool,
}

impl Binary {
    fn new(n: f64, single: bool) -> Self {
        let (bits, fraction, bias) = if single {
            (u64::from((n.abs() as f32).to_bits()), 23, 127)
        } else {
            (n.abs().to_bits(), 52, 1023)
        };
        let field = (bits >> fraction) as i32;
        let hidden = 1 << fraction;
        let significand = bits % hidden + if field == 0 { 0 } else { hidden };
        Self {
            significand,
            power: field.max(1) - bias - fraction,
            asymmetric: field > 1 && significand == hidden,
        }
    }

    fn midpoint(&self, decimal: u64, scale: i32) -> bool {
        // Remove powers of two before comparing the odd parts. A power of
        // two has half the usual spacing on its lower side.
        let twos = decimal.trailing_zeros();
        let power = scale + twos as i32;
        if power != self.power - 1 && !(self.asymmetric && power == self.power - 2) {
            return false;
        }
        let odd = decimal >> twos;
        let Some(fives) = 5u64.checked_pow(scale.unsigned_abs()) else {
            return false;
        };
        let equal = |boundary: u64| {
            if scale >= 0 {
                odd.checked_mul(fives) == Some(boundary)
            } else {
                boundary.checked_mul(fives) == Some(odd)
            }
        };
        if power == self.power - 2 {
            equal(4 * self.significand - 1)
        } else {
            equal(2 * self.significand + 1) || (!self.asymmetric && equal(2 * self.significand - 1))
        }
    }
}

impl<T: fmt::LowerExp + fmt::Display + Copy + Into<f64>> fmt::Display for FloatText<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let value: f64 = self.0.into();
        if value.is_infinite() {
            return f.write_str(if value.is_sign_negative() {
                "-Infinity"
            } else {
                "Infinity"
            });
        }
        if value == 0.0 || value.is_nan() {
            return write!(f, "{}", self.0);
        }
        let single = std::mem::size_of::<T>() == 4;
        let binary = Binary::new(value, single);
        let mut raw = format!("{:e}", self.0);
        let mut rounded = false;
        loop {
            let (mantissa, exponent) = raw.split_once('e').ok_or(fmt::Error)?;
            let exponent = exponent.parse::<i32>().map_err(|_| fmt::Error)?;
            let digits = mantissa.trim_start_matches('-');
            let places = digits.len().saturating_sub(2);
            let scale = exponent - places as i32;
            let decimal = digits
                .bytes()
                .filter(u8::is_ascii_digit)
                .fold(0u64, |n, b| n * 10 + u64::from(b - b'0'));
            // The default shortest formatter rounds decimal ties upward.
            // Explicit precision uses ties-to-even. At an exact power of
            // two the other neighbor may be outside the rounding interval.
            if !rounded
                && decimal % 2 == 1
                && binary.power + binary.significand.trailing_zeros() as i32 == scale - 1
            {
                let even = format!("{:.*e}", places, self.0);
                let same = if single {
                    even.parse::<f32>().ok() == Some(value as f32)
                } else {
                    even.parse::<f64>().ok() == Some(value)
                };
                if same && even != raw && !binary.midpoint(decimal - 1, scale) {
                    raw = even;
                    rounded = true;
                    continue;
                }
            }
            if binary.midpoint(decimal, scale) && places < if single { 8 } else { 16 } {
                raw = format!("{:.*e}", places + 1, self.0);
                rounded = true;
                continue;
            }
            if exponent < -4 || exponent >= if single { 6 } else { 15 } {
                return write!(f, "{mantissa}e{exponent:+03}");
            }
            if rounded {
                return write!(f, "{:.*}", (-scale).max(0) as usize, self.0);
            }
            return write!(f, "{}", self.0);
        }
    }
}
