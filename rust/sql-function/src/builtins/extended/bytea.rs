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

//! PostgreSQL binary string access and external byte encodings.
use super::{Error, FunctionCall, ScalarValue};
use sql_error::{Diagnostic, SqlState};

pub(super) fn unknown_encoding(format: &str) -> Error {
    let mut report = Diagnostic::error(
        SqlState::INVALID_PARAMETER_VALUE,
        format!(r#"unrecognized encoding: "{format}""#),
    );
    report.hint = Some(
        r#"Valid encodings are "base32hex", "base64", "base64url", "escape", and "hex"."#.into(),
    );
    Error::Function(Box::new(report))
}

fn invalid(message: impl Into<String>) -> Error {
    Error::Function(Box::new(Diagnostic::error(
        SqlState::INVALID_PARAMETER_VALUE,
        message.into(),
    )))
}

fn bytes(value: &ScalarValue) -> Result<&[u8], Error> {
    value.as_bytes()?.ok_or(Error::TypeMismatch)
}

fn checked_index(value: &ScalarValue, count: usize) -> Result<usize, Error> {
    let index = value.as_i64()?.ok_or(Error::TypeMismatch)?;
    usize::try_from(index)
        .ok()
        .filter(|&i| i < count)
        .ok_or_else(|| {
            Error::Function(Box::new(Diagnostic::error(
                SqlState::ARRAY_SUBSCRIPT_ERROR,
                format!("index {index} out of valid range, 0..{}", count as i64 - 1),
            )))
        })
}

pub(crate) fn get_byte(value: &ScalarValue, index: &ScalarValue) -> Result<ScalarValue, Error> {
    let data = bytes(value)?;
    Ok(ScalarValue::bigint(i64::from(
        data[checked_index(index, data.len())?],
    )))
}

pub(crate) fn set_byte(call: &FunctionCall<'_>) -> Result<ScalarValue, Error> {
    let data = bytes(call.value(0)?)?;
    let index = checked_index(call.value(1)?, data.len())?;
    let mut result = data.to_vec();
    result[index] = call.int4(2)? as u8;
    Ok(ScalarValue::binary(result.into()))
}

// bytea numbers bits from the low end of each byte, unlike bit strings.
pub(crate) fn bytea_bit(call: &FunctionCall<'_>) -> Result<ScalarValue, Error> {
    let data = bytes(call.value(0)?)?;
    let index = checked_index(call.value(1)?, data.len() * 8)?;
    let mask = 1 << (index % 8);
    let byte = data[index / 8];
    if call.arguments().len() == 2 {
        return Ok(ScalarValue::integer(i32::from(byte & mask != 0)));
    }
    let changed = match call.int4(2)? {
        0 => byte & !mask,
        1 => byte | mask,
        _ => return Err(invalid("new bit must be 0 or 1")),
    };
    let mut result = data.to_vec();
    result[index / 8] = changed;
    Ok(ScalarValue::binary(result.into()))
}

pub(crate) fn bytea_bit_count(call: &FunctionCall<'_>) -> Result<ScalarValue, Error> {
    let bits = bytes(call.value(0)?)?
        .iter()
        .map(|b| i64::from(b.count_ones()))
        .sum();
    Ok(ScalarValue::bigint(bits))
}

pub(crate) fn bytea_substr(call: &FunctionCall<'_>) -> Result<ScalarValue, Error> {
    let data = bytes(call.value(0)?)?;
    let start = i64::from(call.int4(1)?) - 1;
    let end = if call.arguments().len() == 3 {
        let len = call.int4(2)?;
        if len < 0 {
            return Err(Error::NegativeSubstringLength);
        }
        start + i64::from(len)
    } else {
        data.len() as i64
    };
    let clip = |i: i64| i.clamp(0, data.len() as i64) as usize;
    Ok(ScalarValue::binary(data[clip(start)..clip(end)].into()))
}

pub(crate) fn bytea_overlay(call: &FunctionCall<'_>) -> Result<ScalarValue, Error> {
    let data = bytes(call.value(0)?)?;
    let replacement = bytes(call.value(1)?)?;
    let pos = call.int4(2)?;
    if pos < 1 {
        return Err(Error::NegativeSubstringLength);
    }
    let length = if call.arguments().len() == 4 {
        call.int4(3)?
    } else {
        replacement.len() as i32
    };
    let end = pos
        .checked_add(length)
        .ok_or_else(|| crate::builtins::cast::range_error("integer"))?;
    let left = &data[..data.len().min((pos - 1) as usize)];
    let right = &data[data.len().min((end.max(1) - 1) as usize)..];
    Ok(ScalarValue::binary(
        [left, replacement, right].concat().into(),
    ))
}

pub(crate) fn crc32(call: &FunctionCall<'_>) -> Result<ScalarValue, Error> {
    Ok(ScalarValue::bigint(i64::from(compression::zlib::crc32(
        bytes(call.value(0)?)?,
    ))))
}

pub(crate) fn crc32c(call: &FunctionCall<'_>) -> Result<ScalarValue, Error> {
    let state = checksum::crc32c(u64::from(u32::MAX), bytes(call.value(0)?)?);
    Ok(ScalarValue::bigint(i64::from(!(state as u32))))
}

pub(crate) fn decode(value: &ScalarValue, format: &ScalarValue) -> Result<ScalarValue, Error> {
    let input = std::str::from_utf8(value.as_bytes()?.ok_or(Error::TypeMismatch)?)
        .map_err(|_| Error::InvalidText)?;
    let format = std::str::from_utf8(format.as_bytes()?.ok_or(Error::TypeMismatch)?)
        .map_err(|_| Error::InvalidText)?;
    decode_text(input, format)
}

pub(crate) fn input(input: &str) -> Result<ScalarValue, Error> {
    match input.strip_prefix(r"\x") {
        Some(hex) => decode_text(hex, "hex"),
        None => decode_text(input, "escape"),
    }
}

fn decode_text(input: &str, format: &str) -> Result<ScalarValue, Error> {
    let mut bytes = Vec::with_capacity(input.len());
    if format.eq_ignore_ascii_case("base32hex") {
        decode_base32hex(input, &mut bytes)?;
    } else if format.eq_ignore_ascii_case("base64") {
        decode_base64(input, &mut bytes, false)?;
    } else if format.eq_ignore_ascii_case("base64url") {
        decode_base64(input, &mut bytes, true)?;
    } else if format.eq_ignore_ascii_case("hex") {
        let digit = |c: char| {
            c.to_digit(16)
                .ok_or_else(|| invalid(format!(r#"invalid hexadecimal digit: "{c}""#)))
        };
        let mut chars = input.chars();
        while let Some(c) = chars.next() {
            if matches!(c, ' ' | '\r' | '\n' | '\t') {
                continue;
            }
            let high = digit(c)?;
            let low = chars
                .next()
                .ok_or_else(|| invalid("invalid hexadecimal data: odd number of digits"))?;
            bytes.push((high * 16 + digit(low)?) as u8);
        }
    } else if format.eq_ignore_ascii_case("escape") {
        let mut source = input.as_bytes();
        while !source.is_empty() {
            match source {
                [b'\\', b'\\', rest @ ..] => {
                    bytes.push(b'\\');
                    source = rest;
                }
                [b'\\', a @ b'0'..=b'3', b @ b'0'..=b'7', c @ b'0'..=b'7', rest @ ..] => {
                    bytes.push((a - b'0') * 64 + (b - b'0') * 8 + (c - b'0'));
                    source = rest;
                }
                [b'\\', ..] => {
                    return Err(Error::Function(Box::new(Diagnostic::error(
                        SqlState::INVALID_TEXT_REPRESENTATION,
                        "invalid input syntax for type bytea",
                    ))));
                }
                [first, rest @ ..] => {
                    bytes.push(*first);
                    source = rest;
                }
                [] => break,
            }
        }
    } else {
        return Err(unknown_encoding(format));
    }
    Ok(ScalarValue::binary(bytes.into()))
}

// PG accepts non-zero trailing bits. The first padding character sets
// the number of output bytes for this and subsequent four-symbol groups.
const BASE32HEX: &[u8; 32] = b"0123456789ABCDEFGHIJKLMNOPQRSTUV";

pub(super) fn encode_base32hex(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len().div_ceil(5) * 8);
    for chunk in bytes.chunks(5) {
        let mut block = [0; 8];
        block[..chunk.len()].copy_from_slice(chunk);
        let value = u64::from_be_bytes(block);
        let symbols = (chunk.len() * 8).div_ceil(5);
        for i in 0..symbols {
            let digit = (value >> (59 - 5 * i)) & 31;
            out.push(BASE32HEX[digit as usize] as char);
        }
        out.extend(std::iter::repeat_n('=', 8 - symbols));
    }
    out
}

fn decode_base32hex(input: &str, bytes: &mut Vec<u8>) -> Result<(), Error> {
    let mut padded = false;
    let mut bits = 0;
    let mut buffer = 0u16;
    let mut symbols = 0;
    for c in input
        .chars()
        .filter(|c| !matches!(c, ' ' | '\t' | '\n' | '\r'))
    {
        if c == '=' {
            if !matches!(symbols % 8, 2 | 4 | 5 | 7) {
                return Err(invalid(
                    "unexpected \"=\" while decoding base32hex sequence",
                ));
            }
            padded = true;
            continue;
        }
        let digit = c.to_digit(32).filter(|_| !padded).ok_or_else(|| {
            invalid(format!(
                r#"invalid symbol "{c}" found while decoding base32hex sequence"#
            ))
        })?;
        symbols += 1;
        buffer = (buffer << 5) | digit as u16;
        bits += 5;
        if bits >= 8 {
            bits -= 8;
            bytes.push((buffer >> bits) as u8);
        }
    }
    Ok(())
}

fn decode_base64(input: &str, bytes: &mut Vec<u8>, url: bool) -> Result<(), Error> {
    let format = if url { "base64url" } else { "base64" };
    let mut width = 3;
    let mut group = 0u32;
    let mut used = 0;
    for c in input.chars() {
        let digit = match c {
            ' ' | '\n' | '\r' | '\t' => continue,
            _ if url && width != 3 && c != '=' => {
                return Err(invalid(format!(
                    r#"invalid symbol "{c}" found while decoding {format} sequence"#
                )));
            }
            'A'..='Z' => c as u8 - b'A',
            'a'..='z' => c as u8 - b'a' + 26,
            '0'..='9' => c as u8 - b'0' + 52,
            '-' if url => 62,
            '_' if url => 63,
            '+' => 62,
            '/' => 63,
            '=' => {
                if width == 3 || (url && used != 3) {
                    if used < 2 {
                        return Err(invalid(format!(
                            "unexpected \"=\" while decoding {format} sequence"
                        )));
                    }
                    width = used - 1;
                }
                0
            }
            _ => {
                return Err(invalid(format!(
                    r#"invalid symbol "{c}" found while decoding {format} sequence"#
                )));
            }
        };
        group = (group << 6) | u32::from(digit);
        used += 1;
        if used == 4 {
            bytes.extend_from_slice(&group.to_be_bytes()[1..=width]);
            used = 0;
            group = 0;
        }
    }
    if url && width == 3 && matches!(used, 2 | 3) {
        group <<= 6 * (4 - used);
        bytes.extend_from_slice(&group.to_be_bytes()[1..used]);
    } else if used != 0 {
        let mut error = Diagnostic::error(
            SqlState::INVALID_PARAMETER_VALUE,
            format!("invalid {format} end sequence"),
        );
        error.hint =
            Some("Input data is missing padding, is truncated, or is otherwise corrupted.".into());
        return Err(Error::Function(Box::new(error)));
    }
    Ok(())
}
