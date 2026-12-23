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

mod component;
mod record;
pub use component::{append, decode_signed, integer_array, key, KeyFormat};
use component::append_bytes;
pub(crate) use component::{complete, restore};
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

pub enum KeyPart {
    Column(usize, KeyFormat),
    RecordImage(usize, KeyOrder),
    Included(u64),
    Expression(super::RowExpression, KeyFormat),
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
        if self.compact_primary() && ty.base_type().is_signed_integer() {
            Ok((super::IndexEncoding::Signed, Vec::new()))
        } else {
            Ok((super::IndexEncoding::Tuple, vec![KeyPart::Column(slot, self.column_format(slot, KeyOrder::default())?)]))
        }
    }
}

// A variable locator is stored once. Its length lives outside the ordered
// bytes so even an empty string or a short primary prefix sorts correctly.
// The high bit distinguishes unique values from nullable-key suffixes.
const IN_VALUE: u32 = 1 << 31;

fn split_locator<'a>(
    compact: bool, key: &'a [u8], payload: &'a [u8],
) -> Result<(&'a [u8], &'a [u8]), Error> {
    if compact {
        // An empty value means the complete signed locator is already
        // the suffix. The index must have at least one key component.
        if payload.is_empty() {
            let (prefix, suffix) = key.split_last_chunk::<8>().ok_or(Error::InvalidRow)?;
            if prefix.is_empty() { return Err(Error::InvalidRow); }
            return Ok((suffix, payload));
        }
        return payload.split_at_checked(8).ok_or(Error::InvalidRow);
    }
    let (word, body) = payload.split_first_chunk::<4>().ok_or(Error::InvalidRow)?;
    let word = u32::from_le_bytes(*word);
    let len = (word & !IN_VALUE) as usize;
    if len == 0 { return Err(Error::InvalidRow); }
    if word & IN_VALUE != 0 {
        body.split_at_checked(len).ok_or(Error::InvalidRow)
    } else {
        let start = key.len().checked_sub(len).ok_or(Error::InvalidRow)?;
        Ok((&key[start..], body))
    }
}

impl RowCodec {
    pub fn index_locator<'a>(&self, key: &'a [u8], payload: &'a [u8]) -> Result<&'a [u8], Error> {
        split_locator(self.compact_primary(), key, payload).map(|(locator, _)| locator)
    }

    pub fn signed_index_locator(key: &[u8], payload: &[u8]) -> Result<i64, Error> {
        decode_signed(split_locator(true, key, payload)?.0)
    }

    fn index_payload(&self, primary: &[u8], in_key: bool, has_image: bool) -> Option<Vec<u8>> {
        if primary.is_empty() { return None; }
        if self.compact_primary() {
            // None borrows the primary bytes. An explicit empty value
            // costs no allocation. Keep the locator prefix for INCLUDE.
            return (in_key && !has_image).then(Vec::new);
        }
        // row_key bounds the key by MAX_ROW_BYTES (< 2^31).
        let mut payload = Vec::with_capacity(4 + if in_key { 0 } else { primary.len() });
        let word = primary.len() as u32 | if in_key { 0 } else { IN_VALUE };
        payload.extend_from_slice(&word.to_le_bytes());
        if !in_key { payload.extend_from_slice(primary); }
        Some(payload)
    }

    fn posting(&self, key: Vec<u8>, primary: &[u8]) -> storage_row::IndexRow {
        storage_row::IndexRow { key, value: self.index_payload(primary, true, false) }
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
    /// Restore a single ascending range key, including expression keys with
    /// no matching column in the heap tuple.
    pub fn range_key(&self, mut key: &[u8], ty: &sql_types::SqlType) -> Result<ScalarValue, Error> {
        if !ty.oid().is_range() || self.encoding != super::IndexEncoding::Tuple ||
            self.parts.len() != 1 || self.key_format(0).order != KeyOrder::default() {
            return Err(Error::InvalidRow);
        }
        let mut field = ScalarValue::NULL;
        component::restore(&mut key, ty, &mut field)?;
        Ok(field)
    }

    pub fn key_format(&self, position: usize) -> KeyFormat {
        match self.parts.get(position) {
            Some(KeyPart::Column(_, format) | KeyPart::Expression(_, format)) if !self.encoding.inverted() => format.clone(),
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
        if self.parts.is_empty() {
            let Some(key) = codec.index_key(self.column, self.unique, primary, row)? else {
                return Ok(Default::default());
            };
            return Ok(storage_row::IndexRows::from_buf([storage_row::IndexRow {
                key, value: codec.index_payload(primary, !self.unique, false),
            }]));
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
            return Ok(storage_row::IndexRows::from_buf([codec.posting(key, primary)]));
        }
        if self.encoding == super::IndexEncoding::ScalarHash {
            let [KeyPart::Column(slot, ..)] = self.parts.as_slice() else {
                return Err(Error::InvalidRow);
            };
            let field = row.get(*slot).ok_or(Error::InvalidRow)?;
            let Some(hash) = scalar_hash(field)? else { return Ok(Default::default()) };
            let mut key = super::key(hash).to_vec();
            key.extend_from_slice(primary);
            return Ok(storage_row::IndexRows::from_buf([codec.posting(key, primary)]));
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
                codec.posting(key, primary)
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
                        Ok(codec.posting(key, primary))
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
                Ok(codec.posting(key, primary))
            }).collect();
        }
        let mut key = Vec::with_capacity(16 + if self.unique { 0 } else { primary.len() });
        if self.encoding == super::IndexEncoding::TextRange {
            // Order the members of each 64-locator block by value. MVCC
            // then selects exactly the visible extrema for a given snapshot.
            let mut prefix = [0; 8];
            let len = primary.len().min(prefix.len());
            prefix[..len].copy_from_slice(&primary[..len]);
            let locator = u64::from_be_bytes(prefix);
            key.extend_from_slice(&(locator >> 6).to_be_bytes());
        }
        let mut included = Vec::new();
        let mut has_null = false;
        let mut residue = crate::RowKey::new();
        // Consecutive trailing index columns can already contain a leading
        // portion of the primary key. Keep a contiguous locator for reads.
        let mut overlap = 0;
        let mut overlap_start = 0;
        for part in &self.parts {
            if !codec.compact_primary() && !checking && !matches!(part, KeyPart::Included(_)) {
                match part {
                    KeyPart::Column(slot, format) if format.order == KeyOrder::default() => {
                        if codec.primary_slots().get(overlap) != Some(slot) { overlap = 0; }
                        if overlap == 0 { overlap_start = key.len(); }
                        if codec.primary_slots().get(overlap) == Some(slot) { overlap += 1; }
                    }
                    _ => overlap = 0,
                }
            }
            let value;
            let (field, format) = match part {
                KeyPart::Included(id) => {
                    included.push(*id);
                    continue;
                }
                KeyPart::Column(slot, format) => {
                    let field = row.get(*slot).ok_or(Error::InvalidRow)?;
                    if !checking && format.needs_image() {
                        if format.compact_image() {
                            if !field.is_null() {
                                format.save(field, |bytes| residue.extend_from_slice(bytes))?;
                            }
                        } else {
                            included.push(codec.columns().get(*slot).ok_or(Error::InvalidRow)?.id);
                        }
                    }
                    (field, format)
                }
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
                KeyPart::Expression(eval, format) => {
                    value = eval.evaluate_as(row, notice, actor).map_err(Error::Engine)?;
                    (&value, format)
                }
            };
            has_null |= field.is_null();
            format.append(&mut key, field)?;
        }
        if checking && has_null && !self.nulls_not_distinct {
            return Ok(Default::default());
        }
        let append_locator = !self.unique || (has_null && !self.nulls_not_distinct);
        if append_locator {
            let skip = if overlap == 0 { 0 } else { key.len() - overlap_start };
            if skip > 0 && !primary.starts_with(&key[overlap_start..]) {
                return Err(Error::InvalidRow);
            }
            key.extend_from_slice(&primary[skip..]);
        }
        let mut value = codec.index_payload(
            primary, append_locator || overlap == codec.primary_slots().len(),
            !residue.is_empty() || !included.is_empty(),
        );
        if !residue.is_empty() {
            let body = value.get_or_insert_with(|| {
                let mut payload = Vec::with_capacity(primary.len() + residue.len());
                payload.extend_from_slice(primary);
                payload
            });
            body.extend_from_slice(&residue);
        }
        if !checking && !included.is_empty() {
            value.get_or_insert_with(|| primary.to_vec()).extend(codec.encode_projection(row, &included)?);
        }
        Ok(storage_row::IndexRows::from_buf([storage_row::IndexRow { key, value }]))
    }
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
    encode_equality_key(values, None)
}

impl RowCodec {
    /// Use the referenced column's array comparison rules on both sides of
    /// a foreign key, including deferred actions and partition moves.
    pub fn reference_key(&self, slots: &[usize], values: &[ScalarValue]) -> Result<Option<Vec<u8>>, Error> {
        if slots.len() != values.len() {
            return Err(Error::InvalidRow);
        }
        if values.iter().any(ScalarValue::is_null) {
            return Ok(None);
        }
        encode_equality_key(values, Some((self, slots))).map(Some)
    }
}

fn encode_equality_key(values: &[ScalarValue], source: Option<(&RowCodec, &[usize])>) -> Result<Vec<u8>, Error> {
    let mut bytes = Vec::new();
    for (index, value) in values.iter().enumerate() {
        if let Some((codec, slots)) = source {
            let column = codec.columns().get(slots[index]).ok_or(Error::InvalidRow)?;
            let ty = column.column_type.sql_type.base_type();
            if values::array::supports_order(ty) {
                KeyFormat::new(ty, KeyOrder::default()).append(&mut bytes, value)?;
                continue;
            }
        }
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
    order: Vec<(usize, KeyFormat)>,
    signed: bool,
    compact_primary: bool,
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
            let order = self.codec.primary_slots().iter().map(|&slot| {
                let col = &self.codec.columns()[slot];
                Ok((position(col.id)?, self.codec.column_format(slot, KeyOrder::default())?))
            }).collect::<Result<_, Error>>()?;
            return Ok(UniqueProbe {
                tablet: self.base.tablet,
                order,
                signed: self.codec.compact_primary(),
                compact_primary: self.codec.compact_primary(),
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
            order.push((position(col.id)?, format.clone()));
        }
        if order.is_empty() {
            order.push((position(index.column)?, KeyFormat::default()));
        }
        Ok(UniqueProbe {
            tablet: index.tablet,
            order,
            signed: index.parts.is_empty(),
            compact_primary: self.codec.compact_primary(),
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
            split_locator(self.compact_primary, key, payload).map(|(locator, _)| locator)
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
            for (slot, format) in &self.order {
                format.append(&mut key, &values[*slot])?;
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

    /// The planner separately checks the record member types before
    /// selecting a direct record-column equality probe.
    pub fn record_column_key(&self, codec: &RowCodec) -> Option<CoveringKey> {
        let [KeyPart::Column(slot, format)] = self.parts.as_slice() else { return None };
        if self.encoding != super::IndexEncoding::Tuple || codec.has_virtual_columns()
            || format.order != KeyOrder::default() || !codec.layout().column(*slot)?.sql_type.is_composite() {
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
                KeyPart::Column(slot, format) => {
                    // The covering decoder consumes ascending marker/value pairs.
                    if format.order != KeyOrder::default() {
                        return None;
                    }
                    let ty = codec.layout().column(*slot)?.sql_type.base_type();
                    if format.needs_image() {
                        if !format.compact_image() {
                            included.push(u32::try_from(codec.columns()[*slot].id).ok()?);
                        }
                    } else if !KeyFormat::supports_order(ty) {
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
            codec.primary_slots().iter().any(|&slot| codec.key_only(slot) && codec.columns()[slot].id == *id)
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
        let (locator, mut image) = split_locator(codec.compact_primary(), key, payload)?;
        let mut values = vec![ScalarValue::NULL; codec.layout().len()];
        codec.restore_primary(locator, &mut values)?;
        for &slot in &self.keys {
            let ty = &codec.layout().column(slot).ok_or(Error::InvalidRow)?.sql_type;
            component::restore(&mut key, ty, &mut values[slot])?;
            component::complete(ty, &mut values[slot], &mut image)?;
        }
        if self.included.is_empty() {
            if !image.is_empty() { return Err(Error::InvalidRow); }
        } else {
            codec.decode_fields(None, image, Some(&self.included), &mut values)?;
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
    fn named_record_fields_share_sql_numeric_semantics_and_keep_originals() {
        use sql_types::Oid;
        for primary_record in [true, false] {
            let mut col = ColumnDefinition::for_create(
                16, b"r".to_vec(), ColumnKind::Composite, 512, i64::from(primary_record), false,
            );
            col.sql_type = sql_types::SqlType::composite(Oid(18000));
            let mut codec = RowCodec::new(VersionedColumns::initial(vec![
                col, ColumnDefinition::for_create(17, b"i".to_vec(),
                    ColumnKind::Signed(IntegerWidth::I64), 8, i64::from(!primary_record), false),
            ])).unwrap();
            codec.bind_record_columns(&[(0, vec![
                Oid::INT4.sql_type(), Oid::NUMERIC.sql_type(), Oid::TEXT.sql_type(), Oid::FLOAT8.sql_type()
            ])]);
            let (encoding, parts) = codec.column_key(16).unwrap();
            let index = IndexTarget {
                tablet: storage_row::TabletId(2), column: 16, encoding,
                predicate: None, unique: true, nulls_not_distinct: false, parts,
            };
            let check = |text: &str| {
                let row = [ScalarValue::binary(text.as_bytes().into()), ScalarValue::bigint(3)];
                let primary = crate::row_key(&codec, &row).unwrap();
                let image = codec.encode(&row, None, 1).unwrap();
                assert_eq!(codec.decode(&primary, &image, None).unwrap().values(), row);
                let entry = index.entries(&codec, &primary, &row).unwrap().pop().unwrap();
                assert!(entry == index.backfill(&codec, &primary, &image).unwrap()[0]);
                let covering = index.projected_key(&codec, &[16]).unwrap();
                let values = covering.decode(&codec, &entry.key, entry.value_or(&primary)).unwrap();
                assert_eq!(values[0], row[0]);
                if primary_record { assert_eq!(primary.as_slice(), entry.key); }
                entry.key
            };
            assert_eq!(check(r#"(2,1.20,"a,b",-0)"#), check(r#"(2,1.2,"a,b",0)"#));
            assert!(check("(2,1.00,,5)") < check("(10,1,,5)"));
            assert!(check("(2,1,,5)") < check("(,1,,5)"));
        }
    }

    #[test]
    fn primary_record_arrays_restore_member_scales_and_bounds() {
        use sql_types::{Oid, SqlType};
        let mut col = ColumnDefinition::for_create(16, b"r".to_vec(), ColumnKind::Composite, 512, 1, false);
        col.sql_type = SqlType::record_array(Oid(18001), Oid(18000));
        let mut codec = RowCodec::new(VersionedColumns::initial(vec![col])).unwrap();
        codec.bind_record_columns(&[(0, vec![Oid::NUMERIC.sql_type(), Oid::TEXT.sql_type()])]);
        let check = |s: &str| {
            let row = [ScalarValue::binary(s.as_bytes().into())];
            let primary = crate::row_key(&codec, &row).unwrap();
            let image = codec.encode(&row, None, 1).unwrap();
            assert_eq!(codec.decode(&primary, &image, None).unwrap().values(), row);
            primary
        };
        let a = check(r#"{"(2.00,USD)",NULL}"#);
        assert_eq!(a, check(r#"{"(2,USD)",NULL}"#));
        assert!(a < check(r#"{"(10,USD)",NULL}"#));
        assert!(a > check(r#"[0:1]={"(2.0,USD)",NULL}"#));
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
                    KeyPart::Column(1, KeyFormat::default()),
                    KeyPart::Column(
                        2,
                        KeyFormat::new(&sql_types::Oid::BYTEA.sql_type(), KeyOrder { descending, nulls_first }),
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
                let entry = &encoded[0];
                let payload = entry.value_or(&primary);
                assert!(payload.is_empty());
                assert_eq!(codec.index_locator(&entry.key, payload).unwrap(), primary);
                assert_eq!(RowCodec::signed_index_locator(&entry.key, payload).unwrap(), i64::from(id));
                entries.push((entry.key.clone(), id));
            }
            entries.sort_unstable_by(|a, b| a.0.cmp(&b.0));
            assert_eq!(
                entries.into_iter().map(|(_, id)| id).collect::<Vec<_>>(),
                expected
            );
        }
    }

    #[test]
    fn covering_tuple_restores_originals_without_distinguishing_equal_keys() {
        use sql_types::Oid;
        use storage_row::TabletId;
        let columns = [
            ColumnKind::Signed(IntegerWidth::I64),
            ColumnKind::CatalogScalar(Oid::NUMERIC),
            ColumnKind::Char(charset::TextCollation::C),
            ColumnKind::Float8,
            ColumnKind::CatalogScalar(Oid::INTERVAL),
            ColumnKind::Varbinary,
            ColumnKind::Signed(IntegerWidth::I32),
        ].into_iter().enumerate().map(|(slot, kind)| {
            ColumnDefinition::for_create(
                16 + slot as i64, format!("c{slot}").into_bytes(), kind, 8,
                i64::from(slot == 0), slot != 0,
            )
        }).collect();
        let codec = RowCodec::new(VersionedColumns::initial(columns)).unwrap();
        let parts = (1..7).map(|slot| {
            let ty = &codec.layout().column(slot).unwrap().sql_type;
            KeyPart::Column(slot, KeyFormat::new(ty, KeyOrder::default()))
        }).collect();
        let index = IndexTarget {
            tablet: TabletId(2), column: 17, encoding: IndexEncoding::Tuple,
            predicate: None, unique: true, nulls_not_distinct: true, parts,
        };
        let leaf = crate::LeafStorage { codec, base: TabletId(1).into(), indexes: vec![index] };
        let codec = &leaf.codec;
        let index = &leaf.indexes[0];
        let covering = index.covering_key(codec).unwrap();
        let probe = leaf.unique_probe(Some(index), &[22, 21, 20, 19, 18, 17]).unwrap();
        let bytes = |s: &[u8]| ScalarValue::binary(s.into());
        let check = |n: &str, code: &[u8], zero: f64, duration: &[u8]| {
            let row = [
                ScalarValue::bigint(i64::MIN),
                ScalarValue::decimal(values::Decimal::from_sql_text(n.as_bytes()).unwrap()).unwrap(),
                bytes(code), ScalarValue::double(zero), bytes(duration), bytes(b"a\0b\0"),
                ScalarValue::integer(-17),
            ];
            let primary = crate::row_key(codec, &row).unwrap();
            let entry = index.entries(codec, &primary, &row).unwrap().pop().unwrap();
            let image = codec.encode(&row, None, 50).unwrap();
            assert!(index.backfill(codec, &primary, &image).unwrap()[0] == entry);
            let reversed = row[1..].iter().rev().cloned().collect::<Vec<_>>();
            assert_eq!(probe.key(&reversed).unwrap(), entry.key);
            assert_eq!(index.constraint_key(codec, &row).unwrap().unwrap(), entry.key);
            let payload = entry.value_or(&primary);
            let decoded = covering.decode(codec, &entry.key, payload).unwrap();
            assert_eq!(decoded[0].as_i64().unwrap(), Some(i64::MIN));
            assert_eq!(decoded[1].as_decimal().unwrap().unwrap().to_sql_text(), n);
            assert_eq!(decoded[2].as_bytes().unwrap(), Some(code));
            assert_eq!(decoded[3].as_float().unwrap().unwrap().to_bits(), zero.to_bits());
            assert_eq!(decoded[4].as_bytes().unwrap(), Some(duration));
            assert_eq!(decoded[5].as_bytes().unwrap().unwrap(), b"a\0b\0");
            assert_eq!(decoded[6].as_i64().unwrap(), Some(-17));
            assert!(covering.decode(codec, &entry.key[..entry.key.len()-1], payload).is_err());
            entry.key
        };
        assert_eq!(
            check("-1.20", b"foo  ", -0.0, b"1 mon"),
            check("-1.2", b"foo", 0.0, b"30 days"),
        );
        for n in ["0.00", "1.200", "NaN", "Infinity", "-Infinity"] {
            check(n, b"foo", 0.0, b"1 mon");
        }
    }

    #[test]
    fn secondary_keys_share_a_variable_locator_across_nullable_and_covering_paths() {
        use storage_row::TabletId;
        let codec = RowCodec::new(VersionedColumns::initial(vec![
            ColumnDefinition::for_create(16, b"k".to_vec(), ColumnKind::Varbinary, 512, 1, false),
            ColumnDefinition::for_create(17, b"i".to_vec(), ColumnKind::Signed(IntegerWidth::I32), 4, 2, false),
            ColumnDefinition::for_create(18, b"v".to_vec(), ColumnKind::Signed(IntegerWidth::I32), 4, 0, true),
        ])).unwrap();
        let leaf = crate::LeafStorage { codec, base: TabletId(1).into(), indexes: vec![] };
        let codec = &leaf.codec;
        let part = |slot| KeyPart::Column(slot, KeyFormat::new(
            &codec.layout().column(slot).unwrap().sql_type, KeyOrder::default()));
        let mut index = IndexTarget {
            tablet: TabletId(2), column: 18, encoding: IndexEncoding::Tuple,
            predicate: None, unique: true, nulls_not_distinct: false, parts: vec![part(2)],
        };
        let mut row = [ScalarValue::binary(vec![0; 210].into()), ScalarValue::integer(6), ScalarValue::integer(1)];
        let primary = crate::row_key(codec, &row).unwrap();
        let probe = leaf.unique_probe(None, &[17, 16]).unwrap();
        assert_eq!(probe.key(&[row[1].clone(), row[0].clone()]).unwrap(), primary.as_slice());
        let check = |index: &IndexTarget, row: &[ScalarValue], in_key: bool| {
            let image = codec.encode(row, None, 4).unwrap();
            let entry = index.entries(codec, &primary, row).unwrap().pop().unwrap();
            assert!(index.backfill(codec, &primary, &image).unwrap()[0] == entry);
            let payload = entry.value_or(&primary);
            assert_eq!(codec.index_locator(&entry.key, payload).unwrap(), primary.as_slice());
            assert_eq!(entry.key.ends_with(&primary), in_key);
            assert_eq!(payload.len(), if in_key { 4 } else { 4 + primary.len() });
            assert!(codec.index_locator(&entry.key, &payload[..3]).is_err());
            assert_eq!(index.covering_key(codec).unwrap().decode(codec, &entry.key, payload).unwrap(), row);
            entry.key
        };
        let original = check(&index, &row, false);
        assert_eq!(original, leaf.unique_probe(Some(&index), &[18]).unwrap().key(&row[2..]).unwrap());
        row[2] = ScalarValue::NULL;
        check(&index, &row, true);
        row[2] = ScalarValue::integer(1);
        index.unique = false;
        let expected = check(&index, &row, true);
        index.parts.push(part(0));
        assert_eq!(check(&index, &row, true), expected);
        index.parts.push(part(1));
        assert_eq!(check(&index, &row, true), expected);
        index.unique = true;
        assert_eq!(check(&index, &row, true), expected);
    }
}
