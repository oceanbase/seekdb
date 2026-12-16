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

//! PostgreSQL money in the C monetary locale. A signed integer stores cents.
use std::fmt;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Money(pub i64);

impl Money {
    pub fn parse(input: &str) -> Option<Self> {
        let raw = input.trim();
        let (negative, unsigned) = match raw.strip_prefix('(') {
            Some(amount) => (true, amount.strip_suffix(')')?.trim()),
            None => {
                let raw = raw.strip_prefix('$').unwrap_or(raw).trim_start();
                (raw.starts_with('-'), raw.strip_prefix(['-', '+']).unwrap_or(raw).trim_start())
            }
        };
        let amount = unsigned.strip_prefix('$').unwrap_or(unsigned).trim_start();
        let (whole, fraction) = amount.split_once('.').unwrap_or((amount, ""));
        if !fraction.bytes().all(|b| b.is_ascii_digit()) {
            return None;
        }
        let mut units = 0i128;
        let mut digits = false;
        for byte in whole.bytes() {
            match byte {
                b',' if digits => continue,
                b'0'..=b'9' => {
                    digits = true;
                    units = units.checked_mul(10)?.checked_add(i128::from(byte - b'0'))?;
                }
                _ => return None,
            }
        }
        if !digits && fraction.is_empty() {
            return None;
        }
        let mut decimal = fraction.bytes().map(|b| i128::from(b - b'0'));
        let cents = 10 * decimal.next().unwrap_or(0) + decimal.next().unwrap_or(0)
            + i128::from(decimal.next().unwrap_or(0) >= 5);
        let value = units.checked_mul(100)?.checked_add(cents)?;
        Some(Self(i64::try_from(if negative { -value } else { value }).ok()?))
    }
}

impl fmt::Display for Money {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.0 < 0 {
            f.write_str("-")?;
        }
        f.write_str("$")?;
        let cents = self.0.unsigned_abs();
        let digits = (cents / 100).to_string();
        for (index, digit) in digits.chars().enumerate() {
            if index > 0 && (digits.len() - index).is_multiple_of(3) {
                f.write_str(",")?;
            }
            write!(f, "{digit}")?;
        }
        write!(f, ".{:02}", cents % 100)
    }
}
