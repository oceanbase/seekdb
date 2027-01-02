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

use crate::{Error, postgres};
use sql_types::postgres::{Array, ArrayAxis, ArrayDimension, ArraySubscripts, Oid};
use sql_types::SqlType;
use values::ScalarValue;

/// Resolve the storage and index format once, before evaluating any keys.
pub(super) enum Subscript {
    Json,
    Array { storage: Oid, spec: ArraySubscripts },
}

impl Subscript {
    pub(super) fn bind(
        source: &SqlType,
        result: &SqlType,
        spec: ArraySubscripts,
        keys: usize,
    ) -> Result<Self, Error> {
        let source = source.base_type();
        if source.oid() == Oid::JSONB {
            return (keys == 1).then_some(Self::Json).ok_or(Error::InvalidProgram);
        }
        let storage = if source.record_element().is_some() {
            result.base_type().builtin().and_then(Oid::array_type).unwrap_or(Oid::TEXT_ARRAY)
        } else {
            source.oid()
        };
        Ok(Self::Array { storage, spec })
    }

    pub(super) fn read(&self, value: &ScalarValue, keys: &[ScalarValue]) -> Result<ScalarValue, Error> {
        match self {
            Self::Json => crate::json_subscript::read(value, &keys[0]),
            Self::Array { storage, spec } => {
                let mut indices = [0; 2 * Array::MAX_DIMENSIONS];
                let indices = indices.get_mut(..keys.len()).ok_or(Error::InvalidProgram)?;
                for (index, key) in indices.iter_mut().zip(keys) {
                    let Some(n) = key.as_i64()? else { return Ok(ScalarValue::NULL) };
                    *index = n;
                }
                read(value, *storage, spec, indices)
            }
        }
    }
}

#[derive(Clone, Copy)]
struct Span {
    first: i64,
    last: i64,
}

impl From<&ArrayDimension> for Span {
    fn from(d: &ArrayDimension) -> Self {
        let first = i64::from(d.lower);
        Self {
            first,
            last: first + i64::from(d.len) - 1,
        }
    }
}

impl Span {
    fn len(self) -> usize {
        (self.last - self.first + 1).max(0) as usize
    }
}

fn requested(
    spec: &ArraySubscripts,
    keys: &[i64],
    dims: &[ArrayDimension],
) -> Result<Vec<Span>, Error> {
    let mut keys = keys.iter().copied();
    let mut spans = Vec::new();
    for (i, axis) in spec.axes().iter().enumerate() {
        let full = dims.get(i).map(Span::from);
        let span = match *axis {
            ArrayAxis::Index => {
                let index = keys.next().ok_or(Error::InvalidProgram)?;
                // In a mixed slice every plain index means [1:index].
                Span {
                    first: if spec.is_slice() { 1 } else { index },
                    last: index,
                }
            }
            ArrayAxis::Slice { lower, upper } => {
                let first = if lower {
                    keys.next()
                } else {
                    full.map(|s| s.first)
                };
                let last = if upper {
                    keys.next()
                } else {
                    full.map(|s| s.last)
                };
                Span {
                    first: first.ok_or(Error::InvalidProgram)?,
                    last: last.ok_or(Error::InvalidProgram)?,
                }
            }
        };
        spans.push(span);
    }
    if spec.is_slice() {
        spans.extend(dims.iter().skip(spans.len()).map(Span::from));
    }
    Ok(spans)
}

// Enumerate the selected cells in row-major order. The last axis varies
// fastest, including for arrays whose physical lower bounds are not one.
fn offsets<'a>(dims: &'a [ArrayDimension], spans: &'a [Span]) -> impl Iterator<Item = usize> + 'a {
    let count = spans.iter().map(|s| s.len()).product();
    (0..count).map(move |mut n| {
        let mut stride = 1;
        let mut offset = 0;
        for (dim, span) in dims.iter().zip(spans).rev() {
            let relative = (span.first - i64::from(dim.lower)) as usize;
            offset += stride * (relative + n % span.len());
            n /= span.len();
            stride *= dim.len as usize;
        }
        offset
    })
}

fn decode(value: &ScalarValue, ty: Oid) -> Result<Array, Error> {
    let bytes = value.as_bytes()?.ok_or(Error::TypeMismatch)?;
    Array::parse(
        std::str::from_utf8(bytes).map_err(|_| Error::InvalidText)?,
        ty,
    )
    .ok_or(Error::InvalidText)
}

fn point(value: &ScalarValue) -> Result<sql_types::postgres::Point, Error> {
    let bytes = value.as_bytes()?.ok_or(Error::TypeMismatch)?;
    let raw = std::str::from_utf8(bytes).map_err(|_| Error::InvalidText)?;
    sql_types::postgres::Point::parse(raw).map_err(|_| Error::InvalidText)
}

fn fixed_slice_error(message: &'static str) -> Error {
    Error::Function(Box::new(sql_error::Diagnostic::error(
        sql_error::SqlState::FEATURE_NOT_SUPPORTED,
        message,
    )))
}

pub(super) fn read(
    value: &ScalarValue,
    ty: Oid,
    spec: &ArraySubscripts,
    keys: &[i64],
) -> Result<ScalarValue, Error> {
    if value.is_null() {
        return Ok(ScalarValue::NULL);
    }
    if ty == Oid::NAME {
        // A PostgreSQL name is a zero-based, NUL-padded array of bytes.
        let [index] = keys else { return Ok(ScalarValue::NULL) };
        if !(0..i64::from(Oid::NAME.len_bytes())).contains(index) {
            return Ok(ScalarValue::NULL);
        }
        let bytes = value.as_bytes()?.ok_or(Error::InvalidProgram)?;
        let byte = bytes.get(*index as usize).copied().unwrap_or(0);
        return Ok(ScalarValue::binary(if byte == 0 { Vec::new() } else { vec![byte] }.into()));
    }
    if ty == Oid::POINT {
        if spec.is_slice() {
            return Err(fixed_slice_error(
                "slices of fixed-length arrays not implemented",
            ));
        }
        let p = point(value)?;
        return Ok(match keys {
            [0] => ScalarValue::double(p.0),
            [1] => ScalarValue::double(p.1),
            _ => ScalarValue::NULL,
        });
    }
    if !spec.is_slice() && keys.len() == 1 {
        return postgres::array_item(ty, value, &ScalarValue::bigint(keys[0]));
    }
    let array = decode(value, ty)?;
    let dims = &array.dimensions;
    let slice = spec.is_slice();
    let empty = || {
        if slice {
            postgres::text("{}".into())
        } else {
            ScalarValue::NULL
        }
    };
    if dims.len() < spec.axes().len() || !slice && dims.len() != spec.axes().len() {
        return Ok(empty());
    }
    let mut spans = requested(spec, keys, dims)?;
    for (span, dim) in spans.iter_mut().zip(dims) {
        let full = Span::from(dim);
        span.first = span.first.max(full.first);
        span.last = span.last.min(full.last);
        if span.len() == 0 {
            return Ok(empty());
        }
    }
    let mut cells = offsets(dims, &spans);
    if !slice {
        let index = cells.next().ok_or(Error::InvalidProgram)?;
        return match array.elements.get(index).ok_or(Error::InvalidText)? {
            None => Ok(ScalarValue::NULL),
            Some(item) => postgres::array_element(item, ty.array_element().ok_or(Error::InvalidProgram)?),
        };
    }
    let elements = cells.map(|offset| array.elements[offset].clone()).collect();
    let dimensions = spans
        .iter()
        .map(|s| ArrayDimension {
            lower: 1,
            len: s.len() as i32,
        })
        .collect();
    Ok(postgres::text(
        Array {
            dimensions,
            elements,
        }
        .to_string(),
    ))
}

fn bounds_error(message: &str) -> Error {
    Error::Function(Box::new(sql_error::Diagnostic::error(
        sql_error::SqlState::ARRAY_SUBSCRIPT_ERROR,
        message,
    )))
}

pub(super) fn assign(
    base: &ScalarValue,
    ty: Oid,
    spec: &ArraySubscripts,
    keys: &[i64],
    value: ScalarValue,
    max_bytes: usize,
) -> Result<ScalarValue, Error> {
    if ty == Oid::POINT {
        if base.is_null() || value.is_null() {
            return Ok(base.clone());
        }
        if spec.is_slice() {
            return Err(fixed_slice_error(
                "updates on slices of fixed-length arrays not implemented",
            ));
        }
        let mut p = point(base)?;
        let coordinate = value.as_float()?.ok_or(Error::TypeMismatch)?;
        match keys {
            [0] => p.0 = coordinate,
            [1] => p.1 = coordinate,
            _ => return Err(bounds_error("array subscript out of range")),
        }
        return Ok(postgres::text(p.to_string()));
    }
    let mut array = if base.is_null() {
        Array::vector(1, Vec::new())
    } else {
        decode(base, ty)?
    };
    let slice = spec.is_slice();
    if slice && value.is_null() {
        return Ok(base.clone());
    }
    let empty = array.dimensions.is_empty();
    if empty
        && spec.axes().iter().any(|axis| {
            matches!(
                axis,
                ArrayAxis::Slice { lower: false, .. } | ArrayAxis::Slice { upper: false, .. }
            )
        })
    {
        let mut diag = sql_error::Diagnostic::error(
            sql_error::SqlState::ARRAY_SUBSCRIPT_ERROR,
            "array slice subscript must provide both boundaries",
        );
        diag.detail=Some("When assigning to a slice of an empty array value, slice boundaries must be fully specified.".into());
        return Err(Error::Function(Box::new(diag)));
    }
    let rank = array.dimensions.len();
    if !empty && (spec.axes().len() > rank || !slice && spec.axes().len() != rank) {
        return Err(bounds_error("wrong number of array subscripts"));
    }
    let spans = requested(spec, keys, &array.dimensions)?;
    let source = if slice {
        decode(&value, ty)?.elements
    } else {
        let element = ty.array_element().ok_or(Error::InvalidProgram)?;
        vec![
            (!value.is_null())
                .then(|| postgres::render(&value, element))
                .transpose()?,
        ]
    };
    if spans.iter().any(|s| s.len() == 0) {
        if empty {
            return Ok(postgres::text("{}".into()));
        }
        return Err(bounds_error("upper bound cannot be less than lower bound"));
    }
    let count = spans
        .iter()
        .try_fold(1usize, |n, s| n.checked_mul(s.len()))
        .filter(|&n| n < 1 << 27)
        .ok_or_else(|| {
            Error::Function(Box::new(sql_error::Diagnostic::error(
                sql_error::SqlState::PROGRAM_LIMIT_EXCEEDED,
                "array size exceeds the maximum allowed (134217727)",
            )))
        })?;
    if source.len() < count {
        return Err(bounds_error("source array too small"));
    }
    if empty {
        for span in &spans {
            if span.last >= i64::from(i32::MAX) {
                return Err(Error::ProgramLimit);
            }
            array.dimensions.push(ArrayDimension {
                lower: span.first as i32,
                len: span.len() as i32,
            });
        }
        array.elements = source;
        array.elements.truncate(count);
        return Ok(postgres::text(array.to_string()));
    }
    if rank == 1 {
        let old = Span::from(&array.dimensions[0]);
        let expanded = Span {
            first: old.first.min(spans[0].first),
            last: old.last.max(spans[0].last),
        };
        if expanded.last >= i64::from(i32::MAX)
            || expanded.len() >= 1 << 27
            || expanded.len().saturating_sub(old.len() + count) > max_bytes / 4
        {
            return Err(Error::ProgramLimit);
        }
        array.elements.resize_with(expanded.len(), || None);
        array
            .elements
            .rotate_right((old.first - expanded.first) as usize);
        array.dimensions[0] = ArrayDimension {
            lower: expanded.first as i32,
            len: expanded.len() as i32,
        };
    } else {
        for (dim, span) in array.dimensions.iter().zip(&spans) {
            let full = Span::from(dim);
            if span.first < full.first || span.last > full.last {
                return Err(bounds_error("array subscript out of range"));
            }
        }
    }
    for (offset, item) in offsets(&array.dimensions, &spans).zip(source) {
        array.elements[offset] = item;
    }
    Ok(postgres::text(array.to_string()))
}
