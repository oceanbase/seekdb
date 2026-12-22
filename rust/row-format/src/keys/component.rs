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
use super::{Error, KeyOrder};
use charset::{Padding, TextCollation};
use sql_types::{Oid, SqlType};
use values::ScalarValue;

/// Shared by compact clustered keys, index locators and signed tuple components.
pub fn key(value: i64) -> [u8; 8] {
    (value ^ i64::MIN).to_be_bytes()
}

pub fn decode_signed(bytes: &[u8]) -> Result<i64, Error> {
    Ok(i64::from_be_bytes(bytes.try_into().map_err(|_| Error::InvalidRow)?) ^ i64::MIN)
}

#[derive(Clone, Copy, Default)]
enum Encoding {
    #[default]
    Scalar,
    Text(TextCollation, Padding),
    Interval,
    IntegerArray(Oid),
    Numeric,
    Float4,
    Float8,
}

/// The catalog resolves the declaration and ordering once per component.
/// A probe can arrive with a narrower type than the indexed column.
#[derive(Clone, Copy, Default)]
pub struct KeyFormat {
    pub order: KeyOrder,
    encoding: Encoding,
}

impl KeyFormat {
    pub fn new(ty: &SqlType, order: KeyOrder) -> Self {
        let ty = ty.base_type();
        let encoding = match ty.builtin() {
            Some(Oid::INTERVAL) => Encoding::Interval,
            Some(oid) if integer_array(oid) => Encoding::IntegerArray(oid),
            Some(Oid::NUMERIC) => Encoding::Numeric,
            Some(Oid::FLOAT4) => Encoding::Float4,
            Some(Oid::FLOAT8) => Encoding::Float8,
            _ if let Some(collation) = ty.text_collation() => {
                let padding = if ty.is_char() {
                    Padding::TrimTrailingSpaces
                } else {
                    Padding::Preserve
                };
                Encoding::Text(collation, padding)
            }
            _ => Encoding::Scalar,
        };
        Self { order, encoding }
    }

    pub(crate) fn needs_image(self) -> bool {
        // These sort keys lose calendar units, padding, scale or the sign of zero.
        // Only ascending tuple columns participate in covering scans.
        self.order == KeyOrder::default()
            && matches!(
                self.encoding,
                Encoding::Interval
                    | Encoding::Text(_, Padding::TrimTrailingSpaces)
                    | Encoding::Numeric
                    | Encoding::Float4
                    | Encoding::Float8
            )
    }

    pub fn append(self, key: &mut Vec<u8>, field: &ScalarValue) -> Result<(), Error> {
        let start = key.len();
        if field.is_null() {
            key.push(1);
        } else {
            match self.encoding {
                Encoding::Interval => append_interval(key, field)?,
                Encoding::IntegerArray(ty) => append_integer_array(key, field, ty)?,
                Encoding::Text(collation, padding) => {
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

/// Consume one ascending component. Interval and array images travel
/// separately. Decimal, CHAR and floating point values are completed by
/// the compact restoration data when a caller selects the column.
pub(crate) fn restore(key: &mut &[u8], ty: &SqlType, value: &mut ScalarValue) -> Result<(), Error> {
    let ty = ty.base_type();
    match key.split_off_first().ok_or(Error::InvalidRow)? {
        1 => *value = ScalarValue::NULL,
        0 if ty.is_signed_integer() => {
            *value =
                ScalarValue::bigint(decode_signed(key.split_off(..8).ok_or(Error::InvalidRow)?)?);
            value.validate_type(ty).map_err(|_| Error::InvalidRow)?;
        }
        0 if ty.is_named_enum() => {
            let member = decode_signed(key.split_off(..8).ok_or(Error::InvalidRow)?)?;
            *value = ScalarValue::named_enum(ty, member.try_into().map_err(|_| Error::InvalidRow)?)
                .map_err(|_| Error::InvalidRow)?;
        }
        0 if ty.builtin() == Some(Oid::INTERVAL) => {
            key.split_off(..16).ok_or(Error::InvalidRow)?;
        }
        0 if ty.is_floating() => {
            let ordered = u64::from_be_bytes(take(key)?);
            let sign = 1 << 63;
            let n = f64::from_bits(if ordered & sign == 0 {
                !ordered
            } else {
                ordered ^ sign
            });
            *value = if ty.is_f32() {
                ScalarValue::float(n as f32)
            } else {
                ScalarValue::double(n)
            };
        }
        0 if ty.is_decimal() => *value = restore_numeric(key)?,
        0 => {
            let restore = !ty.builtin().is_some_and(integer_array);
            let mut bytes = Vec::new();
            loop {
                let byte = *key.split_off_first().ok_or(Error::InvalidRow)?;
                if byte == 0 {
                    match key.split_off_first().ok_or(Error::InvalidRow)? {
                        0 => break,
                        255 => {}
                        _ => return Err(Error::InvalidRow),
                    }
                }
                if restore {
                    bytes.push(byte);
                }
            }
            if restore {
                *value = ScalarValue::from_bytes(ty, &bytes).map_err(|_| Error::InvalidRow)?;
            }
        }
        _ => return Err(Error::InvalidRow),
    }
    Ok(())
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
    pub(crate) fn compact_image(self) -> bool {
        matches!(
            self.encoding,
            Encoding::Text(_, Padding::TrimTrailingSpaces)
                | Encoding::Numeric
                | Encoding::Float4
                | Encoding::Float8
        )
    }

    pub(crate) fn save(self, field: &ScalarValue, mut put: impl FnMut(&[u8])) -> Result<(), Error> {
        match self.encoding {
            Encoding::Text(collation, Padding::TrimTrailingSpaces) => {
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

/// Binary sort component shared by B-tree writes, foreign keys and range probes.
/// The end marker sorts before any additional element, and NULL elements sort
/// last. Equal sequences compare by rank, lengths, then signed lower bounds.
fn append_integer_array(out: &mut Vec<u8>, field: &ScalarValue, ty: Oid) -> Result<(), Error> {
    let bytes = field.as_bytes().ok().flatten().ok_or(Error::InvalidRow)?;
    let text = std::str::from_utf8(bytes).map_err(|_| Error::InvalidRow)?;
    let array = sql_types::postgres::Array::parse(text, ty).ok_or(Error::InvalidRow)?;
    let mut key = Vec::new();
    for element in array.elements {
        if let Some(value) = element {
            key.push(1);
            key.extend_from_slice(&crate::key(value.parse().map_err(|_| Error::InvalidRow)?));
        } else {
            key.push(2);
        }
    }
    key.push(0);
    key.push(array.dimensions.len() as u8);
    for dimension in &array.dimensions {
        key.extend_from_slice(&dimension.len.to_be_bytes());
    }
    for dimension in &array.dimensions {
        key.extend_from_slice(&(dimension.lower ^ i32::MIN).to_be_bytes());
    }
    out.push(0);
    append_bytes(out, &key);
    Ok(())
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
    for &byte in bytes {
        key.push(byte);
        if byte == 0 {
            key.push(255);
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

#[cfg(test)]
mod tests {
    use super::*;
    use values::Decimal;

    fn encoded(ty: Oid, value: &ScalarValue) -> Vec<u8> {
        let mut key = Vec::new();
        KeyFormat::new(&ty.sql_type(), KeyOrder::default())
            .append(&mut key, value)
            .unwrap();
        key
    }

    #[test]
    fn numeric_keys_order_the_full_sql_exponent_range() {
        let number = |s: &str| {
            let decimal = Decimal::from_sql_text(s.as_bytes()).unwrap();
            encoded(Oid::NUMERIC, &ScalarValue::decimal(decimal).unwrap())
        };
        let long = "1".to_owned() + &"0".repeat(32_767);
        let values = [
            "-Infinity",
            &format!("-{long}"),
            "-10",
            "-1.21",
            "-1.2",
            "-0.01",
            "0",
            "0.01",
            "1.2",
            "1.21",
            "10",
            &long,
            "Infinity",
            "NaN",
        ]
        .map(number);
        assert!(values.windows(2).all(|pair| pair[0] < pair[1]));
        assert_eq!(number("1.20"), number("1.2"));
        assert_eq!(
            number("10.00"),
            encoded(Oid::NUMERIC, &ScalarValue::integer(10))
        );
    }

    #[test]
    fn array_probes_compare_elements_then_dimensions() {
        let array = |s: &str| encoded(Oid::INT4_ARRAY, &ScalarValue::binary(s.as_bytes().into()));
        assert!(array("{-10}") < array("{-2}"));
        assert!(array("{2}") < array("{2,0}"));
        assert!(array("{2,10}") < array("{2,NULL}"));
        assert!(array("[0:1]={2,3}") < array("{2,3}"));
    }
}
