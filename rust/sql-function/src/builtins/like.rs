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

use crate::{FunctionCall, FunctionError as Error};
use sql_types::{postgres::builtins::procedure::*, Oid};
use std::borrow::Cow;
use values::ScalarValue;

fn utf8(bytes: &[u8]) -> Result<Cow<'_, str>, Error> {
    crate::call::decode_text(bytes, charset::TextCollation::C)
}

/// As in PG like_escape, convert an explicit ESCAPE to the internal backslash
/// form before case conversion.
fn normalize<'a>(pattern: &'a [u8], escape: &[u8], binary: bool) -> Result<Cow<'a, [u8]>, Error> {
    if escape == b"\\" {
        return Ok(Cow::Borrowed(pattern));
    }
    let too_long = if binary { escape.len() > 1 } else { utf8(escape)?.chars().nth(1).is_some() };
    if too_long {
        let mut error = sql_error::Diagnostic::error(
            sql_error::SqlState::INVALID_ESCAPE_SEQUENCE,
            "invalid escape string",
        );
        error.hint = Some("Escape string must be empty or one character.".into());
        return Err(Error::Function(Box::new(error)));
    }
    let mut result = Vec::with_capacity(pattern.len());
    let mut rest = pattern;
    while !rest.is_empty() {
        if !escape.is_empty() && rest.starts_with(escape) {
            result.push(b'\\');
            rest = &rest[escape.len()..];
            if rest.is_empty() {
                break;
            }
        } else if rest[0] == b'\\' {
            result.push(b'\\');
        }
        result.push(rest[0]);
        rest = &rest[1..];
    }
    Ok(Cow::Owned(result))
}

pub(crate) fn like_escape(call: &FunctionCall<'_>) -> Result<ScalarValue, Error> {
    let pattern = call.value(0)?.as_bytes()?.ok_or(Error::TypeMismatch)?;
    let escape = call.value(1)?.as_bytes()?.ok_or(Error::TypeMismatch)?;
    let binary = call.info.description.function_oid == LIKE_ESCAPE_BYTEA;
    Ok(ScalarValue::binary(normalize(pattern, escape, binary)?.into_owned().into()))
}

fn dangling_escape() -> Error {
    Error::Function(Box::new(sql_error::Diagnostic::error(
        sql_error::SqlState::INVALID_ESCAPE_SEQUENCE,
        "LIKE pattern must not end with escape character",
    )))
}

// Read a mandatory literal run, removing escapes only when present.
// match_like validates the trailing escape before starting the search.
fn literal(pattern: &[u8]) -> (Cow<'_, [u8]>, &[u8]) {
    let mut start = 0;
    let mut copied = 0;
    let mut bytes = Vec::new();
    let end = loop {
        let Some(offset) = memchr::memchr3(b'%', b'_', b'\\', &pattern[start..]) else {
            break pattern.len();
        };
        let at = start + offset;
        if pattern[at] != b'\\' || at + 1 == pattern.len() { break at; }
        bytes.extend_from_slice(&pattern[copied..at]);
        copied = at + 1;
        start = at + 2;
    };
    let run = if copied == 0 {
        Cow::Borrowed(&pattern[..end])
    } else {
        bytes.extend_from_slice(&pattern[copied..end]);
        Cow::Owned(bytes)
    };
    (run, &pattern[end..])
}

// Consume exactly one character (one byte for bytea). Literal searches
// begin on UTF-8 boundaries because their first byte cannot be a continuation.
fn advance(input: &[u8], binary: bool) -> &[u8] {
    let mut rest = &input[1..];
    if !binary {
        while rest.first().is_some_and(|b| b & 0xc0 == 0x80) { rest = &rest[1..]; }
    }
    rest
}

fn skip(mut input: &[u8], count: usize, single_byte: bool) -> Option<&[u8]> {
    if single_byte { return input.get(count..); }
    for _ in 0..count {
        if input.is_empty() { return None; }
        input = advance(input, false);
    }
    Some(input)
}

// Between two % signs the pattern has fixed character width. Decode its
// literals once. A later literal missing from the remaining text rules out
// every retry, even if the first literal has many overlapping occurrences.
fn mixed_runs(mut input: &[u8], mut pattern: &[u8], binary: bool) -> bool {
    let mut parts = Vec::new();
    let mut single_byte = binary.then_some(true);
    while !input.is_empty() {
        match pattern.first() {
            None => return false,
            Some(b'_') => {
                input = advance(input, binary);
                pattern = &pattern[1..];
            }
            Some(b'%') => {
                while let Some(&c @ (b'%' | b'_')) = pattern.first() {
                    if c == b'_' {
                        if input.is_empty() { return false; }
                        input = advance(input, binary);
                    }
                    pattern = &pattern[1..];
                }
                if pattern.is_empty() { return true; }
                let (first, mut tail) = literal(pattern);
                parts.clear();
                while tail.starts_with(b"_") {
                    let n = tail.iter().take_while(|&&b| b == b'_').count();
                    let (text, next) = literal(&tail[n..]);
                    parts.push((n, text));
                    tail = next;
                }
                let bytes = !parts.is_empty() && *single_byte.get_or_insert_with(|| input.is_ascii());
                if tail.is_empty() {
                    // The final group is anchored at the end of the input.
                    for (n, text) in parts.iter().rev() {
                        let Some(left) = input.strip_suffix(text.as_ref()) else { return false };
                        let Some(end) = (if bytes {
                            left.len().checked_sub(*n)
                        } else {
                            left.iter().enumerate().rev().filter(|(_, b)| **b & 0xc0 != 0x80)
                                .nth(n - 1).map(|(i, _)| i)
                        }) else { return false };
                        input = &left[..end];
                    }
                    return input.ends_with(&first);
                }
                let finder = memchr::memmem::Finder::new(&first);
                'search: loop {
                    let Some(at) = finder.find(input) else { return false };
                    let candidate = &input[at..];
                    let mut rest = &candidate[first.len()..];
                    let mut wildcards = 0;
                    for (n, text) in &parts {
                        wildcards += n;
                        let Some(next) = skip(rest, *n, bytes) else { return false };
                        if let Some(after) = next.strip_prefix(text.as_ref()) {
                            rest = after;
                        } else {
                            let Some(shift) = memchr::memmem::find(next, text) else { return false };
                            // Each _ can consume at most three extra bytes in
                            // UTF-8. Skip only starts that cannot reach the next
                            // literal, then round up to a character boundary.
                            let slack = if bytes { 0 } else { 3 * wildcards };
                            let step = shift.saturating_sub(slack).max(1);
                            input = advance(&candidate[step - 1..], bytes);
                            continue 'search;
                        }
                    }
                    input = rest;
                    pattern = tail;
                    break;
                }
            }
            Some(_) => {
                let (text, tail) = literal(pattern);
                let Some(rest) = input.strip_prefix(text.as_ref()) else { return false };
                input = rest;
                pattern = tail;
            }
        }
    }
    pattern.iter().all(|&c| c == b'%')
}

// With only '%' wildcards, each literal must occur after the previous
// one, and the two end pieces are anchored. UTF-8 literal byte matches
// cannot start inside a character. The same search works for bytea.
fn literal_runs(mut input: &[u8], pattern: &[u8]) -> bool {
    let mut pieces = pattern.split(|&b| b == b'%');
    let prefix = pieces.next().unwrap_or_default();
    let Some(suffix) = pieces.next_back() else { return input == prefix };
    let Some(middle) = input.strip_prefix(prefix).and_then(|s| s.strip_suffix(suffix)) else {
        return false;
    };
    input = middle;
    for literal in pieces.filter(|part| !part.is_empty()) {
        let Some(at) = memchr::memmem::find(input, literal) else { return false };
        input = &input[at + literal.len()..];
    }
    true
}

pub fn match_like(
    input: &ScalarValue,
    pattern: &ScalarValue,
    escape: &ScalarValue,
    binary: bool,
    insensitive: bool,
    collation: Option<Oid>,
) -> Result<ScalarValue, Error> {
    let (Some(pattern), Some(escape)) = (pattern.as_bytes()?, escape.as_bytes()?) else {
        return Ok(ScalarValue::NULL);
    };
    let pattern = normalize(pattern, escape, binary)?;
    let Some(input) = input.as_bytes()? else { return Ok(ScalarValue::NULL) };
    // Normalization doubles literal backslashes. Only an odd trailing run
    // leaves an escape without a character, independent of the input text.
    if pattern.iter().rev().take_while(|&&c| c == b'\\').count() % 2 != 0 {
        return Err(dangling_escape());
    }
    let mut input = Cow::Borrowed(input);
    let mut pattern = pattern;
    let unicode = collation == Some(Oid::UNICODE_FAST_COLLATION);
    if insensitive && !binary {
        if unicode {
            input = Cow::Owned(utf8(&input)?.to_lowercase().into_bytes());
            pattern = Cow::Owned(utf8(&pattern)?.to_lowercase().into_bytes());
        } else {
            if input.iter().any(u8::is_ascii_uppercase) { input.to_mut().make_ascii_lowercase(); }
            if pattern.iter().any(u8::is_ascii_uppercase) { pattern.to_mut().make_ascii_lowercase(); }
        }
    }
    let matched = if memchr::memchr2(b'_', b'\\', &pattern).is_none() {
        literal_runs(&input, &pattern)
    } else {
        mixed_runs(&input, &pattern, binary)
    };
    Ok(ScalarValue::boolean(matched))
}

pub(crate) fn text_like(call: &FunctionCall<'_>) -> Result<ScalarValue, Error> {
    let op = call.info.description.function_oid;
    let insensitive = matches!(op, TEXTICLIKE | TEXTICNLIKE | NAMEICLIKE | NAMEICNLIKE | BPCHARICLIKE | BPCHARICNLIKE);
    let negate = matches!(op, TEXTNLIKE | TEXTICNLIKE | NAMENLIKE | NAMEICNLIKE | BPCHARNLIKE | BPCHARICNLIKE | BYTEANLIKE);
    let binary = matches!(op, BYTEALIKE | BYTEANLIKE);
    let escape = ScalarValue::binary(b"\\"[..].into());
    let result = match_like(call.value(0)?, call.value(1)?, &escape, binary, insensitive, call.input_collation())?;
    Ok(ScalarValue::boolean((result == ScalarValue::boolean(true)) != negate))
}
