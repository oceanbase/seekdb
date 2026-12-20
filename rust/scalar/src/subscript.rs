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
use values::ScalarValue;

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

pub(super) fn read(
    value: &ScalarValue,
    ty: Oid,
    spec: &ArraySubscripts,
    keys: &[i64],
) -> Result<ScalarValue, Error> {
    if !spec.is_slice() && keys.len() == 1 {
        return postgres::array_access(ty, value, &ScalarValue::bigint(keys[0]), false);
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
            Some(item) => postgres::input(
                item.clone(),
                ty.array_element().ok_or(Error::InvalidProgram)?,
                -1,
            ),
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
