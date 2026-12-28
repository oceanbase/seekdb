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

//! Scalar methods share the PG error mapping and interruptible string cursor.
use super::*;

mod strings;
pub(super) use strings::string_method;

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

impl Context<'_> {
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
