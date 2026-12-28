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

use crate::{Span, node::Name};

pub(crate) type Token = Result<Name, (Span, &'static str)>;

pub(crate) fn decode(
    start: usize,
    end: usize,
    literal: &str,
    continuation: &[&str],
    custom: Option<(Span, &[u8])>,
) -> Token {
    let escape = match custom {
        None => b'\\',
        Some((_, [c]))
            if !c.is_ascii_hexdigit()
                && !matches!(c, b'+' | b'\'' | b'"')
                && !crate::lex::space(*c) =>
        {
            *c
        }
        Some((span, _)) => return Err((span, "invalid Unicode escape character")),
    };

    // PostgreSQL collapses doubled delimiters before interpreting escapes.
    let quote = &literal[..1];
    let doubled = quote.repeat(2);
    let mut source = literal[1..literal.len() - 1].replace(&doubled, quote);
    for part in continuation {
        source.push_str(&part[1..part.len() - 1].replace(&doubled, quote));
    }
    let mut text = String::with_capacity(source.len());
    let mut high: Option<u32> = None;
    let mut i = 0;
    while i < source.len() {
        let pos = start + 3 + i;
        let span = Span {
            start: pos,
            end: pos,
        };
        let pair_error = (span, "invalid Unicode surrogate pair");
        if source.as_bytes()[i] != escape {
            if high.is_some() {
                return Err(pair_error);
            }
            let n = source[i..].find(escape as char).unwrap_or(source.len() - i);
            text.push_str(&source[i..i + n]);
            i += n;
            continue;
        }
        i += 1;
        if source.as_bytes().get(i) == Some(&escape) {
            if high.is_some() {
                return Err(pair_error);
            }
            text.push(escape as char);
            i += 1;
            continue;
        }
        let width = if source[i..].starts_with('+') {
            i += 1;
            6
        } else {
            4
        };
        let mut code = source
            .get(i..i + width)
            .filter(|s| s.as_bytes().iter().all(u8::is_ascii_hexdigit))
            .and_then(|s| u32::from_str_radix(s, 16).ok())
            .ok_or((span, "invalid Unicode escape"))?;
        i += width;
        if code == 0 || code > 0x10ffff {
            return Err((span, "invalid Unicode escape value"));
        }
        if let Some(first) = high.take() {
            if !(0xdc00..=0xdfff).contains(&code) {
                return Err(pair_error);
            }
            code = 0x10000u32 + ((first - 0xd800) << 10) + (code - 0xdc00);
        } else if (0xd800..=0xdbff).contains(&code) {
            high = Some(code);
            continue;
        }
        text.push(char::from_u32(code).ok_or(pair_error)?);
    }
    if high.is_some() {
        let pos = start + 3 + i;
        return Err((
            Span {
                start: pos,
                end: pos,
            },
            "invalid Unicode surrogate pair",
        ));
    }
    if quote == "\"" && text.is_empty() {
        return Err((Span { start, end }, "zero-length delimited identifier at or near \"\"\"\""));
    }
    Ok(Name {
        text,
        quoted: true,
        start,
        end,
    })
}
