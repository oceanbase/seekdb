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
use catalog_types::{Column, ColumnType, ColumnVisibility};
use row_data::{ColumnDesc, OwnedRow, RowLayout, Value, ValueRef};
use sql_types::{
    column::ScalarType, CollationCoercibility, IntegerType, LobKind, SqlType, TextCollation,
};
use storage_row::{Encoder, Layout, Selection};

use super::Error;

struct TableLayout {
    layout: RowLayout,
    columns: Vec<Column>,
    defaults: Vec<Option<Value>>,
}

/// Column layout and value encoding independent of relation and tablet identity.
pub struct RowCodec {
    primary_slot: usize,
    virtual_slots: Vec<usize>,
    layout: RowLayout,
    columns: Vec<Column>,
    defaults: Vec<Option<Value>>,
    physical: Layout,
}

impl RowCodec {
    pub fn new(schema: VersionedColumns, varchar_collation: TextCollation) -> Result<Self, Error> {
        let virtual_slots = schema.columns.iter()
            .filter(|c| c.lifetime.contains(schema.generation))
            .enumerate()
            .filter_map(|(slot, c)| c.definition.storage.virtual_only.then_some(slot))
            .collect();
        let primary_slot = schema
            .columns
            .iter()
            .filter(|c| c.lifetime.contains(schema.generation))
            .position(|c| c.definition.key_position == 1)
            .ok_or(Error::Unsupported)?;
        let (
            TableLayout {
                layout,
                columns,
                defaults,
            },
            physical,
        ) = Self::versioned_layout(schema, varchar_collation)?;
        Ok(Self {
            primary_slot,
            virtual_slots,
            layout,
            columns,
            defaults,
            physical,
        })
    }

    pub fn is_virtual(&self, slot: usize) -> bool {
        !self.virtual_slots.is_empty() && self.virtual_slots.binary_search(&slot).is_ok()
    }

    pub fn has_virtual_columns(&self) -> bool {
        !self.virtual_slots.is_empty()
    }

    pub fn heap_bytes(&self) -> usize {
        const ARC: usize = 2 * size_of::<usize>();
        self.layout.heap_bytes()
            + self.virtual_slots.capacity() * size_of::<usize>()
            + self.columns.capacity() * size_of::<Column>()
            + self
                .columns
                .iter()
                .map(|c| c.name.capacity())
                .sum::<usize>()
            + self.defaults.capacity() * size_of::<Option<Value>>()
            + self
                .defaults
                .iter()
                .flatten()
                .map(|v| match v {
                    Value::Text(bytes, _) | Value::Binary(bytes) => ARC + bytes.len(),
                    _ => 0,
                })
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
            .filter(|&&slot| slot != self.primary_slot() && !self.is_virtual(slot))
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
                .filter(|&s| s != self.primary_slot)
                .eq((0..width).filter(|&s| s != self.primary_slot))
    }

    pub fn default_value(&self, slot: usize) -> Option<&Value> {
        self.defaults.get(slot)?.as_ref()
    }

    pub fn primary_slot(&self) -> usize {
        self.primary_slot
    }

    pub fn max_primary_key(&self) -> Option<u64> {
        match self.layout.column(self.primary_slot)?.ty {
            SqlType::Integer(IntegerType::Signed(width)) => Some(width.unsigned_max() >> 1),
            _ => None,
        }
    }

    pub fn validate_layout(columns: &[ColumnDefinition]) -> Result<(), Error> {
        Self::layout_for(columns, TextCollation::Utf8mb4GeneralCi).map(|_| ())
    }

    /// The destination of an ALTER rewrite uses the same assignment
    /// type and typmod as a normal write to the new layout.
    pub fn column_type(c: &ColumnDefinition, varchar_collation: TextCollation) -> Result<ColumnType, Error> {
        let key = c.key_position == 1;
        let (scalar, collation, chars) = match c.data_type {
            ColumnKind::CatalogScalar(ty) => match ty.value_type() {
                SqlType::Integer(integer) => (ScalarType::Integer(integer), 63, false),
                SqlType::Decimal(_) => (ScalarType::Decimal, 63, false),
                SqlType::Varchar(_) => (ScalarType::Varchar, 46, true),
                _ => return Err(Error::Unsupported),
            },
            ColumnKind::Composite => (ScalarType::Varchar, 46, true),
            ColumnKind::Date => (ScalarType::Date, 63, false),
            ColumnKind::PgTimestamp => (ScalarType::DateTime, 63, false),
            ColumnKind::Float32 => (ScalarType::Float32, 63, false),
            ColumnKind::Float64 => (ScalarType::Float64, 63, false),
            ColumnKind::Boolean => (
                ScalarType::Integer(IntegerType::Signed(sql_types::IntegerWidth::Bits8)),
                63, false,
            ),
            ColumnKind::Signed(width) => {
                (ScalarType::Integer(IntegerType::Signed(width)), 63, false)
            }
            ColumnKind::Utf8mb4 => {
                (ScalarType::Varchar, varchar_collation.catalog_id(), true)
            }
            ColumnKind::Utf8mb4Char => (ScalarType::Character, 45, true),
            ColumnKind::Varbinary => (ScalarType::Varchar, 63, false),
            ColumnKind::Text(kind) => (lob_scalar(kind), 45, false),
            ColumnKind::Blob(kind) => (lob_scalar(kind), 63, false),
            _ => return Err(Error::Unsupported),
        };
        if scalar == ScalarType::Decimal {
            let modifier = c.logical_type.ok_or(Error::Unsupported)?.typmod;
            let (precision, scale) = if modifier >= 4 {
                (((modifier - 4) >> 16) as i16, ((modifier - 4) & 0xffff) as i16)
            } else {
                (sql_decimal::MAX_PRECISION.into(), sql_decimal::MAX_SCALE.into())
            };
            return Ok(ColumnType {
                scalar, nullable: c.nullable, precision, scale, length: c.size as i32,
                length_in_characters: false, collation,
            });
        }
        let nullable = c.nullable && !key;
        Ok(ColumnType {
            scalar,
            nullable,
            precision: c.storage.precision,
            scale: if c.data_type == ColumnKind::PgTimestamp {
                c.size.min(6) as i16
            } else {
                c.storage.scale
            },
            length: i32::try_from(c.size).map_err(|_| Error::Unsupported)?,
            length_in_characters: chars,
            collation,
        })
    }

    fn layout_for<'a>(
        columns: impl IntoIterator<Item = &'a ColumnDefinition>,
        varchar_collation: TextCollation,
    ) -> Result<TableLayout, Error> {
        let mut typed = Vec::new();
        let mut metadata = Vec::new();
        let mut defaults = Vec::new();
        let mut keys = 0;
        for c in columns {
            let key = c.key_position == 1;
            keys += usize::from(key);
            if !matches!(c.key_position, 0 | 1)
                || (key && (c.storage.virtual_only
                    || !matches!(c.data_type, ColumnKind::Signed(_) | ColumnKind::Boolean)))
                || (c.generated && !c.storage.current_default_is_expression)
                || c.storage.autoincrement
                || c.storage.descending
            {
                return Err(Error::Unsupported);
            }
            let ty = Self::column_type(c, varchar_collation)?;
            let nullable = ty.nullable || c.has_unvalidated_not_null();
            let sql_type = ty
                .sql_type(CollationCoercibility::Implicit)
                .ok_or(Error::Unsupported)?;
            typed.push(ColumnDesc {
                ty: sql_type,
                nullable,
            });
            let default = if c.storage.has_current_default && !c.storage.current_default_is_expression {
                let raw = &c.storage.current_default;
                Some(decode_default(sql_type, raw)?)
            } else {
                None
            };
            defaults.push(default);
            metadata.push(Column {
                logical_type: c.logical_type,
                id: c.storage.id,
                name: c.name.clone(),
                visibility: if c.visible {
                    ColumnVisibility::Visible
                } else {
                    ColumnVisibility::Hidden
                },
                not_null_for_read: !nullable,
                auto_increment: false,
                generated: c.generated,
                ty,
            });
        }
        if keys != 1 {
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
        match self.layout.column(slot).map(|column| column.ty) {
            Some(SqlType::Integer(IntegerType::Signed(_))) => Ok(column.id),
            _ => Err(Error::Unsupported),
        }
    }

    pub fn backfill_key(
        &self,
        column: u64,
        unique: bool,
        primary: &[u8],
        row: &[u8],
    ) -> Result<Option<Vec<u8>>, Error> {
        let row = self.decode(primary, row, None)?;
        self.index_key(column, unique, primary, row.values())
    }

    pub fn index_key(
        &self,
        column: u64,
        unique: bool,
        primary: &[u8],
        row: &[Value],
    ) -> Result<Option<Vec<u8>>, Error> {
        let slot = self
            .columns
            .iter()
            .position(|item| item.id == column)
            .ok_or(Error::InvalidRow)?;
        match row.get(slot) {
            Some(Value::Null) => Ok(None),
            Some(Value::Signed(value)) => {
                let mut encoded = Vec::with_capacity(16);
                encoded.extend_from_slice(&key(*value));
                if !unique {
                    encoded.extend_from_slice(primary);
                }
                Ok(Some(encoded))
            }
            _ => Err(Error::InvalidRow),
        }
    }

    /// Before images must round-trip rows predating NOT VALID constraints.
    /// Only a newly written row must satisfy every enabled constraint.
    pub fn encode_before(&self, values: &[Value]) -> Result<Vec<u8>, Error> {
        self.encode_image(values, None, false)
    }

    pub fn encode(
        &self,
        values: &[Value],
        assigned: Option<&[u64]>,
    ) -> Result<Vec<u8>, Error> {
        self.encode_image(values, assigned, true)
    }

    fn encode_image(
        &self,
        values: &[Value],
        assigned: Option<&[u64]>,
        enforce: bool,
    ) -> Result<Vec<u8>, Error> {
        if values.len() != self.columns.len()
            || assigned.is_some_and(|ids| {
                ids.iter()
                    .any(|id| !self.columns.iter().any(|c| c.id == *id))
            })
        {
            return Err(Error::InvalidRow);
        }
        let mut encoded =
            Encoder::with_capacity(32 + assigned.map_or(values.len(), <[u64]>::len) * 16);
        let mut size = storage_row::IMAGE_HEADER_BYTES;
        for (slot, value) in values.iter().enumerate() {
            // Old images never carry virtual fields, even for NOT NULL.
            if self.is_virtual(slot) {
                continue;
            }
            let column = self.layout.column(slot).ok_or(Error::InvalidRow)?;
            let integer;
            let decimal;
            let word;
            let bytes: Option<&[u8]> = match (column.ty, value) {
                (_, Value::Null) if column.nullable && (!enforce || self.columns[slot].ty.nullable) => None,
                (_, Value::Null) => return Err(Error::NotNull { slot }),
                (SqlType::Decimal(_), Value::Decimal(value)) => {
                    decimal = value.to_sql_text();
                    Some(decimal.as_bytes())
                }
                (SqlType::Floating(sql_types::FloatingType::SINGLE), Value::Float32(v)) => {
                    word = v.to_le_bytes();
                    Some(&word)
                }
                (SqlType::Floating(sql_types::FloatingType::DOUBLE), Value::Float64(v)) => {
                    integer = v.to_le_bytes();
                    Some(&integer)
                }
                (
                    SqlType::Temporal(sql_types::TemporalType::Date),
                    Value::Temporal(row_data::Temporal::Date(Some(days))),
                ) => {
                    word = days.to_le_bytes();
                    Some(&word)
                }
                (
                    SqlType::Temporal(sql_types::TemporalType::DateTime(_)),
                    Value::Temporal(row_data::Temporal::DateTime(Some(micros))),
                ) => {
                    integer = micros.to_le_bytes();
                    Some(&integer)
                }
                (SqlType::Integer(IntegerType::Signed(width)), Value::Signed(value))
                    if (*value << (64 - width as u32)) >> (64 - width as u32) == *value =>
                {
                    integer = value.to_le_bytes();
                    Some(&integer)
                }
                (SqlType::Integer(_), Value::Signed(_)) => return Err(Error::NumericOverflow),
                (SqlType::Varchar(ty) | SqlType::Char(ty), Value::Text(value, _)) => {
                    let text = std::str::from_utf8(value).map_err(|_| Error::InvalidRow)?;
                    if text.chars().count() > ty.max_chars as usize {
                        return Err(Error::InvalidRow);
                    }
                    Some(
                        if matches!(column.ty, SqlType::Char(_)) {
                            text.trim_end_matches(' ')
                        } else {
                            text
                        }
                        .as_bytes(),
                    )
                }
                (SqlType::Text(ty), Value::Text(value, _))
                    if value.len() <= ty.kind.max_bytes() as usize
                        && std::str::from_utf8(value).is_ok() =>
                {
                    Some(value)
                }
                (SqlType::Blob(kind), Value::Binary(value))
                    if value.len() <= kind.max_bytes() as usize =>
                {
                    Some(value)
                }
                (SqlType::Varbinary(ty), Value::Binary(value))
                    if value.len() <= ty.max_bytes as usize =>
                {
                    Some(value)
                }
                _ => return Err(Error::InvalidRow),
            };
            // The ordered primary key already travels with every mutation.
            if slot == self.primary_slot {
                continue;
            }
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
        match assigned {
            None => encoded
                .finish_image(self.physical.generation())
                .ok_or(Error::InvalidRow),
            Some(_) => Ok(encoded.finish()),
        }
    }

    pub fn decode(
        &self,
        key: &[u8],
        row: &[u8],
        selected: Option<&[u32]>,
    ) -> Result<OwnedRow<'_>, Error> {
        let primary = u64::from_be_bytes(key.try_into().map_err(|_| Error::InvalidRow)?);
        let mut values = OwnedRow::nulls(&self.layout);
        values
            .set(
                self.primary_slot,
                Value::Signed((primary ^ (1 << 63)) as i64),
            )
            .map_err(|_| Error::InvalidRow)?;
        let mut slot = 0;
        let emit = |id: u32, bytes: Option<&[u8]>| {
            while self.columns.get(slot)?.id < u64::from(id) {
                slot += 1;
            }
            if self.columns.get(slot)?.id != u64::from(id) {
                return None;
            }
            let column = self.layout.column(slot)?;
            let value = match (bytes, column.ty) {
                (Some(raw), SqlType::Decimal(_)) => decode_default(column.ty, raw).ok()?,
                _ => decode_value(bytes, column)?.into_owned(),
            };
            values.set(slot, value).ok()?;
            slot += 1;
            Some(())
        };
        match selected {
            Some(ids) => self.physical.visit_projected(row, ids, emit),
            None => self.physical.visit(row, Selection::All, emit),
        }
        .ok_or(Error::InvalidRow)?;
        Ok(values)
    }

    /// Convert the supported native physical representations at the DDL boundary.
    pub fn physical_layout(schema: &VersionedColumns) -> Result<storage_row::Layout, Error> {
        let full = Self::layout_for(
            schema.columns.iter().map(|c| &c.definition),
            TextCollation::Utf8mb4GeneralCi,
        )?;
        Self::storage_layout(schema, &full)
    }

    fn storage_layout(
        schema: &VersionedColumns,
        full: &TableLayout,
    ) -> Result<storage_row::Layout, Error> {
        use storage_row::{Column, Kind, Layout};
        let mut columns = Vec::with_capacity(schema.columns.len());
        for (slot, column) in schema.columns.iter().enumerate() {
            if column.definition.storage.virtual_only {
                continue;
            }
            let descriptor = full.layout.column(slot).ok_or(Error::InvalidRow)?;
            let kind = match descriptor.ty {
                SqlType::Integer(_) => Kind::Signed64,
                SqlType::Varchar(_) | SqlType::Char(_) | SqlType::Text(_) => Kind::Utf8,
                SqlType::Floating(_)
                | SqlType::Decimal(_)
                | SqlType::Temporal(_)
                | SqlType::Blob(_)
                | SqlType::Varbinary(_) => Kind::Bytes,
                _ => return Err(Error::Unsupported),
            };
            let storage = &column.definition.storage;
            let missing = if column.lifetime.added == 0 || !storage.has_original_default {
                None
            } else {
                let raw = &storage.original_default;
                Some(match descriptor.ty {
                    SqlType::Integer(kind) => match decode_integer(kind, raw) {
                        Ok(IntegerDefault::Signed(v)) => v.to_le_bytes().to_vec(),
                        Err(catalog_types::integer_defaults::DecodeError::OutOfRange) => {
                            return Err(Error::NumericOverflow);
                        }
                        _ => return Err(Error::Unsupported),
                    },
                    SqlType::Char(_) => std::str::from_utf8(raw)
                        .map_err(|_| Error::InvalidRow)?
                        .trim_end_matches(' ')
                        .as_bytes()
                        .to_vec(),
                    _ => raw.clone(),
                })
            };
            columns.push(Column {
                id: u32::try_from(column.definition.storage.id).map_err(|_| Error::Unsupported)?,
                kind,
                // A logical NOT NULL constraint applies to current rows.
                // Historical images may still carry a NULL or a missing field.
                nullable: descriptor.nullable
                    || (column.definition.key_position == 0 && schema.generation > 0),
                added: column.lifetime.added,
                dropped: column.lifetime.dropped,
                missing,
            });
        }
        // Storage requires a leading key and ascending field IDs. A key
        // declared later in SQL uses the reserved locator ID physically.
        // Its SQL attribute number and the IDs of all payloads stay stable.
        let key = schema
            .columns
            .iter()
            .filter(|c| !c.definition.storage.virtual_only)
            .position(|c| c.definition.key_position == 1)
            .ok_or(Error::Unsupported)?;
        if key != 0 {
            let mut locator = columns.remove(key);
            locator.id = 1;
            columns.insert(0, locator);
        }
        Layout::new(schema.generation, columns).ok_or(Error::Unsupported)
    }

    pub fn validate_columns(schema: &VersionedColumns) -> Result<(), Error> {
        Self::layout_for(
            schema.columns.iter().map(|column| &column.definition),
            TextCollation::Utf8mb4GeneralCi,
        )
        .map(|_| ())
    }

    fn versioned_layout(
        schema: VersionedColumns,
        varchar_collation: TextCollation,
    ) -> Result<(TableLayout, Layout), Error> {
        let full = Self::layout_for(
            schema.columns.iter().map(|column| &column.definition),
            varchar_collation,
        )?;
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
            let descriptor = *full.layout.column(slot).ok_or(Error::InvalidRow)?;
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

/// Materialize a fast default once. SET/DROP DEFAULT must never replace
/// these bytes; they belong to the historical storage layout.
pub fn set_missing_value(column: &mut ColumnDefinition, value: Value) -> Result<(), Error> {
    use row_data::Temporal;
    let storage = &mut column.storage;
    storage.has_original_default = !matches!(&value, Value::Null);
    storage.original_default = match value {
        Value::Null => Vec::new(),
        Value::Signed(n) => n.to_string().into_bytes(),
        Value::Text(s, _) | Value::Binary(s) => s.to_vec(),
        Value::Decimal(n) => n.to_sql_text().into_bytes(),
        Value::Float32(n) => n.to_le_bytes().to_vec(),
        Value::Float64(n) => n.to_le_bytes().to_vec(),
        Value::Temporal(Temporal::Date(Some(n))) => n.to_le_bytes().to_vec(),
        Value::Temporal(Temporal::DateTime(Some(n))) => n.to_le_bytes().to_vec(),
        _ => return Err(Error::Unsupported),
    };
    Ok(())
}

pub fn decode_default(sql_type: SqlType, raw: &[u8]) -> Result<Value, Error> {
    Ok(match sql_type {
        SqlType::Decimal(_) => Value::Decimal(sql_decimal::Decimal::from_sql_text(raw).map_err(|_| Error::InvalidRow)?.into()),
        // ALTER TYPE can narrow a column with a wider constant default.
        // Apply its target width on use, independently of existing rows.
        SqlType::Integer(_) => match decode_integer(
            IntegerType::Signed(sql_types::IntegerWidth::Bits64),
            raw,
        ) {
            Ok(IntegerDefault::Signed(value)) => Value::Signed(value),
            _ => return Err(Error::Unsupported),
        },
        SqlType::Floating(sql_types::FloatingType::SINGLE) => Value::Float32(
            f32::from_le_bytes(raw.try_into().map_err(|_| Error::InvalidRow)?),
        ),
        SqlType::Floating(sql_types::FloatingType::DOUBLE) => Value::Float64(
            f64::from_le_bytes(raw.try_into().map_err(|_| Error::InvalidRow)?),
        ),
        SqlType::Temporal(sql_types::TemporalType::Date) => Value::Temporal(
            row_data::Temporal::Date(Some(i32::from_le_bytes(raw.try_into().map_err(|_| Error::InvalidRow)?))),
        ),
        SqlType::Temporal(sql_types::TemporalType::DateTime(_)) => Value::Temporal(
            row_data::Temporal::DateTime(Some(i64::from_le_bytes(raw.try_into().map_err(|_| Error::InvalidRow)?))),
        ),
        SqlType::Blob(_) | SqlType::Varbinary(_) => Value::Binary(raw.into()),
        SqlType::Text(ty) if std::str::from_utf8(raw).is_ok() => Value::Text(raw.into(), ty.text),
        SqlType::Varchar(ty) | SqlType::Char(ty)
            if std::str::from_utf8(raw).is_ok() =>
        {
            Value::Text(raw.into(), ty.text)
        }
        _ => return Err(Error::Unsupported),
    })
}

fn decode_value<'a>(bytes: Option<&'a [u8]>, column: &ColumnDesc) -> Option<ValueRef<'a>> {
    Some(match (bytes, column.ty) {
        (None, _) if column.nullable => ValueRef::Null,
        (Some(bytes), SqlType::Floating(sql_types::FloatingType::SINGLE)) => {
            ValueRef::Float32(f32::from_le_bytes(bytes.try_into().ok()?))
        }
        (Some(bytes), SqlType::Floating(sql_types::FloatingType::DOUBLE)) => {
            ValueRef::Float64(f64::from_le_bytes(bytes.try_into().ok()?))
        }
        (Some(bytes), SqlType::Temporal(sql_types::TemporalType::Date)) => ValueRef::Temporal(
            row_data::Temporal::Date(Some(i32::from_le_bytes(bytes.try_into().ok()?))),
        ),
        (Some(bytes), SqlType::Temporal(sql_types::TemporalType::DateTime(_))) => {
            ValueRef::Temporal(row_data::Temporal::DateTime(Some(i64::from_le_bytes(
                bytes.try_into().ok()?,
            ))))
        }
        (Some(bytes), SqlType::Integer(_)) => {
            ValueRef::Signed(i64::from_le_bytes(bytes.try_into().ok()?))
        }
        (Some(bytes), SqlType::Varchar(ty) | SqlType::Char(ty)) => ValueRef::Text(bytes, ty.text),
        (Some(bytes), SqlType::Text(ty)) => ValueRef::Text(bytes, ty.text),
        (Some(bytes), SqlType::Blob(_) | SqlType::Varbinary(_)) => ValueRef::Binary(bytes),
        _ => return None,
    })
}

fn lob_scalar(kind: LobKind) -> ScalarType {
    match kind {
        LobKind::Tiny => ScalarType::TinyText,
        LobKind::Regular => ScalarType::Text,
        LobKind::Medium => ScalarType::MediumText,
        LobKind::Long => ScalarType::LongText,
    }
}

pub fn key(value: i64) -> [u8; 8] {
    ((value as u64) ^ (1 << 63)).to_be_bytes()
}

pub fn row_key(table: &RowCodec, row: &[Value]) -> Result<[u8; 8], Error> {
    match row.get(table.primary_slot) {
        Some(Value::Signed(value)) => Ok(key(*value)),
        Some(Value::Null) => Err(Error::NotNull {
            slot: table.primary_slot(),
        }),
        _ => Err(Error::InvalidRow),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use catalog_types::native_table::{ColumnLifetime, VersionedColumn};
    use sql_types::IntegerWidth;

    #[test]
    fn default_changes_do_not_reinterpret_older_images() {
        let column = |id, key| {
            ColumnDefinition::for_create(
                id,
                vec![b'x'],
                ColumnKind::Signed(IntegerWidth::Bits64),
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
        let (logical, layout) =
            RowCodec::versioned_layout(schema, TextCollation::Utf8mb4GeneralCi).unwrap();
        assert_eq!(logical.defaults[1], Some(Value::Signed(7)));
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
                ColumnKind::Signed(IntegerWidth::Bits64),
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
}
