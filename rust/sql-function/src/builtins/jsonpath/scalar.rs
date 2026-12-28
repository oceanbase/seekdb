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

mod strings;

// The parsed steps outlive this execution. The key is an identity only,
// never dereferenced. Releasing a compiled path also releases its charge.
#[derive(Default)]
pub(super) struct MethodCache {
    paths: std::cell::RefCell<std::collections::HashMap<*const Step, (JsonPath, Charge)>>,
}

impl MethodCache {
    pub(super) fn evict(&self) {
        *self.paths.borrow_mut() = Default::default();
    }

    fn query(&self, cx: &Context<'_>, step: &Step, doc: &Value) -> Result<String> {
        let Step::Method(name, args) = step else {
            return Err(Error::InvalidProgram);
        };
        let run = |path: &JsonPath| {
            let result = path.query_first(doc).map_err(|e| diagnostic(name, e))?;
            Ok(result.ok_or(Error::InvalidProgram)?.as_ref().to_string())
        };
        let key = std::ptr::from_ref(step);
        if let Some((path, _)) = self.paths.borrow().get(&key) {
            return run(path);
        }

        // Reserve before formatting, including JSON quoting, parser scratch
        // and owned arguments. Only the compiled part survives this block.
        let mut len = "strict $.()".len() + name.len();
        for arg in args {
            len += 1 + match arg {
                Expr::String(s) => strings::encoded_len(cx, s)? + 2,
                Expr::Number(n) => n.len(),
                _ => return Err(Error::InvalidProgram),
            };
        }
        let entry = cx.reserve(len * 2 + 4 * size_of::<(JsonPath, Charge)>())?;
        let compiled = {
            let _temporary = cx.reserve(len + (len * 2).max(128))?;
            let mut source = String::with_capacity(len);
            source.push_str("strict $");
            step.format(&mut source);
            cx.control.check()?;
            JsonPath::new(&source).map_err(|e| method_error(name, e.to_string()))?
        };
        let result = run(&compiled)?;
        self.paths.borrow_mut().insert(key, (compiled, entry));
        Ok(result)
    }
}

impl Context<'_> {
    pub(super) fn scalar(&self, value: &str, step: &Step) -> Result<String> {
        let Step::Method(name, args) = step else {
            return Err(Error::InvalidProgram);
        };
        self.control.check()?;
        let mut scratch = self.reserve(value.len())?;
        let doc = if value.starts_with('"') {
            Value::String(self.decode_text(value)?)
        } else {
            serde_json::from_str(value).map_err(|_| Error::InvalidText)?
        };
        if let Value::String(text) = &doc {
            if let Some(output) = strings::prepare(self, &mut scratch, text, name, args)? {
                self.control.check()?;
                return Ok(output);
            }
        } else {
            scratch.add(self, value.len().max(128))?;
        }
        let output = self.method_cache.query(self, step, &doc);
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
