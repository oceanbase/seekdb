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
use sql_types::postgres::{interval::Interval, time::Time, DateStyle, DateValue, Array, ArrayDimension, FloatText, Network, TupleId};
use sql_types::{Oid, SqlType};
use values::{Decimal, ScalarValue};

fn parse(field: &ScalarValue, ty: Oid) -> Result<Array, Error> {
    let bytes = field.as_bytes().ok().flatten().ok_or(Error::InvalidRow)?;
    let text = std::str::from_utf8(bytes).map_err(|_| Error::InvalidRow)?;
    Array::parse(text, ty).ok_or(Error::InvalidRow)
}

pub(super) fn append(out: &mut Vec<u8>, field: &ScalarValue, ty: &SqlType) -> Result<(), Error> {
    let members = ty.enum_element().and_then(SqlType::enum_members);
    let ty = ty.builtin().unwrap_or(Oid::TEXT_ARRAY);
    let array = parse(field, ty)?;
    out.push(0);
    append_elements(out, array, |out, s| {
        match ty {
            Oid::INT2_ARRAY
            | Oid::INT4_ARRAY
            | Oid::INT8_ARRAY
            | Oid::XID_ARRAY
            | Oid::OID_ARRAY
            | Oid::REGCLASS_ARRAY
            | Oid::REGTYPE_ARRAY => {
                out.extend_from_slice(&crate::key(s.parse().map_err(|_| Error::InvalidRow)?));
            }
            Oid::INT2_VECTOR_ARRAY | Oid::OID_VECTOR_ARRAY => {
                for n in s.split_ascii_whitespace() {
                    out.push(1);
                    out.extend_from_slice(&crate::key(n.parse().map_err(|_| Error::InvalidRow)?));
                }
                out.push(0);
            }
            Oid::DATE_ARRAY => {
                let date = values::array::date_value(s).ok_or(Error::InvalidRow)?;
                out.extend_from_slice(&crate::key(i64::from(date.days())));
            }
            Oid::TIME_ARRAY => {
                out.extend_from_slice(&crate::key(values::array::time_micros(s).ok_or(Error::InvalidRow)?));
            }
            Oid::TIMESTAMP_ARRAY | Oid::TIMESTAMPTZ_ARRAY => {
                let n = values::array::timestamp_micros(s).ok_or(Error::InvalidRow)?;
                out.extend_from_slice(&crate::key(n));
            }
            Oid::INET_ARRAY | Oid::CIDR_ARRAY => {
                let network = Network::parse(s, ty == Oid::CIDR_ARRAY).ok_or(Error::InvalidRow)?;
                let (v6, base, bits, host) = values::array::network_key(network);
                let width = if v6 { 16 } else { 4 };
                out.push(u8::from(v6));
                out.extend_from_slice(&base.to_be_bytes()[16 - width..]);
                out.push(bits);
                if !network.cidr {
                    out.extend_from_slice(
                        &host.to_be_bytes()[16 - width + usize::from(bits / 8)..],
                    );
                }
            }
            Oid::TID_ARRAY => {
                let tid = TupleId::parse(s).ok_or(Error::InvalidRow)?;
                out.extend_from_slice(&crate::key(tid.packed()));
            }
            Oid::BOOL_ARRAY => out.push(u8::from(s == "t")),
            Oid::FLOAT4_ARRAY | Oid::FLOAT8_ARRAY => {
                out.extend_from_slice(&float_key(s.parse().map_err(|_| Error::InvalidRow)?));
            }
            Oid::BPCHAR_ARRAY => append_bytes(out, s.trim_end_matches(' ').as_bytes()),
            Oid::NUM_RANGE_ARRAY | Oid::NUM_MULTIRANGE_ARRAY => {
                super::numeric_range::write(out, s, ty == Oid::NUM_MULTIRANGE_ARRAY)?;
            }
            Oid::NUMERIC_ARRAY => super::decimal_key(
                out,
                &Decimal::postgres_input(s).map_err(|_| Error::InvalidRow)?,
            ),
            Oid::JSONB_ARRAY => super::jsonb::write(out, s, 0)?,
            Oid::INTERVAL_ARRAY => {
                let span = Interval::from_storage(s).ok_or(Error::InvalidRow)?;
                out.extend_from_slice(&(span.key() ^ i128::MIN).to_be_bytes());
            }
            _ if let Some(members) = members => {
                let id = Oid(s.parse().map_err(|_| Error::InvalidRow)?);
                append_bytes(out, members.order_key(id).ok_or(Error::InvalidRow)?);
            }
            _ => append_bytes(out, s.as_bytes()),
        }
        Ok(())
    })
}

pub(in crate::keys) fn append_records(
    out: &mut Vec<u8>,
    bytes: &[u8],
    types: &[Oid],
) -> Result<(), Error> {
    let text = std::str::from_utf8(bytes).map_err(|_| Error::InvalidRow)?;
    let array = Array::parse(text, Oid::TEXT_ARRAY).ok_or(Error::InvalidRow)?;
    append_elements(out, array, |out, s| {
        super::append_record(out, s.as_bytes(), types)
    })
}

fn append_elements(
    out: &mut Vec<u8>,
    array: Array,
    mut emit: impl FnMut(&mut Vec<u8>, &str) -> Result<(), Error>,
) -> Result<(), Error> {
    for element in array.elements {
        let Some(s) = element else {
            out.push(2);
            continue;
        };
        out.push(1);
        emit(out, &s)?;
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
    let members = ty.enum_element().and_then(SqlType::enum_members);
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
            Oid::INT2_ARRAY
            | Oid::INT4_ARRAY
            | Oid::INT8_ARRAY
            | Oid::XID_ARRAY
            | Oid::OID_ARRAY
            | Oid::REGCLASS_ARRAY
            | Oid::REGTYPE_ARRAY => decode_signed(&take::<8>(key)?)?.to_string(),
            Oid::INT2_VECTOR_ARRAY | Oid::OID_VECTOR_ARRAY => {
                use std::fmt::Write;
                let mut s = String::new();
                loop {
                    match key.split_off_first() {
                        Some(0) => break,
                        Some(1) => {
                            if !s.is_empty() {
                                s.push(' ');
                            }
                            write!(s, "{}", decode_signed(&take::<8>(key)?)?)
                                .map_err(|_| Error::InvalidRow)?;
                        }
                        _ => return Err(Error::InvalidRow),
                    }
                }
                s
            }
            Oid::DATE_ARRAY => {
                let days = i32::try_from(decode_signed(&take::<8>(key)?)?).map_err(|_| Error::InvalidRow)?;
                DateValue::from_days(days).ok_or(Error::InvalidRow)?.text(DateStyle::Iso)
            }
            Oid::TIME_ARRAY => Time { micros: decode_signed(&take::<8>(key)?)?, east: None }.to_string(),
            Oid::TIMESTAMP_ARRAY | Oid::TIMESTAMPTZ_ARRAY => {
                values::array::timestamp_text(decode_signed(&take::<8>(key)?)?)
                    .ok_or(Error::InvalidRow)?
            }
            Oid::INET_ARRAY | Oid::CIDR_ARRAY => {
                let cidr = ty.oid() == Oid::CIDR_ARRAY;
                let width = match key.split_off_first() {
                    Some(0) => 4usize,
                    Some(1) => 16,
                    _ => return Err(Error::InvalidRow),
                };
                let mut bytes = [0; 16];
                bytes[16 - width..]
                    .copy_from_slice(key.split_off(..width).ok_or(Error::InvalidRow)?);
                let bits = *key.split_off_first().ok_or(Error::InvalidRow)?;
                if usize::from(bits) > width * 8 {
                    return Err(Error::InvalidRow);
                }
                if !cidr {
                    let len = width - usize::from(bits / 8);
                    let host = key.split_off(..len).ok_or(Error::InvalidRow)?;
                    for (b, h) in bytes[16 - len..].iter_mut().zip(host) {
                        *b |= h;
                    }
                }
                let address = if width == 16 {
                    std::net::IpAddr::from(bytes)
                } else {
                    std::net::IpAddr::from(
                        <[u8; 4]>::try_from(&bytes[12..]).map_err(|_| Error::InvalidRow)?,
                    )
                };
                Network::new(address, bits, cidr)
                    .ok_or(Error::InvalidRow)?
                    .to_string()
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
            Oid::NUM_RANGE_ARRAY | Oid::NUM_MULTIRANGE_ARRAY => {
                super::numeric_range::read(key, ty.oid() == Oid::NUM_MULTIRANGE_ARRAY)?
            }
            Oid::NUMERIC_ARRAY => super::restore_numeric(key)?
                .as_decimal()
                .ok()
                .flatten()
                .ok_or(Error::InvalidRow)?
                .to_sql_text(),
            Oid::JSONB_ARRAY => {
                let mut s = String::new();
                super::jsonb::read(key, &mut s, 0)?;
                s
            }
            Oid::INTERVAL_ARRAY => (i128::from_be_bytes(take(key)?) ^ i128::MIN).to_string(),
            _ if ty.record_element().is_some() => {
                let record = super::record::restore(key, &Oid::TEXT.sql_type())?;
                let bytes = record.as_bytes().ok().flatten().ok_or(Error::InvalidRow)?;
                std::str::from_utf8(bytes)
                    .map_err(|_| Error::InvalidRow)?
                    .to_owned()
            }
            _ if let Some(members) = members => members
                .by_order_key(&read_bytes(key)?)
                .ok_or(Error::InvalidRow)?
                .0
                .to_string(),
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

pub(super) fn needs_image(ty: Oid) -> bool {
    matches!(
        ty,
        Oid::FLOAT4_ARRAY
            | Oid::FLOAT8_ARRAY
            | Oid::NUMERIC_ARRAY
            | Oid::NUM_RANGE_ARRAY
            | Oid::NUM_MULTIRANGE_ARRAY
            | Oid::BPCHAR_ARRAY
            | Oid::JSONB_ARRAY
            | Oid::INTERVAL_ARRAY
    )
}

// The key already retains the element count and NULL positions. Store
// only what each element loses by normalization, in encounter order.
pub(super) fn save(field: &ScalarValue, ty: Oid, mut put: impl FnMut(&[u8])) -> Result<(), Error> {
    for s in parse(field, ty)?.elements.into_iter().flatten() {
        match ty {
            Oid::FLOAT4_ARRAY | Oid::FLOAT8_ARRAY => match s.as_str() {
                "0" => put(&[0]),
                "-0" => put(&[1]),
                _ => {}
            },
            Oid::BPCHAR_ARRAY => {
                let spaces = u32::try_from(s.len() - s.trim_end_matches(' ').len())
                    .map_err(|_| Error::RowTooLarge)?;
                put(&spaces.to_le_bytes());
            }
            Oid::NUMERIC_ARRAY | Oid::JSONB_ARRAY | Oid::NUM_RANGE_ARRAY | Oid::NUM_MULTIRANGE_ARRAY => super::jsonb::save_scales(&s, &mut put)?,
            Oid::INTERVAL_ARRAY => {
                let span = Interval::from_storage(&s).ok_or(Error::InvalidRow)?;
                put(&span.months.to_le_bytes());
                put(&span.days.to_le_bytes());
            }
            _ => return Err(Error::Unsupported),
        }
    }
    Ok(())
}

pub(super) fn save_records(
    field: &ScalarValue,
    types: &[Oid],
    put: &mut dyn FnMut(&[u8]),
) -> Result<(), Error> {
    for s in parse(field, Oid::TEXT_ARRAY)?
        .elements
        .into_iter()
        .flatten()
    {
        super::record::save(&ScalarValue::binary(s.into_bytes().into()), types, put)?;
    }
    Ok(())
}

pub(super) fn complete(
    field: &mut ScalarValue,
    ty: &SqlType,
    image: &mut &[u8],
) -> Result<(), Error> {
    let mut array = parse(field, ty.builtin().unwrap_or(Oid::TEXT_ARRAY))?;
    let mut changed = false;
    let mut remaining = storage_row::MAX_ROW_BYTES;
    for s in array.elements.iter_mut().flatten() {
        match ty.oid() {
            Oid::FLOAT4_ARRAY | Oid::FLOAT8_ARRAY => {
                if s != "0" {
                    continue;
                }
                match image.split_off_first() {
                    Some(0) => continue,
                    Some(1) => s.insert(0, '-'),
                    _ => return Err(Error::InvalidRow),
                }
            }
            Oid::BPCHAR_ARRAY => {
                let spaces = u32::from_le_bytes(take(image)?) as usize;
                if spaces == 0 {
                    continue;
                }
                if spaces > remaining {
                    return Err(Error::InvalidRow);
                }
                s.extend(std::iter::repeat_n(' ', spaces));
            }
            Oid::NUMERIC_ARRAY | Oid::JSONB_ARRAY | Oid::NUM_RANGE_ARRAY | Oid::NUM_MULTIRANGE_ARRAY => {
                let Some(original) = super::jsonb::restore_scales(s, image)? else {
                    continue;
                };
                *s = original;
            }
            Oid::INTERVAL_ARRAY => {
                let mut span = Interval {
                    months: i32::from_le_bytes(take(image)?),
                    days: i32::from_le_bytes(take(image)?),
                    micros: 0,
                };
                let total = s.parse::<i128>().map_err(|_| Error::InvalidRow)?;
                span.micros = total
                    .checked_sub(span.key())
                    .and_then(|n| i64::try_from(n).ok())
                    .ok_or(Error::InvalidRow)?;
                *s = span.to_string();
            }
            _ if ty.record_element().is_some() => {
                let mut record = ScalarValue::binary(s.as_bytes().into());
                super::record::complete(&mut record, &Oid::TEXT.sql_type(), image)?;
                let bytes = record.as_bytes().ok().flatten().ok_or(Error::InvalidRow)?;
                *s = std::str::from_utf8(bytes)
                    .map_err(|_| Error::InvalidRow)?
                    .to_owned();
            }
            _ => return Err(Error::Unsupported),
        }
        remaining = remaining.checked_sub(s.len()).ok_or(Error::RowTooLarge)?;
        changed = true;
    }
    if changed {
        *field = ScalarValue::from_bytes(ty, array.to_string().as_bytes())
            .map_err(|_| Error::InvalidRow)?;
    }
    Ok(())
}
