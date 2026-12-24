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
/// form before case conversion. An unmatched escape is handled by the matcher.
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

/// Match bytes for bytea and characters for text. Only the last '%' needs a
/// retry position: it can absorb any extra input consumed by an earlier '%'.
fn matches<I: Iterator<Item = u32> + Clone>(mut text: I, mut pattern: I) -> Result<bool, Error> {
    const MANY: u32 = '%' as u32;
    const ONE: u32 = '_' as u32;
    const ESCAPE: u32 = '\\' as u32;
    let mut retry = None;
    while let Some(c) = text.clone().next() {
        match pattern.next() {
            Some(MANY) => {
                // PG consumes adjacent wildcards before looking ahead to
                // the first literal, including an escaped literal.
                loop {
                    match pattern.clone().next() {
                        Some(MANY) => (),
                        Some(ONE) => {
                            if text.next().is_none() {
                                return Ok(false);
                            }
                        }
                        None => return Ok(true),
                        Some(ESCAPE) if pattern.clone().nth(1).is_none() => return Err(dangling_escape()),
                        _ => break,
                    }
                    pattern.next();
                }
                retry = Some((text.clone(), pattern.clone()));
                continue;
            }
            Some(p) if p == ONE || (if p == ESCAPE { pattern.next().ok_or_else(dangling_escape)? } else { p }) == c => {
                text.next();
                continue;
            }
            _ => (),
        }
        let Some((start, suffix)) = &mut retry else { return Ok(false) };
        start.next();
        text = start.clone();
        pattern = suffix.clone();
    }
    Ok(pattern.all(|p| p == MANY))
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
    let literals = memchr::memchr2(b'_', b'\\', &pattern).is_none();
    let matched = if binary {
        if literals {
            literal_runs(input, &pattern)
        } else {
            matches(input.iter().copied().map(u32::from), pattern.iter().copied().map(u32::from))?
        }
    } else {
        let (mut input, mut pattern) = (utf8(input)?, utf8(&pattern)?);
        let unicode = collation == Some(Oid::UNICODE_FAST_COLLATION);
        if insensitive && unicode {
            input = Cow::Owned(input.to_lowercase());
            pattern = Cow::Owned(pattern.to_lowercase());
        }
        if literals {
            if insensitive && !unicode {
                input.to_mut().make_ascii_lowercase();
                pattern.to_mut().make_ascii_lowercase();
            }
            literal_runs(input.as_bytes(), pattern.as_bytes())
        } else {
            let fold = |c: char| u32::from(if insensitive && !unicode { c.to_ascii_lowercase() } else { c });
            matches(input.chars().map(fold), pattern.chars().map(fold))?
        }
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
