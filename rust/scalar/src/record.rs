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

//! PostgreSQL record text I/O. An empty field is NULL. A quoted empty
//! string is a non-NULL field. Types come from the snapshot's descriptor.
use super::{postgres, Error, ScalarValue, ScalarValueView};
use sql_types::{Oid, SqlType};

fn parse(bytes: &[u8]) -> Result<Vec<Option<Vec<u8>>>, Error> {
    values::record::parse(bytes).map_err(|_| Error::InvalidText)
}

/// A mixed composite satisfies neither IS NULL nor IS NOT NULL.
pub(super) fn null_test(value: ScalarValueView<'_>, width: usize, expect_null: bool) -> Result<bool, Error> {
    if value.is_null() {
        return Ok(expect_null);
    }
    let bytes = value.as_bytes()?.ok_or(Error::TypeMismatch)?;
    if width == 0 && bytes == b"()" {
        return Ok(true);
    }
    Ok(parse(bytes)?.iter().all(|field| field.is_none() == expect_null))
}

fn decode(bytes: Option<Vec<u8>>, ty: SqlType) -> Result<ScalarValue, Error> {
    let Some(bytes) = bytes else {
        return Ok(ScalarValue::NULL);
    };
    let s = String::from_utf8(bytes).map_err(|_| Error::InvalidText)?;
    // A nested composite is already represented by its record text.
    let Some(target) = ty.builtin() else {
        parse(s.as_bytes())?;
        return Ok(postgres::text(s));
    };
    if matches!(target, Oid::VARCHAR | Oid::BPCHAR)
        && ty.typmod() >= 4
        && s.chars().count() > (ty.typmod() - 4) as usize
    {
        return Err(Error::ValueTooLong);
    }
    postgres::input(s, target, ty.typmod())
}

pub(super) fn field(value: ScalarValue, slot: usize, ty: SqlType) -> Result<ScalarValue, Error> {
    if value.is_null() {
        return Ok(ScalarValue::NULL);
    }
    let bytes = value.as_bytes()?.ok_or(Error::TypeMismatch)?;
    decode(
        parse(&bytes)?
            .into_iter()
            .nth(slot)
            .ok_or(Error::InvalidText)?,
        ty,
    )
}

pub fn normalize(value: &ScalarValue, types: &[SqlType]) -> Result<ScalarValue, Error> {
    if value.is_null() {
        return Ok(ScalarValue::NULL);
    }
    let bytes = value.as_bytes()?.ok_or(Error::TypeMismatch)?;
    if types.is_empty() && bytes == b"()" {
        return Ok(value.clone());
    }
    let fields = parse(bytes)?;
    if fields.len() != types.len() {
        return Err(Error::InvalidText);
    }
    let values = fields
        .into_iter()
        .zip(types.iter().cloned())
        .map(|(field, ty)| decode(field, ty))
        .collect::<Result<Vec<_>, _>>()?;
    construct(values, types)
}

pub fn construct(values: Vec<ScalarValue>, types: &[SqlType]) -> Result<ScalarValue, Error> {
    let mut result = vec![b'('];
    for (i, (v, ty)) in values.iter().zip(types).enumerate() {
        if i != 0 {
            result.push(b',')
        }
        if v.is_null() {
            continue;
        }
        let ty = ty.builtin().unwrap_or(Oid::TEXT);
        let s=if ty==Oid::BOOL {if v.as_i64()?==Some(0) {"f".to_owned()} else {"t".to_owned()}} else {postgres::render(v,ty)?};
        values::record::append(&mut result, s.as_bytes());
    }
    result.push(b')');
    Ok(postgres::text(
        String::from_utf8(result).map_err(|_| Error::InvalidText)?,
    ))
}

/// Row ordering stops at the first unequal pair, including an indeterminate
/// pair. Equality can still be disproved by a later pair after a NULL.
pub(super) fn compare<'a, T>(
    operator: super::Comparison,
    left: &'a [T],
    right: &'a [T],
    evaluate: impl Fn(&'a T) -> Result<super::EvalValue<'a>, Error>,
) -> Result<ScalarValue, Error> {
    use super::{Comparison, Truth};
    use std::cmp::Ordering;
    if left.len() != right.len() {
        return Err(Error::TypeMismatch);
    }
    let mut unknown = false;
    for (l, r) in left.iter().zip(right) {
        let left = evaluate(l)?;
        let a = left.view()?;
        let right = evaluate(r)?;
        let b = right.view()?;
        if a.is_null() || b.is_null() {
            match operator {
                Comparison::Eq | Comparison::Ne => unknown = true,
                Comparison::NullSafeEq if a.is_null() != b.is_null() => return Ok(Truth::from(false).into()),
                Comparison::NullSafeEq => {}
                _ => return Ok(Truth::Unknown.into()),
            }
            continue;
        }
        let order = super::compare_choice(a, b, None)?;
        if order != Ordering::Equal {
            return Ok(Truth::from(operator.test(order)).into());
        }
    }
    Ok(if unknown { Truth::Unknown } else { Truth::from(operator.test(Ordering::Equal)) }.into())
}
