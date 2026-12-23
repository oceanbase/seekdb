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
use values::ScalarValue;

pub fn like_pattern(pattern: &ScalarValue, escape: &ScalarValue) -> Result<String, Error> {
    let (Some(pattern), Some(escape)) = (pattern.as_bytes()?, escape.as_bytes()?) else {
        return Err(Error::TypeMismatch);
    };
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
    let mut chars = charset::decode_utf8(pattern)
        .map_err(|_| Error::InvalidText)?
        .chars();
    let mut out = String::from(r"\A");
    while let Some(c) = chars.next() {
        let literal = match c {
            c if Some(c) == marker => chars.next().ok_or_else(invalid)?,
            '%' => {
                out.push_str(".*");
                continue;
            }
            '_' => {
                out.push('.');
                continue;
            }
            c => c,
        };
        out.push_str(&regex::escape(literal.encode_utf8(&mut [0; 4])));
    }
    out.push_str(r"\z");
    Ok(out)
}

pub(crate) fn text_like(call: &FunctionCall<'_>) -> Result<ScalarValue, Error> {
    use sql_types::postgres::builtins::procedure::*;
    let op = call.info.description.function_oid;
    let insensitive = matches!(op, TEXTICLIKE | TEXTICNLIKE);
    let negate = matches!(op, TEXTNLIKE | TEXTICNLIKE);
    let escape = super::cast::text("\\".to_owned());
    let pattern = like_pattern(call.value(1)?, &escape)?;
    let matcher = regex::RegexBuilder::new(&pattern)
        .case_insensitive(insensitive)
        .dot_matches_new_line(true)
        .build()
        .map_err(|_| Error::InvalidRegularExpression)?;
    Ok(ScalarValue::boolean(
        matcher.is_match(&call.text(0)?) != negate,
    ))
}
