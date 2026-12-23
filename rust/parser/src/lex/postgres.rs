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

use std::borrow::Cow;

use super::{identifier, quoted_end, space};
use crate::{ParseErrorKind, Span};

pub(crate) struct StringToken<'a> {
    pub len: usize,
    pub text: Cow<'a, [u8]>,
}

pub(crate) struct StringError {
    pub kind: ParseErrorKind,
    pub span: Span,
    pub detail: String,
}

impl StringError {
    fn syntax(detail: &str, start: usize, end: usize) -> Self {
        Self {
            kind: ParseErrorKind::InvalidStringLiteral,
            span: Span { start, end },
            detail: detail.into(),
        }
    }

    fn encoding(bytes: &[u8], len: usize) -> Self {
        let width = match bytes[0] {
            0xc0..=0xdf => 2,
            0xe0..=0xef => 3,
            0xf0..=0xf7 => 4,
            _ => 1,
        };
        let bad = bytes
            .iter()
            .take(width)
            .map(|b| format!("0x{b:02x}"))
            .collect::<Vec<_>>();
        Self {
            kind: ParseErrorKind::InvalidEncoding,
            span: Span { start: 0, end: len },
            detail: format!(
                r#"invalid byte sequence for encoding "UTF8": {}"#,
                bad.join(" ")
            ),
        }
    }
}

pub(crate) fn string(input: &[u8]) -> Result<Option<StringToken<'_>>, StringError> {
    match input {
        [b'$', ..] => dollar_string(input),
        [b'E' | b'e', b'\'', ..] => escape_string(input).map(Some),
        _ => Ok(None),
    }
}

fn dollar_string(input: &[u8]) -> Result<Option<StringToken<'_>>, StringError> {
    if input.get(1).is_some_and(u8::is_ascii_digit) {
        return Ok(None);
    }
    let mut end = 1;
    while input.get(end).is_some_and(|&b| b != b'$' && identifier(b)) {
        end += 1;
    }
    if input.get(end) != Some(&b'$') {
        return Ok(None);
    }
    let (delimiter, body) = input.split_at(end + 1);
    let close = body
        .windows(delimiter.len())
        .position(|w| w == delimiter)
        .ok_or_else(|| StringError::syntax("unterminated dollar-quoted string", 0, input.len()))?;
    Ok(Some(StringToken {
        len: delimiter.len() * 2 + close,
        text: Cow::Borrowed(&body[..close]),
    }))
}

fn continuation(input: &[u8], mut pos: usize) -> Option<usize> {
    let mut newline = false;
    while let Some(&b) = input.get(pos) {
        if space(b) {
            newline |= matches!(b, b'\n' | b'\r');
            pos += 1;
        } else if input[pos..].starts_with(b"--") {
            pos += input[pos..]
                .iter()
                .position(|b| matches!(b, b'\n' | b'\r'))?;
        } else {
            return (newline && b == b'\'').then_some(pos);
        }
    }
    None
}

fn escape_string(input: &[u8]) -> Result<StringToken<'_>, StringError> {
    let mut text = Vec::new();
    let mut quote = 1;
    let len = loop {
        let end = quoted_end(input, quote, true)
            .ok_or_else(|| StringError::syntax("unterminated quoted string", 0, input.len()))?;
        decode_escapes(&input[..end - 1], quote + 1, &mut text)?;
        let Some(next) = continuation(input, end) else {
            break end;
        };
        quote = next;
    };
    let nul = text.iter().position(|&b| b == 0).unwrap_or(text.len());
    if let Err(error) = std::str::from_utf8(&text[..nul]) {
        return Err(StringError::encoding(&text[error.valid_up_to()..], len));
    }
    if nul < text.len() {
        return Err(StringError::encoding(&text[nul..], len));
    }
    Ok(StringToken {
        len,
        text: Cow::Owned(text),
    })
}

fn digits(input: &[u8], pos: &mut usize, radix: u32, limit: usize) -> u32 {
    let mut value = 0;
    for &b in input[*pos..].iter().take(limit) {
        let Some(d) = char::from(b).to_digit(radix) else {
            break;
        };
        value = value * radix + d;
        *pos += 1;
    }
    value
}

fn unicode_escape(input: &[u8], pos: &mut usize) -> Result<u32, StringError> {
    let start = *pos;
    let width = match input.get(*pos..*pos + 2) {
        Some(b"\\u") => 4,
        Some(b"\\U") => 8,
        _ => {
            return Err(StringError::syntax(
                "invalid Unicode surrogate pair",
                start,
                start + 1,
            ))
        }
    };
    *pos += 2;
    let end = *pos + width;
    let value = digits(input, pos, 16, width);
    if *pos != end {
        return Err(StringError {
            kind: ParseErrorKind::InvalidEscapeSequence,
            span: Span { start, end: *pos },
            detail: "invalid Unicode escape".into(),
        });
    }
    Ok(value)
}

fn unicode_char(input: &[u8], pos: &mut usize) -> Result<char, StringError> {
    let start = *pos;
    let mut value = unicode_escape(input, pos)?;
    if (0xd800..=0xdbff).contains(&value) {
        let low_start = *pos;
        let low = unicode_escape(input, pos)?;
        if !(0xdc00..=0xdfff).contains(&low) {
            return Err(StringError::syntax(
                "invalid Unicode surrogate pair",
                low_start,
                *pos,
            ));
        }
        value = 0x10000 + ((value - 0xd800) << 10) + (low - 0xdc00);
    } else if (0xdc00..=0xdfff).contains(&value) {
        return Err(StringError::syntax(
            "invalid Unicode surrogate pair",
            start,
            *pos,
        ));
    }
    char::from_u32(value)
        .filter(|&c| c != '\0')
        .ok_or_else(|| StringError::syntax("invalid Unicode escape value", start, *pos))
}

fn decode_escapes(input: &[u8], mut pos: usize, text: &mut Vec<u8>) -> Result<(), StringError> {
    while let Some(&b) = input.get(pos) {
        pos += 1;
        match b {
            b'\'' => {
                text.push(b'\'');
                pos += 1;
            }
            b'\\' => {
                match input.get(pos).copied().ok_or_else(|| {
                    StringError::syntax("unterminated quoted string", 0, input.len())
                })? {
                    b'0'..=b'7' => text.push(digits(input, &mut pos, 8, 3) as u8),
                    b'x' if input.get(pos + 1).is_some_and(u8::is_ascii_hexdigit) => {
                        pos += 1;
                        text.push(digits(input, &mut pos, 16, 2) as u8);
                    }
                    b'u' | b'U' => {
                        pos -= 1;
                        let c = unicode_char(input, &mut pos)?;
                        text.extend_from_slice(c.encode_utf8(&mut [0; 4]).as_bytes());
                    }
                    escaped => {
                        pos += 1;
                        text.push(match escaped {
                            b'b' => 8,
                            b'f' => 12,
                            b'n' => b'\n',
                            b'r' => b'\r',
                            b't' => b'\t',
                            b'v' => 11,
                            other => other,
                        });
                    }
                }
            }
            other => text.push(other),
        }
    }
    Ok(())
}

/// PostgreSQL scan.l takes the longest operator up to a comment. SQL
/// operators can be immediately followed by a unary sign (as in 1+-2).
pub(crate) fn operator(input: &[u8]) -> Option<&str> {
    const SPECIAL: &[u8] = b"~!@#^&|?%`";
    let mut end = 0;
    let mut special = false;
    while let Some(&ch) = input.get(end) {
        if input[end..].starts_with(b"--") || input[end..].starts_with(b"/*") {
            break;
        }
        if SPECIAL.contains(&ch) {
            special = true;
        } else if !b"+-*/<>=".contains(&ch) {
            break;
        }
        end += 1;
    }
    if !special {
        while end > 1 && matches!(input[end - 1], b'+' | b'-') {
            end -= 1;
        }
    }
    if end == 0 {
        return None;
    }
    std::str::from_utf8(&input[..end]).ok()
}
