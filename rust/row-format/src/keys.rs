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
use values::order_key::{append_bytes, decimal_key, float_key, ArrayOrder};
use values::ScalarValue;

mod record;
pub use record::RecordKey;

/// ScalarValue carries the payload alone. Keep the declared key semantics
/// with the index so writes and probes can encode even unstored values.
#[derive(Clone, Copy, Default)]
pub struct KeyFormat {
    trim_spaces: Option<charset::CharacterSet>,
    decimal: bool,
    array: Option<ArrayOrder>,
}

impl KeyFormat {
    pub fn new(ty: &sql_types::SqlType) -> Self {
        let ty = ty.base_type();
        Self {
            trim_spaces: if ty.is_char() { ty.text_collation().map(|c| c.charset()) } else { None },
            decimal: ty.is_decimal(),
            array: ArrayOrder::new(ty.oid()),
        }
    }

    pub(super) fn bytes(self, bytes: &[u8]) -> &[u8] {
        self.trim_spaces.map_or(bytes, |cs| cs.trim_end_spaces(bytes))
    }
}

pub enum KeyPart {
    Column(usize, KeyFormat),
    Included(u64),
    Expression(super::RowExpression, KeyFormat),
    Record(super::RowExpression, RecordKey),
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
        let ty = &self.layout().column(slot).ok_or(Error::InvalidRow)?.sql_type;
        if ty.base_type().is_signed_integer() {
            Ok((super::IndexEncoding::Signed, Vec::new()))
        } else {
            Ok((super::IndexEncoding::Tuple, vec![KeyPart::Column(slot, KeyFormat::new(ty))]))
        }
    }
}

impl IndexTarget {
    pub fn key_format(&self, position: usize) -> Option<KeyFormat> {
        match self.parts.get(position)? {
            KeyPart::Column(_, format) | KeyPart::Expression(_, format) => Some(*format),
            KeyPart::Included(_) | KeyPart::Record(..) => None,
        }
    }

    pub fn expression_bytes(&self) -> usize {
        self.predicate.as_ref().map_or(0, |expr| expr.heap_bytes())
            + self.parts.capacity() * size_of::<KeyPart>()
            + self
                .parts
                .iter()
                .map(|part| match part {
                    KeyPart::Column(..) | KeyPart::Included(_) => 0,
                    KeyPart::Expression(expr, _) => expr.heap_bytes(),
                    KeyPart::Record(expr, layout) => expr.heap_bytes() + layout.heap_bytes(),
                })
                .sum::<usize>()
    }

    pub fn backfill(
        &self,
        codec: &RowCodec,
        primary: &[u8],
        data: &[u8],
    ) -> Result<Option<storage_row::IndexRow>, Error> {
        let row = codec.decode(primary, data, None)?;
        self.entry(codec, primary, row.values())
    }

    pub fn entry(
        &self,
        codec: &RowCodec,
        primary: &[u8],
        row: &[ScalarValue],
    ) -> Result<Option<storage_row::IndexRow>, Error> {
        self.entry_as(codec, primary, row, None)
    }

    pub fn entry_as(
        &self, codec: &RowCodec, primary: &[u8], row: &[ScalarValue], actor: Option<&str>,
    ) -> Result<Option<storage_row::IndexRow>, Error> {
        if let Some(predicate) = &self.predicate {
            match predicate.evaluate_as(row, actor).map_err(Error::Engine)?.as_i64() {
                Ok(None | Some(0)) => return Ok(None),
                Ok(Some(1)) => {}
                _ => return Err(Error::InvalidRow),
            }
        }
        if self.parts.is_empty() {
            return Ok(codec.index_key(self.column, self.unique, primary, row)?
                .map(storage_row::IndexRow::key_only));
        }
        let mut key = Vec::new();
        let mut included = Vec::new();
        let mut has_null = false;
        for part in &self.parts {
            let value;
            let (field, format) = match part {
                KeyPart::Included(id) => {
                    included.push(*id);
                    continue;
                }
                KeyPart::Column(slot, format) => (row.get(*slot).ok_or(Error::InvalidRow)?, format),
                KeyPart::Record(eval, layout) => {
                    let record = eval.evaluate_as(row, actor).map_err(Error::Engine)?;
                    if let Some(text) = record.as_bytes().map_err(|_| Error::InvalidRow)? {
                        key.push(0);
                        layout.append(&mut key, text)?;
                    } else {
                        key.push(1);
                        has_null = true;
                    }
                    continue;
                }
                KeyPart::Expression(eval, format) => {
                    value = eval.evaluate_as(row, actor).map_err(Error::Engine)?;
                    (&value, format)
                }
            };
            has_null |= field.is_null();
            append(&mut key, field, *format)?;
        }
        if !self.unique || (has_null && !self.nulls_not_distinct) {
            key.extend_from_slice(primary);
        }
        let value = if included.is_empty() {
            None
        } else {
            let mut image = primary.to_vec();
            image.extend(codec.encode_projection(row, &included)?);
            Some(image)
        };
        Ok(Some(storage_row::IndexRow { key, value }))
    }
}

pub fn append(key: &mut Vec<u8>, field: &ScalarValue, format: KeyFormat) -> Result<(), Error> {
    if field.is_null() {
        key.push(1);
        return Ok(());
    }
    key.push(0);
    if let Ok(Some(n)) = field.as_i64() {
        key.extend_from_slice(&super::key(n));
    } else if let Ok(Some(n)) = field.as_decimal() {
        decimal_key(key, n);
    } else if let Ok(Some(n)) = field.as_float() {
        key.extend_from_slice(&float_key(n));
    } else if let Ok(Some(bytes)) = field.as_bytes() {
        if let Some(order) = format.array {
            order.append(key, bytes).map_err(|_| Error::InvalidRow)?;
        } else {
            append_bytes(key, format.bytes(bytes));
        }
    } else {
        return Err(Error::Unsupported);
    }
    Ok(())
}

/// Encodes an equality key using the same components as index maintenance.
/// MATCH SIMPLE exempts rows with any null component.
pub fn equality_key(values: &[ScalarValue], formats: &[KeyFormat]) -> Result<Option<Vec<u8>>, Error> {
    if values.len() != formats.len() {
        return Err(Error::InvalidRow);
    }
    let mut bytes = Vec::new();
    for (value, &format) in values.iter().zip(formats) {
        if value.is_null() {
            return Ok(None);
        }
        // Referenced and referencing columns may have different numeric types.
        if let Ok(Some(n)) = value.as_decimal() {
            if let Some(i) = n.truncated_coefficient_i64(0) {
                if n.compare(&values::Decimal::from_integer(i.into())).is_eq() {
                    append(&mut bytes, &ScalarValue::bigint(i), KeyFormat::default())?;
                    continue;
                }
            }
            bytes.push(2);
        }
        append(&mut bytes, value, format)?;
    }
    Ok(Some(bytes))
}

/// The incoming values are ordered by the REFERENCES list. The target index
/// can store the same columns in a different order.
pub struct UniqueProbe {
    pub tablet: storage_row::TabletId,
    order: Vec<(usize, KeyFormat)>,
    signed: bool,
}

impl super::LeafStorage {
    pub fn unique_probe(&self, index: Option<&IndexTarget>, columns: &[u64]) -> Result<UniqueProbe, Error> {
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
                order: vec![(position(primary)?, KeyFormat::default())],
                signed: true,
            });
        };
        if !index.unique || index.predicate.is_some() {
            return Err(Error::InvalidRow);
        }
        let mut order = Vec::new();
        for part in &index.parts {
            if matches!(part, KeyPart::Included(_)) {
                continue;
            }
            let KeyPart::Column(slot, format) = part else {
                return Err(Error::InvalidRow);
            };
            let col = &self.codec.columns()[*slot];
            order.push((position(col.id)?, *format));
        }
        if order.is_empty() {
            order.push((position(index.column)?, KeyFormat::default()));
        }
        Ok(UniqueProbe {
            tablet: index.tablet,
            order,
            signed: index.parts.is_empty(),
        })
    }
}

impl UniqueProbe {
    pub fn contains(&self, read: &impl storage_row::RowRead, values: &[ScalarValue]) -> Result<bool, Error> {
        read.contains_key(&self.key(values)?).map_err(Error::Engine)
    }

    pub fn key(&self, values: &[ScalarValue]) -> Result<Vec<u8>, Error> {
        if values.len() != self.order.len() {
            return Err(Error::InvalidRow);
        }
        let key = if self.signed {
            let [value] = values else {
                return Err(Error::InvalidRow);
            };
            super::key(value.as_i64().ok().flatten().ok_or(Error::InvalidRow)?).to_vec()
        } else {
            let mut key = Vec::new();
            for &(slot, format) in &self.order {
                match values[slot].as_i64() {
                    Ok(Some(n)) if format.decimal => {
                        key.push(0);
                        decimal_key(&mut key, &values::Decimal::from_integer(n.into()));
                    }
                    _ => append(&mut key, &values[slot], format)?,
                }
            }
            key
        };
        Ok(key)
    }
}

/// Losslessly recover simple key components and the included image. The
/// locator is also the physical primary column, even for a hidden row ID.
pub struct CoveringKey {
    keys: Vec<usize>,
    included: Vec<u32>,
}

impl IndexTarget {
    pub fn covering_key(&self, codec: &RowCodec) -> Option<CoveringKey> {
        if self.encoding != super::IndexEncoding::Tuple || codec.has_virtual_columns() {
            return None;
        }
        let mut keys = Vec::new();
        let mut included = Vec::new();
        for part in &self.parts {
            match part {
                KeyPart::Column(slot, _) => {
                    let ty = &codec.layout().column(*slot)?.sql_type;
                    if !ty.is_signed_integer() && ty.builtin() != Some(sql_types::Oid::NAME) {
                        return None;
                    }
                    keys.push(*slot);
                }
                KeyPart::Included(id) => included.push(u32::try_from(*id).ok()?),
                KeyPart::Expression(..) | KeyPart::Record(..) => return None,
            }
        }
        included.sort_unstable();
        included.dedup();
        if keys.is_empty() || included.is_empty() || !codec.columns().iter().enumerate().all(|(i, col)| {
            i == codec.primary_slot() || keys.contains(&i) || included.iter().any(|id| u64::from(*id) == col.id)
        }) {
            return None;
        }
        Some(CoveringKey { keys, included })
    }
}

impl CoveringKey {
    pub fn slots(&self) -> &[usize] { &self.keys }

    pub fn decode(&self, codec: &RowCodec, mut key: &[u8], payload: &[u8]) -> Result<Vec<ScalarValue>, Error> {
        let (locator, image) = payload.split_at_checked(8).ok_or(Error::InvalidRow)?;
        let mut values = codec.decode(locator, image, Some(&self.included))?.into_values();
        for &slot in &self.keys {
            let ty = &codec.layout().column(slot).ok_or(Error::InvalidRow)?.sql_type;
            values[slot] = match key.split_off_first().ok_or(Error::InvalidRow)? {
                1 => ScalarValue::NULL,
                0 if ty.is_signed_integer() => {
                    let bytes = key.split_off(..8).ok_or(Error::InvalidRow)?;
                    let encoded = u64::from_be_bytes(bytes.try_into().map_err(|_| Error::InvalidRow)?);
                    ScalarValue::bigint((encoded ^ (1 << 63)) as i64)
                }
                0 if ty.builtin() == Some(sql_types::Oid::NAME) => {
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
                        bytes.push(byte);
                    }
                    ScalarValue::from_bytes(ty, &bytes).map_err(|_| Error::InvalidRow)?
                }
                _ => return Err(Error::InvalidRow),
            };
        }
        Ok(values)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use sql_types::Oid;

    fn key(ty: Oid, array: &str) -> Vec<u8> {
        let ty = ty.sql_type();
        let value = ScalarValue::from_bytes(&ty, array.as_bytes()).unwrap();
        let mut key = Vec::new();
        append(&mut key, &value, KeyFormat::new(&ty)).unwrap();
        key
    }

    #[test]
    fn array_index_components_preserve_order_before_any_suffix() {
        for (ty, ordered) in [
            (Oid::NUMERIC_ARRAY, &[
                "{}", "{-10}", "{-2.01}", "{-2}", "{0}", "{0.002}",
                "[-1:-1]={2}", "{2}", "{{2}}", "{2,1}", "{{2,1}}",
                "{{2},{1}}", "{2,NULL}", "{10}", "{NULL}",
            ][..]),
            (Oid::FLOAT8_ARRAY, &["{-Infinity}", "{0}", "{1}", "{Infinity}", "{NaN}", "{NULL}"]),
            (Oid::INT8_ARRAY, &["{-100}", "{-1}", "{2}", "{10}"]),
            (Oid::TEXT_ARRAY, &[r#"{""}"#, "{a}", r#"{"a,b"}"#, "{aa}", "{NULL}"]),
        ] {
            for pair in ordered.windows(2) {
                let mut smaller = key(ty, pair[0]);
                let larger = key(ty, pair[1]);
                assert!(!larger.starts_with(&smaller), "{pair:?}");
                smaller.extend_from_slice(&[255; 8]);
                assert!(smaller < larger, "{pair:?}");
            }
        }
    }

    #[test]
    fn equivalent_array_elements_produce_identical_index_keys() {
        for (ty, a, b) in [
            (Oid::NUMERIC_ARRAY, "{1.0,NULL,-0.0100}", "{1.00,NULL,-0.01}"),
            (Oid::FLOAT4_ARRAY, "{0,NaN}", "{-0,NaN}"),
            (Oid::FLOAT8_ARRAY, "{-0}", "{0}"),
        ] {
            assert_eq!(key(ty, a), key(ty, b));
        }
    }
}
