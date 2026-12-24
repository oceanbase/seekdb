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

pub(crate) mod postgres;

pub(crate) fn space(byte: u8) -> bool {
    matches!(byte, b' ' | b'\t' | b'\n' | b'\r' | 0x0b | 0x0c)
}

pub(crate) fn identifier(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'$' | 0x80..=0xff)
}

pub(crate) fn quoted_end(input: &[u8], start: usize, backslash_escapes: bool) -> Option<usize> {
    let quote = input[start];
    let mut pos = start + 1;
    while let Some(&byte) = input.get(pos) {
        pos += 1;
        if byte == quote {
            if input.get(pos) == Some(&quote) {
                pos += 1;
            } else {
                return Some(pos);
            }
        } else if byte == b'\\' && backslash_escapes {
            pos += 1;
        }
    }
    None
}

/// PostgreSQL escape strings use octal or hexadecimal bytes, independent
/// of the session's ordinary string literal mode.
pub(crate) fn decode_pg_escape(text: &[u8], start: usize) -> Result<Vec<u8>, (crate::Span, &'static str)> {
    let mut result = Vec::with_capacity(text.len() - 2);
    let mut bytes = text[1..text.len() - 1].iter().copied().peekable();
    let mut high = None;
    while let Some(c) = bytes.next() {
        let pos = start + text.len() - 2 - bytes.len();
        if high.is_some() && (c != b'\\' || !matches!(bytes.peek(), Some(b'u' | b'U'))) {
            return Err((crate::Span { start: pos, end: pos + 1 }, "invalid Unicode surrogate pair"));
        }
        if c == b'\'' {
            bytes.next(); // doubled quote
            result.push(c);
        } else if c == b'\\' {
            let Some(code) = bytes.next() else { break };
            let byte = match code {
                b'u' | b'U' => {
                    let width = if code == b'u' { 4 } else { 8 };
                    let mut scalar = 0u32;
                    for _ in 0..width {
                        let digit = bytes.next().and_then(|b| (b as char).to_digit(16))
                            .ok_or((crate::Span { start: pos, end: pos + 2 }, "invalid Unicode escape in E string"))?;
                        scalar = (scalar << 4) | digit;
                    }
                    let span = crate::Span { start: pos, end: pos + width + 2 };
                    if scalar == 0 || scalar > 0x10ffff {
                        return Err((span, "invalid Unicode escape value"));
                    }
                    if let Some(lead) = high.take() {
                        if !(0xdc00..=0xdfff).contains(&scalar) {
                            return Err((span, "invalid Unicode surrogate pair"));
                        }
                        scalar = 0x10000u32 + ((lead - 0xd800) << 10) + (scalar - 0xdc00);
                    } else if (0xd800..=0xdbff).contains(&scalar) {
                        high = Some(scalar);
                        continue;
                    }
                    let ch = char::from_u32(scalar).ok_or((span, "invalid Unicode surrogate pair"))?;
                    result.extend_from_slice(ch.encode_utf8(&mut [0; 4]).as_bytes());
                    continue;
                }
                b'b' => 8,
                b'f' => 12,
                b'n' => b'\n',
                b'r' => b'\r',
                b't' => b'\t',
                b'0'..=b'7' => {
                    let mut value = code - b'0';
                    for _ in 0..2 {
                        let Some(d) = bytes.next_if(|b| matches!(b, b'0'..=b'7')) else { break };
                        value = (value << 3) | (d - b'0');
                    }
                    value
                }
                b'x' if bytes.peek().is_some_and(u8::is_ascii_hexdigit) => {
                    let mut value = 0;
                    for _ in 0..2 {
                        let Some(d) = bytes.next_if(u8::is_ascii_hexdigit) else { break };
                        value = (value << 4) | (d as char).to_digit(16).unwrap() as u8;
                    }
                    value
                }
                byte => byte,
            };
            result.push(byte);
        } else {
            result.push(c);
        }
    }
    if high.is_some() {
        let pos = start + text.len() - 1;
        return Err((crate::Span { start: pos, end: pos + 1 }, "invalid Unicode surrogate pair"));
    }
    Ok(result)
}

pub(crate) fn decode_string(text: &[u8], no_backslash_escapes: bool) -> Vec<u8> {
    let mut result = Vec::with_capacity(text.len() - 2);
    decode_string_into(text, no_backslash_escapes, &mut result);
    result
}

pub(crate) fn decode_string_into(text: &[u8], no_backslash_escapes: bool, result: &mut Vec<u8>) {
    let quote = text[0];
    let bytes = &text[1..text.len() - 1];
    let mut pos = 0;
    while pos < bytes.len() {
        let byte = bytes[pos];
        pos += 1;
        if byte == quote {
            pos += 1;
            result.push(byte);
        } else if byte == b'\\' && !no_backslash_escapes {
            let escaped = bytes[pos];
            pos += 1;
            let decoded = match escaped {
                b'0' => 0,
                b'b' => 8,
                b'n' => b'\n',
                b'r' => b'\r',
                b't' => b'\t',
                b'Z' => 26,
                b'%' | b'_' => {
                    result.push(b'\\');
                    escaped
                }
                byte => byte,
            };
            result.push(decoded);
        } else {
            result.push(byte);
        }
    }
}

pub fn decode_binary_literal(
    text: &[u8],
    notation: crate::ast::BinaryNotation,
) -> Vec<u8> {
    let mut result = Vec::new();
    decode_binary_into(text, notation, &mut result);
    result
}

pub(crate) fn decode_binary_into(
    text: &[u8],
    notation: crate::ast::BinaryNotation,
    result: &mut Vec<u8>,
) {
    use crate::ast::BinaryNotation;
    let bits = match notation {
        BinaryNotation::Hex => 4,
        BinaryNotation::Bit => 1,
        _ => unreachable!(),
    };
    let start = result.len();
    let length = (text.len() * bits).div_ceil(8);
    result.resize(start + length, 0);
    let bytes = &mut result[start..];
    let padding = length * 8 - text.len() * bits;
    for (i, byte) in text.iter().copied().enumerate() {
        let value = if byte.is_ascii_digit() {
            byte - b'0'
        } else {
            byte.to_ascii_lowercase() - b'a' + 10
        };
        let offset = padding + i * bits;
        bytes[offset / 8] |= value << (8 - bits - offset % 8);
    }
}
