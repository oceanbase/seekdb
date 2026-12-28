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

//! PostgreSQL's path grammar has its own string escapes and numeric syntax.
use super::input::InputError as Error;

#[derive(Debug, PartialEq, Clone)]
pub(super) enum Token {
    End,
    Symbol(&'static str),
    Word(String),
    Variable(String),
    String(String),
    Number(String),
}

impl Token {
    pub fn unexpected(&self) -> Error {
        match self {
            Self::End | Self::Word(_) => {
                Error::Syntax("syntax error at end of jsonpath input".into())
            }
            Self::String(_) => near("syntax error", "\""),
            Self::Symbol(s) => near("syntax error", s),
            Self::Number(s) | Self::Variable(s) => near("syntax error", s),
        }
    }
}

fn near(message: &str, part: &str) -> Error {
    Error::Syntax(format!(
        r#"{message} at or near "{part}" of jsonpath input"#
    ))
}

fn other(c: char) -> bool {
    !c.is_ascii_whitespace() && !r#"?%$.[]{}()|&!=<>@#,*:-+/\""#.contains(c)
}

fn hex(source: &mut &str, unicode: bool) -> Result<u32, Error> {
    let start = *source;
    *source = &source[2..];
    let braces = unicode && source.starts_with('{');
    if braces {
        *source = &source[1..];
    }
    let limit = if braces {
        6
    } else if unicode {
        4
    } else {
        2
    };
    let count = source
        .bytes()
        .take(limit)
        .take_while(u8::is_ascii_hexdigit)
        .count();
    let digits = &source[..count];
    *source = &source[count..];
    if count == 0
        || if braces {
            !source.starts_with('}')
        } else {
            count != limit
        }
    {
        let msg = if unicode {
            "invalid Unicode escape sequence"
        } else {
            "invalid hexadecimal character sequence"
        };
        return Err(near(msg, &start[..start.len() - source.len()]));
    }
    if braces {
        *source = &source[1..];
    }
    u32::from_str_radix(digits, 16).map_err(|_| Error::Invalid)
}

fn escaped(source: &mut &str) -> Result<char, Error> {
    let Some(c) = source[1..].chars().next() else {
        return Err(Token::End.unexpected());
    };
    if c != 'x' && c != 'u' {
        *source = &source[1 + c.len_utf8()..];
        return Ok(match c {
            'n' => '\n',
            'b' => '\x08',
            'f' => '\x0c',
            'r' => '\r',
            't' => '\t',
            'v' => '\x0b',
            _ => c,
        });
    }
    let value = hex(source, c == 'u')?;
    let value = match value {
        0 => return Err(Error::Null),
        0xd800..=0xdbff => {
            if !source.starts_with("\\u") {
                return Err(Error::LowSurrogate);
            }
            match hex(source, true)? {
                low @ 0xdc00..=0xdfff => 0x10000 + ((value - 0xd800) << 10) + low - 0xdc00,
                0xd800..=0xdbff => return Err(Error::HighSurrogate),
                _ => return Err(Error::LowSurrogate),
            }
        }
        0xdc00..=0xdfff => return Err(Error::LowSurrogate),
        x => x,
    };
    char::from_u32(value).ok_or(Error::Invalid)
}

fn string(source: &mut &str, quoted: bool) -> Result<String, Error> {
    let mut result = String::new();
    if quoted {
        *source = &source[1..];
    }
    while let Some(c) = source.chars().next() {
        if c == '\\' {
            result.push(escaped(source)?);
        } else if quoted && c == '"' {
            *source = &source[1..];
            return Ok(result);
        } else if quoted || other(c) {
            result.push(c);
            *source = &source[c.len_utf8()..];
        } else {
            break;
        }
    }
    if quoted {
        return Err(Error::Syntax(
            "unterminated quoted string at end of jsonpath input".into(),
        ));
    }
    Ok(result)
}

fn digits(bytes: &[u8], mut i: usize, radix: u32) -> usize {
    while bytes.get(i).is_some_and(|b| (*b as char).is_digit(radix)) {
        i += 1;
        if bytes.get(i) == Some(&b'_')
            && bytes
                .get(i + 1)
                .is_some_and(|b| (*b as char).is_digit(radix))
        {
            i += 1;
        }
    }
    i
}

fn number(source: &mut &str) -> Result<Token, Error> {
    let bytes = source.as_bytes();
    let base = match bytes {
        [b'0', b'x' | b'X', ..] => 16,
        [b'0', b'b' | b'B', ..] => 2,
        [b'0', b'o' | b'O', ..] => 8,
        _ => 10,
    };
    if base != 10 {
        let end = digits(bytes, 2, base);
        if end > 2 {
            let raw = source[2..end].replace('_', "");
            *source = &source[end..];
            let n = u128::from_str_radix(&raw, base).map_err(|_| Error::Range)?;
            return Ok(Token::Number(n.to_string()));
        }
    }
    let mut end = if bytes[0] == b'0' {
        1
    } else {
        digits(bytes, 0, 10)
    };
    if bytes.get(end) == Some(&b'.') {
        end = digits(bytes, end + 1, 10);
    }
    if matches!(bytes.get(end), Some(b'e' | b'E')) {
        let start = end + 1 + usize::from(matches!(bytes.get(end + 1), Some(b'+' | b'-')));
        let last = digits(bytes, start, 10);
        if last > start {
            end = last;
        }
    }
    if let Some(c) = source[end..].chars().next().filter(|c| other(*c)) {
        // The scanner chooses the longest match. A bare identifier can
        // outmatch the integer plus a single trailing junk character.
        if source[..end].chars().all(other) && source[end + c.len_utf8()..].starts_with(other) {
            return Err(Token::End.unexpected());
        }
        return Err(near(
            "trailing junk after numeric literal",
            &source[..end + c.len_utf8()],
        ));
    }
    let mut normalized = String::new();
    super::super::write_number(&source[..end].replace('_', ""), &mut normalized)
        .map_err(|_| Error::Range)?;
    *source = &source[end..];
    Ok(Token::Number(normalized))
}

pub(super) fn next(source: &mut &str) -> Result<Token, Error> {
    loop {
        *source = source.trim_start_matches(|c: char| c.is_ascii_whitespace());
        if !source.starts_with("/*") {
            break;
        }
        let (_, rest) = source[2..].split_once("*/").ok_or_else(|| {
            Error::Syntax("unexpected end of comment at end of jsonpath input".into())
        })?;
        *source = rest;
    }
    let Some(c) = source.chars().next() else {
        return Ok(Token::End);
    };
    if c.is_ascii_digit() || c == '.' && source.as_bytes().get(1).is_some_and(u8::is_ascii_digit) {
        return number(source);
    }
    if c == '$'
        && source[1..]
            .chars()
            .next()
            .is_some_and(|c| other(c) || c == '"')
    {
        *source = &source[1..];
        return Ok(Token::Variable(string(source, source.starts_with('"'))?));
    }
    if c == '"' {
        return Ok(Token::String(string(source, true)?));
    }
    if other(c) || c == '\\' {
        return Ok(Token::Word(string(source, false)?));
    }
    for op in [
        "&&", "||", "**", "<=", ">=", "==", "!=", "<>", "?", "%", "$", ".", "[", "]", "{", "}",
        "(", ")", "!", "<", ">", "@", ",", "*", "-", "+", "/",
    ] {
        if let Some(rest) = source.strip_prefix(op) {
            *source = rest;
            return Ok(Token::Symbol(op));
        }
    }
    Err(near("syntax error", &source[..c.len_utf8()]))
}
