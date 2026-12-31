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

/// Array elements are already in storage format. A stored timestamptz is
/// UTC and must never be interpreted as a local timestamp a second time.
pub fn array_element(value: &str, element: Oid) -> Result<ScalarValue, Error> {
    if matches!(element, Oid::DATE | Oid::TIMESTAMP | Oid::TIMESTAMPTZ) {
        return values::array::calendar_value(value, element)
            .map(ScalarValue::bigint).ok_or(Error::InvalidText);
    }
    if let Some(number) = values::array::signed_value(value, element) {
        return Ok(number);
    }
    if element == Oid::CHAR {
        return Ok(ScalarValue::binary([sql_types::postgres::parse_char(value.as_bytes())].into()));
    }
    if element.is_reg_type() {
        return value.parse::<u32>().map(|id| ScalarValue::bigint(id.into())).map_err(|_| Error::InvalidText);
    }
    input(value.to_owned(), element, -1)
}

/// Array indexes refer to row-major offsets, independently of SQL bounds.
pub(super) fn array_cell(
    source: &ScalarValue,
    index: usize,
    item: &str,
    ty: Oid,
) -> Result<ScalarValue, Error> {
    let element = ty.array_element().ok_or(Error::InvalidProgram)?;
    let mut value = if let Some(types) = source.record_array_types() {
        sql_function::record_field_input(item.to_owned(), types.get(index).ok_or(Error::InvalidRow)?)?
    } else if element == Oid::RECORD {
        text(item.to_owned())
    } else {
        array_element(item, element)?
    };
    let fields = values::record::FieldDescriptor::select(source.nested_records(), &[index]);
    if !fields.is_empty() {
        value = value.with_nested_records(fields.into_boxed_slice())?;
    }
    Ok(value)
}

pub(super) fn text(value: String) -> ScalarValue {
    ScalarValue::text(value.into_bytes().into(), TextCollation::C).expect("Rust strings are UTF-8")
}

/// PostgreSQL output functions differ from explicit text casts for booleans.
pub fn type_output(value: &ScalarValue, source: Oid) -> Result<String, Error> {
    Ok(values::text_output::type_output(value, source).map_err(sql_function::FunctionError::from)?)
}

pub fn array_item_text(value: &ScalarValue, element: Oid) -> Result<String, Error> {
    value.check_record_output()?;
    array_item_storage(value, element)
}

/// A constructor can forward a stale element because it retains the
/// corresponding descriptors. Text-only consumers must check it first.
pub fn array_item_storage(value: &ScalarValue, element: Oid) -> Result<String, Error> {
    Ok(values::array::storage_text(value, element).map_err(sql_function::FunctionError::from)?)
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
pub fn collect_array(
    items: Vec<Option<String>>,
    ty: Oid,
    layouts: values::record::ArrayLayouts,
) -> Result<ScalarValue, Error> {
    use sql_error::{Diagnostic, SqlState};
    use sql_types::postgres::ArrayDimension;
    if !ty.is_true_array() || items.is_empty() {
        return Ok(layouts.finish(text_array(items), None)?);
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
    let width = elements.len() / rows as usize;
    let array = text(Array { dimensions, elements }.to_string());
    Ok(layouts.finish(array, Some(width))?)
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

/// Bound array arguments are stable across the rows of one execution.
/// Keep the index out of the plan so rebinding cannot reuse an earlier set.
#[derive(Default)]
pub(super) struct ArrayMembership {
    entries: std::cell::RefCell<std::collections::HashMap<usize, Members>>,
}

struct Members {
    source: ScalarValue,
    ty: Oid,
    keys: std::collections::HashSet<String>,
    has_null: bool,
}

impl ArrayMembership {
    pub(super) fn lookup(
        &self,
        slot: usize,
        ty: Oid,
        array: &ScalarValue,
        key: &ScalarValue,
    ) -> Result<ScalarValue, Error> {
        let Some(bytes) = array.as_bytes()? else {
            return Ok(ScalarValue::NULL);
        };
        let mut entries = self.entries.borrow_mut();
        // A nested execution can use the same slot with different parameters.
        // Retaining the source also keeps shared byte storage alive.
        let matches = entries.get(&slot).is_some_and(|entry| {
            entry.ty == ty
                && entry
                    .source
                    .as_bytes()
                    .ok()
                    .flatten()
                    .is_some_and(|old| std::ptr::eq(old, bytes) || old == bytes)
        });
        if !matches {
            let literal = std::str::from_utf8(bytes).map_err(|_| Error::InvalidText)?;
            let values = Array::parse(literal, ty)
                .ok_or(Error::InvalidText)?
                .elements;
            let has_null = values.iter().any(Option::is_none);
            let element = ty.array_element().ok_or(Error::InvalidProgram)?;
            let keys = values.into_iter().flatten().map(|value| {
                let key = Array::element_key(element, &value);
                if key == value { value } else { key.to_owned() }
            }).collect();
            entries.insert(
                slot,
                Members {
                    source: array.clone(),
                    ty,
                    keys,
                    has_null,
                },
            );
        }
        let set = &entries[&slot];
        membership_result(
            ty,
            key,
            set.keys.is_empty() && !set.has_null,
            set.has_null,
            |item| set.keys.contains(item),
        )
    }
}

fn membership_result(
    ty: Oid,
    key: &ScalarValue,
    empty: bool,
    has_null: bool,
    contains: impl FnOnce(&str) -> bool,
) -> Result<ScalarValue, Error> {
    if empty {
        return Ok(ScalarValue::boolean(false));
    }
    if key.is_null() {
        return Ok(ScalarValue::NULL);
    }
    let element = ty.array_element().ok_or(Error::InvalidProgram)?;
    // For numeric = ANY(integer[]), equality promotes the array elements
    // to numeric. Only an exact integer can match a key in the cached set.
    let matched = match (element, key.as_decimal()) {
        (Oid::INT2 | Oid::INT4 | Oid::INT8, Ok(Some(value))) => value
            .truncated_coefficient_i64(0)
            .filter(|n| value.compare(&values::Decimal::from_integer((*n).into())).is_eq())
            .is_some_and(|n| contains(&n.to_string())),
        _ => contains(Array::element_key(element, &render(key, element)?)),
    };
    Ok(if matched {
        ScalarValue::boolean(true)
    } else if has_null {
        ScalarValue::NULL
    } else {
        ScalarValue::boolean(false)
    })
}

pub(super) fn array_access(
    ty: Oid,
    left: &ScalarValue,
    right: &ScalarValue,
    membership: bool,
) -> Result<ScalarValue, Error> {
    let Some(bytes) = left.as_bytes()? else {
        return Ok(ScalarValue::NULL);
    };
    let literal = std::str::from_utf8(bytes).map_err(|_| Error::InvalidText)?;
    let array = Array::parse(literal, ty).ok_or(Error::InvalidText)?;
    if !membership && array.dimensions.len() > 1 { return Ok(ScalarValue::NULL); }
    let lower = array.lower();
    let values = array.elements;
    if membership {
        let element = ty.array_element().ok_or(Error::InvalidProgram)?;
        membership_result(
            ty,
            right,
            values.is_empty(),
            values.iter().any(Option::is_none),
            |needle| values.iter().flatten().any(|item| Array::element_key(element, item) == needle),
        )
    } else {
        let Some(index) = right.as_i64()? else {
            return Ok(ScalarValue::NULL);
        };
        let Some(offset) = index
            .checked_sub(i64::from(lower))
            .and_then(|n| usize::try_from(n).ok())
        else {
            return Ok(ScalarValue::NULL);
        };
        let Some(Some(value)) = values.get(offset) else {
            return Ok(ScalarValue::NULL);
        };
        array_cell(left, offset, value, ty)
    }
}

use values::ScalarValueView;
pub(super) fn jsonb_bytes(value: ScalarValueView<'_>) -> Option<&[u8]> {
    match value {
        ScalarValueView::Text {
            bytes, declaration, ..
        }
        | ScalarValueView::Binary {
            bytes, declaration, ..
        } if declaration.oid() == Oid::JSONB => Some(bytes),
        _ => None,
    }
}
