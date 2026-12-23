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
    pub fn parse(input: &str) -> Result<Self, super::integer::IntegerError> {
        use super::integer::IntegerError::{Range, Syntax};
        fn currency(s: &str) -> &str {
            s.strip_prefix('$').unwrap_or(s).trim_start()
        }
        let mut raw = currency(input.trim_start());
        let mut negative = raw.starts_with(['-', '(']);
        raw = currency(raw.strip_prefix(['+', '-', '(']).unwrap_or(raw));

        // Accumulate a negative amount so the magnitude of i64::MIN is valid.
        let mut cents = 0i64;
        let mut scale = 0;
        let mut decimal = false;
        let mut bytes = raw.bytes().peekable();
        while let Some(&b) = bytes.peek() {
            match b {
                b',' => (),
                b'.' if !decimal => decimal = true,
                b'0'..=b'9' if scale < 2 => {
                    cents = cents
                        .checked_mul(10)
                        .and_then(|n| n.checked_sub(i64::from(b - b'0')))
                        .ok_or(Range)?;
                    if decimal {
                        scale += 1;
                    }
                }
                _ => break,
            }
            bytes.next();
        }
        if bytes.peek().is_some_and(|b| matches!(*b, b'5'..=b'9')) {
            cents = cents.checked_sub(1).ok_or(Range)?;
        }
        while scale < 2 {
            cents = cents.checked_mul(10).ok_or(Range)?;
            scale += 1;
        }
        for b in bytes.skip_while(u8::is_ascii_digit) {
            match b {
                b'-' => negative = true,
                b')' | b'+' | b'$' => (),
                _ if b.is_ascii_whitespace() => (),
                _ => return Err(Syntax),
            }
        }
        Ok(Self(if negative {
            cents
        } else {
            cents.checked_neg().ok_or(Range)?
        }))
    }

    pub fn words(self) -> String {
        const UNITS: [&str; 20] = [
            "zero",
            "one",
            "two",
            "three",
            "four",
            "five",
            "six",
            "seven",
            "eight",
            "nine",
            "ten",
            "eleven",
            "twelve",
            "thirteen",
            "fourteen",
            "fifteen",
            "sixteen",
            "seventeen",
            "eighteen",
            "nineteen",
        ];
        const TENS: [&str; 10] = [
            "", "", "twenty", "thirty", "forty", "fifty", "sixty", "seventy", "eighty", "ninety",
        ];
        fn group(out: &mut Vec<&'static str>, n: usize) {
            let rest = n % 100;
            if n >= 100 {
                out.extend([UNITS[n / 100], "hundred"]);
                if rest == 0 {
                    return;
                }
                if rest < 20 {
                    out.push("and");
                }
            }
            if rest < 20 {
                out.push(UNITS[rest]);
            } else {
                out.push(TENS[rest / 10]);
                if rest % 10 != 0 {
                    out.push(UNITS[rest % 10]);
                }
            }
        }
        let dollars = self.0.unsigned_abs() / 100;
        let cents = self.0.unsigned_abs() % 100;
        let mut out = Vec::new();
        if self.0 < 0 {
            out.push("minus");
        }
        for (i, unit) in ["", "thousand", "million", "billion", "trillion", "quadrillion"]
            .into_iter()
            .enumerate()
            .rev()
        {
            let part = dollars / 1000u64.pow(i as u32) % 1000;
            if part != 0 {
                group(&mut out, part as usize);
                if !unit.is_empty() {
                    out.push(unit);
                }
            }
        }
        if dollars == 0 {
            out.push("zero");
        } else if dollars.is_multiple_of(1000) {
            // cash_words leaves the final three-digit group empty.
            out.push("");
        }
        out.push(if dollars == 1 { "dollar" } else { "dollars" });
        out.push("and");
        group(&mut out, cents as usize);
        out.push(if cents == 1 { "cent" } else { "cents" });
        let mut words = out.join(" ");
        words[..1].make_ascii_uppercase();
        words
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
