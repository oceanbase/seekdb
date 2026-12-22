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

//! A named record is a single SQL field. Its stored spelling does not
//! define numeric order. Keep member tags so projection and size estimation
//! can recover the record without resolving a catalog during a raw read.
use super::{take, Error, KeyFormat, KeyOrder};
use sql_types::{postgres::FloatText, Oid, SqlType};
use values::{Decimal, ScalarValue};

const END: u16 = 0;
const NULL: u16 = u16::MAX;

fn parts(field: &ScalarValue) -> Result<Vec<Option<Vec<u8>>>, Error> {
    let bytes = field.as_bytes().ok().flatten().ok_or(Error::InvalidRow)?;
    values::record::parse(bytes).map_err(|_| Error::InvalidRow)
}

// The SQL record constructor already canonicalizes bytea, UUID, boolean
// and text fields. Preserve these spellings with a bytewise comparator.
fn carrier(ty: Oid) -> Oid {
    match ty {
        Oid::INT2 | Oid::INT4 | Oid::INT8 | Oid::OID => Oid::INT8,
        Oid::BPCHAR
        | Oid::NUMERIC
        | Oid::FLOAT4
        | Oid::FLOAT8
        | Oid::JSONB
        | Oid::TSVECTOR
        | Oid::TIME_WITH_TIME_ZONE
        | Oid::INTERVAL => ty,
        _ if values::array::supports_builtin(ty) => ty,
        _ => Oid::BYTEA,
    }
}

fn scalar(bytes: &[u8], oid: Oid) -> Result<ScalarValue, Error> {
    let text = || std::str::from_utf8(bytes).map_err(|_| Error::InvalidRow);
    Ok(match oid {
        Oid::INT8 => ScalarValue::bigint(text()?.parse().map_err(|_| Error::InvalidRow)?),
        Oid::NUMERIC => {
            ScalarValue::decimal(Decimal::from_sql_text(bytes).map_err(|_| Error::InvalidRow)?)
                .map_err(|_| Error::InvalidRow)?
        }
        Oid::FLOAT4 => ScalarValue::float(text()?.parse().map_err(|_| Error::InvalidRow)?),
        Oid::FLOAT8 => ScalarValue::double(text()?.parse().map_err(|_| Error::InvalidRow)?),
        _ => ScalarValue::binary(bytes.into()),
    })
}

fn display(value: &ScalarValue, oid: Oid) -> Result<Vec<u8>, Error> {
    Ok(match oid {
        Oid::INT8 => value
            .as_i64()
            .ok()
            .flatten()
            .ok_or(Error::InvalidRow)?
            .to_string()
            .into_bytes(),
        Oid::NUMERIC => value
            .as_decimal()
            .ok()
            .flatten()
            .ok_or(Error::InvalidRow)?
            .to_sql_text()
            .into_bytes(),
        Oid::FLOAT4 | Oid::FLOAT8 => {
            let n = value.as_float().ok().flatten().ok_or(Error::InvalidRow)?;
            if oid == Oid::FLOAT4 {
                FloatText(n as f32).to_string()
            } else {
                FloatText(n).to_string()
            }
            .into_bytes()
        }
        _ => value
            .as_bytes()
            .ok()
            .flatten()
            .ok_or(Error::InvalidRow)?
            .to_vec(),
    })
}

pub(in crate::keys) fn append_record(
    key: &mut Vec<u8>,
    bytes: &[u8],
    types: &[Oid],
) -> Result<(), Error> {
    let fields = if types.is_empty() && bytes == b"()" {
        Vec::new()
    } else {
        values::record::parse(bytes).map_err(|_| Error::InvalidRow)?
    };
    if fields.len() != types.len() {
        return Err(Error::InvalidRow);
    }
    for (item, &ty) in fields.into_iter().zip(types) {
        let Some(bytes) = item else {
            key.extend_from_slice(&NULL.to_be_bytes());
            continue;
        };
        let oid = carrier(ty);
        key.extend_from_slice(&(oid.0 as u16).to_be_bytes());
        let format = KeyFormat::new(&oid.sql_type(), KeyOrder::default());
        format.append(key, &scalar(&bytes, oid)?)?;
    }
    key.extend_from_slice(&END.to_be_bytes());
    Ok(())
}

pub(super) fn restore(key: &mut &[u8], ty: &SqlType) -> Result<ScalarValue, Error> {
    let mut result = vec![b'('];
    let mut first = true;
    loop {
        let tag = u16::from_be_bytes(take(key)?);
        if tag == END {
            break;
        }
        if !first {
            result.push(b',');
        }
        first = false;
        if tag == NULL {
            continue;
        }
        let oid = Oid(tag.into());
        if oid != carrier(oid) || key.first() != Some(&0) {
            return Err(Error::InvalidRow);
        }
        let mut value = ScalarValue::NULL;
        super::restore(key, &oid.sql_type(), &mut value)?;
        if oid == Oid::INTERVAL {
            // Calendar components are restored by the side data below.
            values::record::append(&mut result, b"");
        } else {
            values::record::append(&mut result, &display(&value, oid)?);
        }
    }
    result.push(b')');
    ScalarValue::from_bytes(ty, &result).map_err(|_| Error::InvalidRow)
}

pub(super) fn save(
    field: &ScalarValue,
    types: &[Oid],
    put: &mut dyn FnMut(&[u8]),
) -> Result<(), Error> {
    let fields = if types.is_empty() && field.as_bytes().ok().flatten() == Some(b"()") {
        Vec::new()
    } else {
        parts(field)?
    };
    if fields.len() != types.len() {
        return Err(Error::InvalidRow);
    }
    for (i, (item, &ty)) in fields.into_iter().zip(types).enumerate() {
        let Some(bytes) = item else { continue };
        let oid = carrier(ty);
        let format = KeyFormat::new(&oid.sql_type(), KeyOrder::default());
        if !format.needs_image() {
            continue;
        }
        let pos = u16::try_from(i + 1).map_err(|_| Error::RowTooLarge)?;
        put(&pos.to_le_bytes());
        put(&(oid.0 as u16).to_le_bytes());
        if oid == Oid::INTERVAL {
            let len = u32::try_from(bytes.len()).map_err(|_| Error::RowTooLarge)?;
            put(&len.to_le_bytes());
            put(&bytes);
        } else {
            format.save(&scalar(&bytes, oid)?, &mut *put)?;
        }
    }
    put(&END.to_le_bytes());
    Ok(())
}

pub(super) fn complete(
    field: &mut ScalarValue,
    ty: &SqlType,
    image: &mut &[u8],
) -> Result<(), Error> {
    let mut pos = u16::from_le_bytes(take(image)?);
    if pos == END {
        return Ok(());
    }
    let mut fields = parts(field)?;
    while pos != END {
        let bytes = fields
            .get_mut(usize::from(pos) - 1)
            .and_then(Option::as_mut)
            .ok_or(Error::InvalidRow)?;
        let oid = Oid(u16::from_le_bytes(take(image)?).into());
        if oid != carrier(oid) {
            return Err(Error::InvalidRow);
        }
        if oid == Oid::INTERVAL {
            let len = u32::from_le_bytes(take(image)?) as usize;
            *bytes = image.split_off(..len).ok_or(Error::InvalidRow)?.to_vec();
        } else {
            let mut value = scalar(bytes, oid)?;
            super::complete(&oid.sql_type(), &mut value, image)?;
            *bytes = display(&value, oid)?;
        }
        pos = u16::from_le_bytes(take(image)?);
    }
    let mut result = vec![b'('];
    for (i, item) in fields.into_iter().enumerate() {
        if i != 0 {
            result.push(b',');
        }
        if let Some(bytes) = item {
            values::record::append(&mut result, &bytes);
        }
    }
    result.push(b')');
    *field = ScalarValue::from_bytes(ty, &result).map_err(|_| Error::InvalidRow)?;
    Ok(())
}
