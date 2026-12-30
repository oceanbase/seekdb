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

use super::{ParseError as Error, Result};

#[derive(Debug, PartialEq)]
pub(super) enum Token {
    Name(String),
    Variable(String),
    Quoted(String),
    Number(String),
    Symbol(&'static str),
    End,
}

impl Token {
    pub fn error(&self) -> Error {
        Error::Syntax(match self {
            Self::Name(s) | Self::Variable(s) | Self::Number(s) => s.clone(),
            Self::Quoted(_) => "\"".into(),
            Self::Symbol(s) => s.to_string(),
            Self::End => String::new(),
        })
    }
}

const SYMBOLS: &[&str] = &[
    "**", "&&", "||", "==", "!=", "<>", "<=", ">=", "@", "[", "]", "(", ")", "{", "}", ",", ".",
    "*", "?", "+", "-", "/", "%", "!", "<", ">", "=",
];

fn delimiter(ch: char) -> bool {
    ch.is_ascii_whitespace() || "$@[](){},.*?+-/%!<>|&=\"".contains(ch)
}

pub(super) fn scan(source: &mut &str) -> Result<Token> {
    loop {
        *source = source.trim_start();
        if let Some(comment) = source.strip_prefix("/*") {
            *source = comment
                .split_once("*/")
                .ok_or_else(|| Error::Syntax("/*".into()))?
                .1;
        } else {
            break;
        }
    }
    let Some(&first) = source.as_bytes().first() else {
        return Ok(Token::End);
    };
    // Whitespace separates the root from infix keywords such as
    // "starts with". Variable names must immediately follow the dollar.
    if let Some(rest) = source.strip_prefix('$') {
        *source = rest;
        if let Some(name) = rest.strip_prefix('"') {
            *source = name;
            return string(source, true).map(Token::Variable);
        }
        if rest.starts_with(|c| !delimiter(c)) {
            return string(source, false).map(Token::Variable);
        }
        return Ok(Token::Symbol("$"));
    }
    if first == b'"' {
        *source = &source[1..];
        return string(source, true).map(Token::Quoted);
    }
    if first.is_ascii_digit()
        || (first == b'.' && source.as_bytes().get(1).is_some_and(u8::is_ascii_digit))
    {
        return number(source).map(Token::Number);
    }
    for &symbol in SYMBOLS {
        if let Some(rest) = source.strip_prefix(symbol) {
            *source = rest;
            return Ok(Token::Symbol(symbol));
        }
    }
    string(source, false).map(Token::Name)
}

fn digit(s: &mut &str, width: usize) -> Result<u32> {
    let raw = s.get(..width).ok_or(Error::Escape(String::new()))?;
    if !raw.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(Error::Escape(String::new()));
    }
    *s = &s[width..];
    u32::from_str_radix(raw, 16).map_err(|_| Error::Escape(String::new()))
}

fn unicode(s: &mut &str) -> Result<u32> {
    if let Some(rest) = s.strip_prefix('{') {
        let n = rest
            .find('}')
            .filter(|n| (1..=6).contains(n))
            .ok_or(Error::Escape(String::new()))?;
        *s = rest;
        let val = digit(s, n)?;
        *s = &s[1..];
        Ok(val)
    } else {
        digit(s, 4)
    }
}

fn string(s: &mut &str, quoted: bool) -> Result<String> {
    let mut value = String::new();
    while let Some(ch) = s.chars().next() {
        if !quoted && delimiter(ch) {
            if value.is_empty() {
                return Err(Error::Syntax(ch.to_string()));
            }
            break;
        }
        *s = &s[ch.len_utf8()..];
        if ch == '"' {
            return Ok(value);
        }
        if ch != '\\' {
            value.push(ch);
            continue;
        }
        let code = s.chars().next().ok_or(Error::Escape(String::new()))?;
        *s = &s[code.len_utf8()..];
        let c = match code {
            'b' => '\x08',
            'f' => '\x0c',
            'v' => '\x0b',
            'r' => '\r',
            'n' => '\n',
            't' => '\t',
            'x' | 'u' => {
                let rest = *s;
                let mut n = if code == 'x' { digit(s, 2) } else { unicode(s) }.map_err(|_| {
                    let end = rest.bytes().take_while(u8::is_ascii_hexdigit).count();
                    Error::Escape(format!("\\{code}{}", &rest[..end]))
                })?;
                if (0xd800..=0xdbff).contains(&n) {
                    *s = s.strip_prefix("\\u").ok_or(Error::LowSurrogate)?;
                    let low = unicode(s)?;
                    if !(0xdc00..=0xdfff).contains(&low) {
                        return Err(if (0xd800..=0xdbff).contains(&low) {
                            Error::HighSurrogate
                        } else {
                            Error::LowSurrogate
                        });
                    }
                    n = 0x10000 + (n - 0xd800) * 1024 + low - 0xdc00;
                }
                if n == 0 {
                    return Err(Error::Null);
                }
                if (0xdc00..=0xdfff).contains(&n) {
                    return Err(Error::LowSurrogate);
                }
                char::from_u32(n).ok_or(Error::Escape(String::new()))?
            }
            other => other,
        };
        value.push(c);
    }
    if quoted {
        Err(Error::Unterminated)
    } else {
        Ok(value)
    }
}

fn number(s: &mut &str) -> Result<String> {
    let raw = *s;
    let mut pos = 0;
    let radix = match raw.as_bytes() {
        [b'0', b'x' | b'X', ..] => 16,
        [b'0', b'b' | b'B', ..] => 2,
        [b'0', b'o' | b'O', ..] => 8,
        _ => 10,
    };
    let digits = |pos: &mut usize, base: u32| {
        let start = *pos;
        while let Some(&b) = raw.as_bytes().get(*pos) {
            if b == b'_'
                && *pos != start
                && raw
                    .as_bytes()
                    .get(*pos + 1)
                    .is_some_and(|b| (*b as char).is_digit(base))
            {
                *pos += 1;
            } else if (b as char).is_digit(base) {
                *pos += 1
            } else {
                break;
            }
        }
        *pos != start
    };
    let invalid =
        |end: usize| Error::Numeric(raw[..raw.ceil_char_boundary(end.min(raw.len()))].into());
    if radix != 10 {
        if raw.as_bytes().get(2) == Some(&b'_') {
            return Err(Error::Syntax(String::new()));
        }
        pos = 2;
        if !digits(&mut pos, radix) {
            return Err(invalid(pos));
        }
    } else {
        if matches!(raw.as_bytes(), [b'0', b'0'..=b'9', ..]) {
            return Err(if raw.as_bytes().get(2).is_some_and(u8::is_ascii_digit) {
                Error::Syntax(String::new())
            } else {
                invalid(2)
            });
        }
        digits(&mut pos, 10);
        if raw.as_bytes().get(pos) == Some(&b'.') {
            pos += 1;
            digits(&mut pos, 10);
        }
        if matches!(raw.as_bytes().get(pos), Some(b'e' | b'E')) {
            pos += 1;
            if matches!(raw.as_bytes().get(pos), Some(b'+' | b'-')) {
                pos += 1
            }
            if !digits(&mut pos, 10) {
                return Err(invalid(pos));
            }
        }
    }
    if raw
        .as_bytes()
        .get(pos)
        .is_some_and(|b| b.is_ascii_alphanumeric() || *b == b'_' || !b.is_ascii())
    {
        if radix != 10 || raw[pos..].starts_with("__") {
            return Err(Error::Syntax(String::new()));
        }
        return Err(invalid(pos + 1));
    }
    let n = raw[..pos].replace('_', "");
    *s = &raw[pos..];
    if radix != 10 {
        return u128::from_str_radix(&n[2..], radix)
            .map(|v| v.to_string())
            .map_err(|_| Error::Range);
    }
    let mut normalized = String::new();
    super::super::write_number(&n, &mut normalized).map_err(|_| Error::Range)?;
    Ok(normalized)
}
