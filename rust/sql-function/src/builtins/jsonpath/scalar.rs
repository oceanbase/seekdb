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

//! Adapter for a single item method. The PG walker owns the sequence,
//! error suppression, cancellation and output accounting.
use super::*;
use serde_json::Value;
use sql_json_path::{EvalError, JsonPath};

pub(super) fn method_error(name: &str, message: impl Into<String>) -> Error {
    let code = match name {
        "size" => SqlState::SQL_JSON_ARRAY_NOT_FOUND,
        "keyvalue" => SqlState::SQL_JSON_OBJECT_NOT_FOUND,
        "date" | "datetime" | "time" | "time_tz" | "timestamp" | "timestamp_tz" => {
            SqlState::INVALID_ARGUMENT_FOR_SQL_JSON_DATETIME_FUNCTION
        }
        "lower" | "upper" | "initcap" | "ltrim" | "rtrim" | "btrim" | "replace" | "split_part" => {
            SqlState::INVALID_PARAMETER_VALUE
        }
        _ => SqlState::NON_NUMERIC_SQL_JSON_ITEM,
    };
    report(code, message)
}

fn diagnostic(name: &str, err: EvalError) -> Error {
    use EvalError::*;
    match err {
        InvalidDateTimeValue(..) => {
            let mut d = Diagnostic::error(SqlState::INVALID_DATETIME_FORMAT, err.to_string());
            d.detail = Some("Value must be an integer.".into());
            Error::Function(Box::new(d))
        }
        InvalidDateTimeFormatSeparator(_)
        | UnmatchedDateTimeFormatCharacter(_)
        | DateTimeInputTooShort
        | TrailingDateTimeCharacters => report(SqlState::INVALID_DATETIME_FORMAT, err.to_string()),
        _ => method_error(name, err.to_string()),
    }
}

// Steps belong to the immutable path that outlives this evaluation. The key
// is only an identity, never dereferenced. Compile lazily for short circuits.
#[derive(Default)]
pub(super) struct MethodCache {
    paths: std::cell::RefCell<std::collections::HashMap<*const Step, JsonPath>>,
    bytes: Cell<usize>,
}

impl MethodCache {
    fn query(&self, step: &Step, name: &str, doc: &Value, budget: usize) -> Result<String> {
        let mut paths = self.paths.borrow_mut();
        let key = std::ptr::from_ref(step);
        let compiled;
        let path = if let Some(path) = paths.get(&key) {
            path
        } else {
            let mut source = String::from("strict $");
            step.format(&mut source);
            compiled = JsonPath::new(&source).map_err(|e| method_error(name, e.to_string()))?;
            // Keep the cache optional under tight budgets. Account for the
            // method node, argument strings and hash table headroom.
            let bytes = self
                .bytes
                .get()
                .saturating_add(source.len() + 2 * std::mem::size_of::<JsonPath>());
            if bytes <= budget / 4 {
                self.bytes.set(bytes);
                paths.entry(key).or_insert(compiled)
            } else {
                &compiled
            }
        };
        let result = path.query_first(doc).map_err(|e| diagnostic(name, e))?;
        Ok(result.ok_or(Error::InvalidProgram)?.as_ref().to_string())
    }
}

// 0.2.0 accepts the short JSON escapes but cannot parse \uXXXX. Inspect
// decoded arguments so a literal backslash followed by 'u' stays literal.
fn needs_unicode_escape(s: &str) -> bool {
    s.bytes().any(|b| b < 32 && !matches!(b, 8..=10 | 12 | 13))
}

fn string_override(
    cx: &Context<'_>,
    scratch: &mut Charge,
    text: &str,
    name: &str,
    args: &[Expr],
) -> Result<Option<String>> {
    match (name, args) {
        ("replace", [Expr::String(from), Expr::String(to)]) => {
            if from.is_empty() {
                return Ok(Some(quote(text)));
            }
            // Account for both the expanded text and its JSON encoding.
            // A control character may occupy six bytes when quoted.
            let encoded = to.bytes().fold(0usize, |n, b| {
                n.saturating_add(match b {
                    b'"' | b'\\' | 8..=10 | 12 | 13 => 2,
                    0..=7 | 11 | 14..=31 => 6,
                    _ => 1,
                })
            });
            let growth = encoded.saturating_sub(from.len());
            if growth > 0 {
                let mut count = 0usize;
                for _ in text.matches(from) {
                    cx.poll()?;
                    count += 1;
                }
                scratch.add(cx, count.saturating_mul(growth).saturating_mul(3))?;
            }
            if needs_unicode_escape(from) || needs_unicode_escape(to) {
                return Ok(Some(quote(&text.replace(from, to))));
            }
        }
        ("split_part", [Expr::String(delimiter), Expr::Number(field)]) => {
            let n = field
                .parse::<i32>()
                .map_err(|_| diagnostic(name, EvalError::SplitPartOutOfRange))?;
            if n == 0 {
                return Err(diagnostic(name, EvalError::SplitPartZero));
            }
            if delimiter.is_empty() {
                return Ok(Some(quote(if n.unsigned_abs() == 1 { text } else { "" })));
            }
            // The library collects every part. Stream instead under memory
            // pressure, matching overlapping delimiters from the left.
            let per_part = 2 * std::mem::size_of::<&str>();
            let parts_bytes = text.len().saturating_add(1).saturating_mul(per_part);
            if needs_unicode_escape(delimiter) || parts_bytes > cx.available() {
                let mut parts = text.split(delimiter);
                let index = if n < 0 {
                    parts.clone().count().checked_sub(n.unsigned_abs() as usize)
                } else {
                    Some(n as usize - 1)
                };
                return Ok(Some(quote(
                    index.and_then(|i| parts.nth(i)).unwrap_or_default(),
                )));
            }
            scratch.add(cx, parts_bytes)?;
        }
        ("ltrim" | "rtrim" | "btrim", [Expr::String(set)]) if needs_unicode_escape(set) => {
            let remove = |ch: char| set.contains(ch);
            return Ok(Some(quote(match name {
                "ltrim" => text.trim_start_matches(remove),
                "rtrim" => text.trim_end_matches(remove),
                _ => text.trim_matches(remove),
            })));
        }
        _ => {}
    }
    Ok(None)
}

impl Context<'_> {
    pub(super) fn scalar(&self, value: &str, step: &Step) -> Result<String> {
        let Step::Method(name, args) = step else {
            return Err(Error::InvalidProgram);
        };
        self.control.check()?;
        // 0.2.0 materializes its argument, method result and serialized
        // output. Reserve space for all three before entering the library.
        let mut scratch = self.reserve(value.len().saturating_mul(4))?;
        let doc = if value.starts_with('"') {
            Value::String(self.decode_text(value)?)
        } else {
            serde_json::from_str(value).map_err(|_| Error::InvalidText)?
        };
        let result = match &doc {
            Value::String(text) => string_override(self, &mut scratch, text, name, args)?,
            _ => None,
        };
        let output = result.map_or_else(
            || self.method_cache.query(step, name, &doc, self.available()),
            Ok,
        );
        self.control.check()?;
        output
    }

    // The caller reserves storage for the decoded argument.
    pub(super) fn decode_text(&self, raw: &str) -> Result<String> {
        let mut chars = pg::container::StringCursor::new(raw).map_err(|_| Error::InvalidText)?;
        let mut text = String::with_capacity(chars.remaining_bytes());
        while let Some(c) = self.character(&mut chars)? {
            text.push(c);
        }
        Ok(text)
    }

    // C-locale case mapping preserves the encoded size. Keep escaped control
    // characters exactly as encoded, including backslashes and quotes.
    pub(super) fn map_case(&self, raw: &str, name: &str) -> Result<Item<'static>> {
        let mut chars = pg::container::StringCursor::new(raw).map_err(|_| Error::InvalidText)?;
        let mut initcap = super::super::string::initcap_mapper();
        self.buffer(raw.len(), |out| {
            out.push('"');
            let mut start = 1;
            while let Some(ch) = self.character(&mut chars)? {
                let end = raw.len() - 1 - chars.remaining_bytes();
                let mapped = match name {
                    "lower" => ch.to_ascii_lowercase(),
                    "upper" => ch.to_ascii_uppercase(),
                    _ => initcap(ch),
                };
                if mapped == ch {
                    out.push_str(&raw[start..end]);
                } else {
                    out.push(mapped);
                }
                start = end;
            }
            out.push('"');
            Ok(())
        })
    }
}
