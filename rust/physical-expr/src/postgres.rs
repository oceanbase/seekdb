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
use sql_types::{postgres::Array, Oid};

pub fn render(value: &ScalarValue, source: Oid) -> Result<String, Error> {
    Ok(sql_function::conversion::postgres_text(value, source)?)
}

pub fn input(value: String, target: Oid, modifier: i32) -> Result<ScalarValue, Error> {
    Ok(sql_function::conversion::postgres_input(
        value, target, modifier,
    )?)
}

pub fn array_element(value: &str, element: Oid) -> Result<ScalarValue, Error> {
    Ok(sql_function::array::stored_element(value, element)?)
}

pub(super) fn text(value: String) -> ScalarValue {
    ScalarValue::text(value.into_bytes().into(), TextCollation::C).expect("Rust strings are UTF-8")
}

/// PostgreSQL output functions differ from explicit text casts for booleans.
pub fn type_output(value: &ScalarValue, source: Oid) -> Result<String, Error> {
    Ok(values::text_output::type_output(value, source).map_err(sql_function::FunctionError::from)?)
}

pub fn array_item_text(value: &ScalarValue, element: Oid) -> Result<String, Error> {
    Ok(sql_function::array::storage_text(value, element)?)
}

pub fn diagnostic_value(value: &ScalarValue, source: Oid) -> Result<String, Error> {
    if value.is_null() {
        return Ok("null".into());
    }
    let mut result = type_output(value, source)?;
    if result.len() > 64 {
        result.truncate(result.floor_char_boundary(64));
        result.push_str("...");
    }
    Ok(result)
}

/// Both array_agg and ARRAY(subquery) add a leading dimension when
/// their input rows are arrays. Keep vector types as scalar elements.
pub fn collect_array(items: Vec<Option<String>>, ty: Oid) -> Result<ScalarValue, Error> {
    use sql_error::{Diagnostic, SqlState};
    use sql_types::postgres::ArrayDimension;
    if !ty.is_true_array() || items.is_empty() {
        return Ok(text_array(items));
    }
    let error = |state, message: &'static str| Error::Function(Box::new(Diagnostic::error(state, message)));
    let rows = i32::try_from(items.len()).map_err(|_| Error::ProgramLimit)?;
    let mut dimensions = Vec::new();
    let mut elements = Vec::new();
    for item in items {
        let raw = item.ok_or_else(|| error(SqlState::NULL_VALUE_NOT_ALLOWED, "cannot accumulate null arrays"))?;
        let part = Array::parse(&raw, ty).ok_or(Error::InvalidText)?;
        if part.dimensions.is_empty() {
            return Err(error(SqlState::ARRAY_SUBSCRIPT_ERROR, "cannot accumulate empty arrays"));
        }
        if dimensions.is_empty() {
            if part.dimensions.len() >= Array::MAX_DIMENSIONS {
                return Err(error(SqlState::PROGRAM_LIMIT_EXCEEDED, "number of array dimensions (7) exceeds the maximum allowed (6)"));
            }
            dimensions.push(ArrayDimension { lower: 1, len: rows });
            dimensions.extend(part.dimensions);
        } else if dimensions[1..] != part.dimensions {
            return Err(error(SqlState::ARRAY_SUBSCRIPT_ERROR, "cannot accumulate arrays of different dimensionality"));
        }
        elements.extend(part.elements);
    }
    Ok(text(Array { dimensions, elements }.to_string()))
}

pub fn text_array(elements: Vec<Option<String>>) -> ScalarValue {
    text(Array::vector(1, elements).to_string())
}

/// Apply procedural subscript assignments with the same bounds checks as SQL updates.
pub fn assign_array(
    base: &ScalarValue,
    ty: Oid,
    max_bytes: usize,
    changes: impl Iterator<Item = Result<(Vec<ScalarValue>, ScalarValue), Error>>,
) -> Result<ScalarValue, Error> {
    use sql_types::postgres::{ArrayAxis, ArraySubscripts};
    let mut result = base.clone();
    for change in changes {
        let (indices, value) = change?;
        if indices.is_empty() || indices.len() > Array::MAX_DIMENSIONS {
            return Err(Error::InvalidProgram);
        }
        let axes = [ArrayAxis::Index; Array::MAX_DIMENSIONS];
        let spec = ArraySubscripts::new(&axes[..indices.len()]).ok_or(Error::InvalidProgram)?;
        let mut keys = [0; Array::MAX_DIMENSIONS];
        for (key, index) in keys.iter_mut().zip(&indices) {
            *key = index.as_i64()?.ok_or_else(|| {
                Error::Function(Box::new(sql_error::Diagnostic::error(
                    sql_error::SqlState::NULL_VALUE_NOT_ALLOWED,
                    "array subscript in assignment must not be null",
                )))
            })?;
        }
        result = crate::subscript::assign(&result, ty, &spec, &keys[..indices.len()], value, max_bytes)?;
    }
    Ok(result)
}

/// Apply ordered writes to a one-dimensional array. Find the entire range
/// before allocating the result so extending both ends moves old values once.
pub(super) fn assign_array_1d(
    base: &ScalarValue,
    ty: Oid,
    max_bytes: usize,
    changes: impl Iterator<Item = Result<(ScalarValue, ScalarValue), Error>>,
) -> Result<ScalarValue, Error> {
    use sql_error::{Diagnostic, SqlState};
    let element = ty.array_element().ok_or(Error::InvalidProgram)?;
    let mut array = match base.as_bytes()? {
        Some(bytes) => Array::parse(
            std::str::from_utf8(bytes).map_err(|_| Error::InvalidText)?,
            ty,
        )
        .ok_or(Error::InvalidText)?,
        None => Array::vector(1, Vec::new()),
    };
    if array.dimensions.len() > 1 {
        return Err(Error::Function(Box::new(Diagnostic::error(
            SqlState::ARRAY_SUBSCRIPT_ERROR,
            "wrong number of array subscripts",
        ))));
    }
    let mut lower = i64::from(array.lower());
    let mut upper = lower + array.elements.len() as i64 - 1;
    let mut edits = Vec::new();
    for change in changes {
        let (index, value) = change?;
        let index = index.as_i64()?.ok_or_else(|| {
            Error::Function(Box::new(Diagnostic::error(
                SqlState::NULL_VALUE_NOT_ALLOWED,
                "array subscript in assignment must not be null",
            )))
        })?;
        if upper < lower {
            (lower, upper) = (index, index);
        } else {
            lower = lower.min(index);
            upper = upper.max(index);
        }
        let text = (!value.is_null())
            .then(|| array_item_text(&value, element))
            .transpose()?;
        edits.push((index, text));
    }
    // The PostgreSQL array limit is MaxAllocSize divided by sizeof(Datum).
    const MAX_ITEMS: i64 = ((1 << 30) - 1) / 8;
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
        (i64::from(array.lower()) - lower) as usize
    };
    array.elements.resize_with(count, || None);
    array.elements.rotate_right(prefix);
    array = Array::vector(lower.try_into().map_err(|_| Error::ProgramLimit)?, array.elements);
    for (index, value) in edits {
        array.elements[(index - lower) as usize] = value;
    }
    Ok(text(array.to_string()))
}

pub(super) fn array_item(
    ty: Oid,
    array: &ScalarValue,
    key: &ScalarValue,
) -> Result<ScalarValue, Error> {
    Ok(sql_function::array::ArrayReader::Builtin(ty).get(array, key)?)
}
