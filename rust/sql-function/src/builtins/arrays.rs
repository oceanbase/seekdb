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

use super::cast::text;
use crate::{FunctionCall, FunctionError as Error};
use sql_error::{Diagnostic, SqlState};
use sql_types::{
    Oid,
    postgres::{Array, ArrayDimension, builtins::procedure::*},
};
use values::{record::ArrayLayouts, ScalarValue};

fn failure(state: SqlState, message: impl Into<String>) -> Error {
    Error::Function(Box::new(Diagnostic::error(state, message.into())))
}

pub(super) fn read(call: &FunctionCall<'_>, i: usize) -> Result<Array, Error> {
    if call.value(i)?.is_empty_vector() {
        return Ok(Array { dimensions: vec![ArrayDimension { lower: 1, len: 0 }], elements: Vec::new() });
    }
    let array = call.argument_type(i)?.base_type();
    let ty = if array.enum_element().is_some() { Oid::TEXT_ARRAY }
        else { array.domain_array_storage().unwrap_or(array.oid()) };
    Array::parse(&call.text(i)?, ty).ok_or(Error::InvalidText)
}

pub(crate) fn array_shape(call: &FunctionCall<'_>) -> Result<ScalarValue, Error> {
    use std::fmt::Write;
    let array = read(call, 0)?;
    if array.dimensions.is_empty() {
        return Ok(ScalarValue::NULL);
    }
    Ok(match call.info.description.function_oid {
        ARRAY_DIMS => {
            let mut result = String::new();
            for d in &array.dimensions {
                let last = i64::from(d.lower) + i64::from(d.len) - 1;
                let _ = write!(result, "[{}:{last}]", d.lower);
            }
            text(result)
        }
        ARRAY_NDIMS => ScalarValue::integer(array.dimensions.len() as i32),
        ARRAY_LOWER => {
            let i = call.int4(1)?.wrapping_sub(1) as usize;
            array
                .dimensions
                .get(i)
                .map_or(ScalarValue::NULL, |d| ScalarValue::integer(d.lower))
        }
        _ => return Err(Error::InvalidProgram),
    })
}

// Operations on the first dimension move entire contiguous subarrays.
pub(crate) fn array_reorder(call: &FunctionCall<'_>) -> Result<ScalarValue, Error> {
    let mut array = read(call, 0)?;
    let count = array.dimensions.first().map_or(0, |d| d.len);
    let op = call.info.description.function_oid;
    let take = match op {
        TRIM_ARRAY | ARRAY_SAMPLE => {
            let n = call.int4(1)?;
            if !(0..=count).contains(&n) {
                let (state, label) = if op == TRIM_ARRAY {
                    (
                        SqlState::ARRAY_SUBSCRIPT_ERROR,
                        "number of elements to trim",
                    )
                } else {
                    (SqlState::INVALID_PARAMETER_VALUE, "sample size")
                };
                return Err(failure(
                    state,
                    format!("{label} must be between 0 and {count}"),
                ));
            }
            if op == TRIM_ARRAY { count - n } else { n }
        }
        ARRAY_REVERSE | ARRAY_SHUFFLE => count,
        _ => return Err(Error::InvalidProgram),
    };
    if take == 0 {
        return Ok(text("{}".to_owned()));
    }
    let mut layouts = ArrayLayouts::from_array(call.value(0)?, array.elements.len())?;
    let stride = array.elements.len() / count as usize;
    if op == TRIM_ARRAY {
        for dim in &mut array.dimensions {
            dim.lower = 1;
        }
    } else {
        let moves = if op == ARRAY_REVERSE { count / 2 } else { take };
        for i in 0..moves as usize {
            let j = if op == ARRAY_REVERSE {
                count as usize - 1 - i
            } else {
                fastrand::usize(i..count as usize)
            };
            for offset in 0..stride {
                array.elements.swap(i * stride + offset, j * stride + offset);
                layouts.swap(i * stride + offset, j * stride + offset);
            }
        }
        if op == ARRAY_SAMPLE {
            array.dimensions[0].lower = 1;
        }
    }
    array.dimensions[0].len = take;
    array.elements.truncate(take as usize * stride);
    layouts.truncate(array.elements.len());
    Ok(layouts.finish(text(array.to_string()), None)?)
}

fn shape_error(detail: &str) -> Error {
    let mut report = Diagnostic::error(
        SqlState::ARRAY_SUBSCRIPT_ERROR,
        "wrong number of array subscripts",
    );
    report.detail = Some(detail.to_owned());
    Error::Function(Box::new(report))
}

fn dimensions(call: &FunctionCall<'_>, i: usize) -> Result<Vec<i32>, Error> {
    if call.value(i)?.is_null() {
        return Err(failure(
            SqlState::NULL_VALUE_NOT_ALLOWED,
            "dimension array or low bound array cannot be null",
        ));
    }
    let values = read(call, i)?;
    if values.dimensions.len() > 1 {
        return Err(shape_error(if i == 1 {
            "Dimension array must be one dimensional."
        } else {
            "Low bound array must be one dimensional."
        }));
    }
    values
        .elements
        .into_iter()
        .map(|value| {
            let value = value.ok_or_else(|| {
                failure(
                    SqlState::NULL_VALUE_NOT_ALLOWED,
                    if i == 1 {
                        "dimension values cannot be null"
                    } else {
                        "low bound values cannot be null"
                    },
                )
            })?;
            value.parse().map_err(|_| Error::InvalidText)
        })
        .collect()
}

pub(crate) fn array_fill(call: &FunctionCall<'_>) -> Result<ScalarValue, Error> {
    use std::fmt::Write;
    let lengths = dimensions(call, 1)?;
    let bounds = if call.arguments().len() == 3 {
        let bounds = dimensions(call, 2)?;
        if bounds.len() != lengths.len() {
            return Err(shape_error(
                "Low bound array has different size than dimensions array.",
            ));
        }
        bounds
    } else {
        vec![1; lengths.len()]
    };
    if lengths.len() > Array::MAX_DIMENSIONS {
        return Err(failure(
            SqlState::PROGRAM_LIMIT_EXCEEDED,
            format!(
                "number of array dimensions ({}) exceeds the maximum allowed ({})",
                lengths.len(),
                Array::MAX_DIMENSIONS
            ),
        ));
    }
    let too_large = || {
        failure(
            SqlState::PROGRAM_LIMIT_EXCEEDED,
            "array size exceeds the maximum allowed (134217727)",
        )
    };
    let mut count = 1usize;
    let mut dims = Vec::new();
    for (len, lower) in lengths.into_iter().zip(bounds) {
        if len < 0 {
            return Err(too_large());
        }
        count = count
            .checked_mul(len as usize)
            .filter(|&n| n < 1 << 27)
            .ok_or_else(too_large)?;
        if lower.checked_add(len).is_none() {
            return Err(failure(
                SqlState::PROGRAM_LIMIT_EXCEEDED,
                format!("array lower bound is too large: {lower}"),
            ));
        }
        dims.push(ArrayDimension { len, lower });
    }
    if dims.is_empty() || count == 0 {
        return Ok(text("{}".to_owned()));
    }
    let value = call.value(0)?;
    let item = (!value.is_null())
        .then(|| values::array::storage_text(value, call.argument_type(0)?.oid()).map_err(Error::from))
        .transpose()?;
    let mut body = String::new();
    Array::write_element(&mut body, item.as_deref()).map_err(|_| Error::InvalidText)?;
    // Grow one level at a time. Avoid allocating a separate string for
    // every cell of a large array containing a repeated scalar.
    for d in dims.iter().rev() {
        let size = (body.len() + 1)
            .checked_mul(d.len as usize)
            .filter(|&n| n < (1 << 30) - 1)
            .ok_or_else(too_large)?;
        let mut next = String::new();
        next.try_reserve_exact(size + 1).map_err(|_| too_large())?;
        next.push('{');
        for i in 0..d.len {
            if i > 0 {
                next.push(',');
            }
            next.push_str(&body);
        }
        next.push('}');
        body = next;
    }
    if dims.iter().any(|d| d.lower != 1) {
        let mut prefix = String::new();
        for d in dims {
            let _ = write!(prefix, "[{}:{}]", d.lower, d.lower + d.len - 1);
        }
        prefix.push('=');
        body.insert_str(0, &prefix);
    }
    let ty = call.argument_type(0)?;
    let mut layouts = ArrayLayouts::default();
    if ty.oid() == Oid::RECORD {
        for index in 0..count {
            layouts.set(index, value, ty);
        }
    }
    Ok(layouts.finish(text(body), None)?)
}

// Sort the first axis. Nested arrays order their NULL cells last before
// direction is applied. Only scalar rows honor the explicit NULL placement.
pub(crate) fn array_sort(call: &FunctionCall<'_>) -> Result<ScalarValue, Error> {
    use std::cmp::Ordering;
    let mut array = read(call, 0)?;
    let rows = array.dimensions.first().map_or(0, |d| d.len as usize);
    if rows < 2 {
        return Ok(call.value(0)?.clone());
    }
    let ty = call.argument_type(0)?.base_type().oid();
    let element = ty.array_element().ok_or(Error::InvalidProgram)?;
    let descending = call.arguments().len() >= 2 && call.int4(1)? != 0;
    let nulls_first = if call.arguments().len() == 3 {
        call.int4(2)? != 0
    } else {
        descending
    };
    let nulls = if array.dimensions.len() == 1 && (nulls_first != descending) {
        values::NullOrder::First
    } else {
        values::NullOrder::Last
    };
    let stride = array.elements.len() / rows;
    let mut order: Vec<_> = (0..rows).collect();
    if !Array::supports_order(ty)
        && !matches!(
            element,
            Oid::NUMERIC
                | Oid::VARCHAR
                | Oid::BPCHAR
                | Oid::NAME
                | Oid::INT2_VECTOR
                | Oid::OID_VECTOR
        )
    {
        return Err(failure(
            SqlState::FEATURE_NOT_SUPPORTED,
            format!(
                "could not identify a comparison function for type {}",
                element.display_name()
            ),
        ));
    }
    let declaration = element.sql_type();
    let keys = array
        .elements
        .iter()
        .map(|value| match value {
            Some(raw) => super::cast::postgres_input(raw.clone(), element, -1),
            None => Ok(ScalarValue::NULL),
        })
        .collect::<Result<Vec<_>, _>>()?;
    let views = keys
        .iter()
        .map(|v| v.view(&declaration))
        .collect::<Result<Vec<_>, _>>()?;
    let vectors = if matches!(element, Oid::INT2_VECTOR | Oid::OID_VECTOR) {
        Some(
            array
                .elements
                .iter()
                .map(|v| {
                    v.as_ref()
                        .map(|s| Array::parse(s, element).ok_or(Error::InvalidText))
                        .transpose()
                })
                .collect::<Result<Vec<_>, _>>()?,
        )
    } else {
        None
    };
    let mut failure = None;
    order.sort_by(|&left, &right| {
        for offset in 0..stride {
            let (i, j) = (left * stride + offset, right * stride + offset);
            let comparison = match &vectors {
                Some(v) if v[i].is_some() && v[j].is_some() => v[i]
                    .as_ref()
                    .and_then(|a| a.compare(v[j].as_ref()?, element))
                    .ok_or(Error::InvalidText),
                _ => views[i]
                    .compare_for_ordering(views[j], nulls)
                    .map_err(Error::from),
            };
            match comparison {
                Ok(Ordering::Equal) => continue,
                Ok(ord) => return if descending { ord.reverse() } else { ord },
                Err(err) => {
                    failure = Some(err);
                    return Ordering::Equal;
                }
            }
        }
        Ordering::Equal
    });
    if let Some(e) = failure {
        return Err(e);
    }
    array.elements = order
        .into_iter()
        .flat_map(|i| i * stride..(i + 1) * stride)
        .map(|n| array.elements[n].take())
        .collect();
    Ok(text(array.to_string()))
}

pub(super) fn concatenate(mut left: Array, right: Array) -> Result<ScalarValue, Error> {
    let (a, b) = (left.dimensions.len(), right.dimensions.len());
    if a == 0 {
        return Ok(text(right.to_string()));
    }
    if b == 0 {
        return Ok(text(left.to_string()));
    }
    let error = |detail: String| {
        let mut d = Diagnostic::error(
            SqlState::ARRAY_SUBSCRIPT_ERROR,
            "cannot concatenate incompatible arrays",
        );
        d.detail = Some(detail);
        Error::Function(Box::new(d))
    };
    // A rank difference of one means the smaller operand is one whole
    // row. Bounds below the leading dimension must match exactly.
    let (mut dims, extra) = if a == b {
        if left.dimensions[1..] != right.dimensions[1..] {
            return Err(error(
                "Arrays with differing element dimensions are not compatible for concatenation."
                    .into(),
            ));
        }
        (left.dimensions, right.dimensions[0].len)
    } else if a.abs_diff(b) == 1 {
        let (large, small) = if a > b {
            (left.dimensions, right.dimensions)
        } else {
            (right.dimensions, left.dimensions)
        };
        if large[1..] != small {
            return Err(error(
                "Arrays with differing dimensions are not compatible for concatenation.".into(),
            ));
        }
        (large, 1)
    } else {
        return Err(error(format!(
            "Arrays of {a} and {b} dimensions are not compatible for concatenation."
        )));
    };
    let first = &mut dims[0];
    first.len = first.len.checked_add(extra).ok_or(Error::InvalidText)?;
    if first.lower.checked_add(first.len).is_none() {
        return Err(failure(
            SqlState::PROGRAM_LIMIT_EXCEEDED,
            format!("array lower bound is too large: {}", first.lower),
        ));
    }
    left.elements.extend(right.elements);
    Ok(text(
        Array {
            dimensions: dims,
            elements: left.elements,
        }
        .to_string(),
    ))
}

pub(super) fn edit_elements(
    call: &FunctionCall<'_>,
    mut array: Array,
    ty: Oid,
    remove: bool,
) -> Result<ScalarValue, Error> {
    if remove && array.dimensions.len() > 1 {
        return Err(failure(
            SqlState::FEATURE_NOT_SUPPORTED,
            "removing elements from multidimensional arrays is not supported",
        ));
    }
    let element = ty.array_element().ok_or(Error::InvalidProgram)?;
    let string = |i| -> Result<_, Error> {
        let value = call.value(i)?;
        (!value.is_null())
            .then(|| values::array::storage_text(value, element).map_err(Error::from))
            .transpose()
    };
    let needle = string(1)?;
    let source = call.value(0)?;
    let search = call.value(1)?;
    let replacement = if remove { None } else { string(2)? };
    let lower = array.lower();
    let mut layouts = ArrayLayouts::from_array(call.value(0)?, array.elements.len())?;
    let mut out = Vec::with_capacity(array.elements.len());
    for (index, item) in array.elements.into_iter().enumerate() {
        let equal = match (&item, &needle) {
            (Some(a), Some(b)) if element == Oid::RECORD => {
                let ty = source.record_array_types().and_then(|types| types.get(index))
                    .ok_or(Error::TypeMismatch)?;
                let other = search.record_type().unwrap_or(call.argument_type(1)?);
                let fields = values::record::FieldDescriptor::select(source.nested_records(), &[index]);
                super::record::element_order((a, ty, &fields), (b, other, search.nested_records()))?.is_eq()
            }
            (Some(a), Some(_)) if matches!(element, Oid::NUMERIC | Oid::FLOAT4 | Oid::FLOAT8) => {
                let declaration = element.sql_type();
                let value = super::cast::postgres_input(a.clone(), element, -1)?;
                value
                    .view(&declaration)?
                    .compare(call.value(1)?.view(&declaration)?)?
                    .is_eq()
            }
            _ => item == needle,
        };
        if !equal {
            if index != out.len() {
                layouts.swap(index, out.len());
            }
            out.push(item);
        } else if !remove {
            layouts.set(index, call.value(2)?, call.argument_type(2)?);
            out.push(replacement.clone());
        }
    }
    layouts.truncate(out.len());
    if remove {
        array = Array::vector(lower, out);
    } else {
        array.elements = out;
    }
    Ok(layouts.finish(text(array.to_string()), None)?)
}

pub(crate) fn width_bucket_array(call: &FunctionCall<'_>) -> Result<ScalarValue, Error> {
    let array = read(call, 1)?;
    if array.dimensions.len() > 1 {
        return Err(failure(
            SqlState::ARRAY_SUBSCRIPT_ERROR,
            "thresholds must be one-dimensional array",
        ));
    }
    if array.elements.iter().any(Option::is_none) {
        return Err(failure(
            SqlState::NULL_VALUE_NOT_ALLOWED,
            "thresholds array must not contain NULLs",
        ));
    }
    let target = call.argument_type(0)?.base_type().clone();
    let value = call.value(0)?.view(&target)?;
    let mut lo = 0;
    let mut hi = array.elements.len();
    // Upper bound search also handles repeated thresholds and NaNs.
    while lo < hi {
        let mid = lo + (hi - lo) / 2;
        let item = array.elements[mid].as_ref().ok_or(Error::InvalidProgram)?;
        let threshold = super::cast::postgres_input(item.clone(), target.oid(), -1)?;
        if value.compare(threshold.view(&target)?)?.is_lt() {
            hi = mid;
        } else {
            lo = mid + 1;
        }
    }
    Ok(ScalarValue::integer(lo as i32))
}
