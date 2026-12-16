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
use super::{postgres, Error, Value};
use sql_types::postgres::{Builtin, TypeRef};

fn parse(bytes: &[u8]) -> Result<Vec<Option<Vec<u8>>>, Error> {
    row_data::record::parse(bytes).map_err(|_| Error::InvalidText)
}

fn decode(bytes: Option<Vec<u8>>, ty: TypeRef) -> Result<Value, Error> {
    let Some(bytes) = bytes else {
        return Ok(Value::Null);
    };
    let s = String::from_utf8(bytes).map_err(|_| Error::InvalidText)?;
    // A nested composite is already represented by its record text.
    let Some(target) = ty.builtin() else {
        parse(s.as_bytes())?;
        return Ok(postgres::text(s));
    };
    if matches!(target, Builtin::Varchar | Builtin::Bpchar)
        && ty.typmod >= 4
        && s.chars().count() > (ty.typmod - 4) as usize
    {
        return Err(Error::ValueTooLong);
    }
    postgres::convert(postgres::text(s), Builtin::Unknown, target, ty.typmod)
}

pub(super) fn field(value: Value, slot: usize, ty: TypeRef) -> Result<Value, Error> {
    if matches!(value, Value::Null) {
        return Ok(Value::Null);
    }
    let Value::Text(bytes, _) = value else {
        return Err(Error::TypeMismatch);
    };
    decode(
        parse(&bytes)?
            .into_iter()
            .nth(slot)
            .ok_or(Error::InvalidText)?,
        ty,
    )
}

pub fn normalize(value: &Value, types: &[TypeRef]) -> Result<Value, Error> {
    if matches!(value, Value::Null) {
        return Ok(Value::Null);
    }
    let Value::Text(bytes, _) = value else {
        return Err(Error::TypeMismatch);
    };
    if types.is_empty() && bytes.as_ref() == b"()" {
        return Ok(value.clone());
    }
    let fields = parse(bytes)?;
    if fields.len() != types.len() {
        return Err(Error::InvalidText);
    }
    let values = fields
        .into_iter()
        .zip(types.iter().copied())
        .map(|(field, ty)| decode(field, ty))
        .collect::<Result<Vec<_>, _>>()?;
    construct(values, types)
}

pub fn construct(values: Vec<Value>, types: &[TypeRef]) -> Result<Value, Error> {
    let mut result = vec![b'('];
    for (i, (v, ty)) in values.iter().zip(types).enumerate() {
        if i != 0 {
            result.push(b',')
        }
        if matches!(v, Value::Null) {
            continue;
        }
        let ty = ty.builtin().unwrap_or(Builtin::Text);
        let s = match v {
            Value::Signed(n) if ty == Builtin::Bool => {
                if *n == 0 {
                    "f".to_owned()
                } else {
                    "t".to_owned()
                }
            }
            _ => postgres::render(v, ty)?,
        };
        row_data::record::append(&mut result, s.as_bytes());
    }
    result.push(b')');
    Ok(postgres::text(
        String::from_utf8(result).map_err(|_| Error::InvalidText)?,
    ))
}
