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

//! JSON can keep unpaired UTF-16 code units as source text. Converting
//! strings to database text must also validate pairs and reject U+0000.
use super::Error;
use std::borrow::Cow;

#[derive(Debug, Clone, Copy)]
pub enum EscapeError {
    HexDigits,
    HighSurrogate,
    LowSurrogate,
    Null,
}

pub(super) fn check(input: &str) -> Result<(), Error> {
    if input.contains('\\') {
        super::syntax::parse(input, usize::MAX, true, |_, _, _| Ok(()))?;
    }
    Ok(())
}

fn unit(input: &str, at: &mut usize) -> Result<u16, Error> {
    let mut value = 0;
    for _ in 0..4 {
        let Some(c) = input[*at..].chars().next() else {
            return Err(Error::Escape {
                kind: EscapeError::HexDigits,
                end: *at,
            });
        };
        *at += c.len_utf8();
        let digit = c.to_digit(16).ok_or(Error::Escape {
            kind: EscapeError::HexDigits,
            end: *at,
        })?;
        value = value * 16 + digit as u16;
    }
    Ok(value)
}

/// The opening quote is at start. Validation alone does not allocate or
/// interpret UTF-16 code units. Decoding borrows every unescaped string.
pub(super) fn string(
    input: &str,
    start: usize,
    decode: bool,
) -> Result<(usize, Cow<'_, str>), Error> {
    let mut at = start + 1;
    let mut segment = at;
    let mut buf = String::new();
    let mut high = None;
    let bytes = input.as_bytes();
    while let Some(&byte) = bytes.get(at) {
        if high.is_some() && byte != b'\\' {
            return Err(Error::Escape {
                kind: EscapeError::LowSurrogate,
                end: input.ceil_char_boundary(at + 1),
            });
        }
        match byte {
            b'"' => {
                let s = if segment == start + 1 {
                    Cow::Borrowed(&input[segment..at])
                } else {
                    buf.push_str(&input[segment..at]);
                    Cow::Owned(buf)
                };
                return Ok((at + 1, s));
            }
            0..=31 => {
                return Err(Error::Invalid {
                    end: at,
                    detail: format!("Character with value 0x{byte:02x} must be escaped."),
                })
            }
            b'\\' => {
                if decode {
                    buf.push_str(&input[segment..at]);
                }
                at += 1;
                let Some(c) = input[at..].chars().next() else {
                    break;
                };
                at += c.len_utf8();
                if high.is_some() && c != 'u' {
                    return Err(Error::Escape {
                        kind: EscapeError::LowSurrogate,
                        end: at,
                    });
                }
                let ch = match c {
                    '"' | '\\' | '/' => c,
                    'b' => '\x08',
                    'f' => '\x0c',
                    'n' => '\n',
                    'r' => '\r',
                    't' => '\t',
                    'u' => {
                        let u = unit(input, &mut at)?;
                        if !decode {
                            continue;
                        }
                        let invalid = |kind| Error::Escape { kind, end: at };
                        let code = match (high.take(), u) {
                            (None, 0xd800..=0xdbff) => {
                                high = Some(u);
                                segment = at;
                                continue;
                            }
                            (Some(_), 0xd800..=0xdbff) => {
                                return Err(invalid(EscapeError::HighSurrogate))
                            }
                            (Some(h), 0xdc00..=0xdfff) => {
                                0x10000 + (u32::from(h - 0xd800) << 10) + u32::from(u - 0xdc00)
                            }
                            (Some(_), _) | (_, 0xdc00..=0xdfff) => {
                                return Err(invalid(EscapeError::LowSurrogate))
                            }
                            (_, 0) => return Err(invalid(EscapeError::Null)),
                            (_, u) => u32::from(u),
                        };
                        char::from_u32(code).ok_or(Error::Syntax)?
                    }
                    _ => {
                        return Err(Error::Invalid {
                            end: at,
                            detail: format!(r#"Escape sequence "\{c}" is invalid."#),
                        })
                    }
                };
                if decode {
                    buf.push(ch);
                    segment = at;
                }
            }
            _ => at += 1,
        }
    }
    Err(Error::Invalid {
        end: at,
        detail: format!(r#"Token "{}" is invalid."#, &input[start..at]),
    })
}

pub fn unquote(raw: &str) -> Result<Cow<'_, str>, Error> {
    if !raw.starts_with('"') {
        return Err(Error::Syntax);
    }
    let (end, text) = string(raw, 0, true)?;
    if end != raw.len() {
        return Err(Error::Syntax);
    }
    Ok(text)
}

fn escaped(byte: u8) -> Option<char> {
    Some(match byte {
        b'"' => '"',
        b'\\' => '\\',
        b'\n' => 'n',
        b'\r' => 'r',
        b'\t' => 't',
        8 => 'b',
        12 => 'f',
        0..=31 => 'u',
        _ => return None,
    })
}

pub(super) fn needs_escape(text: &str) -> bool {
    text.bytes().any(|byte| escaped(byte).is_some())
}

/// Include the quotes and the extra bytes needed to escape a decoded key.
pub(super) fn quoted_len(text: &str) -> usize {
    text.bytes().fold(text.len() + 2, |len, byte| {
        len + match escaped(byte) {
            Some('u') => 5,
            Some(_) => 1,
            None => 0,
        }
    })
}

/// Quote one decoded string, copying runs of unescaped UTF-8 as a slice.
pub(super) fn append_quoted(text: &str, out: &mut String) {
    use std::fmt::Write;
    let mut start = 0;
    out.push('"');
    for (i, byte) in text.bytes().enumerate() {
        let Some(escape) = escaped(byte) else {
            continue;
        };
        out.push_str(&text[start..i]);
        out.push('\\');
        out.push(escape);
        if escape == 'u' {
            write!(out, "{byte:04x}").expect("writing to a String");
        }
        start = i + 1;
    }
    out.push_str(&text[start..]);
    out.push('"');
}

pub fn quote(text: &str) -> String {
    let mut out = String::with_capacity(text.len() + 2);
    append_quoted(text, &mut out);
    out
}
