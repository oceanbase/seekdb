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

use crate::info::CachedPattern;
use crate::{FunctionCall, FunctionError as Error};
use std::sync::OnceLock;
use values::ScalarValue;

/// One entry per expression, including when a prepared plan is reused with
/// different parameters. A different pattern never replaces the cached one.
#[derive(Clone, Default)]
pub struct LikeMatcher(OnceLock<CachedPattern>);

impl std::fmt::Debug for LikeMatcher {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("LikeMatcher").finish_non_exhaustive()
    }
}

pub(crate) struct LikePattern {
    pattern: Box<[u8]>,
    escape: Box<[u8]>,
    insensitive: bool,
    regex: regex::Regex,
}

impl LikeMatcher {
    pub fn evaluate(
        &self, input: &ScalarValue, pattern: &ScalarValue, escape: &ScalarValue, insensitive: bool,
    ) -> Result<ScalarValue, Error> {
        if pattern.is_null() || escape.is_null() {
            return Ok(ScalarValue::NULL);
        }
        let pattern = pattern.as_bytes()?.ok_or(Error::TypeMismatch)?;
        let escape = escape.as_bytes()?.ok_or(Error::TypeMismatch)?;
        let matcher = prepare(&self.0, pattern, escape, insensitive)?;
        let Some(input) = input.as_bytes()? else { return Ok(ScalarValue::NULL) };
        let input = charset::decode_utf8(input).map_err(|_| Error::InvalidText)?;
        Ok(ScalarValue::boolean(matcher.compile()?.is_match(input)))
    }
}

// LIKE validates ESCAPE and translates the pattern before inspecting a
// nullable operand. Only compile the expression if it will actually run.
enum Matcher<'a> {
    Cached(&'a regex::Regex),
    Pending {
        cache: &'a OnceLock<CachedPattern>,
        pattern: &'a [u8],
        escape: &'a [u8],
        insensitive: bool,
        source: String,
    },
}

fn prepare<'a>(
    cache: &'a OnceLock<CachedPattern>, pattern: &'a [u8], escape: &'a [u8], insensitive: bool,
) -> Result<Matcher<'a>, Error> {
    match cache.get() {
        Some(CachedPattern::Like(entry))
            if entry.insensitive == insensitive
                && entry.escape.as_ref() == escape
                && entry.pattern.as_ref() == pattern => Ok(Matcher::Cached(&entry.regex)),
        _ => Ok(Matcher::Pending {
            cache, pattern, escape, insensitive, source: translate(pattern, escape)?,
        }),
    }
}

impl<'a> Matcher<'a> {
    fn compile(self) -> Result<std::borrow::Cow<'a, regex::Regex>, Error> {
        use std::borrow::Cow;
        match self {
            Self::Cached(re) => Ok(Cow::Borrowed(re)),
            Self::Pending { cache, pattern, escape, insensitive, source } => {
                let regex = regex::RegexBuilder::new(&source)
                    .case_insensitive(insensitive)
                    .dot_matches_new_line(true)
                    .build()
                    .map_err(|_| Error::InvalidRegularExpression)?;
                if cache.get().is_none() {
                    cache.get_or_init(|| CachedPattern::Like(LikePattern {
                        pattern: pattern.into(), escape: escape.into(), insensitive, regex: regex.clone(),
                    }.into()));
                }
                Ok(Cow::Owned(regex))
            }
        }
    }
}

fn translate(pattern: &[u8], escape: &[u8]) -> Result<String, Error> {
    let mut escape = charset::decode_utf8(escape)
        .map_err(|_| Error::InvalidText)?
        .chars();
    let marker = escape.next();
    let invalid = || {
        Error::Function(Box::new(sql_error::Diagnostic::error(
            sql_error::SqlState::INVALID_ESCAPE_SEQUENCE,
            "invalid escape sequence",
        )))
    };
    if escape.next().is_some() {
        return Err(invalid());
    }
    let pattern = charset::decode_utf8(pattern).map_err(|_| Error::InvalidText)?;
    let mut chars = pattern.char_indices();
    let mut out = String::with_capacity(pattern.len() + 4);
    out.push_str(r"\A");
    // Escape a whole literal span at once. An escaped character starts
    // the next span and must not be interpreted as a wildcard.
    let mut start = 0;
    while let Some((offset, c)) = chars.next() {
        if Some(c) != marker && !matches!(c, '%' | '_') {
            continue;
        }
        if start < offset {
            out.push_str(&regex::escape(&pattern[start..offset]));
        }
        start = offset + c.len_utf8();
        if Some(c) == marker {
            chars.next().ok_or_else(invalid)?;
        } else if c == '%' {
            out.push_str(".*");
        } else {
            out.push('.');
        }
    }
    if start < pattern.len() {
        out.push_str(&regex::escape(&pattern[start..]));
    }
    out.push_str(r"\z");
    Ok(out)
}

pub(crate) fn text_like(call: &FunctionCall<'_>) -> Result<ScalarValue, Error> {
    use sql_types::postgres::builtins::procedure::*;
    let op = call.info.description.function_oid;
    let insensitive = matches!(op, TEXTICLIKE | TEXTICNLIKE);
    let negate = matches!(op, TEXTNLIKE | TEXTICNLIKE);
    let pattern = call.value(1)?.as_bytes()?.ok_or(Error::TypeMismatch)?;
    let matcher = prepare(&call.info.pattern, pattern, b"\\", insensitive)?.compile()?;
    Ok(ScalarValue::boolean(matcher.is_match(&call.text(0)?) != negate))
}
