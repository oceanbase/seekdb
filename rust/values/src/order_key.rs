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

//! Prefix-free encodings ordered by SQL value, independent of display precision.
use crate::{Decimal, Error};
use sql_types::{postgres::Array, Oid};
use std::cmp::Ordering;

pub fn signed(value: i64) -> [u8; 8] {
    ((value as u64) ^ (1 << 63)).to_be_bytes()
}

pub fn append_bytes(key: &mut Vec<u8>, bytes: &[u8]) {
    for &byte in bytes {
        key.push(byte);
        if byte == 0 {
            key.push(255);
        }
    }
    key.extend_from_slice(&[0, 0]);
}

/// Encode significant digits in scientific order. A terminator sorts a
/// prefix before a greater magnitude. Complement negative magnitudes so
/// lexicographic order matches SQL comparison independently of display scale.
pub fn decimal_key(key: &mut Vec<u8>, value: &Decimal) {
    if value.is_zero() {
        key.push(1);
        return;
    }
    let negative = value.is_negative();
    key.push(if negative { 0 } else { 2 });
    let start = key.len();
    let text = value.to_sql_text();
    let number = text.trim_start_matches('-');
    let point = number.find('.').unwrap_or(number.len());
    let digits = number.replace('.', "");
    let significant = digits.trim_start_matches('0');
    let exponent = point as i16 - (digits.len() - significant.len()) as i16;
    key.extend_from_slice(&((exponent as u16) ^ 0x8000).to_be_bytes());
    key.extend_from_slice(significant.trim_end_matches('0').as_bytes());
    key.push(0);
    if negative {
        for byte in &mut key[start..] {
            *byte = !*byte;
        }
    }
}

pub fn float_key(n: f64) -> [u8; 8] {
    let bits = if n == 0.0 {
        0
    } else if n.is_nan() {
        f64::NAN.to_bits()
    } else {
        n.to_bits()
    };
    (if bits >> 63 == 1 {
        !bits
    } else {
        bits ^ (1 << 63)
    })
    .to_be_bytes()
}

pub fn append_array<E>(
    key: &mut Vec<u8>,
    array: &Array,
    mut append: impl FnMut(&mut Vec<u8>, &str) -> Result<(), E>,
) -> Result<(), E> {
    // The end marker precedes any next element. NULL elements sort last.
    // Equal contents compare by rank, lengths, then lower bounds.
    for item in &array.elements {
        if let Some(value) = item {
            key.push(1);
            append(key, value)?;
        } else {
            key.push(2);
        }
    }
    key.push(0);
    key.push(array.dimensions.len() as u8);
    for dim in &array.dimensions {
        key.extend_from_slice(&signed(dim.len as i64));
    }
    for dim in &array.dimensions {
        key.extend_from_slice(&signed(i64::from(dim.lower)));
    }
    Ok(())
}

pub enum ArrayElement<'a> {
    Integer(i64),
    Numeric(Decimal),
    Float(f64),
    Text(&'a [u8]),
}

#[derive(Clone, Copy)]
pub struct ArrayOrder(Oid);

impl ArrayOrder {
    pub fn new(ty: Oid) -> Option<Self> {
        match ty {
            Oid::INT2_ARRAY
            | Oid::INT4_ARRAY
            | Oid::INT8_ARRAY
            | Oid::OID_ARRAY
            | Oid::REGCLASS_ARRAY
            | Oid::NUMERIC_ARRAY
            | Oid::FLOAT4_ARRAY
            | Oid::FLOAT8_ARRAY
            | Oid::TEXT_ARRAY => Some(Self(ty)),
            _ => None,
        }
    }

    pub fn compare(self, left: &[u8], right: &[u8]) -> Result<Ordering, Error> {
        let mut a = Vec::new();
        let mut b = Vec::new();
        self.append(&mut a, left)?;
        self.append(&mut b, right)?;
        Ok(a.cmp(&b))
    }

    pub fn parse(self, bytes: &[u8]) -> Result<Array, Error> {
        let text = std::str::from_utf8(bytes).map_err(|_| Error::InvalidRow)?;
        Array::parse(text, self.0).ok_or(Error::InvalidRow)
    }

    pub fn element(self, value: &str) -> Result<ArrayElement<'_>, Error> {
        let ty = self.0.array_element().ok_or(Error::TypeMismatch)?;
        let value = Array::element_key(ty, value);
        Ok(match ty {
            Oid::NUMERIC => ArrayElement::Numeric(
                Decimal::from_sql_text(value.as_bytes()).map_err(|_| Error::InvalidRow)?,
            ),
            Oid::FLOAT4 => ArrayElement::Float(f64::from(
                value.parse::<f32>().map_err(|_| Error::InvalidRow)?,
            )),
            Oid::FLOAT8 => ArrayElement::Float(value.parse().map_err(|_| Error::InvalidRow)?),
            Oid::TEXT => ArrayElement::Text(value.as_bytes()),
            _ => ArrayElement::Integer(value.parse().map_err(|_| Error::InvalidRow)?),
        })
    }

    pub fn append(self, key: &mut Vec<u8>, bytes: &[u8]) -> Result<(), Error> {
        append_array(key, &self.parse(bytes)?, |key, value| {
            match self.element(value)? {
                ArrayElement::Numeric(n) => decimal_key(key, &n),
                ArrayElement::Float(n) => key.extend_from_slice(&float_key(n)),
                ArrayElement::Text(s) => append_bytes(key, s),
                ArrayElement::Integer(n) => key.extend_from_slice(&signed(n)),
            }
            Ok(())
        })
    }
}
