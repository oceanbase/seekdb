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

//! Range values retain their type OID alongside canonical PostgreSQL text.
//! Decode finite bounds with the subtype input function.

use super::{system_view::text, text_arg};
use sql_error::{Diagnostic, SqlState};
use sql_types::Oid;
use values::ScalarValue;

pub(super) fn construct(
    oid: Oid,
    subtype: Oid,
    args: &[ScalarValue],
) -> error::Result<ScalarValue> {
    let [lower, upper, flags @ ..] = args else {
        return Err(sql_error::invalid_row());
    };
    let flags = match flags {
        [] => "[)",
        [value] if value.is_null() => {
            return Err(Diagnostic::error(
                SqlState::DATA_EXCEPTION,
                "range constructor flags argument must not be null",
            )
            .into());
        }
        [value] => text_arg(value)?,
        _ => return Err(sql_error::invalid_row()),
    };
    let [left @ (b'[' | b'('), right @ (b']' | b')')] = *flags.as_bytes() else {
        let mut error = Diagnostic::error(SqlState::SYNTAX_ERROR, "invalid range bound flags");
        error.hint = Some(r#"Valid values are "[]", "[)", "(]", and "()"."#.into());
        return Err(error.into());
    };
    let mut include_lower = left == b'[' && !lower.is_null();
    let mut include_upper = right == b']' && !upper.is_null();
    let ty = subtype
        .as_builtin()
        .ok_or_else(sql_error::unsupported)?
        .sql_type();
    if !lower.is_null() && !upper.is_null() {
        let a = lower.view(&ty).map_err(executor::expression::Error::from)?;
        let b = upper.view(&ty).map_err(executor::expression::Error::from)?;
        let order = a.compare(b).map_err(executor::expression::Error::from)?;
        if order.is_gt() {
            return Err(Diagnostic::error(
                SqlState::DATA_EXCEPTION,
                "range lower bound must be less than or equal to range upper bound",
            )
            .into());
        }
        if order.is_eq() && !(include_lower && include_upper) {
            return Ok(text("empty"));
        }
    }
    let format_bound = |value: &ScalarValue, advance: bool| -> error::Result<String> {
        if value.is_null() {
            return Ok(String::new());
        }
        if oid == Oid::INT4_RANGE && advance {
            let n = value
                .as_i64()
                .map_err(executor::expression::Error::from)?
                .ok_or_else(sql_error::invalid_row)?;
            let n = i32::try_from(n)
                .ok()
                .and_then(|n| n.checked_add(1))
                .ok_or_else(|| {
                    Diagnostic::error(SqlState::NUMERIC_VALUE_OUT_OF_RANGE, "integer out of range")
                })?;
            return Ok(n.to_string());
        }
        let input = executor::expression::postgres_text(value, subtype)?;
        Ok(escape(input))
    };
    let lo = format_bound(lower, !include_lower)?;
    let hi = format_bound(upper, include_upper)?;
    if oid == Oid::INT4_RANGE {
        if !lo.is_empty() && lo == hi {
            return Ok(text("empty"));
        }
        include_lower = !lower.is_null();
        include_upper = false;
    }
    let left = if include_lower { '[' } else { '(' };
    let right = if include_upper { ']' } else { ')' };
    Ok(text(format!("{left}{lo},{hi}{right}")))
}

fn escape(value: String) -> String {
    if !value.is_empty()
        && !value.bytes().any(|b| {
            b.is_ascii_whitespace() || matches!(b, b',' | b'"' | b'\\' | b'[' | b']' | b'(' | b')')
        })
    {
        return value;
    }
    let mut result = String::from('"');
    for c in value.chars() {
        if matches!(c, '"' | '\\') {
            result.push(c);
        }
        result.push(c);
    }
    result.push('"');
    result
}

pub(super) fn bound(input: &str, upper: bool, subtype: Oid) -> error::Result<ScalarValue> {
    if input == "empty" {
        return Ok(ScalarValue::NULL);
    }
    let [b'[' | b'(', body @ .., b']' | b')'] = input.as_bytes() else {
        return Err(sql_error::invalid_row());
    };
    let fields =
        sql_types::postgres::record::parse_fields(body).map_err(|_| sql_error::invalid_row())?;
    let [lower, higher] = <[_; 2]>::try_from(fields).map_err(|_| sql_error::invalid_row())?;
    let Some(bytes) = (if upper { higher } else { lower }) else {
        return Ok(ScalarValue::NULL);
    };
    Ok(executor::expression::postgres_input(
        std::str::from_utf8(&bytes)?.into(),
        subtype,
        -1,
    )?)
}
