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
            let bytes = self.bytes.get().saturating_add(source.len() + 2 * std::mem::size_of::<JsonPath>());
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

fn string_override(text: &str, name: &str, args: &[Expr], budget: usize) -> Result<Option<String>> {
    match (name, args) {
        ("replace", [Expr::String(from), Expr::String(to)]) => {
            if from.is_empty() {
                return Ok(Some(quote(text)));
            }
            let growth = to.len().saturating_sub(from.len());
            if growth > 0 && text.matches(from).count() > budget.saturating_sub(text.len()) / growth {
                return Err(report(SqlState::OUT_OF_MEMORY, "query memory limit exceeded"));
            }
            if needs_unicode_escape(from) || needs_unicode_escape(to) {
                return Ok(Some(quote(&text.replace(from, to))));
            }
        }
        ("split_part", [Expr::String(delimiter), Expr::Number(field)]) => {
            let n = field.parse::<i32>().map_err(|_| diagnostic(name, EvalError::SplitPartOutOfRange))?;
            if n == 0 {
                return Err(diagnostic(name, EvalError::SplitPartZero));
            }
            if delimiter.is_empty() {
                return Ok(Some(quote(if n.unsigned_abs() == 1 { text } else { "" })));
            }
            // The library collects every part. Stream instead under memory
            // pressure, matching overlapping delimiters from the left.
            let per_part = 2 * std::mem::size_of::<&str>();
            if needs_unicode_escape(delimiter) || text.len().saturating_add(1) > budget / per_part {
                let mut parts = text.split(delimiter);
                let index = if n < 0 {
                    parts.clone().count().checked_sub(n.unsigned_abs() as usize)
                } else {
                    Some(n as usize - 1)
                };
                return Ok(Some(quote(index.and_then(|i| parts.nth(i)).unwrap_or_default())));
            }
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
        let doc: Value = serde_json::from_str(value).map_err(|_| Error::InvalidText)?;
        let budget = self.control.memory_budget_bytes();
        let result = match &doc {
            Value::String(text) => string_override(text, name, args, budget)?,
            _ => None,
        };
        let output = result.map_or_else(|| self.method_cache.query(step, name, &doc, budget), Ok);
        self.control.check()?;
        output
    }
}
