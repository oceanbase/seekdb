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

//! Ordered scalar components shared by index writes, probes and scan bounds.
mod array;
mod jsonb;
mod record;
mod numeric_range;
use super::{Error, KeyOrder};
pub(super) use array::append_records;
use charset::{Padding, TextCollation};
pub(super) use record::append_record;
use sql_types::{
    postgres::{time::Time, TsVector},
    Oid, SqlType,
};
use values::ScalarValue;

/// Shared by compact clustered keys, index locators and signed tuple components.
pub fn key(value: i64) -> [u8; 8] {
    (value ^ i64::MIN).to_be_bytes()
}

pub fn decode_signed(bytes: &[u8]) -> Result<i64, Error> {
    Ok(i64::from_be_bytes(bytes.try_into().map_err(|_| Error::InvalidRow)?) ^ i64::MIN)
}

#[derive(Clone, Default)]
enum Encoding {
    #[default]
    Scalar,
    Text(TextCollation, Padding, Oid),
    Interval,
    TimeTz,
    TsVector,
    Jsonb,
    Record(Option<std::sync::Arc<[Oid]>>),
    RecordArray(std::sync::Arc<[Oid]>),
    Enum(SqlType),
    Array(SqlType),
    Numeric,
    NumericRange(bool),
    Float4,
    Float8,
}

/// The catalog resolves the declaration and ordering once per component.
/// A probe can arrive with a narrower type than the indexed column.
#[derive(Clone, Default)]
pub struct KeyFormat {
    pub order: KeyOrder,
    encoding: Encoding,
}

// Numeric range arrays use the SQL range comparator and the same ordered
// bound encoding as scalar ranges, including for foreign-key probes.
pub(super) fn supports_array_key(ty: &SqlType) -> bool {
    matches!(ty.builtin(), Some(Oid::NUM_RANGE_ARRAY | Oid::NUM_MULTIRANGE_ARRAY))
        || values::array::supports_order(ty)
}

impl KeyFormat {
    /// Allow range scans and sort elision only for components with the
    /// resolved SQL comparator. Other types may still support equality.
    pub fn supports_order(ty: &SqlType) -> bool {
        let ty = ty.base_type();
        ty.is_signed_integer()
            || ty.is_floating()
            || ty.is_decimal()
            || ty.is_named_enum()
            || ty.is_binary_string()
            || supports_array_key(ty)
            || matches!(
                ty.builtin(),
                Some(
                    Oid::TEXT
                        | Oid::VARCHAR
                        | Oid::NAME
                        | Oid::BPCHAR
                        | Oid::CHAR
                        | Oid::TIME
                        | Oid::TIME_WITH_TIME_ZONE
                        | Oid::JSONB
                        | Oid::TSVECTOR
                        | Oid::INTERVAL
                )
            )
    }

    pub(crate) fn record(types: std::sync::Arc<[Oid]>, array: bool, order: KeyOrder) -> Self {
        Self {
            order,
            encoding: if array {
                Encoding::RecordArray(types)
            } else {
                Encoding::Record(Some(types))
            },
        }
    }

    pub(super) fn collation(&self) -> Option<Oid> {
        match self.encoding {
            Encoding::Text(_, _, oid) => Some(oid),
            _ => None,
        }
    }

    pub fn new(ty: &SqlType, order: KeyOrder) -> Self {
        let ty = ty.base_type();
        if let Some(oid) = ty.domain_array_storage() {
            return Self::new(&oid.sql_type(), order);
        }
        let encoding = match ty.builtin() {
            Some(Oid::INTERVAL) => Encoding::Interval,
            Some(Oid::JSONB) => Encoding::Jsonb,
            Some(Oid::TSVECTOR) => Encoding::TsVector,
            Some(Oid::TIME_WITH_TIME_ZONE) => Encoding::TimeTz,
            _ if ty.is_composite() || ty.record_element().is_some() => Encoding::Record(None),
            _ if ty.is_named_enum() => Encoding::Enum(ty.clone()),
            _ if supports_array_key(ty) => Encoding::Array(ty.clone()),
            Some(Oid::NUMERIC) => Encoding::Numeric,
            Some(oid @ (Oid::NUM_RANGE | Oid::NUM_MULTIRANGE)) => Encoding::NumericRange(oid.is_multirange()),
            Some(Oid::FLOAT4) => Encoding::Float4,
            Some(Oid::FLOAT8) => Encoding::Float8,
            _ if let Some(collation) = ty.text_collation() => {
                let padding = if ty.is_char() {
                    Padding::TrimTrailingSpaces
                } else {
                    Padding::Preserve
                };
                Encoding::Text(collation, padding, ty.collation_oid())
            }
            _ => Encoding::Scalar,
        };
        Self { order, encoding }
    }

    pub(crate) fn needs_image(&self) -> bool {
        // These sort keys lose calendar units, padding, scale or the sign of zero.
        // Only ascending tuple columns participate in covering scans.
        self.order == KeyOrder::default()
            && (self.compact_image() || matches!(self.encoding, Encoding::Interval))
    }

    pub fn append(&self, key: &mut Vec<u8>, field: &ScalarValue) -> Result<(), Error> {
        let start = key.len();
        if field.is_null() {
            key.push(1);
        } else {
            match self.encoding {
                Encoding::NumericRange(multi) => numeric_range::append(key, field, multi)?,
                Encoding::Interval => append_interval(key, field)?,
                Encoding::Enum(ref ty) => {
                    let member = field.enum_member().ok_or(Error::InvalidRow)?;
                    let bytes = ty
                        .enum_members()
                        .and_then(|m| m.order_key(member))
                        .ok_or(Error::InvalidRow)?;
                    key.push(0);
                    append_bytes(key, bytes);
                }
                Encoding::Record(ref types) => {
                    key.push(0);
                    let bytes = field.as_bytes().ok().flatten().ok_or(Error::InvalidRow)?;
                    append_record(key, bytes, types.as_deref().ok_or(Error::Unsupported)?)?
                }
                Encoding::RecordArray(ref types) => {
                    key.push(0);
                    let bytes = field.as_bytes().ok().flatten().ok_or(Error::InvalidRow)?;
                    append_records(key, bytes, types)?
                }
                Encoding::Jsonb => jsonb::append(key, field)?,
                Encoding::TsVector => {
                    let input = field.as_bytes().ok().flatten().ok_or(Error::InvalidRow)?;
                    let text = std::str::from_utf8(input).map_err(|_| Error::InvalidRow)?;
                    let vector = TsVector::parse(text).map_err(|_| Error::InvalidRow)?;
                    key.push(0);
                    vector.append_key(key);
                }
                Encoding::TimeTz => {
                    let input = field.as_bytes().ok().flatten().ok_or(Error::InvalidRow)?;
                    let text = std::str::from_utf8(input).map_err(|_| Error::InvalidRow)?;
                    let time = Time::from_storage(text, true).map_err(|_| Error::InvalidRow)?;
                    let (micros, west) = time.order_key();
                    key.push(0);
                    key.extend_from_slice(&crate::key(micros));
                    key.extend_from_slice(&(west ^ i32::MIN).to_be_bytes());
                }
                Encoding::Array(ref ty) => array::append(key, field, ty)?,
                Encoding::Text(collation, padding, _) => {
                    let bytes = field.as_bytes().ok().flatten().ok_or(Error::InvalidRow)?;
                    key.push(0);
                    append_bytes(key, collation.sort_key(bytes, padding));
                }
                Encoding::Numeric if let Ok(Some(n)) = field.as_i64() => {
                    key.push(0);
                    decimal_key(key, &values::Decimal::from_integer(n.into()));
                }
                Encoding::Float4 if let Ok(Some(n)) = field.as_i64() => {
                    append(key, &ScalarValue::float(n as f32))?
                }
                Encoding::Float8 if let Ok(Some(n)) = field.as_i64() => {
                    append(key, &ScalarValue::double(n as f64))?
                }
                _ => append(key, field)?,
            }
        }
        self.order.apply(&mut key[start..]);
        Ok(())
    }
}

/// Consume one ascending component. Interval images travel separately. Decimal, CHAR and floating point values are completed by
/// the compact restoration data when a caller selects the column.
pub(crate) fn restore(key: &mut &[u8], ty: &SqlType, value: &mut ScalarValue) -> Result<(), Error> {
    let ty = ty.base_type();
    if let Some(oid) = ty.domain_array_storage() {
        return restore(key, &oid.sql_type(), value);
    }
    match key.split_off_first().ok_or(Error::InvalidRow)? {
        1 => *value = ScalarValue::NULL,
        0 if ty.is_signed_integer() => {
            *value =
                ScalarValue::bigint(decode_signed(key.split_off(..8).ok_or(Error::InvalidRow)?)?);
            value.validate_type(ty).map_err(|_| Error::InvalidRow)?;
        }
        0 if ty.is_named_enum() => {
            let bytes = read_bytes(key)?;
            let member = ty
                .enum_members()
                .and_then(|m| m.by_order_key(&bytes))
                .ok_or(Error::InvalidRow)?;
            *value = ScalarValue::named_enum(ty, member).map_err(|_| Error::InvalidRow)?;
        }
        0 if ty.is_composite() => *value = record::restore(key, ty)?,
        0 if ty.builtin() == Some(Oid::JSONB) => *value = jsonb::restore(key, ty)?,
        0 if ty.builtin() == Some(Oid::TSVECTOR) => {
            let vector = TsVector::read_key(key).ok_or(Error::InvalidRow)?;
            *value = ScalarValue::from_bytes(ty, vector.to_string().as_bytes())
                .map_err(|_| Error::InvalidRow)?;
        }
        0 if ty.builtin() == Some(Oid::TIME_WITH_TIME_ZONE) => {
            let utc = decode_signed(key.split_off(..8).ok_or(Error::InvalidRow)?)?;
            let west = i32::from_be_bytes(take(key)?) ^ i32::MIN;
            let micros = utc
                .checked_sub(i64::from(west) * 1_000_000)
                .filter(|m| (0..=86_400_000_000).contains(m))
                .ok_or(Error::InvalidRow)?;
            let time = Time {
                micros,
                east: Some(west.checked_neg().ok_or(Error::InvalidRow)?),
            };
            *value = ScalarValue::from_bytes(ty, time.to_string().as_bytes())
                .map_err(|_| Error::InvalidRow)?;
        }
        0 if ty.builtin() == Some(Oid::INTERVAL) => {
            key.split_off(..16).ok_or(Error::InvalidRow)?;
        }
        0 if ty.is_floating() => {
            let n = restore_float(key)?;
            *value = if ty.is_f32() {
                ScalarValue::float(n as f32)
            } else {
                ScalarValue::double(n)
            };
        }
        0 if matches!(ty.builtin(), Some(Oid::NUM_RANGE | Oid::NUM_MULTIRANGE)) => {
            *value = numeric_range::restore(key, ty)?;
        }
        0 if ty.is_decimal() => *value = restore_numeric(key)?,
        0 if supports_array_key(ty) || ty.record_element().is_some() => {
            *value = array::restore(key, ty)?
        }
        0 => {
            let bytes = read_bytes(key)?;
            *value = ScalarValue::from_bytes(ty, &bytes).map_err(|_| Error::InvalidRow)?;
        }
        _ => return Err(Error::InvalidRow),
    }
    Ok(())
}

/// Borrow the common case directly. Escaped NULs alone need unescaping.
fn read_bytes<'a>(key: &mut &'a [u8]) -> Result<std::borrow::Cow<'a, [u8]>, Error> {
    let mut result = Vec::new();
    loop {
        let len = key
            .iter()
            .position(|&byte| byte == 0)
            .ok_or(Error::InvalidRow)?;
        let (head, rest) = key.split_at(len);
        let suffix = rest.get(1).ok_or(Error::InvalidRow)?;
        *key = &rest[2..];
        match suffix {
            0 if result.is_empty() => return Ok(std::borrow::Cow::Borrowed(head)),
            0 => {
                result.extend_from_slice(head);
                return Ok(std::borrow::Cow::Owned(result));
            }
            255 => {
                result.extend_from_slice(head);
                result.push(0);
            }
            _ => return Err(Error::InvalidRow),
        }
    }
}

fn take<const N: usize>(bytes: &mut &[u8]) -> Result<[u8; N], Error> {
    let (head, rest) = bytes.split_first_chunk().ok_or(Error::InvalidRow)?;
    *bytes = rest;
    Ok(*head)
}

fn restore_numeric(key: &mut &[u8]) -> Result<ScalarValue, Error> {
    use values::Decimal;
    let decimal = match *key.split_off_first().ok_or(Error::InvalidRow)? {
        0 => Decimal::from_sql_text(b"-Infinity"),
        2 => Ok(Decimal::from_integer(0)),
        4 => Decimal::from_sql_text(b"Infinity"),
        5 => Ok(Decimal::nan()),
        class @ (1 | 3) => {
            let mask = if class == 1 { 255 } else { 0 };
            let exponent = i32::from_be_bytes(take::<4>(key)?.map(|b| b ^ mask)) ^ i32::MIN;
            let len = key
                .iter()
                .position(|&b| b == mask)
                .ok_or(Error::InvalidRow)?;
            if len == 0
                || len > Decimal::MAX_INTEGER_DIGITS + usize::from(values::decimal::MAX_SCALE)
            {
                return Err(Error::InvalidRow);
            }
            // Up to 38 significant or whole digits fit in i128. Recover
            // directly without constructing and parsing a SQL exponent.
            if len <= 38 && exponent <= 38 {
                let mut coefficient = 0i128;
                for &byte in &key[..len] {
                    let digit = byte ^ mask;
                    if !digit.is_ascii_digit() {
                        return Err(Error::InvalidRow);
                    }
                    coefficient = coefficient * 10 + i128::from(digit - b'0');
                }
                let shift = exponent.checked_sub(len as i32).ok_or(Error::InvalidRow)?;
                let scale = if shift > 0 {
                    coefficient *= 10i128.pow(shift as u32);
                    0
                } else {
                    u16::try_from(shift.unsigned_abs()).map_err(|_| Error::InvalidRow)?
                };
                if class == 1 {
                    coefficient = -coefficient;
                }
                *key = &key[len + 1..];
                let decimal =
                    Decimal::numeric(coefficient.into(), scale).map_err(|_| Error::InvalidRow)?;
                return ScalarValue::decimal(decimal).map_err(|_| Error::InvalidRow);
            }
            let mut text = String::with_capacity(len + 10);
            if class == 1 {
                text.push('-');
            }
            for &byte in &key[..len] {
                let digit = byte ^ mask;
                if !digit.is_ascii_digit() {
                    return Err(Error::InvalidRow);
                }
                text.push(char::from(digit));
            }
            *key = &key[len + 1..];
            let shift = exponent.checked_sub(len as i32).ok_or(Error::InvalidRow)?;
            if shift != 0 {
                text.push('e');
                text.push_str(&shift.to_string());
            }
            Decimal::postgres_input(&text)
        }
        _ => return Err(Error::InvalidRow),
    }
    .map_err(|_| Error::InvalidRow)?;
    ScalarValue::decimal(decimal).map_err(|_| Error::InvalidRow)
}

/// The component and its type determine how many additional bytes are
/// required. Keep ordinary floats and all reversible types payload-free.
impl KeyFormat {
    pub(crate) fn compact_image(&self) -> bool {
        matches!(
            self.encoding,
            Encoding::Text(_, Padding::TrimTrailingSpaces, _)
                | Encoding::Record(_)
                | Encoding::RecordArray(_)
                | Encoding::Jsonb
                | Encoding::Numeric
                | Encoding::NumericRange(_)
                | Encoding::Float4
                | Encoding::Float8
        ) || matches!(self.encoding, Encoding::Array(ref ty) if array::needs_image(ty.oid()))
    }

    pub(crate) fn save(
        &self,
        field: &ScalarValue,
        mut put: impl FnMut(&[u8]),
    ) -> Result<(), Error> {
        match self.encoding {
            Encoding::Text(collation, Padding::TrimTrailingSpaces, _) => {
                let bytes = field.as_bytes().ok().flatten().ok_or(Error::InvalidRow)?;
                let trimmed = collation.sort_key(bytes, Padding::TrimTrailingSpaces);
                let spaces =
                    u32::try_from(bytes.len() - trimmed.len()).map_err(|_| Error::RowTooLarge)?;
                put(&spaces.to_le_bytes());
            }
            Encoding::Numeric => {
                let n = field.as_decimal().ok().flatten().ok_or(Error::InvalidRow)?;
                put(&n.scale().to_le_bytes());
            }
            Encoding::Record(ref types) => {
                record::save(field, types.as_deref().ok_or(Error::Unsupported)?, &mut put)?
            }
            Encoding::RecordArray(ref types) => array::save_records(field, types, &mut put)?,
            Encoding::Jsonb | Encoding::NumericRange(_) => jsonb::save(field, put)?,
            Encoding::Array(ref ty) if array::needs_image(ty.oid()) => {
                array::save(field, ty.oid(), put)?;
            }
            Encoding::Float4 | Encoding::Float8 => {
                let n = field.as_float().ok().flatten().ok_or(Error::InvalidRow)?;
                if n == 0.0 {
                    put(&[u8::from(n.is_sign_negative())]);
                }
                if n.is_nan() {
                    put(&n.to_le_bytes());
                }
            }
            _ => {}
        }
        Ok(())
    }
}

pub(crate) fn complete(
    ty: &SqlType,
    field: &mut ScalarValue,
    image: &mut &[u8],
) -> Result<(), Error> {
    let ty = ty.base_type();
    if field.is_null() {
        return Ok(());
    }
    if let Some(oid) = ty.domain_array_storage() {
        return complete(&oid.sql_type(), field, image);
    }
    if ty.is_decimal() {
        let scale = u16::from_le_bytes(take(image)?);
        let n = field.as_decimal().ok().flatten().ok_or(Error::InvalidRow)?;
        if scale < n.scale() || scale > values::decimal::MAX_SCALE {
            return Err(Error::InvalidRow);
        }
        if n.scale() != scale {
            let number = n
                .rescale(i32::from(scale), false)
                .map_err(|_| Error::InvalidRow)?;
            *field = ScalarValue::decimal(number).map_err(|_| Error::InvalidRow)?;
        }
    } else if ty.is_composite() {
        record::complete(field, ty, image)?;
    } else if matches!(ty.builtin(), Some(Oid::JSONB | Oid::NUM_RANGE | Oid::NUM_MULTIRANGE)) {
        jsonb::complete(field, ty, image)?;
    } else if ty.is_char() {
        let spaces = u32::from_le_bytes(take(image)?) as usize;
        if spaces != 0 {
            let trimmed = field.as_bytes().ok().flatten().ok_or(Error::InvalidRow)?;
            let len = trimmed
                .len()
                .checked_add(spaces)
                .filter(|&n| n <= storage_row::MAX_ROW_BYTES)
                .ok_or(Error::InvalidRow)?;
            let mut bytes = Vec::with_capacity(len);
            bytes.extend_from_slice(trimmed);
            bytes.resize(len, b' ');
            *field = ScalarValue::from_bytes(ty, &bytes).map_err(|_| Error::InvalidRow)?;
        }
    } else if ty.builtin().is_some_and(array::needs_image) || ty.record_element().is_some() {
        array::complete(field, ty, image)?;
    } else if ty.is_floating() {
        let n = field.as_float().ok().flatten().ok_or(Error::InvalidRow)?;
        let n = if n == 0.0 {
            match image.split_off_first() {
                Some(0) => 0.0,
                Some(1) => -0.0,
                _ => return Err(Error::InvalidRow),
            }
        } else if n.is_nan() {
            let original = f64::from_le_bytes(take(image)?);
            if !original.is_nan() {
                return Err(Error::InvalidRow);
            }
            original
        } else {
            return Ok(());
        };
        *field = if ty.is_f32() {
            ScalarValue::float(n as f32)
        } else {
            ScalarValue::double(n)
        };
    }
    Ok(())
}

pub fn integer_array(ty: Oid) -> bool {
    matches!(
        ty,
        Oid::INT2_ARRAY | Oid::INT4_ARRAY | Oid::INT8_ARRAY | Oid::OID_ARRAY
    )
}

fn restore_float(key: &mut &[u8]) -> Result<f64, Error> {
    let ordered = u64::from_be_bytes(take(key)?);
    let sign = 1 << 63;
    Ok(f64::from_bits(if ordered & sign == 0 {
        !ordered
    } else {
        ordered ^ sign
    }))
}

fn append_interval(key: &mut Vec<u8>, field: &ScalarValue) -> Result<(), Error> {
    let bytes = field.as_bytes().ok().flatten().ok_or(Error::InvalidRow)?;
    let text = std::str::from_utf8(bytes).map_err(|_| Error::InvalidRow)?;
    let value =
        sql_types::postgres::interval::Interval::from_storage(text).ok_or(Error::InvalidRow)?;
    key.push(0);
    key.extend_from_slice(&(value.key() ^ i128::MIN).to_be_bytes());
    Ok(())
}

pub(super) fn append_bytes(key: &mut Vec<u8>, bytes: &[u8]) {
    key.reserve(bytes.len() + 2);
    if !bytes.contains(&0) {
        key.extend_from_slice(bytes);
    } else {
        for &byte in bytes {
            key.push(byte);
            if byte == 0 {
                key.push(255);
            }
        }
    }
    key.extend_from_slice(&[0, 0]);
}

pub fn append(key: &mut Vec<u8>, field: &ScalarValue) -> Result<(), Error> {
    if field.is_null() {
        key.push(1);
        return Ok(());
    }
    key.push(0);
    if let Some(member) = field.enum_member() {
        key.extend_from_slice(&crate::key(i64::from(member)));
    } else if let Ok(Some(n)) = field.as_i64() {
        key.extend_from_slice(&crate::key(n));
    } else if let Ok(Some(n)) = field.as_decimal() {
        decimal_key(key, n);
    } else if let Ok(Some(n)) = field.as_float() {
        key.extend_from_slice(&float_key(n));
    } else if let Ok(Some(bytes)) = field.as_bytes() {
        append_bytes(key, bytes);
    } else {
        return Err(Error::Unsupported);
    }
    Ok(())
}

/// Encode significant digits in scientific order. A terminator sorts a
/// prefix before a greater magnitude. Complement negative magnitudes so
/// lexicographic order matches SQL comparison independently of display scale.
pub(super) fn decimal_key(key: &mut Vec<u8>, value: &values::Decimal) {
    if !value.is_finite() {
        // Prefixes 1..=3 are reserved for negative, zero and positive finite values.
        key.push(if value.is_nan() {
            5
        } else if value.is_negative() {
            0
        } else {
            4
        });
        return;
    }
    if value.is_zero() {
        key.push(2);
        return;
    }
    let negative = value.is_negative();
    key.push(if negative { 1 } else { 3 });
    let start = key.len();
    let significant = value.coefficient().magnitude().to_str_radix(10);
    // SQL NUMERIC permits 131072 whole digits and 16383 fractional digits.
    let exponent = significant.len() as i32 - i32::from(value.scale());
    key.extend_from_slice(&(exponent ^ i32::MIN).to_be_bytes());
    key.extend_from_slice(significant.trim_end_matches('0').as_bytes());
    key.push(0);
    if negative {
        for byte in &mut key[start..] {
            *byte = !*byte;
        }
    }
}

fn float_key(n: f64) -> [u8; 8] {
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
