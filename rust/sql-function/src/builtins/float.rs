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

use crate::FunctionError;
use sql_error::{Diagnostic, SqlState};
use sql_types::Oid;
use values::ScalarValue;

pub(super) fn range(reason: &str) -> FunctionError {
    FunctionError::Function(Box::new(Diagnostic::error(
        SqlState::NUMERIC_VALUE_OUT_OF_RANGE,
        format!("value out of range: {reason}"),
    )))
}

pub(super) fn narrow(n: f64) -> Result<ScalarValue, FunctionError> {
    let result = n as f32;
    if result.is_infinite() && n.is_finite() {
        Err(range("overflow"))
    } else if result == 0.0 && n != 0.0 {
        Err(range("underflow"))
    } else {
        Ok(ScalarValue::float(result))
    }
}

pub(super) fn input(raw: &str, target: Oid) -> Result<ScalarValue, FunctionError> {
    let s = raw.trim_ascii();
    let body = s.strip_prefix(['-', '+']).unwrap_or(s);
    let name = target.display_name();
    let invalid = || {
        FunctionError::Function(Box::new(Diagnostic::error(
            SqlState::INVALID_TEXT_REPRESENTATION,
            format!(r#"invalid input syntax for type {name}: "{raw}""#),
        )))
    };
    let outside = || {
        FunctionError::Function(Box::new(Diagnostic::error(
            SqlState::NUMERIC_VALUE_OUT_OF_RANGE,
            format!(r#""{s}" is out of range for type {name}"#),
        )))
    };
    if let Some(hex) = body.strip_prefix("0x").or_else(|| body.strip_prefix("0X")) {
        let single = target == Oid::FLOAT4;
        let (fraction, bias) = if single { (23, 127) } else { (52, 1023) };
        let bits = binary_literal(hex, fraction, bias)
            .ok_or_else(invalid)?
            .map_err(|()| outside())?;
        let sign = s.starts_with('-');
        return Ok(if single {
            ScalarValue::float(f32::from_bits(bits as u32 | (u32::from(sign) << 31)))
        } else {
            ScalarValue::double(f64::from_bits(bits | (u64::from(sign) << 63)))
        });
    }
    // Parse at the destination precision. Rounding an intermediate double
    // can put the value on the wrong side of a single-precision midpoint.
    let (value, check) = if target == Oid::FLOAT4 {
        let v = s.parse::<f32>().map_err(|_| invalid())?;
        (ScalarValue::float(v), f64::from(v))
    } else {
        let v = s.parse::<f64>().map_err(|_| invalid())?;
        (ScalarValue::double(v), v)
    };
    if check.is_infinite()
        && !body.eq_ignore_ascii_case("inf")
        && !body.eq_ignore_ascii_case("infinity")
    {
        return Err(outside());
    }
    if check == 0.0
        && body
            .bytes()
            .take_while(|b| !matches!(b, b'e' | b'E'))
            .any(|b| matches!(b, b'1'..=b'9'))
    {
        return Err(outside());
    }
    Ok(value)
}

// Keep the leading 64 significant bits and a sticky bit for correct rounding
// even when a long hexadecimal significand ends just above a midpoint.
fn binary_literal(s: &str, fraction: i64, bias: i64) -> Option<Result<u64, ()>> {
    let (digits, mut power) = match s.split_once(['p', 'P']) {
        Some((digits, exp)) => {
            let unsigned = exp.strip_prefix(['+', '-']).unwrap_or(exp);
            if unsigned.is_empty() || !unsigned.bytes().all(|b| b.is_ascii_digit()) {
                return None;
            }
            let n = unsigned.bytes().fold(0i64, |n, d| {
                n.saturating_mul(10).saturating_add((d - b'0') as i64)
            });
            (digits, if exp.starts_with('-') { -n } else { n })
        }
        None => (s, 0),
    };
    let mut point = false;
    let mut seen = false;
    let mut significand = 0u64;
    for c in digits.chars() {
        if c == '.' && !point {
            point = true;
            continue;
        }
        let nibble = u64::from(c.to_digit(16)?);
        seen = true;
        if point {
            power = power.saturating_sub(4);
        }
        if significand.leading_zeros() >= 4 {
            significand = (significand << 4) | nibble;
        } else {
            significand |= u64::from(nibble != 0);
            power = power.saturating_add(4);
        }
    }
    if !seen || significand == 0 {
        return seen.then_some(Ok(0));
    }
    let leading = significand.leading_zeros();
    significand <<= leading;
    let exponent = power.saturating_add(63 - i64::from(leading));
    if exponent > bias || exponent < -bias - fraction {
        return Some(Err(()));
    }
    let normal = exponent.max(1 - bias);
    let shift = 63 - fraction + (normal - exponent);
    let high = significand.checked_shr(shift as u32).unwrap_or(0);
    let half = 1u64 << (shift - 1);
    let low = significand & (half | (half - 1));
    let up = low > half || (low == half && high & 1 != 0);
    let bits = (((normal + bias - 1) as u64) << fraction) + high + u64::from(up);
    Some(if bits == 0 || bits >> fraction > 2 * bias as u64 {
        Err(())
    } else {
        Ok(bits)
    })
}
