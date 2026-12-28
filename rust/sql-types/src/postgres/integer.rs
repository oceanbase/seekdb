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

//! Integer text input. Signed integers use SQL prefixes and separators.
//! Object identifiers instead follow PostgreSQL's base-zero unsigned scan.

use std::num::IntErrorKind;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum IntegerError {
    Syntax,
    Range,
}

fn classify(error: std::num::ParseIntError) -> IntegerError {
    match error.kind() {
        IntErrorKind::PosOverflow | IntErrorKind::NegOverflow => IntegerError::Range,
        _ => IntegerError::Syntax,
    }
}

pub fn signed(input: &str) -> Result<i128, IntegerError> {
    let text = input.trim_ascii();
    let digits = text.strip_prefix(['-', '+']).unwrap_or(text);
    let radix = match digits.as_bytes() {
        [b'0', b'x' | b'X', ..] => 16,
        [b'0', b'o' | b'O', ..] => 8,
        [b'0', b'b' | b'B', ..] => 2,
        _ if !digits.contains('_') => return text.parse().map_err(classify),
        _ => 10,
    };
    let digits = if radix == 10 { digits } else { &digits[2..] };
    let negative = text.starts_with('-');
    // A separator is allowed immediately after a radix prefix, but not
    // before the first decimal digit or after another separator.
    let mut can_separate = radix != 10;
    let mut value = 0i128;
    for ch in digits.chars() {
        if ch == '_' && can_separate {
            can_separate = false;
            continue;
        }
        let n = i128::from(ch.to_digit(radix).ok_or(IntegerError::Syntax)?);
        value = value
            .checked_mul(i128::from(radix))
            .and_then(|v| v.checked_add(if negative { -n } else { n }))
            .ok_or(IntegerError::Range)?;
        can_separate = true;
    }
    if digits.is_empty() || !can_separate {
        return Err(IntegerError::Syntax);
    }
    Ok(value)
}

pub fn oid(text: &str) -> Result<u32, IntegerError> {
    scan_oid(text.trim_ascii_start(), false).map(|(id, _)| id)
}

// oidvectorin resumes at the first unconsumed character. oidin requires
// the remaining characters to be whitespace before checking the narrowing.
fn scan_unsigned(input: &str, vector: bool) -> Result<(u64, &str), IntegerError> {
    let digits = input.strip_prefix(['-', '+']).unwrap_or(input);
    let (radix, digits) = match digits.as_bytes() {
        [b'0', b'x' | b'X', d, ..] if d.is_ascii_hexdigit() => (16, &digits[2..]),
        [b'0', ..] => (8, digits),
        _ => (10, digits),
    };
    let end = digits
        .find(|ch: char| !ch.is_digit(radix))
        .unwrap_or(digits.len());
    let (number, rest) = digits.split_at(end);
    let value = u64::from_str_radix(number, radix).map_err(classify)?;
    if !vector && !rest.trim_ascii().is_empty() {
        return Err(IntegerError::Syntax);
    }
    let value = if input.starts_with('-') {
        value.wrapping_neg()
    } else {
        value
    };
    Ok((value, rest))
}

pub fn unsigned(text: &str) -> Result<u64, IntegerError> {
    scan_unsigned(text.trim_ascii_start(), false).map(|(id, _)| id)
}

// Bias the signed storage key so the existing comparisons, aggregates,
// index encodings and range scans all preserve unsigned order.
pub fn pack_unsigned(value: u64) -> i64 {
    value as i64 ^ i64::MIN
}

pub fn unpack_unsigned(value: i64) -> u64 {
    (value ^ i64::MIN) as u64
}

fn scan_oid(input: &str, vector: bool) -> Result<(u32, &str), IntegerError> {
    let (value, rest) = scan_unsigned(input, vector)?;
    let id = value as u32;
    // Allow both zero and sign extension of a 32-bit identifier.
    if value != u64::from(id) && value != id as i32 as u64 {
        return Err(IntegerError::Range);
    }
    Ok((id, rest))
}

fn scan_int2(input: &str) -> Result<(i16, &str), IntegerError> {
    let digits = input.strip_prefix(['-', '+']).unwrap_or(input);
    let rest = digits.trim_start_matches(|ch: char| ch.is_ascii_digit());
    let value = input[..input.len() - rest.len()]
        .parse()
        .map_err(classify)?;
    if !rest.is_empty() && !rest.starts_with(' ') {
        return Err(IntegerError::Syntax);
    }
    Ok((value, rest))
}

/// Retain the unconsumed input on failure so SQL can report the same
/// failing suffix as the respective vector input function.
pub fn vector(mut input: &str, element: super::Oid) -> Result<String, (IntegerError, &str)> {
    use std::fmt::Write;
    let mut result = String::new();
    loop {
        input = input.trim_ascii_start();
        if input.is_empty() {
            return Ok(result);
        }
        let (number, rest) = match element {
            super::Oid::INT2 => scan_int2(input).map(|(n, rest)| (i64::from(n), rest)),
            super::Oid::OID => scan_oid(input, true).map(|(n, rest)| (i64::from(n), rest)),
            _ => Err(IntegerError::Syntax),
        }
        .map_err(|error| (error, input))?;
        if !result.is_empty() {
            result.push(' ');
        }
        write!(result, "{number}").expect("writing to a String cannot fail");
        input = rest;
    }
}
