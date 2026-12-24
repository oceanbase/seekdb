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

//! Keep one ASCII digit per bit in the scalar representation. Lexical byte
//! comparison then implements bit ordering, even for non-octet widths.
use crate::FunctionError;
use sql_error::{Diagnostic, SqlState};
use sql_types::{Oid, SqlType};
use values::ScalarValue;

fn error(state: SqlState, message: impl Into<String>) -> FunctionError {
    FunctionError::Function(Box::new(Diagnostic::error(state, message)))
}

pub(super) fn input(
    raw: &str,
    result: &SqlType,
    explicit: bool,
) -> Result<ScalarValue, FunctionError> {
    let (digits, width) = if let Some(hex) = raw.strip_prefix(['x', 'X']) {
        (hex, 4)
    } else {
        (raw.strip_prefix(['b', 'B']).unwrap_or(raw), 1)
    };
    let mut bits = Vec::with_capacity(digits.len());
    for ch in digits.chars() {
        let n = ch.to_digit(1 << width).ok_or_else(|| {
            let base = if width == 4 { "hexadecimal" } else { "binary" };
            error(
                SqlState::INVALID_TEXT_REPRESENTATION,
                format!("\"{ch}\" is not a valid {base} digit"),
            )
        })?;
        for shift in (0..width).rev() {
            bits.push(b'0' + ((n >> shift) & 1) as u8);
        }
    }
    coerce(bits, result, explicit)
}

pub(super) fn coerce(
    mut bits: Vec<u8>,
    result: &SqlType,
    explicit: bool,
) -> Result<ScalarValue, FunctionError> {
    if explicit {
        if let Ok(n) = usize::try_from(result.typmod()) {
            bits.truncate(n);
            if result.oid() == Oid::BIT {
                bits.resize(n, b'0');
            }
        }
    } else {
        check_bit_length(bits.len(), result)?;
    }
    Ok(ScalarValue::binary(bits.into()))
}

pub fn check_bit_length(len: usize, result: &SqlType) -> Result<(), FunctionError> {
    let Ok(n) = usize::try_from(result.typmod()) else {
        return Ok(());
    };
    if result.oid() == Oid::BIT && len != n {
        return Err(error(
            SqlState::STRING_DATA_LENGTH_MISMATCH,
            format!("bit string length {len} does not match type bit({n})"),
        ));
    }
    if len > n {
        return Err(error(
            SqlState::STRING_DATA_RIGHT_TRUNCATION,
            format!("bit string too long for type bit varying({n})"),
        ));
    }
    Ok(())
}

pub(crate) fn bit_operation(call: &crate::FunctionCall<'_>) -> Result<ScalarValue, FunctionError> {
    use sql_types::postgres::builtins::procedure::*;
    let op = call.info.description.function_oid;
    let bits = |n| {
        call.value(n)?
            .as_bytes()?
            .ok_or(FunctionError::TypeMismatch)
    };
    let source = bits(0)?;
    let len = source.len();
    let output: Vec<u8> = match op {
        BITCMP | VARBITCMP => return Ok(ScalarValue::bigint(source.cmp(bits(1)?) as i64)),
        BIT_STRING_LENGTH | BIT_LENGTH_BIT => return Ok(ScalarValue::bigint(len as i64)),
        BIT_OCTET_LENGTH => return Ok(ScalarValue::bigint(len.div_ceil(8) as i64)),
        BIT_COUNT_BIT => {
            return Ok(ScalarValue::bigint(
                source.iter().filter(|&&b| b == b'1').count() as i64,
            ));
        }
        BITCAT => [source, bits(1)?].concat(),
        BITNOT => source.iter().map(|b| b ^ 1).collect(),
        BITAND | BITOR | BITXOR => {
            let other = bits(1)?;
            if len != other.len() {
                let name = match op {
                    BITAND => "AND",
                    BITOR => "OR",
                    _ => "XOR",
                };
                return Err(error(
                    SqlState::STRING_DATA_LENGTH_MISMATCH,
                    format!("cannot {name} bit strings of different sizes"),
                ));
            }
            source
                .iter()
                .zip(other)
                .map(|(a, b)| match op {
                    BITAND => a & b,
                    BITOR => a | b,
                    _ => b'0' | (a ^ b),
                })
                .collect()
        }
        BITSHIFTLEFT | BITSHIFTRIGHT => {
            let count = call.int4(1)?;
            let shift = len.min(count.unsigned_abs() as usize);
            let mut out = vec![b'0'; len];
            if (op == BITSHIFTLEFT) != (count < 0) {
                out[..len - shift].copy_from_slice(&source[shift..]);
            } else {
                out[shift..].copy_from_slice(&source[..len - shift]);
            }
            out
        }
        BIT_POSITION => {
            let text = |s| charset::decode_utf8(s).map_err(|_| FunctionError::InvalidText);
            let pos = if source.is_empty() {
                0
            } else {
                text(source)?.find(text(bits(1)?)?).map_or(0, |i| i + 1)
            };
            return Ok(ScalarValue::bigint(pos as i64));
        }
        BIT_GET | BIT_SET => {
            let i = call.int4(1)?;
            if i < 0 || i as usize >= len {
                return Err(error(
                    SqlState::ARRAY_SUBSCRIPT_ERROR,
                    format!("bit index {i} out of valid range (0..{})", len as i64 - 1),
                ));
            }
            if op == BIT_GET {
                return Ok(ScalarValue::bigint(i64::from(source[i as usize] - b'0')));
            }
            let value = call.int4(2)?;
            if !(0..=1).contains(&value) {
                return Err(error(
                    SqlState::INVALID_PARAMETER_VALUE,
                    "new bit must be 0 or 1",
                ));
            }
            let mut out = source.to_vec();
            out[i as usize] = b'0' + value as u8;
            out
        }
        BIT_SUBSTRING | BIT_SUBSTRING_LENGTH => {
            let start = i64::from(call.int4(1)?) - 1;
            let end = if op == BIT_SUBSTRING_LENGTH {
                let n = call.int4(2)?;
                if n < 0 {
                    return Err(FunctionError::NegativeSubstringLength);
                }
                start + i64::from(n)
            } else {
                len as i64
            };
            let clip = |i: i64| i.clamp(0, len as i64) as usize;
            source[clip(start)..clip(end)].to_vec()
        }
        BIT_OVERLAY | BIT_OVERLAY_LENGTH => {
            let replacement = bits(1)?;
            let start = call.int4(2)?;
            if start <= 0 {
                return Err(FunctionError::NegativeSubstringLength);
            }
            let n = if op == BIT_OVERLAY_LENGTH {
                call.int4(3)?
            } else {
                replacement.len() as i32
            };
            let end = start
                .checked_add(n)
                .ok_or_else(|| super::cast::range_error("integer"))?;
            let clip = |index: i32| (index.saturating_sub(1).max(0) as usize).min(len);
            [&source[..clip(start)], replacement, &source[clip(end)..]].concat()
        }
        _ => return Err(FunctionError::InvalidProgram),
    };
    Ok(ScalarValue::binary(output.into()))
}
