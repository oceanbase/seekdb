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

//! Prefix-free secondary key components. A NULL-bearing unique key includes
//! the row locator so distinct rows containing NULL never conflict.
use super::{Error, IndexTarget, RowCodec};
use row_data::Value;

pub enum KeyPart {
    Column(usize),
    Expression(super::RowExpression),
}

impl RowCodec {
    /// Use the compact integer path only while the live column has that
    /// representation. A rewrite may change the type without changing its ID.
    pub fn column_key(&self, column: u64) -> Result<(super::IndexEncoding, Vec<KeyPart>), Error> {
        let slot = self
            .columns()
            .iter()
            .position(|c| c.id == column)
            .ok_or(Error::UnknownColumn)?;
        match self.layout().column(slot).ok_or(Error::InvalidRow)?.ty {
            sql_types::SqlType::Integer(sql_types::IntegerType::Signed(_)) => {
                Ok((super::IndexEncoding::Signed, Vec::new()))
            }
            _ => Ok((super::IndexEncoding::Tuple, vec![KeyPart::Column(slot)])),
        }
    }
}

impl IndexTarget {
    pub fn expression_bytes(&self) -> usize {
        self.predicate.as_ref().map_or(0, |expr| expr.heap_bytes())
            + self.parts.capacity() * size_of::<KeyPart>()
            + self
                .parts
                .iter()
                .map(|part| match part {
                    KeyPart::Column(_) => 0,
                    KeyPart::Expression(expr) => expr.heap_bytes(),
                })
                .sum::<usize>()
    }

    pub fn backfill(
        &self,
        codec: &RowCodec,
        primary: &[u8],
        data: &[u8],
    ) -> Result<Option<Vec<u8>>, Error> {
        let row = codec.decode(primary, data, None)?;
        self.key(codec, primary, row.values())
    }
    pub fn key(
        &self,
        codec: &RowCodec,
        primary: &[u8],
        row: &[Value],
    ) -> Result<Option<Vec<u8>>, Error> {
        if let Some(predicate) = &self.predicate {
            match predicate.evaluate(row).map_err(Error::Engine)? {
                Value::Null | Value::Signed(0) => return Ok(None),
                Value::Signed(1) => {}
                _ => return Err(Error::InvalidRow),
            }
        }
        if self.parts.is_empty() {
            return codec.index_key(self.column, self.unique, primary, row);
        }
        let mut key = Vec::new();
        let mut has_null = false;
        for part in &self.parts {
            let value;
            let field = match part {
                KeyPart::Column(slot) => row.get(*slot).ok_or(Error::InvalidRow)?,
                KeyPart::Expression(eval) => {
                    value = eval.evaluate(row).map_err(Error::Engine)?;
                    &value
                }
            };
            has_null |= matches!(field, Value::Null);
            append(&mut key, field)?;
        }
        if !self.unique || has_null {
            key.extend_from_slice(primary);
        }
        Ok(Some(key))
    }
}

pub fn append(key: &mut Vec<u8>, field: &Value) -> Result<(), Error> {
    if matches!(field, Value::Null) {
        key.push(1);
        return Ok(());
    }
    key.push(0);
    match field {
        Value::Temporal(row_data::Temporal::Date(Some(days))) => {
            key.extend_from_slice(&super::key(i64::from(*days)))
        }
        Value::Temporal(row_data::Temporal::DateTime(Some(micros))) => {
            key.extend_from_slice(&super::key(*micros))
        }
        Value::Signed(n) => key.extend_from_slice(&super::key(*n)),
        Value::Decimal(n) => decimal_key(key, n),
        Value::Float32(n) => key.extend_from_slice(&float_key((*n).into())),
        Value::Float64(n) => key.extend_from_slice(&float_key(*n)),
        Value::Text(bytes, _) | Value::Binary(bytes) => {
            for &byte in bytes.as_ref() {
                key.push(byte);
                if byte == 0 {
                    key.push(255);
                }
            }
            key.extend_from_slice(&[0, 0]);
        }
        _ => return Err(Error::Unsupported),
    }
    Ok(())
}

/// Encode significant digits in scientific order. A terminator sorts a
/// prefix before a greater magnitude. Complement negative magnitudes so
/// lexicographic order matches SQL comparison independently of display scale.
fn decimal_key(key: &mut Vec<u8>, value: &sql_decimal::Decimal) {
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

/// Encodes an equality key using the same components as index maintenance.
/// MATCH SIMPLE exempts rows with any null component.
pub fn equality_key(values: &[Value]) -> Result<Option<Vec<u8>>, Error> {
    let mut bytes = Vec::new();
    for value in values {
        if matches!(value, Value::Null) {
            return Ok(None);
        }
        // Action matching compares values from both relations without an
        // index descriptor. Normalize exact integral numeric values to int8.
        if let Value::Decimal(n) = value {
            if let Some(i) = n.truncated_coefficient_i64(0) {
                if n.compare(&sql_decimal::Decimal::from_integer(i.into())).is_eq() {
                    append(&mut bytes, &Value::Signed(i))?;
                    continue;
                }
            }
            bytes.push(2);
        }
        append(&mut bytes, value)?;
    }
    Ok(Some(bytes))
}

/// The incoming values are ordered by the REFERENCES list. The target index
/// can store the same columns in a different order.
pub struct UniqueProbe {
    pub tablet: storage_row::TabletId,
    order: Vec<(usize, bool)>,
    signed: bool,
}

impl super::LeafStorage {
    pub fn unique_probe(
        &self,
        index: Option<&IndexTarget>,
        columns: &[u64],
    ) -> Result<UniqueProbe, Error> {
        let position = |id| {
            columns
                .iter()
                .position(|v| *v == id)
                .ok_or(Error::InvalidRow)
        };
        let Some(index) = index else {
            let primary = self.codec.columns()[self.codec.primary_slot()].id;
            return Ok(UniqueProbe {
                tablet: self.base.tablet,
                order: vec![(position(primary)?, false)],
                signed: true,
            });
        };
        if !index.unique || index.predicate.is_some() {
            return Err(Error::InvalidRow);
        }
        let mut order = Vec::new();
        for part in &index.parts {
            let KeyPart::Column(slot) = part else {
                return Err(Error::InvalidRow);
            };
            let col = &self.codec.columns()[*slot];
            let numeric = col.logical_type.and_then(|t| t.builtin()) == Some(sql_types::postgres::Builtin::Numeric);
            order.push((position(col.id)?, numeric));
        }
        if order.is_empty() {
            order.push((position(index.column)?, false));
        }
        Ok(UniqueProbe {
            tablet: index.tablet,
            order,
            signed: index.parts.is_empty(),
        })
    }
}

impl UniqueProbe {
    pub fn contains(&self, read: &impl storage_row::RowRead, values: &[Value]) -> Result<bool, Error> {
        if values.len() != self.order.len() {
            return Err(Error::InvalidRow);
        }
        let key = if self.signed {
            let [Value::Signed(n)] = values else {
                return Err(Error::InvalidRow);
            };
            super::key(*n).to_vec()
        } else {
            let mut key = Vec::new();
            for &(slot, numeric) in &self.order {
                match &values[slot] {
                    Value::Signed(n) if numeric => {
                        key.push(0);
                        decimal_key(&mut key, &sql_decimal::Decimal::from_integer((*n).into()));
                    }
                    value => append(&mut key, value)?,
                }
            }
            key
        };
        read.contains_key(&key).map_err(Error::Engine)
    }
}
