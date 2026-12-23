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
use values::ScalarValue;

mod record;
pub use record::RecordKey;
/// Ordering of one B-tree key, independent of the row locator and payload.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct KeyOrder {
    pub descending: bool,
    pub nulls_first: bool,
}

impl KeyOrder {
    // Every encoded field starts with a NULL marker. Reverse only the
    // prefix-free value bytes, so the NULL position is independent of DESC.
    fn apply(self, encoded: &mut [u8]) {
        let (marker, value) = encoded.split_first_mut().expect("key component has a marker");
        *marker ^= u8::from(self.nulls_first);
        if self.descending {
            for byte in value {
                *byte = !*byte;
            }
        }
    }
}

/// ScalarValue carries the payload alone. Keep the declared key semantics
/// with the index so writes and probes can encode even unstored values.
#[derive(Clone, Copy, Default)]
pub struct KeyFormat {
    trim_spaces: Option<charset::CharacterSet>,
}

impl KeyFormat {
    pub fn new(ty: &sql_types::SqlType) -> Self {
        let ty = ty.base_type();
        Self {
            trim_spaces: if ty.is_char() { ty.text_collation().map(|c| c.charset()) } else { None },
        }
    }

    fn bytes(self, bytes: &[u8]) -> &[u8] {
        self.trim_spaces.map_or(bytes, |cs| cs.trim_end_spaces(bytes))
    }
}

pub enum KeyPart {
    Column(usize, KeyOrder, KeyFormat),
    RecordImage(usize, KeyOrder),
    Included(u64),
    Expression(super::RowExpression, KeyOrder, KeyFormat),
    Record(super::RowExpression, RecordKey, KeyOrder),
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
            Ok((super::IndexEncoding::Tuple, vec![KeyPart::Column(slot, KeyOrder::default(), KeyFormat::new(ty))]))
        }
    }
}

/// Stable bucket used by both index maintenance and point scans.
/// The executor rechecks equality for every row in the bucket.
pub fn scalar_hash(value: &ScalarValue) -> Result<Option<i64>, Error> {
    let hash = |bytes: &[u8]| i64::from(sql_types::postgres::hash_bytes_extended(bytes, 0) as u32);
    if let Some(member) = value.enum_member() {
        Ok(Some(hash(&member.0.to_be_bytes())))
    } else if let Ok(integer) = value.as_i64() {
        Ok(integer.map(|n| hash(&n.to_be_bytes())))
    } else {
        Ok(value.as_bytes().map_err(|_| Error::InvalidRow)?.map(hash))
    }
}

impl IndexTarget {
    pub fn key_format(&self, position: usize) -> KeyFormat {
        match self.parts.get(position) {
            Some(KeyPart::Column(_, _, format) | KeyPart::Expression(_, _, format)) => *format,
            _ => KeyFormat::default(),
        }
    }

    pub fn expression_bytes(&self) -> usize {
        self.predicate.as_ref().map_or(0, |expr| expr.heap_bytes())
            + self.parts.capacity() * size_of::<KeyPart>()
            + self
                .parts
                .iter()
                .map(|part| match part {
                    KeyPart::Column(..) | KeyPart::RecordImage(..) | KeyPart::Included(_) => 0,
                    KeyPart::Expression(expr, ..) => expr.heap_bytes(),
                    KeyPart::Record(expr, layout, _) => expr.heap_bytes() + layout.heap_bytes(),
                })
                .sum::<usize>()
    }

    pub fn backfill(
        &self,
        codec: &RowCodec,
        primary: &[u8],
        data: &[u8],
    ) -> Result<storage_row::IndexRows, Error> {
        let row = codec.decode(primary, data, None)?;
        self.entries(codec, primary, row.values())
    }

    pub fn entries(
        &self,
        codec: &RowCodec,
        primary: &[u8],
        row: &[ScalarValue],
    ) -> Result<storage_row::IndexRows, Error> {
        self.entries_with_notice(codec, primary, row, None)
    }

    pub fn entries_with_notice(
        &self, codec: &RowCodec, primary: &[u8], row: &[ScalarValue], notice: Option<&dyn Fn(String)>,
    ) -> Result<storage_row::IndexRows, Error> {
        self.project_entries(codec, primary, row, false, notice, None)
    }

    /// Compare logical values without the row locator that distinguishes
    /// physical entries while a deferrable constraint is outstanding.
    pub fn constraint_key(
        &self, codec: &RowCodec, row: &[ScalarValue],
    ) -> Result<Option<Vec<u8>>, Error> {
        Ok(self.project_entries(codec, &[], row, true, None, None)?.pop().map(|entry| entry.key))
    }

    pub fn entries_as(
        &self, codec: &RowCodec, primary: &[u8], row: &[ScalarValue],
        notice: Option<&dyn Fn(String)>, actor: Option<&str>,
    ) -> Result<storage_row::IndexRows, Error> {
        self.project_entries(codec, primary, row, false, notice, actor)
    }

    fn project_entries(
        &self, codec: &RowCodec, primary: &[u8], row: &[ScalarValue], checking: bool, notice: Option<&dyn Fn(String)>, actor: Option<&str>,
    ) -> Result<storage_row::IndexRows, Error> {
        if let Some(predicate) = &self.predicate {
            match predicate.evaluate_as(row, notice, actor).map_err(Error::Engine)?.as_i64() {
                Ok(None | Some(0)) => return Ok(Default::default()),
                Ok(Some(1)) => {}
                _ => return Err(Error::InvalidRow),
            }
        }
        if let super::IndexEncoding::ExclusionOps(ops) = self.encoding {
            let mut key = Vec::new();
            if self.parts.len() != ops.key_count() {
                return Err(Error::InvalidRow);
            }
            for (part, op) in self.parts.iter().zip(ops.operators()) {
                let computed;
                let field = match part {
                    KeyPart::Column(slot, ..) => row.get(*slot).ok_or(Error::InvalidRow)?,
                    KeyPart::Expression(eval, ..) => {
                        computed = eval.evaluate_as(row, notice, actor).map_err(Error::Engine)?;
                        &computed
                    }
                    _ => return Err(Error::InvalidRow),
                };
                let Some(bytes) = field.as_bytes().map_err(|_| Error::InvalidRow)? else {
                    return Ok(Default::default());
                };
                op.append(&mut key, bytes).ok_or(Error::InvalidRow)?;
            }
            key.extend_from_slice(primary);
            return Ok(storage_row::IndexRows::from_buf([storage_row::IndexRow::key_only(key)]));
        }
        if self.encoding == super::IndexEncoding::ScalarHash {
            let [KeyPart::Column(slot, ..)] = self.parts.as_slice() else {
                return Err(Error::InvalidRow);
            };
            let field = row.get(*slot).ok_or(Error::InvalidRow)?;
            let Some(hash) = scalar_hash(field)? else { return Ok(Default::default()) };
            let mut key = super::key(hash).to_vec();
            key.extend_from_slice(primary);
            return Ok(storage_row::IndexRows::from_buf([storage_row::IndexRow::key_only(key)]));
        }
        if matches!(self.encoding, super::IndexEncoding::RecordHash | super::IndexEncoding::RecordArray) {
            let [KeyPart::Record(eval, layout, _)] = self.parts.as_slice() else {
                return Err(Error::InvalidRow);
            };
            let record = eval.evaluate_as(row, notice, actor).map_err(Error::Engine)?;
            let bytes = record.as_bytes().map_err(|_| Error::InvalidRow)?;
            let keys = if self.encoding == super::IndexEncoding::RecordArray {
                layout.postings(bytes)?
            } else {
                let Some(bytes) = bytes else { return Ok(Default::default()) };
                // Hash canonical fields so equal numerics with different
                // display scales land in the same bucket.
                let mut encoded = Vec::new();
                layout.append(&mut encoded, bytes)?;
                let hash = sql_types::postgres::hash_bytes_extended(&encoded, 0) as u32;
                vec![hash.to_be_bytes().to_vec()]
            };
            return Ok(keys.into_iter().map(|mut key| {
                key.extend_from_slice(primary);
                storage_row::IndexRow::key_only(key)
            }).collect());
        }
        if self.encoding.inverted() {
            let computed;
            let field = match self.parts.as_slice() {
                [KeyPart::Column(slot, ..)] => row.get(*slot).ok_or(Error::InvalidRow)?,
                [KeyPart::Expression(eval, ..)] => {
                    computed = eval.evaluate_as(row, notice, actor).map_err(Error::Engine)?;
                    &computed
                }
                _ => return Err(Error::InvalidRow),
            };
            let Some(bytes) = field.as_bytes().map_err(|_| Error::InvalidRow)? else {
                return Ok(Default::default());
            };
            let document = std::str::from_utf8(bytes).map_err(|_| Error::InvalidRow)?;
            if self.encoding == super::IndexEncoding::JsonbOps {
                return json::postgres::entries(document).map_err(|_| Error::InvalidRow)?
                    .into_iter().map(|entry| {
                        let mut key = Vec::with_capacity(entry.len() + primary.len() + 4);
                        append(&mut key, &ScalarValue::binary(entry.into_bytes().into()))?;
                        key.extend_from_slice(primary);
                        Ok(storage_row::IndexRow::key_only(key))
                    }).collect();
            }
            let hashes = match self.encoding {
                super::IndexEncoding::JsonbPath => json::postgres::path_keys(document).map_err(|_| Error::InvalidRow)?,
                super::IndexEncoding::Trigram => super::trigram::keys(document),
                super::IndexEncoding::IntArray => {
                    let mut keys = std::collections::BTreeSet::new();
                    sql_types::postgres::Array::visit(document, sql_types::Oid::INT4_ARRAY, |item| {
                        if let Some(value) = item {
                            keys.insert(value.parse::<i32>().ok()?);
                        }
                        Some(())
                    }).ok_or(Error::InvalidRow)?;
                    keys.into_iter().collect()
                }
                _ => unreachable!(),
            };
            return hashes.into_iter().map(|hash| {
                let mut key = Vec::with_capacity(9 + primary.len());
                append(&mut key, &ScalarValue::integer(hash))?;
                key.extend_from_slice(primary);
                Ok(storage_row::IndexRow::key_only(key))
            }).collect();
        }
        if self.parts.is_empty() {
            return Ok(codec.index_key(self.column, self.unique, primary, row)?
                .map(storage_row::IndexRow::key_only).into_iter().collect());
        }
        let mut key = Vec::new();
        if self.encoding == super::IndexEncoding::TextRange {
            // Order the members of each 64-locator block by value. MVCC
            // then selects exactly the visible extrema for a given snapshot.
            let locator = u64::from_be_bytes(*primary.first_chunk().ok_or(Error::InvalidRow)?);
            key.extend_from_slice(&(locator >> 6).to_be_bytes());
        }
        let mut included = Vec::new();
        let mut has_null = false;
        for part in &self.parts {
            let value;
            let (field, order, format) = match part {
                KeyPart::Included(id) => {
                    included.push(*id);
                    continue;
                }
                KeyPart::Column(slot, order, format) => (row.get(*slot).ok_or(Error::InvalidRow)?, order, format),
                KeyPart::RecordImage(slot, order) => {
                    // Image equality compares the stored fields. Discard
                    // record quoting but retain scale and null field tags.
                    let start = key.len();
                    let field = row.get(*slot).ok_or(Error::InvalidRow)?;
                    if let Some(bytes) = field.as_bytes().map_err(|_| Error::InvalidRow)? {
                        key.push(0);
                        for component in values::record::parse(bytes).map_err(|_| Error::InvalidRow)? {
                            key.push(u8::from(component.is_none()));
                            if let Some(value) = component { append_bytes(&mut key, &value); }
                        }
                    } else {
                        key.push(1);
                        has_null = true;
                    }
                    order.apply(&mut key[start..]);
                    continue;
                }
                KeyPart::Record(eval, layout, order) => {
                    let start = key.len();
                    let record = eval.evaluate_as(row, notice, actor).map_err(Error::Engine)?;
                    if let Some(text) = record.as_bytes().map_err(|_| Error::InvalidRow)? {
                        key.push(0);
                        layout.append(&mut key, text)?;
                    } else {
                        key.push(1);
                        has_null = true;
                    }
                    order.apply(&mut key[start..]);
                    continue;
                }
                KeyPart::Expression(eval, order, format) => {
                    value = eval.evaluate_as(row, notice, actor).map_err(Error::Engine)?;
                    (&value, order, format)
                }
            };
            has_null |= field.is_null();
            let start = key.len();
            match part {
                KeyPart::Column(slot, ..) if codec.columns()[*slot].column_type.sql_type.base_type().builtin()
                    == Some(sql_types::Oid::INTERVAL) =>
                {
                    // Equal durations may have different month/day/time fields.
                    // Store the original value separately from the comparable key.
                    included.push(codec.columns()[*slot].id);
                    append_interval(&mut key, field)?;
                }
                KeyPart::Column(slot, ..) if codec.columns()[*slot].column_type.sql_type.base_type()
                    .builtin().is_some_and(integer_array) =>
                {
                    let ty = codec.columns()[*slot].column_type.sql_type.base_type().oid();
                    append(&mut key, &integer_array_key(field, ty)?)?;
                }
                _ => append_formatted(&mut key, field, *format)?,
            }
            order.apply(&mut key[start..]);
        }
        if checking && has_null && !self.nulls_not_distinct {
            return Ok(Default::default());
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
        Ok(storage_row::IndexRows::from_buf([storage_row::IndexRow { key, value }]))
    }
}

pub fn integer_array(ty: sql_types::Oid) -> bool {
    use sql_types::Oid;
    matches!(ty, Oid::INT2_ARRAY | Oid::INT4_ARRAY | Oid::INT8_ARRAY | Oid::OID_ARRAY)
}

/// Binary sort component shared by B-tree writes, foreign keys and range probes.
/// The end marker sorts before any additional element, and NULL elements sort
/// last. Equal sequences compare by rank, lengths, then signed lower bounds.
pub fn integer_array_key(field: &ScalarValue, ty: sql_types::Oid) -> Result<ScalarValue, Error> {
    let Some(bytes) = field.as_bytes().map_err(|_| Error::InvalidRow)? else {
        return Ok(ScalarValue::NULL);
    };
    let text = std::str::from_utf8(bytes).map_err(|_| Error::InvalidRow)?;
    let array = sql_types::postgres::Array::parse(text, ty).ok_or(Error::InvalidRow)?;
    let mut key = Vec::new();
    for element in array.elements {
        if let Some(value) = element {
            key.push(1);
            key.extend_from_slice(&super::key(value.parse().map_err(|_| Error::InvalidRow)?));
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
    Ok(ScalarValue::binary(key.into()))
}

fn append_interval(key: &mut Vec<u8>, field: &ScalarValue) -> Result<(), Error> {
    let Some(bytes) = field.as_bytes().map_err(|_| Error::InvalidRow)? else {
        key.push(1);
        return Ok(());
    };
    let text = std::str::from_utf8(bytes).map_err(|_| Error::InvalidRow)?;
    let value = sql_types::postgres::interval::Interval::from_storage(text).ok_or(Error::InvalidRow)?;
    key.push(0);
    key.extend_from_slice(&(value.key() ^ i128::MIN).to_be_bytes());
    Ok(())
}

fn append_bytes(key: &mut Vec<u8>, bytes: &[u8]) {
    for &byte in bytes {
        key.push(byte);
        if byte == 0 {
            key.push(255);
        }
    }
    key.extend_from_slice(&[0, 0]);
}

pub fn append(key: &mut Vec<u8>, field: &ScalarValue) -> Result<(), Error> {
    append_formatted(key, field, KeyFormat::default())
}

pub fn append_formatted(key: &mut Vec<u8>, field: &ScalarValue, format: KeyFormat) -> Result<(), Error> {
    if field.is_null() {
        key.push(1);
        return Ok(());
    }
    key.push(0);
    if let Some(member) = field.enum_member() {
        key.extend_from_slice(&super::key(i64::from(member)));
    } else if let Ok(Some(n)) = field.as_i64() {
        key.extend_from_slice(&super::key(n));
    } else if let Ok(Some(n)) = field.as_decimal() {
        decimal_key(key, n);
    } else if let Ok(Some(n)) = field.as_float() {
        key.extend_from_slice(&float_key(n));
    } else if let Ok(Some(bytes)) = field.as_bytes() {
        append_bytes(key, format.bytes(bytes));
    } else {
        return Err(Error::Unsupported);
    }
    Ok(())
}

/// Encode significant digits in scientific order. A terminator sorts a
/// prefix before a greater magnitude. Complement negative magnitudes so
/// lexicographic order matches SQL comparison independently of display scale.
fn decimal_key(key: &mut Vec<u8>, value: &values::Decimal) {
    if !value.is_finite() {
        // Prefixes 1..=3 are reserved for negative, zero and positive finite values.
        key.push(if value.is_nan() { 5 } else if value.is_negative() { 0 } else { 4 });
        return;
    }
    if value.is_zero() {
        key.push(2);
        return;
    }
    let negative = value.is_negative();
    key.push(if negative { 1 } else { 3 });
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
pub fn equality_key(values: &[ScalarValue]) -> Result<Option<Vec<u8>>, Error> {
    if values.iter().any(ScalarValue::is_null) {
        return Ok(None);
    }
    not_distinct_key(values).map(Some)
}

/// Identify one target of a joined write or a NULLS NOT DISTINCT arbiter.
/// Unlike a referencing foreign key, a NULL here is part of the key.
pub fn not_distinct_key(values: &[ScalarValue]) -> Result<Vec<u8>, Error> {
    let mut bytes = Vec::new();
    for value in values {
        // Action matching compares values from both relations without an
        // index descriptor. Normalize exact integral numeric values to int8.
        if let Ok(Some(n)) = value.as_decimal() {
            if let Some(i) = n.truncated_coefficient_i64(0) {
                if n.compare(&values::Decimal::from_integer(i.into())).is_eq() {
                    append(&mut bytes, &ScalarValue::bigint(i))?;
                    continue;
                }
            }
            bytes.push(2);
        }
        append(&mut bytes, value)?;
    }
    Ok(bytes)
}

/// The incoming values are ordered by the REFERENCES list. The target index
/// can store the same columns in a different order.
pub struct UniqueProbe {
    pub tablet: storage_row::TabletId,
    order: Vec<(usize, Option<sql_types::Oid>, KeyOrder, KeyFormat)>,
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
                order: vec![(position(primary)?, None, KeyOrder::default(), KeyFormat::default())],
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
            let KeyPart::Column(slot, direction, format) = part else {
                return Err(Error::InvalidRow);
            };
            let col = &self.codec.columns()[*slot];
            let ty = col.column_type.sql_type.base_type().builtin();
            order.push((position(col.id)?, ty, *direction, *format));
        }
        if order.is_empty() {
            order.push((position(index.column)?, None, KeyOrder::default(), KeyFormat::default()));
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

    /// A clustered probe already uses the row key. Secondary unique
    /// indexes store it before any included columns.
    pub fn locator<'a>(&self, base: storage_row::TabletId, key: &'a [u8], payload: &'a [u8]) -> Result<&'a [u8], Error> {
        if self.tablet == base {
            Ok(key)
        } else {
            payload.get(..8).ok_or(Error::InvalidRow)
        }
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
            for &(slot, ty, direction, format) in &self.order {
                let start = key.len();
                match values[slot].as_i64() {
                    Ok(Some(n)) if ty == Some(sql_types::Oid::FLOAT4) => append(&mut key, &ScalarValue::float(n as f32))?,
                    Ok(Some(n)) if ty == Some(sql_types::Oid::FLOAT8) => append(&mut key, &ScalarValue::double(n as f64))?,
                    Ok(Some(n)) if ty == Some(sql_types::Oid::NUMERIC) => {
                        key.push(0);
                        decimal_key(&mut key, &values::Decimal::from_integer(n.into()));
                    }
                    _ if ty.is_some_and(integer_array) => {
                        let ty = ty.ok_or(Error::InvalidRow)?;
                        append(&mut key, &integer_array_key(&values[slot], ty)?)?;
                    }
                    _ if ty == Some(sql_types::Oid::INTERVAL) => append_interval(&mut key, &values[slot])?,
                    _ => append_formatted(&mut key, &values[slot], format)?,
                }
                direction.apply(&mut key[start..]);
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
        let all = codec.columns().iter().map(|column| column.id).collect::<Vec<_>>();
        self.projected_key(codec, &all)
    }

    /// Ordinary record columns store the normalized value verbatim.
    /// This supports equality probes but does not imply field-wise sort order.
    pub fn record_column_key(&self, codec: &RowCodec) -> Option<CoveringKey> {
        let [KeyPart::Column(slot, order, _)] = self.parts.as_slice() else { return None };
        if self.encoding != super::IndexEncoding::Tuple || codec.has_virtual_columns()
            || *order != KeyOrder::default() || !codec.layout().column(*slot)?.sql_type.is_composite() {
            return None;
        }
        Some(CoveringKey { keys: vec![*slot], included: Vec::new() })
    }

    /// Recover only columns consumed by the projection. The locator is
    /// present even when there are no INCLUDE attributes in the payload.
    pub fn projected_key(&self, codec: &RowCodec, required: &[u64]) -> Option<CoveringKey> {
        if self.encoding != super::IndexEncoding::Tuple || codec.has_virtual_columns() {
            return None;
        }
        let mut keys = Vec::new();
        let mut included = Vec::new();
        for part in &self.parts {
            match part {
                KeyPart::RecordImage(..) => return None,
                KeyPart::Column(slot, order, _) => {
                    // The covering decoder consumes ascending marker/value pairs.
                    if *order != KeyOrder::default() {
                        return None;
                    }
                    let ty = &codec.layout().column(*slot)?.sql_type;
                    if ty.builtin() == Some(sql_types::Oid::INTERVAL) {
                        included.push(u32::try_from(codec.columns()[*slot].id).ok()?);
                    } else if !ty.is_signed_integer() && !matches!(ty.builtin(), Some(sql_types::Oid::NAME | sql_types::Oid::TEXT | sql_types::Oid::VARCHAR)) {
                        return None;
                    }
                    keys.push(*slot);
                }
                KeyPart::Included(id) => included.push(u32::try_from(*id).ok()?),
                KeyPart::Record(..) | KeyPart::Expression(..) => return None,
            }
        }
        included.sort_unstable();
        included.dedup();
        if keys.is_empty() || !required.iter().all(|id| {
            codec.columns()[codec.primary_slot()].id == *id
                || keys.iter().any(|&slot| codec.columns()[slot].id == *id)
                || included.iter().any(|&column| u64::from(column) == *id)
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
        let mut values = if self.included.is_empty() {
            let mut row = vec![ScalarValue::NULL; codec.layout().len()];
            let id = u64::from_be_bytes(locator.try_into().map_err(|_| Error::InvalidRow)?);
            row[codec.primary_slot()] = ScalarValue::bigint((id ^ (1 << 63)) as i64);
            row
        } else {
            codec.decode(locator, image, Some(&self.included))?.into_values()
        };
        for &slot in &self.keys {
            let ty = &codec.layout().column(slot).ok_or(Error::InvalidRow)?.sql_type;
            values[slot] = match key.split_off_first().ok_or(Error::InvalidRow)? {
                1 => ScalarValue::NULL,
                0 if ty.builtin() == Some(sql_types::Oid::INTERVAL) => {
                    key.split_off(..16).ok_or(Error::InvalidRow)?;
                    continue; // Decoded from the projection above.
                }
                0 if ty.is_signed_integer() => {
                    let bytes = key.split_off(..8).ok_or(Error::InvalidRow)?;
                    let encoded = u64::from_be_bytes(bytes.try_into().map_err(|_| Error::InvalidRow)?);
                    ScalarValue::bigint((encoded ^ (1 << 63)) as i64)
                }
                0 if ty.is_composite() || matches!(ty.builtin(), Some(sql_types::Oid::NAME | sql_types::Oid::TEXT | sql_types::Oid::VARCHAR)) => {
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
    use crate::IndexEncoding;
    use catalog_types::column_history::{ColumnDefinition, ColumnKind};
    use catalog_types::native_table::VersionedColumns;
    use sql_types::IntegerWidth;

    #[test]
    fn record_indexes_preserve_locators_and_deduplicate_array_elements() {
        let codec = RowCodec::new(VersionedColumns::initial(vec![
            ColumnDefinition::for_create(16, b"id".to_vec(), ColumnKind::Signed(IntegerWidth::I32), 4, 1, false),
            ColumnDefinition::for_create(17, b"v".to_vec(), ColumnKind::Varbinary, 100, 0, true),
        ])).unwrap();
        let entries = |encoding, id: i32, text: Option<&str>| {
            let layout = RecordKey::new(vec![sql_types::Oid::NUMERIC]).unwrap();
            let layout = if encoding == IndexEncoding::RecordArray { layout.into_array() } else { layout };
            let eval = crate::RowExpression::new(0, |row, _, _, _, _| Ok(row[1].clone()));
            let index = IndexTarget {
                tablet: storage_row::TabletId(1),
                column: 0,
                encoding,
                predicate: None,
                unique: false,
                nulls_not_distinct: false,
                parts: vec![KeyPart::Record(eval, layout, KeyOrder::default())],
            };
            let primary = crate::key(id.into());
            let row = [
                ScalarValue::integer(id),
                text.map_or(ScalarValue::NULL, |s| ScalarValue::binary(s.as_bytes().into())),
            ];
            let keys = index.entries(&codec, &primary, &row).unwrap();
            let image = codec.encode(&row, None, 42).unwrap();
            assert!(keys == index.backfill(&codec, &primary, &image).unwrap());
            keys.into_iter().map(|entry| entry.key).collect::<Vec<_>>()
        };
        let hash = |id, text| entries(IndexEncoding::RecordHash, id, text);
        let original = hash(1, Some("(1)"));
        assert_eq!(original.len(), 1);
        assert_eq!(original, hash(1, Some("(1.00)")));
        assert_ne!(original, hash(1, Some("(2)")));
        assert_ne!(original, hash(2, Some("(1)")));
        assert!(hash(1, None).is_empty());

        let postings = |text| entries(IndexEncoding::RecordArray, 1, text);
        let unique = postings(Some("{(1),(2),NULL}"));
        assert_eq!(unique.len(), 3);
        assert_eq!(unique, postings(Some("{NULL,(2),(1),(1.00),NULL}")));
        assert_ne!(postings(None), postings(Some("{}")));
        assert_ne!(postings(Some("{NULL}")), postings(Some("{}")));
    }

    #[test]
    fn mixed_order_entries_match_postgres_order_before_and_after_backfill() {
        let columns = VersionedColumns::initial(vec![
            ColumnDefinition::for_create(
                16,
                b"id".to_vec(),
                ColumnKind::Signed(IntegerWidth::I32),
                4,
                1,
                false,
            ),
            ColumnDefinition::for_create(
                17,
                b"grp".to_vec(),
                ColumnKind::Signed(IntegerWidth::I32),
                4,
                0,
                false,
            ),
            ColumnDefinition::for_create(18, b"val".to_vec(), ColumnKind::Varbinary, 20, 0, true),
        ]);
        let codec = RowCodec::new(columns).unwrap();
        let rows: &[(i32, i32, Option<&[u8]>)] = &[
            (1, 0, Some(b"a")),
            (2, 1, Some(b"a")),
            (3, 0, Some(b"a\0")),
            (4, 0, None),
            (5, 0, Some(b"b")),
            (6, 0, Some(b"a")),
        ];
        for (descending, nulls_first, expected) in [
            (false, false, [1, 6, 3, 5, 4, 2]),
            (false, true, [4, 1, 6, 3, 5, 2]),
            (true, false, [5, 3, 1, 6, 4, 2]),
            (true, true, [4, 5, 3, 1, 6, 2]),
        ] {
            let index = IndexTarget {
                tablet: storage_row::TabletId(1),
                column: 17,
                encoding: IndexEncoding::Tuple,
                predicate: None,
                unique: false,
                nulls_not_distinct: false,
                parts: vec![
                    KeyPart::Column(1, KeyOrder::default(), KeyFormat::default()),
                    KeyPart::Column(
                        2,
                        KeyOrder {
                            descending,
                            nulls_first,
                        },
                        KeyFormat::default(),
                    ),
                ],
            };
            let mut entries = Vec::new();
            for &(id, group, value) in rows {
                let row = [
                    ScalarValue::integer(id),
                    ScalarValue::integer(group),
                    value.map_or(ScalarValue::NULL, |s| ScalarValue::binary(s.into())),
                ];
                let primary = crate::key(i64::from(id));
                let encoded = index.entries(&codec, &primary, &row).unwrap();
                let image = codec.encode(&row, None, 42).unwrap();
                let rebuilt = index.backfill(&codec, &primary, &image).unwrap();
                assert!(encoded == rebuilt);
                assert_eq!(encoded.len(), 1);
                entries.push((encoded[0].key.clone(), id));
            }
            entries.sort_unstable_by(|a, b| a.0.cmp(&b.0));
            assert_eq!(
                entries.into_iter().map(|(_, id)| id).collect::<Vec<_>>(),
                expected
            );
        }
    }
}
