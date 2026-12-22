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

//! PostgreSQL compares element values (NULL last), then the number of
//! elements, rank, all dimension lengths, and finally all lower bounds.
use super::{append_bytes, decode_signed, float_key, read_bytes, restore_float, take, Error};
use sql_types::postgres::{Array, ArrayDimension, FloatText, TupleId};
use sql_types::{Oid, SqlType};
use values::ScalarValue;

fn parse(field: &ScalarValue, ty: Oid) -> Result<Array, Error> {
    let bytes = field.as_bytes().ok().flatten().ok_or(Error::InvalidRow)?;
    let text = std::str::from_utf8(bytes).map_err(|_| Error::InvalidRow)?;
    Array::parse(text, ty).ok_or(Error::InvalidRow)
}

pub(super) fn append(out: &mut Vec<u8>, field: &ScalarValue, ty: Oid) -> Result<(), Error> {
    let array = parse(field, ty)?;
    out.push(0);
    for element in array.elements {
        let Some(s) = element else {
            out.push(2);
            continue;
        };
        out.push(1);
        match ty {
            Oid::INT2_ARRAY | Oid::INT4_ARRAY | Oid::INT8_ARRAY | Oid::OID_ARRAY => {
                out.extend_from_slice(&crate::key(s.parse().map_err(|_| Error::InvalidRow)?));
            }
            Oid::TID_ARRAY => {
                let tid = TupleId::parse(&s).ok_or(Error::InvalidRow)?;
                out.extend_from_slice(&crate::key(tid.packed()));
            }
            Oid::BOOL_ARRAY => out.push(u8::from(s == "t")),
            Oid::FLOAT4_ARRAY | Oid::FLOAT8_ARRAY => {
                out.extend_from_slice(&float_key(s.parse().map_err(|_| Error::InvalidRow)?));
            }
            _ => append_bytes(out, s.as_bytes()),
        }
    }
    out.push(0);
    out.push(array.dimensions.len() as u8);
    for dimension in &array.dimensions {
        out.extend_from_slice(&dimension.len.to_be_bytes());
    }
    for dimension in &array.dimensions {
        out.extend_from_slice(&(dimension.lower ^ i32::MIN).to_be_bytes());
    }
    Ok(())
}

pub(super) fn restore(key: &mut &[u8], ty: &SqlType) -> Result<ScalarValue, Error> {
    let mut elements = Vec::new();
    loop {
        match key.split_off_first().ok_or(Error::InvalidRow)? {
            0 => break,
            2 => {
                elements.push(None);
                continue;
            }
            1 => {}
            _ => return Err(Error::InvalidRow),
        }
        let value = match ty.oid() {
            Oid::INT2_ARRAY | Oid::INT4_ARRAY | Oid::INT8_ARRAY | Oid::OID_ARRAY => {
                decode_signed(&take::<8>(key)?)?.to_string()
            }
            Oid::TID_ARRAY => TupleId::unpack(decode_signed(&take::<8>(key)?)?)
                .ok_or(Error::InvalidRow)?
                .to_string(),
            Oid::BOOL_ARRAY => match key.split_off_first() {
                Some(0) => "f".into(),
                Some(1) => "t".into(),
                _ => return Err(Error::InvalidRow),
            },
            Oid::FLOAT4_ARRAY => FloatText(restore_float(key)? as f32).to_string(),
            Oid::FLOAT8_ARRAY => FloatText(restore_float(key)?).to_string(),
            _ => String::from_utf8(read_bytes(key)?.into_owned()).map_err(|_| Error::InvalidRow)?,
        };
        elements.push(Some(value));
    }
    let rank = usize::from(*key.split_off_first().ok_or(Error::InvalidRow)?);
    if rank > Array::MAX_DIMENSIONS {
        return Err(Error::InvalidRow);
    }
    let mut dimensions = Vec::with_capacity(rank);
    let mut count = usize::from(rank > 0);
    for _ in 0..rank {
        let len = i32::from_be_bytes(take(key)?);
        if len <= 0 {
            return Err(Error::InvalidRow);
        }
        count = count.checked_mul(len as usize).ok_or(Error::InvalidRow)?;
        dimensions.push(ArrayDimension { lower: 1, len });
    }
    if count != elements.len() {
        return Err(Error::InvalidRow);
    }
    for dim in &mut dimensions {
        dim.lower = i32::from_be_bytes(take(key)?) ^ i32::MIN;
    }
    let array = Array {
        elements,
        dimensions,
    };
    ScalarValue::from_bytes(ty, array.to_string().as_bytes()).map_err(|_| Error::InvalidRow)
}

// The sorted representation of a floating point array only loses the
// signs of its zeros. Ordinary arrays have no restoration bytes at all.
pub(super) fn save_zero_signs(
    field: &ScalarValue,
    ty: Oid,
    mut put: impl FnMut(&[u8]),
) -> Result<(), Error> {
    for s in parse(field, ty)?.elements.into_iter().flatten() {
        match s.as_str() {
            "0" => put(&[0]),
            "-0" => put(&[1]),
            _ => {}
        }
    }
    Ok(())
}

pub(super) fn complete(
    field: &mut ScalarValue,
    ty: &SqlType,
    image: &mut &[u8],
) -> Result<(), Error> {
    let mut array = parse(field, ty.oid())?;
    let mut changed = false;
    for s in array
        .elements
        .iter_mut()
        .flatten()
        .filter(|s| s.as_str() == "0")
    {
        match image.split_off_first() {
            Some(0) => {}
            Some(1) => {
                s.insert(0, '-');
                changed = true;
            }
            _ => return Err(Error::InvalidRow),
        }
    }
    if changed {
        *field = ScalarValue::from_bytes(ty, array.to_string().as_bytes())
            .map_err(|_| Error::InvalidRow)?;
    }
    Ok(())
}
