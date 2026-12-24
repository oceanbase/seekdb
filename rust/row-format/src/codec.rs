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

use catalog_types::column_history::{ColumnDefinition, ColumnKind};
use catalog_types::integer_defaults::{decode_integer, IntegerDefault};
use catalog_types::native_table::VersionedColumns;
use catalog_types::{Column, ColumnVisibility, ColumnWidth};
use storage_row::{Encoder, Layout, StorageType};
use sql_types::{ColumnDesc, RowLayout};
use sql_types::{IntegerWidth, SqlType};
use values::{Row, ScalarValue, ScalarValueView};

use super::{decode_signed, key, Error, KeyFormat, KeyOrder, RowKey};

struct TableLayout {
    layout: RowLayout,
    columns: Vec<Column>,
    defaults: Vec<Option<ScalarValue>>,
}

/// Column layout and value encoding independent of relation and tablet identity.
pub struct RowCodec {
    primary_slots: Box<[usize]>,
    record_types: Box<[(usize, std::sync::Arc<[sql_types::Oid]>)]>,
    catalog_acls: bool,
    compact_primary: bool,
    virtual_slots: Vec<usize>,
    layout: RowLayout,
    columns: Vec<Column>,
    defaults: Vec<Option<ScalarValue>>,
    physical: Layout,
    toast: crate::toast::Policy,
}

impl RowCodec {
    pub fn new(schema: VersionedColumns) -> Result<Self, Error> {
        let toast = crate::toast::Policy::new(&schema);
        let virtual_slots = schema.columns.iter()
            .filter(|c| c.lifetime.contains(schema.generation))
            .enumerate()
            .filter_map(|(slot, c)| c.definition.storage.virtual_only.then_some(slot))
            .collect();
        let mut ordered = schema.columns.iter()
            .filter(|c| c.lifetime.contains(schema.generation))
            .enumerate()
            .filter_map(|(slot, c)| (c.definition.key_position > 0)
                .then_some((c.definition.key_position, slot)))
            .collect::<Vec<_>>();
        ordered.sort_unstable();
        let primary_slots = ordered.into_iter().map(|(_, slot)| slot).collect::<Box<[_]>>();
        if primary_slots.is_empty() {
            return Err(Error::Unsupported);
        }
        let (
            TableLayout {
                layout,
                columns,
                defaults,
            },
            physical,
        ) = Self::versioned_layout(schema)?;
        Ok(Self {
            compact_primary: primary_slots.len() == 1
                && columns[primary_slots[0]].column_type.sql_type.base_type().is_signed_integer(),
            primary_slots,
            record_types: Box::default(),
            catalog_acls: false,
            virtual_slots,
            layout,
            columns,
            defaults,
            physical,
            toast,
        })
    }

    pub fn bind_catalog_acls(&mut self) {
        self.catalog_acls = self.layout.columns().iter().any(|c| c.sql_type.oid() == sql_types::Oid::ACLITEM_ARRAY);
    }

    /// Named records carry an OID in the scalar SQL type. Resolve member
    /// comparisons from the same snapshot as the table and indexes.
    pub fn bind_record_columns(&mut self, records: &[(usize, Vec<SqlType>)]) {
        self.record_types = records.iter().map(|(slot, fields)| {
            (*slot, fields.iter().map(|field| field.base_type().oid()).collect())
        }).collect();
    }

    pub fn column_format(&self, slot: usize, order: KeyOrder) -> Result<KeyFormat, Error> {
        let ty = &self.columns.get(slot).ok_or(Error::InvalidRow)?.column_type.sql_type;
        if !self.record_types.is_empty() && ty.base_type().domain_array_storage().is_none()
            && (ty.base_type().is_composite() || ty.base_type().record_element().is_some()) {
            let (_, types) = self.record_types.iter().find(|(s, _)| *s == slot).ok_or(Error::InvalidRow)?;
            return Ok(KeyFormat::record(types.clone(), ty.base_type().record_element().is_some(), order));
        }
        Ok(KeyFormat::new(ty, order))
    }

    pub fn set_toast_target(&mut self, target: usize) {
        self.toast.target = target;
    }

    pub fn is_virtual(&self, slot: usize) -> bool {
        !self.virtual_slots.is_empty() && self.virtual_slots.binary_search(&slot).is_ok()
    }

    pub fn has_virtual_columns(&self) -> bool {
        !self.virtual_slots.is_empty()
    }

    pub fn heap_bytes(&self) -> usize {
        self.layout.heap_bytes() + self.toast.heap_bytes()
            + std::mem::size_of_val(&*self.primary_slots)
            + std::mem::size_of_val(&*self.record_types)
            + self.record_types.iter().map(|(_, fields)| std::mem::size_of_val(&**fields)).sum::<usize>()
            + self.virtual_slots.capacity() * size_of::<usize>()
            + self.columns.capacity() * size_of::<Column>()
            + self
                .columns
                .iter()
                .map(|c| c.name.capacity())
                .sum::<usize>()
            + self.defaults.capacity() * size_of::<Option<ScalarValue>>()
            + self
                .defaults
                .iter()
                .flatten()
                .map(ScalarValue::retained_payload_bytes)
                .sum::<usize>()
            + std::mem::size_of_val(self.physical.columns())
            + self
                .physical
                .columns()
                .iter()
                .filter_map(|c| c.missing.as_ref())
                .map(Vec::capacity)
                .sum::<usize>()
    }

    pub fn layout(&self) -> &RowLayout {
        &self.layout
    }

    pub fn columns(&self) -> &[Column] {
        &self.columns
    }

    pub fn projection(&self, slots: &[usize]) -> Result<Option<Vec<u32>>, Error> {
        if self.reads_all_values(slots) {
            return Ok(None);
        }
        let ids = slots
            .iter()
            .filter(|&&slot| !self.key_only(slot) && !self.is_virtual(slot))
            .map(|&slot| {
                u32::try_from(self.columns().get(slot).ok_or(Error::InvalidRow)?.id)
                    .map_err(|_| Error::InvalidRow)
            })
            .collect::<Result<_, _>>()?;
        Ok(Some(ids))
    }

    fn reads_all_values(&self, slots: &[usize]) -> bool {
        // The key travels separately. A dropped column may still own an LOB
        // in older images, so keep pruning when physical and live widths differ.
        let width = self.columns.len();
        self.physical.columns().len() == width
            && slots
                .iter()
                .copied()
                .filter(|&s| !self.key_only(s))
                .eq((0..width).filter(|&s| !self.key_only(s)))
    }

    pub fn default_value(&self, slot: usize) -> Option<&ScalarValue> {
        self.defaults.get(slot)?.as_ref()
    }

    /// The first key column. Only compact_primary() guarantees it is the full locator.
    pub fn primary_slot(&self) -> usize {
        self.primary_slots[0]
    }

    pub fn primary_slots(&self) -> &[usize] {
        &self.primary_slots
    }

    pub fn compact_primary(&self) -> bool {
        self.compact_primary
    }

    pub(crate) fn key_only(&self, slot: usize) -> bool {
        self.primary_slots.contains(&slot) && (self.compact_primary
            || !Self::primary_image(&self.columns[slot].column_type.sql_type))
    }

    fn primary_image(ty: &SqlType) -> bool {
        KeyFormat::new(ty, KeyOrder::default()).needs_image()
    }

    pub fn max_primary_key(&self) -> Option<u64> {
        if !self.compact_primary { return None; }
        let declaration = &self.layout.column(self.primary_slot())?.sql_type;
        declaration.integer_bounds()?.1.try_into().ok()
    }

    /// Values are in declared key order, independent of the table's column order.
    /// A proper prefix can be used to form lexicographic range bounds.
    pub fn encode_primary(&self, values: &[ScalarValue]) -> Result<RowKey, Error> {
        if values.is_empty() || values.len() > self.primary_slots.len() {
            return Err(Error::InvalidRow);
        }
        self.encode_components(self.primary_slots.iter().copied().zip(values))
    }

    fn encode_components<'a>(
        &self, mut fields: impl Iterator<Item = (usize, &'a ScalarValue)>,
    ) -> Result<RowKey, Error> {
        if self.compact_primary {
            let (slot, field) = fields.next().ok_or(Error::InvalidRow)?;
            let n = field.as_i64().map_err(|_| Error::InvalidRow)?.ok_or(Error::NotNull { slot })?;
            return Ok(RowKey::from_slice(&key(n)));
        }
        let mut bytes = Vec::with_capacity(16 * self.primary_slots.len());
        for (slot, field) in fields {
            if field.is_null() {
                return Err(Error::NotNull { slot });
            }
            self.column_format(slot, KeyOrder::default())?.append(&mut bytes, field)?;
        }
        if bytes.len() > storage_row::MAX_ROW_BYTES { return Err(Error::RowTooLarge); }
        Ok(RowKey::from_vec(bytes))
    }

    pub(crate) fn restore_primary(
        &self, mut key: &[u8], values: &mut [ScalarValue],
    ) -> Result<(), Error> {
        if self.compact_primary {
            let slot = self.primary_slot();
            let value = ScalarValue::bigint(decode_signed(key)?);
            value.validate_type(self.columns[slot].column_type.sql_type.base_type())
                .map_err(|_| Error::InvalidRow)?;
            values[slot] = value;
            return Ok(());
        }
        for &slot in self.primary_slots() {
            if key.first() != Some(&0) { return Err(Error::InvalidRow); }
            let ty = &self.columns[slot].column_type.sql_type;
            crate::keys::restore(&mut key, ty, &mut values[slot])?;
        }
        if !key.is_empty() { return Err(Error::InvalidRow); }
        Ok(())
    }

    pub fn validate_layout(columns: &[ColumnDefinition]) -> Result<(), Error> {
        Self::layout_for(columns).map(|_| ())
    }

    pub fn column_type(c: &ColumnDefinition) -> Result<ColumnDesc, Error> {
        let storage = match c.data_type {
            ColumnKind::Range => sql_types::Oid::INT4_RANGE.sql_type(),
            ColumnKind::Composite => sql_types::Oid::RECORD.sql_type(),
            ColumnKind::NamedEnum => sql_types::Oid::INT8.sql_type(),
            kind => kind.declared_type(c.size).ok_or(Error::Unsupported)?,
        };
        let sql_type = c.sql_type.as_ref().unwrap_or(&storage);
        if storage_type_for(sql_type) != Some(storage_type_for(&storage).ok_or(Error::Unsupported)?) {
            return Err(Error::Unsupported);
        }
        Ok(ColumnDesc::new(sql_type.clone(), c.nullable && c.key_position == 0))
    }

    /// Logical columns can be bound before any physical row layout is needed.
    pub fn column_metadata(c: &ColumnDefinition) -> Result<Column, Error> {
        let length = i32::try_from(c.size).map_err(|_| Error::Unsupported)?;
        let column_type = Self::column_type(c)?;
        let nullable = column_type.nullable;
        Ok(Column {
            id: c.storage.id,
            name: c.name.clone(),
            visibility: if c.visible {
                ColumnVisibility::Visible
            } else {
                ColumnVisibility::Hidden
            },
            // Historical rows may still contain NULL until validation succeeds.
            not_null_for_read: !nullable && !c.has_unvalidated_not_null(),
            auto_increment: false,
            generated: c.generated,
            column_type,
            width: ColumnWidth::declared(c.storage.precision, length),
        })
    }

    fn layout_for<'a>(columns: impl IntoIterator<Item = &'a ColumnDefinition>) -> Result<TableLayout, Error> {
        let mut typed = Vec::new();
        let mut metadata = Vec::new();
        let mut defaults = Vec::new();
        let mut keys = Vec::new();
        for c in columns {
            if c.key_position > 0 {
                keys.push(c.key_position);
            }
            if c.key_position < 0 || (c.key_position != 0 && c.storage.virtual_only)
                || (c.generated && !c.storage.current_default_is_expression)
                || c.storage.autoincrement
                || c.storage.descending
            {
                return Err(Error::Unsupported);
            }
            let column = Self::column_metadata(c)?;
            let column_type = &column.column_type;
            let default = if c.storage.has_current_default && !c.storage.current_default_is_expression {
                Some(decode_default(&column_type.sql_type, &c.storage.current_default)?)
            } else {
                None
            };
            typed.push(ColumnDesc::new(column_type.sql_type.clone(), !column.not_null_for_read));
            defaults.push(default);
            metadata.push(column);
        }
        keys.sort_unstable();
        if keys.is_empty() || !keys.into_iter().enumerate().all(|(i, pos)| pos == i as i64 + 1) {
            return Err(Error::Unsupported);
        }
        Ok(TableLayout {
            layout: RowLayout::new(typed),
            columns: metadata,
            defaults,
        })
    }

    pub fn index_column(&self, name: &[u8]) -> Result<u64, Error> {
        let (slot, column) = self
            .columns
            .iter()
            .enumerate()
            .find(|(_, column)| {
                column.visibility != catalog_types::ColumnVisibility::Hidden
                    && catalog_types::name_matches(false, &column.name, name)
            })
            .ok_or(Error::UnknownColumn)?;
        match self.layout.column(slot).map(|column| &column.sql_type) {
            Some(declaration) if declaration.is_signed_integer() => Ok(column.id),
            _ => Err(Error::Unsupported),
        }
    }

    /// Preserve the complete entry. A projection can intentionally emit
    /// an empty payload or store a variable-length locator and an image.
    pub fn backfill_entry(
        &self,
        column: u64,
        unique: bool,
        primary: &[u8],
        row: &[u8],
    ) -> Result<Option<storage_row::IndexRow>, Error> {
        let row = self.decode(primary, row, None)?;
        let (encoding, parts) = self.column_key(column)?;
        let index = crate::IndexTarget {
            tablet: storage_row::TabletId(0), column, encoding, parts, unique,
            predicate: None, nulls_not_distinct: false,
        };
        Ok(index.entries(self, primary, row.values())?.pop())
    }

    pub fn index_key(
        &self,
        column: u64,
        unique: bool,
        primary: &[u8],
        row: &[ScalarValue],
    ) -> Result<Option<Vec<u8>>, Error> {
        let slot = self
            .columns
            .iter()
            .position(|item| item.id == column)
            .ok_or(Error::InvalidRow)?;
        let value = row
            .get(slot)
            .ok_or(Error::InvalidRow)?
            .as_i64()
            .map_err(|_| Error::InvalidRow)?;
        match value {
            // Full non-unique index walks must see nulls last. All signed
            // bounds end at a 16-byte key, even for MAX with the last ID.
            // Constraint checks request a logical key without a locator.
            // A NULL is absent from that key, even for a deferred index.
            None if !unique && !primary.is_empty() => {
                let mut encoded = vec![u8::MAX; 16];
                encoded.extend_from_slice(primary);
                Ok(Some(encoded))
            }
            None => Ok(None),
            Some(value) => {
                let mut encoded = Vec::with_capacity(16);
                encoded.extend_from_slice(&key(value));
                if !unique {
                    encoded.extend_from_slice(primary);
                }
                Ok(Some(encoded))
            }
        }
    }

    /// Before images must round-trip rows predating NOT VALID constraints.
    /// Only a newly written row must satisfy every enabled constraint.
    pub fn encode_before(&self, values: &[ScalarValue]) -> Result<Vec<u8>, Error> {
        let mut fields = self.encode_fields(values, None, false)?;
        // Before images are reconstructed from logical values. Reserve the
        // field for the replacement supplied by every update delta.
        fields.push(Layout::WRITER_XID, None).ok_or(Error::InvalidRow)?;
        fields.finish_image(self.physical.generation()).ok_or(Error::InvalidRow)
    }

    pub fn encode(
        &self,
        values: &[ScalarValue],
        assigned: Option<&[u64]>,
        writer: u32,
    ) -> Result<Vec<u8>, Error> {
        self.encode_row(values, assigned, writer, true)
    }

    /// Rewriting an existing tuple preserves NULLs predating NOT VALID.
    /// The layout still enforces every validated requirement.
    pub fn encode_rewrite(&self, values: &[ScalarValue], writer: u32) -> Result<Vec<u8>, Error> {
        self.encode_row(values, None, writer, false)
    }

    fn encode_row(
        &self,
        values: &[ScalarValue],
        assigned: Option<&[u64]>,
        writer: u32,
        enforce: bool,
    ) -> Result<Vec<u8>, Error> {
        let mut fields = self.encode_fields(values, assigned, enforce)?;
        fields.push(Layout::WRITER_XID, Some(&writer.to_le_bytes())).ok_or(Error::InvalidRow)?;
        match assigned {
            None => fields.finish_image(self.physical.generation()).ok_or(Error::InvalidRow),
            Some(_) => Ok(fields.finish()),
        }
    }

    pub(crate) fn encode_projection(&self, values: &[ScalarValue], included: &[u64]) -> Result<Vec<u8>, Error> {
        // A covering entry is read independently of the base row. Unlike
        // a delta, it must carry the schema generation of its own fields.
        self.encode_fields(values, Some(included), false)?
            .finish_image(self.physical.generation()).ok_or(Error::InvalidRow)
    }

    fn encode_fields(
        &self,
        values: &[ScalarValue],
        assigned: Option<&[u64]>,
        enforce: bool,
    ) -> Result<Encoder, Error> {
        if values.len() != self.columns.len()
            || assigned.is_some_and(|ids| {
                ids.iter()
                    .any(|id| !self.columns.iter().any(|c| c.id == *id))
            })
        {
            return Err(Error::InvalidRow);
        }
        let packed = self.toast.pack(values, &self.layout)?;
        let mut encoded =
            Encoder::with_capacity(32 + assigned.map_or(values.len(), <[u64]>::len) * 16);
        let mut size = storage_row::IMAGE_HEADER_BYTES + storage_row::field_size(Some(&[0; 4]));
        for (slot, value) in values.iter().enumerate() {
            // Old images never carry virtual fields, even for NOT NULL.
            if self.is_virtual(slot) {
                continue;
            }
            let column = self.layout.column(slot).ok_or(Error::InvalidRow)?;
            let integer;
            let float;
            let sql_type = column.sql_type.base_type();
            if self.primary_slots.contains(&slot) && !self.compact_primary {
                if value.is_null() { return Err(Error::NotNull { slot }); }
                let format = self.column_format(slot, KeyOrder::default())?;
                if format.compact_image() {
                    value.validate_type(sql_type).map_err(|_| Error::InvalidRow)?;
                    let id = self.columns[slot].id;
                    if assigned.is_none_or(|ids| ids.contains(&id)) {
                        let mut image = RowKey::new();
                        format.save(value, |bytes| image.extend_from_slice(bytes))?;
                        encoded.push(u32::try_from(id).map_err(|_| Error::InvalidRow)?, Some(&image))
                            .ok_or(Error::InvalidRow)?;
                        size += storage_row::field_size(Some(&image));
                        if size > storage_row::MAX_ROW_BYTES { return Err(Error::RowTooLarge); }
                    }
                    continue;
                }
            }
            let decimal;
            let bytes: Option<&[u8]> = match (
                storage_type_for(sql_type).ok_or(Error::Unsupported)?,
                value.view(sql_type).map_err(|_| Error::InvalidRow)?,
            ) {
                (_, ScalarValueView::Null(_)) if column.nullable && (!enforce || self.columns[slot].column_type.nullable) => None,
                (_, ScalarValueView::Null(_)) => return Err(Error::NotNull { slot }),
                (StorageType::F64, ScalarValueView::Float32 { value, .. }) => {
                    float = f64::from(value).to_le_bytes();
                    Some(&float)
                }
                (StorageType::F64, ScalarValueView::Float64 { value, .. }) => {
                    float = value.to_le_bytes();
                    Some(&float)
                }
                (StorageType::I64, ScalarValueView::NamedEnum { member, .. }) => {
                    integer = i64::from(member).to_le_bytes();
                    Some(&integer)
                }
                (StorageType::I64, ScalarValueView::Signed { value, .. })
                    if let Some(width) = sql_type
                        .integer_width()
                        .filter(|id| id.is_signed_integer()) =>
                {
                    let shift = 64 - u32::from(width.bits());
                    if (value << shift) >> shift != value {
                        return Err(Error::NumericOverflow);
                    }
                    integer = value.to_le_bytes();
                    Some(&integer)
                }
                (StorageType::Bytes, ScalarValueView::Decimal { value, .. }) => {
                    decimal = value.to_sql_text();
                    Some(decimal.as_bytes())
                }
                (StorageType::Bytes, ScalarValueView::Text { bytes, .. }) => {
                    if self.toast.applies(slot) && sql_type.oid() == sql_types::Oid::TEXT && value.is_native_text() {
                        Some(bytes)
                    } else {
                        Some(stored_text(sql_type, bytes)?)
                    }
                }
                (StorageType::Bytes, ScalarValueView::Binary { bytes: value, .. }) => {
                    // A PostgreSQL bytea declaration has no column width.
                    // The physical row builder enforces the overall limit.
                    if sql_type.max_bytes().is_some_and(|limit| value.len() > limit as usize) {
                        return Err(Error::InvalidRow);
                    }
                    Some(value)
                }
                _ => return Err(Error::InvalidRow),
            };
            // The ordered primary key already travels with every mutation.
            if self.key_only(slot) {
                continue;
            }
            let bytes = packed.get(slot).and_then(Option::as_deref).or(bytes);
            size += storage_row::field_size(bytes);
            if size > storage_row::MAX_ROW_BYTES {
                return Err(Error::RowTooLarge);
            }
            let id = self.columns[slot].id;
            if assigned.is_none_or(|ids| ids.contains(&id)) {
                encoded
                    .push(u32::try_from(id).map_err(|_| Error::InvalidRow)?, bytes)
                    .ok_or(Error::InvalidRow)?;
            }
        }
        Ok(encoded)
    }

    pub fn decode(
        &self,
        key: &[u8],
        row: &[u8],
        selected: Option<&[u32]>,
    ) -> Result<Row, Error> {
        self.decode_with_writer(key, row, selected).map(|(row, _)| row)
    }

    pub fn decode_with_writer(
        &self,
        key: &[u8],
        row: &[u8],
        selected: Option<&[u32]>,
    ) -> Result<(Row, Option<u32>), Error> {
        let mut values = vec![ScalarValue::NULL; self.layout.len()];
        self.restore_primary(key, &mut values)?;
        let writer = self.decode_fields(Some(key), row, selected, &mut values)?;
        Ok((Row::from_values(values), writer))
    }

    /// Use the same logical OID for a datum and its pg_toast chunks.
    /// A covering index does not carry a reference to the heap datum.
    pub fn toast_chunk_id(key: &[u8], field: u64) -> std::num::NonZeroU32 {
        use std::hash::{Hash, Hasher};
        let mut hash = std::collections::hash_map::DefaultHasher::new();
        (key, field).hash(&mut hash);
        std::num::NonZeroU32::new(hash.finish() as u32).unwrap_or(std::num::NonZeroU32::MIN)
    }

    pub(crate) fn decode_fields(&self, key: Option<&[u8]>, row: &[u8], selected: Option<&[u32]>, values: &mut [ScalarValue])
        -> Result<Option<u32>, Error>
    {
        self.visit_values(row, selected, |slot, column, bytes| {
            if !self.compact_primary && self.primary_slots.contains(&slot)
                && KeyFormat::new(&column.sql_type, KeyOrder::default()).compact_image() {
                let mut residue = bytes?;
                crate::keys::complete(&column.sql_type, &mut values[slot], &mut residue).ok()?;
                return residue.is_empty().then_some(());
            }
            values[slot] = match bytes.filter(|_| self.toast.applies(slot)) {
                Some(raw) => crate::toast::decode(column.sql_type.base_type(), raw,
                    || key.map(|key| Self::toast_chunk_id(key, self.columns[slot].id)))?,
                // GRANT/REVOKE construct a one-dimensional ACL, even with no entries.
                None if self.catalog_acls && column.sql_type.oid() == sql_types::Oid::ACLITEM_ARRAY
                    && bytes == Some(b"{}") => ScalarValue::empty_vector(),
                None => decode_value(bytes, column)?,
            };
            Some(())
        })
    }

    /// PostgreSQL tuple width for the visible row image. The primary key
    /// travels separately in storage but occupies its declared heap slot.
    pub fn heap_tuple_bytes(&self, key: &[u8], image: &[u8]) -> Result<usize, Error> {
        let mut widths = vec![None; self.columns.len()];
        // Only variable-width key fields need reassembly. Keep unrelated
        // external and compressed columns out of the decoder.
        let mut primary = Vec::new();
        for &slot in self.primary_slots() {
            let column = &self.columns[slot];
            if column.visibility != ColumnVisibility::Visible { continue; }
            let ty = column.column_type.sql_type.base_type();
            let len = if ty.is_named_enum() { 4 } else { ty.oid().len_bytes() };
            if len > 0 {
                widths[slot] = Some((len as usize, match len { 1 => 1, 2 => 2, 8 => 8, _ => 4 }));
            } else if primary.is_empty() {
                primary.resize(self.layout.len(), ScalarValue::NULL);
                self.restore_primary(key, &mut primary)?;
            }
        }
        self.visit_values(image, None, |slot, column, raw| {
            if let Some(bytes) = raw {
                let ty = column.sql_type.base_type();
                let len = ty.oid().len_bytes();
                if !primary.is_empty() && self.primary_slots.contains(&slot)
                    && KeyFormat::new(ty, KeyOrder::default()).compact_image() {
                    let mut image = bytes;
                    crate::keys::complete(ty, &mut primary[slot], &mut image).ok()?;
                    if !image.is_empty() { return None; }
                } else if widths[slot].is_none() {
                    widths[slot] = Some(if len > 0 {
                        (len as usize, match len { 1 => 1, 2 => 2, 8 => 8, _ => 4 })
                    } else {
                        self.toast.heap_field(slot, bytes)?
                    });
                }
            }
            Some(())
        })?;
        for &slot in self.primary_slots() {
            if widths[slot].is_some() || self.columns[slot].visibility != ColumnVisibility::Visible {
                continue;
            }
            let value = primary.get(slot).ok_or(Error::InvalidRow)?;
            let numeric;
            let bytes = if let Ok(Some(n)) = value.as_decimal() {
                numeric = n.to_sql_text();
                numeric.as_bytes()
            } else {
                value.as_bytes().ok().flatten().ok_or(Error::InvalidRow)?
            };
            widths[slot] = self.toast.heap_field(slot, bytes);
        }
        let visible = || self.columns.iter().zip(&widths)
            .filter(|(column, _)| column.visibility == ColumnVisibility::Visible);
        let bitmap = if visible().any(|(_, width)| width.is_none()) {
            visible().count().div_ceil(8)
        } else { 0 };
        let mut size = (23 + bitmap).next_multiple_of(8);
        for (_, width) in visible() {
            if let Some((len, align)) = width {
                size = size.next_multiple_of(*align) + len;
            }
        }
        Ok(size.next_multiple_of(8))
    }

    /// Inspect the persisted bytes without decompressing the column.
    pub fn visit_external(&self, row: &[u8], mut visit: impl FnMut(u64, &[u8])) -> Result<(), Error> {
        self.visit_values(row, None, |slot, _, bytes| {
            if self.toast.applies(slot) {
                if let Some(payload) = bytes.and_then(crate::toast::external) {
                    visit(self.columns[slot].id, payload);
                }
            }
            Some(())
        })?;
        Ok(())
    }

    fn visit_values(
        &self,
        row: &[u8],
        selected: Option<&[u32]>,
        mut write: impl FnMut(usize, &ColumnDesc, Option<&[u8]>) -> Option<()>,
    ) -> Result<Option<u32>, Error> {
        let mut slot = 0;
        let emit = |id: u32, bytes: Option<&[u8]>| {
            while self.columns.get(slot)?.id < u64::from(id) {
                slot += 1;
            }
            if self.columns.get(slot)?.id != u64::from(id) {
                return None;
            }
            write(slot, self.layout.column(slot)?, bytes)?;
            slot += 1;
            Some(())
        };
        self.physical.visit_with_writer(row, selected, emit).ok_or(Error::InvalidRow)
    }

    /// Convert the supported native physical representations at the DDL boundary.
    pub fn physical_layout(schema: &VersionedColumns) -> Result<storage_row::Layout, Error> {
        let full = Self::layout_for(schema.columns.iter().map(|c| &c.definition))?;
        Self::storage_layout(schema, &full)
    }

    fn storage_layout(schema: &VersionedColumns, full: &TableLayout) -> Result<storage_row::Layout, Error> {
        use storage_row::{Column, Layout};
        // Layout expects one leading locator. A composite key occupies this
        // slot as one byte string, without changing any payload column ID.
        let mut columns = Vec::with_capacity(schema.columns.len() + 1);
        let mut keys = schema.columns.iter().enumerate()
            .filter(|(_, c)| c.definition.key_position != 0);
        let (first, _) = keys.next().ok_or(Error::Unsupported)?;
        let compact = keys.next().is_none() && full.layout.column(first)
            .is_some_and(|col| col.sql_type.base_type().is_signed_integer());
        columns.push(Column {
            id: if compact && first == 0 {
                u32::try_from(schema.columns[0].definition.storage.id).map_err(|_| Error::Unsupported)?
            } else { 1 },
            storage_type: if compact { StorageType::I64 } else { StorageType::Bytes },
            nullable: false, added: 0, dropped: None, missing: None,
        });
        for (slot, column) in schema.columns.iter().enumerate() {
            if column.definition.storage.virtual_only {
                continue;
            }
            let descriptor = full.layout.column(slot).ok_or(Error::InvalidRow)?;
            if column.definition.key_position > 0 {
                if !column.lifetime.contains(schema.generation) { return Err(Error::Unsupported); }
                if !Self::primary_image(&descriptor.sql_type) { continue; }
            }
            let storage_type = if column.definition.key_position > 0
                && KeyFormat::new(&descriptor.sql_type, KeyOrder::default()).compact_image() {
                StorageType::Bytes
            } else {
                storage_type_for(&descriptor.sql_type).ok_or(Error::Unsupported)?
            };
            let storage = &column.definition.storage;
            let missing = if column.lifetime.added == 0 || !storage.has_original_default {
                None
            } else {
                let raw = &storage.original_default;
                Some(match descriptor.sql_type.base_type() {
                    sql_type if let Some(kind) = sql_type.integer_width() => {
                        match decode_integer(kind, raw) {
                            Ok(IntegerDefault::Signed(v)) => v.to_le_bytes().to_vec(),
                            Err(catalog_types::integer_defaults::DecodeError::OutOfRange) => {
                                return Err(Error::NumericOverflow)
                            }
                            _ => return Err(Error::Unsupported),
                        }
                    }
                    sql_type if sql_type.is_f32() => f64::from(f32::from_le_bytes(
                        raw.as_slice().try_into().map_err(|_| Error::InvalidRow)?
                    )).to_le_bytes().to_vec(),
                    sql_type if sql_type.text_collation().is_some() => {
                        stored_text(sql_type, raw)?.to_vec()
                    }
                    _ if column.definition.storage_strategy.is_some()
                        && descriptor.sql_type.base_type().oid() == sql_types::Oid::BYTEA =>
                    {
                        crate::toast::escape(raw).unwrap_or_else(|| raw.clone())
                    }
                    _ => raw.clone(),
                })
            };
            columns.push(Column {
                id: u32::try_from(column.definition.storage.id).map_err(|_| Error::Unsupported)?,
                storage_type,
                // Older images can still contain NULL before a later SET NOT NULL.
                nullable: descriptor.nullable
                    || (column.definition.key_position == 0 && schema.generation > 0),
                added: column.lifetime.added,
                dropped: column.lifetime.dropped,
                missing,
            });
        }
        Layout::new(schema.generation, columns).ok_or(Error::Unsupported)
    }

    pub fn validate_columns(schema: &VersionedColumns) -> Result<(), Error> {
        Self::layout_for(schema.columns.iter().map(|column| &column.definition)).map(|_| ())
    }

    fn versioned_layout(schema: VersionedColumns) -> Result<(TableLayout, Layout), Error> {
        let full = Self::layout_for(schema.columns.iter().map(|column| &column.definition))?;
        let physical = Self::storage_layout(&schema, &full)?;
        if schema.generation == 0 {
            return Ok((full, physical));
        }
        let mut descriptors = Vec::new();
        let mut columns = Vec::new();
        let mut defaults = Vec::new();
        for (slot, ((metadata, default), lifetime)) in full
            .columns
            .into_iter()
            .zip(full.defaults)
            .zip(schema.columns.into_iter().map(|column| column.lifetime))
            .enumerate()
        {
            let descriptor = full.layout.column(slot).ok_or(Error::InvalidRow)?.clone();
            let visible = lifetime.contains(schema.generation);
            if visible {
                descriptors.push(descriptor);
                columns.push(metadata);
                defaults.push(default);
            }
        }
        Ok((
            TableLayout {
                layout: RowLayout::new(descriptors),
                columns,
                defaults,
            },
            physical,
        ))
    }
}

fn stored_text<'a>(declaration: &SqlType, bytes: &'a [u8]) -> Result<&'a [u8], Error> {
    ScalarValueView::try_bytes(declaration, bytes).map_err(|_| Error::InvalidRow)?;
    // BPCHAR padding is part of the stored value. Comparisons and casts to
    // text discard trailing spaces, but raw output and octet_length do not.
    Ok(bytes)
}

// Map SQL declarations at the table/engine boundary. The storage engine
// uses the resulting layout and raw payloads independently of SQL.
fn storage_type_for(declaration: &SqlType) -> Option<StorageType> {
    let declaration = declaration.base_type();
    if declaration.is_integer() || declaration.is_named_enum() {
        Some(StorageType::I64)
    } else if declaration.is_floating() {
        Some(StorageType::F64)
    } else if declaration.is_decimal() || declaration.is_text() || declaration.is_binary_string() {
        Some(StorageType::Bytes)
    } else {
        None
    }
}

fn decode_value(bytes: Option<&[u8]>, column: &ColumnDesc) -> Option<ScalarValue> {
    let declaration = column.sql_type.base_type();
    match (bytes, storage_type_for(declaration)?) {
        (None, _) if column.nullable => Some(ScalarValue::NULL),
        (Some(bytes), StorageType::I64) => {
            let stored = i64::from_le_bytes(bytes.try_into().ok()?);
            if declaration.is_named_enum() {
                return ScalarValue::named_enum(declaration, stored.try_into().ok()?).ok();
            }
            let value = ScalarValue::bigint(stored);
            value.validate_type(declaration).ok()?;
            Some(value)
        }
        (Some(bytes), StorageType::F64) => {
            let stored = f64::from_le_bytes(bytes.try_into().ok()?);
            if declaration.is_f32() {
                let value = stored as f32;
                (f64::from(value) == stored || stored.is_nan())
                    .then_some(ScalarValue::float(value))
            } else {
                Some(ScalarValue::double(stored))
            }
        }
        (Some(bytes), StorageType::Bytes) if declaration.is_decimal() => decode_default(declaration, bytes).ok(),
        (Some(bytes), StorageType::Bytes) => {
            ScalarValue::from_bytes(declaration, bytes).ok()
        }
        _ => None,
    }
}

/// Snapshot the ADD default independently of later SET and DROP DEFAULT.
pub fn set_missing_value(column: &mut ColumnDefinition, value: ScalarValue) -> Result<(), Error> {
    let storage = &mut column.storage;
    storage.has_original_default = !value.is_null();
    storage.original_default = if value.is_null() {
        Vec::new()
    } else if let Ok(Some(n)) = value.as_i64() {
        n.to_string().into_bytes()
    } else if let Ok(Some(n)) = value.as_decimal() {
        n.to_sql_text().into_bytes()
    } else if let Ok(Some(n)) = value.as_float() {
        if column.data_type == ColumnKind::Float4 {
            (n as f32).to_le_bytes().to_vec()
        } else {
            n.to_le_bytes().to_vec()
        }
    } else {
        value.into_bytes().map_err(|_| Error::Unsupported)?.to_vec()
    };
    Ok(())
}

pub fn decode_default(sql_type: &SqlType, raw: &[u8]) -> Result<ScalarValue, Error> {
    let ty = sql_type.base_type();
    if ty.is_integer() {
        // Preserve a wider constant until assignment enforces its destination width.
        match decode_integer(IntegerWidth::I64, raw) {
            Ok(IntegerDefault::Signed(value)) => Ok(ScalarValue::bigint(value)),
            _ => Err(Error::Unsupported),
        }
    } else if ty.is_decimal() {
        let value = values::Decimal::from_sql_text(raw).map_err(|_| Error::InvalidRow)?;
        ScalarValue::decimal(value).map_err(|_| Error::InvalidRow)
    } else if ty.is_f32() {
        Ok(ScalarValue::float(f32::from_le_bytes(raw.try_into().map_err(|_| Error::InvalidRow)?)))
    } else if ty.is_f64() {
        Ok(ScalarValue::double(f64::from_le_bytes(raw.try_into().map_err(|_| Error::InvalidRow)?)))
    } else {
        ScalarValue::from_bytes(ty, raw).map_err(|_| Error::Unsupported)
    }
}

pub fn row_key(table: &RowCodec, row: &[ScalarValue]) -> Result<RowKey, Error> {
    if table.primary_slots.iter().any(|&slot| slot >= row.len()) {
        return Err(Error::InvalidRow);
    }
    table.encode_components(table.primary_slots.iter().map(|&slot| (slot, &row[slot])))
}

#[cfg(test)]
mod tests {
    use super::*;
    use storage_row::Selection;
    use catalog_types::column_history::ColumnKind;
    use catalog_types::native_table::{ColumnLifetime, VersionedColumn};

    #[test]
    fn projected_rows_keep_the_primary_key_in_its_declared_slot() {
        use IntegerWidth::{I32, I64};
        let columns = VersionedColumns::initial(vec![
            ColumnDefinition::for_create(
                16,
                b"v".to_vec(),
                ColumnKind::Varchar(charset::TextCollation::C),
                10,
                0,
                true,
            ),
            ColumnDefinition::for_create(17, b"id".to_vec(), ColumnKind::Signed(I32), 4, 1, false),
            ColumnDefinition::for_create(18, b"n".to_vec(), ColumnKind::Signed(I64), 8, 0, true),
        ]);
        let codec = RowCodec::new(columns).unwrap();
        let text = &codec.layout().column(0).unwrap().sql_type;
        for id in [-7, 24] {
            let mut row = vec![
                ScalarValue::from_bytes(text, b"skip me").unwrap(),
                ScalarValue::integer(id),
                ScalarValue::bigint(i64::from(id) * 10),
            ];
            let image = codec.encode(&row, None, 42).unwrap();
            let key = key(i64::from(id));
            let (stored, writer) = codec.decode_with_writer(&key, &image, None).unwrap();
            assert_eq!(stored.values(), row);
            assert_eq!(writer, Some(42));
            let before = codec.encode_before(&row).unwrap();
            let delta = codec.encode(&row, Some(&[18]), 43).unwrap();
            let updated = storage_row::merge(&before, &delta).unwrap();
            assert_eq!(codec.decode_with_writer(&key, &updated, None).unwrap().1, Some(43));
            let mut ids = codec.projection(&[1, 2]).unwrap().unwrap();
            assert_eq!(ids, [18]);
            // A projected tablet read always carries the image generation.
            ids.push(storage_row::Layout::GENERATION);
            let projected =
                storage_row::project(&image, std::iter::empty(), &ids, image.len()).unwrap();
            row[0] = ScalarValue::NULL;
            assert_eq!(
                codec.decode(&key, &projected, Some(&ids)).unwrap().values(),
                row
            );
        }
    }

    #[test]
    fn default_changes_do_not_reinterpret_older_images() {
        let column = |id, key| {
            ColumnDefinition::for_create(
                id,
                vec![b'x'],
                ColumnKind::Signed(IntegerWidth::I64),
                8,
                key,
                key == 0,
            )
        };
        let mut schema = VersionedColumns::initial(vec![column(16, 1)]);
        let mut score = column(17, 0);
        score.storage.has_original_default = true;
        score.storage.original_default = b"3".to_vec();
        score.storage.has_current_default = true;
        score.storage.current_default = b"7".to_vec();
        schema.columns.push(VersionedColumn {
            definition: score,
            lifetime: ColumnLifetime {
                added: 1,
                dropped: None,
            },
        });
        schema.generation = 1;
        let (logical, layout) = RowCodec::versioned_layout(schema).unwrap();
        assert_eq!(logical.defaults[1], Some(ScalarValue::bigint(7)));
        let original = Encoder::with_capacity(20).finish_image(0).unwrap();
        let mut seen = Vec::new();
        layout
            .visit(&original, Selection::All, |id, value| {
                seen.push((id, i64::from_le_bytes(value?.try_into().ok()?)));
                Some(())
            })
            .unwrap();
        assert_eq!(seen, [(17, 3)]);
        let mut null = Encoder::with_capacity(28);
        null.push(17, None).unwrap();
        let mut values = Vec::new();
        layout
            .visit(
                &null.finish_image(1).unwrap(),
                Selection::All,
                |id, value| {
                    values.push((id, value.is_none()));
                    Some(())
                },
            )
            .unwrap();
        assert_eq!(values, [(17, true)]);
    }

    #[test]
    fn invalid_or_reserved_catalog_ids_are_rejected_before_writing() {
        for id in [0, u32::MAX as i64, u32::MAX as i64 + 1, -1] {
            let column = ColumnDefinition::for_create(
                id,
                vec![b'k'],
                ColumnKind::Signed(IntegerWidth::I64),
                8,
                1,
                false,
            );
            assert!(matches!(
                RowCodec::physical_layout(&VersionedColumns::initial(vec![column])),
                Err(Error::Unsupported)
            ));
        }
    }

    #[test]
    fn composite_primary_uses_key_order_without_repeating_reversible_columns() {
        let columns = VersionedColumns::initial(vec![
            ColumnDefinition::for_create(16, b"value".to_vec(), ColumnKind::Signed(IntegerWidth::I32), 4, 0, true),
            ColumnDefinition::for_create(17, b"code".to_vec(), ColumnKind::Varbinary, 128, 2, false),
            ColumnDefinition::for_create(18, b"tenant".to_vec(), ColumnKind::Signed(IntegerWidth::I64), 8, 1, false),
        ]);
        let codec = RowCodec::new(columns.clone()).unwrap();
        assert_eq!(codec.primary_slots(), &[2, 1]);
        let row = [
            ScalarValue::integer(11), ScalarValue::binary(b"ab\0".as_slice().into()),
            ScalarValue::bigint(-7),
        ];
        let key = row_key(&codec, &row).unwrap();
        assert_eq!(codec.encode_primary(&[row[2].clone(), row[1].clone()]).unwrap(), key);
        assert!(key.starts_with(&codec.encode_primary(&row[2..]).unwrap()));
        let image = codec.encode(&row, None, 1).unwrap();
        assert_eq!(codec.decode(&key, &image, None).unwrap().values(), &row);
        assert!(codec.decode(&key[..key.len()-1], &image, None).is_err());
        let other = [row[0].clone(), ScalarValue::binary(b"ab".as_slice().into()), row[2].clone()];
        assert!(row_key(&codec, &other).unwrap() < key);
        assert_eq!(codec.encode(&other, None, 1).unwrap(), image);
        assert_eq!(codec.projection(&[1, 2]).unwrap(), Some(Vec::new()));
        let wide = [row[0].clone(), ScalarValue::binary(vec![b'x'; 110].into()), row[2].clone()];
        let wide_key = row_key(&codec, &wide).unwrap();
        assert!(codec.heap_tuple_bytes(&wide_key, &image).unwrap()
            > codec.heap_tuple_bytes(&key, &image).unwrap() + 96);
        assert!(matches!(codec.encode_primary(&[row[2].clone(), ScalarValue::NULL]), Err(Error::NotNull { slot: 1 })));
        let mut bad = columns;
        bad.columns[1].definition.key_position = 3;
        assert!(matches!(RowCodec::new(bad), Err(Error::Unsupported)));
    }

    #[test]
    fn normalized_primary_restores_only_the_representational_difference() {
        let definitions = vec![
            ColumnDefinition::for_create(16, b"code".to_vec(), ColumnKind::Char(charset::TextCollation::C), 12, 2, false),
            ColumnDefinition::for_create(17, b"value".to_vec(), ColumnKind::CatalogScalar(sql_types::Oid::NUMERIC), 8, 1, false),
            ColumnDefinition::for_create(18, b"ratio".to_vec(), ColumnKind::Float8, 8, 3, false),
            ColumnDefinition::for_create(19, b"tag".to_vec(), ColumnKind::Signed(IntegerWidth::I32), 4, 0, true),
        ];
        let codec = RowCodec::new(VersionedColumns::initial(definitions)).unwrap();
        let check = |code: &[u8], n: &str, ratio: f64| {
            let row = [
                ScalarValue::binary(code.into()),
                ScalarValue::decimal(values::Decimal::from_sql_text(n.as_bytes()).unwrap()).unwrap(),
                ScalarValue::double(ratio), ScalarValue::integer(8),
            ];
            let key = row_key(&codec, &row).unwrap();
            let image = codec.encode(&row, None, 8).unwrap();
            let decoded = codec.decode(&key, &image, None).unwrap();
            let values = decoded.values();
            assert_eq!(values[0].as_bytes().unwrap().unwrap(), code);
            assert_eq!(values[1].as_decimal().unwrap().unwrap().to_sql_text(), n);
            assert_eq!(values[2].as_float().unwrap().unwrap().to_bits(), ratio.to_bits());
            assert_eq!(values[3].as_i64().unwrap(), Some(8));
            let delta = codec.encode(&row, Some(&[16, 17]), 9).unwrap();
            let updated = storage_row::merge(&image, &delta).unwrap();
            assert_eq!(codec.decode_with_writer(&key, &updated, None).unwrap().1, Some(9));
            key
        };
        assert_eq!(check(b"abc  ", "-0.00300", -0.0), check(b"abc", "-0.003", 0.0));
        for n in ["-100.00", "0.00", "1.200", "NaN", "Infinity", "-Infinity"] {
            check(b"x", n, 1.5);
            check(b"x", n, f64::from_bits(0x7ff8_0000_0000_0001));
        }
    }
}
