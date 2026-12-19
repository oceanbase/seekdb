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
use super::{postgres, Error, ScalarValue};
use sql_types::{Oid, SqlType};

fn parse(bytes: &[u8]) -> Result<Vec<Option<Vec<u8>>>, Error> {
    values::record::parse(bytes).map_err(|_| Error::InvalidText)
}

/// SQL row null tests look only at the immediate fields. A mixture
/// of null and nonnull fields satisfies neither predicate.
pub(super) fn null_test(bytes: Option<&[u8]>, negated: bool) -> Result<bool, Error> {
    let Some(bytes) = bytes else { return Ok(!negated) };
    Ok(parse(bytes)?.iter().all(|field| field.is_some() == negated))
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

pub fn field(value: ScalarValue, slot: usize, ty: SqlType) -> Result<ScalarValue, Error> {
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

/// A stored row check can render an input record without opening a nested
/// session. Its descriptor belongs to the same catalog snapshot as the call.
pub fn json(bytes: &[u8], fields: &[(String, Oid)]) -> Result<String, Error> {
    let mut values = parse(bytes)?;
    if fields.is_empty() && bytes == b"()" { values.clear(); }
    if fields.len() != values.len() { return Err(Error::InvalidText); }
    let mut output = vec![b'{'];
    for (i, ((name, ty), value)) in fields.iter().zip(values).enumerate() {
        if i != 0 { output.push(b','); }
        json::format::append_string(name.as_bytes(), true, &mut output);
        output.push(b':');
        if let Some(value) = value {
            append_json(&mut output, *ty, &value)?;
        } else {
            output.extend_from_slice(b"null");
        }
    }
    output.push(b'}');
    String::from_utf8(output).map_err(|_| Error::InvalidText)
}

fn append_json(out: &mut Vec<u8>, ty: Oid, value: &[u8]) -> Result<(), Error> {
    match ty {
        Oid::BOOL => out.extend_from_slice(match value {
            b"t" | b"true" => b"true", b"f" | b"false" => b"false", _ => return Err(Error::InvalidText),
        }),
        Oid::JSON | Oid::JSONB => out.extend_from_slice(value),
        Oid::INT2 | Oid::INT4 | Oid::INT8 | Oid::FLOAT4 | Oid::FLOAT8 | Oid::NUMERIC
            if !matches!(value, b"NaN" | b"Infinity" | b"-Infinity") => out.extend_from_slice(value),
        _ if ty.array_element().is_some() => {
            let items = sql_types::postgres::Array::parse(std::str::from_utf8(value).map_err(|_| Error::InvalidText)?, ty)
                .ok_or(Error::InvalidText)?;
            out.push(b'[');
            for (i, item) in items.elements.iter().enumerate() {
                if i != 0 { out.push(b','); }
                if let Some(item) = item {
                    append_json(out, ty.array_element().ok_or(Error::InvalidText)?, item.as_bytes())?;
                } else {
                    out.extend_from_slice(b"null");
                }
            }
            out.push(b']');
        }
        _ => json::format::append_string(value, true, out),
    }
    Ok(())
}
