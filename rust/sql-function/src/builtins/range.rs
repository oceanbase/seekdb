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

//! Text input and SQL constructors share range ordering and canonicalization.
use super::cast::{postgres_input, postgres_text, text};
use crate::FunctionError;
use sql_error::{Diagnostic, SqlState};
use sql_types::{postgres::RangeLiteral, Oid, SqlType};
use values::ScalarValue;

pub(super) fn numeric_input(input: &str) -> Result<ScalarValue, FunctionError> {
    let Some(range) = RangeLiteral::parse(input).map_err(|detail| {
        let mut report = Diagnostic::error(
            SqlState::INVALID_TEXT_REPRESENTATION,
            format!(r#"malformed range literal: "{input}""#),
        );
        report.detail = Some(detail.into());
        FunctionError::Function(Box::new(report))
    })?
    else {
        return Ok(text("empty".into()));
    };
    let bound = |field: Option<Vec<u8>>| match field {
        None => Ok(ScalarValue::NULL),
        Some(bytes) => postgres_input(
            charset::decode_utf8(&bytes)
                .map_err(|_| FunctionError::InvalidText)?
                .into(),
            Oid::NUMERIC,
            -1,
        ),
    };
    construct_range(
        Oid::NUM_RANGE,
        &Oid::NUMERIC.sql_type(),
        &bound(range.lower)?,
        &bound(range.upper)?,
        &range.flags,
    )
}

pub fn construct_range(
    oid: Oid,
    ty: &SqlType,
    lower: &ScalarValue,
    upper: &ScalarValue,
    flags: &[u8],
) -> Result<ScalarValue, FunctionError> {
    let [left @ (b'[' | b'('), right @ (b']' | b')')] = *flags else {
        let mut error = Diagnostic::error(SqlState::SYNTAX_ERROR, "invalid range bound flags");
        error.hint = Some(r#"Valid values are "[]", "[)", "(]", and "()"."#.into());
        return Err(FunctionError::Function(Box::new(error)));
    };
    let mut include_lower = left == b'[' && !lower.is_null();
    let mut include_upper = right == b']' && !upper.is_null();
    if !lower.is_null() && !upper.is_null() {
        let a = lower.view(ty)?;
        let b = upper.view(ty)?;
        let order = a.compare(b)?;
        if order.is_gt() {
            return Err(FunctionError::Function(Box::new(Diagnostic::error(
                SqlState::DATA_EXCEPTION,
                "range lower bound must be less than or equal to range upper bound",
            ))));
        }
        if order.is_eq() && !(include_lower && include_upper) {
            return Ok(text("empty".into()));
        }
    }
    let format_bound = |value: &ScalarValue, advance: bool| -> Result<String, FunctionError> {
        if value.is_null() {
            return Ok(String::new());
        }
        if oid == Oid::INT4_RANGE && advance {
            let n = value.as_i64()?.ok_or(FunctionError::InvalidRow)?;
            let n = i32::try_from(n)
                .ok()
                .and_then(|n| n.checked_add(1))
                .ok_or_else(|| {
                    FunctionError::Function(Box::new(Diagnostic::error(
                        SqlState::NUMERIC_VALUE_OUT_OF_RANGE,
                        "integer out of range",
                    )))
                })?;
            return Ok(n.to_string());
        }
        let input = postgres_text(value, ty.oid())?;
        Ok(escape(input))
    };
    let lo = format_bound(lower, !include_lower)?;
    let hi = format_bound(upper, include_upper)?;
    if oid == Oid::INT4_RANGE {
        if !lo.is_empty() && lo == hi {
            return Ok(text("empty".into()));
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
