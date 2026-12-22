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

//! PostgreSQL diagnostics and positional array assignments.
use super::{Error, ScalarValue};
use charset::TextCollation;
use sql_types::{
    postgres::{Array, ArrayDimension},
    Oid,
};

pub fn render(value: &ScalarValue, source: Oid) -> Result<String, Error> {
    Ok(sql_function::conversion::postgres_text(value, source)?)
}

pub fn input(value: String, target: Oid, modifier: i32) -> Result<ScalarValue, Error> {
    Ok(sql_function::conversion::postgres_input(
        value, target, modifier,
    )?)
}

pub(super) fn text(value: String) -> ScalarValue {
    ScalarValue::text(value.into_bytes().into(), TextCollation::C).expect("Rust strings are UTF-8")
}

pub fn diagnostic_value(value: &ScalarValue, source: Oid) -> Result<String, Error> {
    if value.is_null() {
        return Ok("null".into());
    }
    if source == Oid::BOOL {
        return Ok(if value.as_i64()? == Some(0) { "f" } else { "t" }.into());
    }
    let mut result = render(value, source)?;
    if result.len() > 64 {
        result.truncate(result.floor_char_boundary(64));
        result.push_str("...");
    }
    Ok(result)
}

pub(super) fn like_pattern(pattern: &ScalarValue, escape: &ScalarValue) -> Result<String, Error> {
    let (Some(pattern), Some(escape)) = (pattern.as_bytes()?, escape.as_bytes()?) else {
        return Err(Error::TypeMismatch);
    };
    let mut escape = std::str::from_utf8(escape)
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
    let mut chars = std::str::from_utf8(pattern)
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

pub(super) fn array_input_error(
    error: sql_types::postgres::ArrayInputError,
    input: String,
) -> Error {
    use sql_error::{Diagnostic, SqlState};
    use sql_types::postgres::ArrayInputError::*;
    let report = match error {
        Syntax => return Error::InvalidText,
        Shape | Bounds => {
            let mut report = Diagnostic::error(
                SqlState::INVALID_TEXT_REPRESENTATION,
                format!(r#"malformed array literal: "{input}""#),
            );
            report.detail = Some(
                if error == Shape {
                    "Multidimensional arrays must have sub-arrays with matching dimensions."
                } else {
                    "Specified array dimensions do not match array contents."
                }
                .into(),
            );
            report
        }
        Rank => Diagnostic::error(
            SqlState::PROGRAM_LIMIT_EXCEEDED,
            format!(
                "number of array dimensions exceeds the maximum allowed ({})",
                Array::MAX_DIMENSIONS
            ),
        ),
        ReversedBounds => Diagnostic::error(
            SqlState::ARRAY_SUBSCRIPT_ERROR,
            "upper bound cannot be less than lower bound",
        ),
        UpperBound => Diagnostic::error(
            SqlState::PROGRAM_LIMIT_EXCEEDED,
            format!("array upper bound is too large: {}", i32::MAX),
        ),
        TooLarge => Diagnostic::error(
            SqlState::PROGRAM_LIMIT_EXCEEDED,
            format!(
                "array size exceeds the maximum allowed ({})",
                Array::MAX_ITEMS
            ),
        ),
    };
    Error::Function(Box::new(report))
}

pub(super) fn construct_array(
    element: Oid,
    values: Vec<Option<String>>,
) -> Result<ScalarValue, Error> {
    use sql_error::{Diagnostic, SqlState};
    if element.array_element().is_none() {
        return Ok(text(Array::vector(1, values).to_string()));
    }
    let len = values.len();
    let mut shape = None;
    let mut elements = Vec::new();
    for value in values {
        let array = match value {
            Some(input) => Array::parse(&input, element).ok_or(Error::InvalidText)?,
            None => Array::default(),
        };
        let dimensions = shape.get_or_insert_with(|| array.dimensions.clone());
        if *dimensions != array.dimensions {
            return Err(Error::Function(Box::new(Diagnostic::error(
                SqlState::ARRAY_SUBSCRIPT_ERROR,
                "multidimensional arrays must have array expressions with matching dimensions",
            ))));
        }
        elements.extend(array.elements);
    }
    let mut dimensions = shape.unwrap_or_default();
    if !dimensions.is_empty() {
        dimensions.insert(0, ArrayDimension { lower: 1, len });
        let rank = dimensions.len();
        let max = Array::MAX_DIMENSIONS;
        if rank > max {
            return Err(Error::Function(Box::new(Diagnostic::error(
                SqlState::PROGRAM_LIMIT_EXCEEDED,
                format!("number of array dimensions ({rank}) exceeds the maximum allowed ({max})"),
            ))));
        }
    }
    Ok(text(
        Array::new(dimensions, elements)
            .ok_or(Error::ProgramLimit)?
            .to_string(),
    ))
}

pub fn text_array(elements: Vec<Option<String>>) -> ScalarValue {
    text(Array::vector(1, elements).to_string())
}

/// Only a vector may grow. Buffer vector writes so extending both ends moves
/// the old contents once. Higher ranks update fixed positions in row-major order.
pub fn assign_array(
    base: &ScalarValue,
    ty: Oid,
    max_bytes: usize,
    changes: impl Iterator<Item = Result<(Vec<ScalarValue>, ScalarValue), Error>>,
) -> Result<ScalarValue, Error> {
    use sql_error::{Diagnostic, SqlState};
    let element = ty.array_element().ok_or(Error::InvalidProgram)?;
    let mut array = match base.as_bytes()? {
        Some(bytes) => Array::parse(
            std::str::from_utf8(bytes).map_err(|_| Error::InvalidText)?,
            ty,
        )
        .ok_or(Error::InvalidText)?,
        None => Array::default(),
    };
    let bounds_error = |message| {
        Error::Function(Box::new(Diagnostic::error(
            SqlState::ARRAY_SUBSCRIPT_ERROR,
            message,
        )))
    };
    let initial = i64::from(array.dimensions.first().map_or(1, |dim| dim.lower));
    let mut lower = initial;
    let mut upper = lower + array.elements.len() as i64 - 1;
    let mut edits = Vec::new();
    let mut rank = array.dimensions.len();
    for change in changes {
        let (keys, value) = change?;
        if keys.is_empty() || keys.len() > Array::MAX_DIMENSIONS {
            return Err(Error::InvalidProgram);
        }
        let mut indices = [0; Array::MAX_DIMENSIONS];
        for (index, key) in indices.iter_mut().zip(&keys) {
            let n = key.as_i64()?.ok_or_else(|| {
                Error::Function(Box::new(Diagnostic::error(
                    SqlState::NULL_VALUE_NOT_ALLOWED,
                    "array subscript in assignment must not be null",
                )))
            })?;
            *index = i32::try_from(n).map_err(|_| Error::ProgramLimit)?;
        }
        let indices = &indices[..keys.len()];
        if rank == 0 {
            rank = indices.len();
        } else if rank != indices.len() {
            return Err(bounds_error("wrong number of array subscripts"));
        }
        let replacement = (!value.is_null())
            .then(|| render(&value, element))
            .transpose()?;
        if rank > 1 {
            if array.elements.is_empty() {
                let dimensions = indices
                    .iter()
                    .map(|&lower| ArrayDimension { lower, len: 1 })
                    .collect();
                array = Array::new(dimensions, vec![replacement]).ok_or(Error::ProgramLimit)?;
            } else {
                let offset = array
                    .offset(indices)
                    .ok_or_else(|| bounds_error("array subscript out of range"))?;
                array.elements[offset] = replacement;
            }
            continue;
        }
        let index = i64::from(indices[0]);
        if upper < lower {
            (lower, upper) = (index, index);
        } else {
            lower = lower.min(index);
            upper = upper.max(index);
        }
        edits.push((index, replacement));
    }
    if rank > 1 {
        return Ok(text(array.to_string()));
    }
    const MAX_ITEMS: i64 = Array::MAX_ITEMS as i64;
    let count = upper - lower + 1;
    if count > MAX_ITEMS {
        return Err(Error::Function(Box::new(Diagnostic::error(
            SqlState::PROGRAM_LIMIT_EXCEEDED,
            format!("array size exceeds the maximum allowed ({MAX_ITEMS})"),
        ))));
    }
    if upper >= i64::from(i32::MAX) {
        return Err(Error::Function(Box::new(Diagnostic::error(
            SqlState::PROGRAM_LIMIT_EXCEEDED,
            format!("array lower bound is too large: {lower}"),
        ))));
    }
    let count = count as usize;
    // Every unassigned gap requires at least the four bytes of NULL.
    if count.saturating_sub(array.elements.len() + edits.len()) > max_bytes / 4 {
        return Err(Error::ProgramLimit);
    }
    let prefix = if array.elements.is_empty() {
        0
    } else {
        (initial - lower) as usize
    };
    array.elements.resize_with(count, || None);
    array.elements.rotate_right(prefix);
    array = Array::vector(
        lower.try_into().map_err(|_| Error::ProgramLimit)?,
        array.elements,
    );
    for (index, value) in edits {
        array.elements[(index - lower) as usize] = value;
    }
    Ok(text(array.to_string()))
}

pub(super) fn array_access(
    ty: Oid,
    left: &ScalarValue,
    keys: &[ScalarValue],
    membership: bool,
) -> Result<ScalarValue, Error> {
    let Some(bytes) = left.as_bytes()? else {
        return Ok(ScalarValue::NULL);
    };
    let literal = std::str::from_utf8(bytes).map_err(|_| Error::InvalidText)?;
    let array = Array::parse(literal, ty).ok_or(Error::InvalidText)?;
    let values = &array.elements;
    if membership {
        let [right] = keys else {
            return Err(Error::InvalidProgram);
        };
        if values.is_empty() {
            return Ok(ScalarValue::bigint(0));
        }
        if right.is_null() {
            return Ok(ScalarValue::NULL);
        }
        let element = ty.array_element().ok_or(Error::InvalidProgram)?;
        let needle = if let Ok(Some(bytes)) = right.as_bytes() {
            std::str::from_utf8(bytes)
                .map_err(|_| Error::InvalidText)?
                .to_owned()
        } else {
            render(right, element)?
        };
        let needle = Array::element_key(element, &needle);
        if values
            .iter()
            .flatten()
            .any(|item| Array::element_key(element, item) == needle)
        {
            Ok(ScalarValue::bigint(1))
        } else if values.iter().any(Option::is_none) {
            Ok(ScalarValue::NULL)
        } else {
            Ok(ScalarValue::bigint(0))
        }
    } else {
        let mut indices = [0; Array::MAX_DIMENSIONS];
        if keys.len() > indices.len() {
            return Err(Error::ProgramLimit);
        }
        for (index, key) in indices.iter_mut().zip(keys) {
            let Some(n) = key.as_i64()? else {
                return Ok(ScalarValue::NULL);
            };
            *index = i32::try_from(n).map_err(|_| Error::ProgramLimit)?;
        }
        let Some(offset) = array.offset(&indices[..keys.len()]) else {
            return Ok(ScalarValue::NULL);
        };
        let Some(Some(value)) = values.get(offset) else {
            return Ok(ScalarValue::NULL);
        };
        match ty.array_element() {
            Some(Oid::NUMERIC) => input(value.clone(), Oid::NUMERIC, -1),
            Some(Oid::FLOAT4) => Ok(ScalarValue::float(
                value.parse().map_err(|_| Error::InvalidText)?,
            )),
            Some(Oid::FLOAT8) => Ok(ScalarValue::double(
                value.parse().map_err(|_| Error::InvalidText)?,
            )),
            Some(Oid::INT2 | Oid::INT4 | Oid::INT8 | Oid::OID | Oid::REGCLASS) => Ok(ScalarValue::bigint(
                value.parse().map_err(|_| Error::InvalidText)?,
            )),
            _ => Ok(text(value.clone())),
        }
    }
}
