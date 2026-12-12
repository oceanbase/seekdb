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

use catalog_metadata::column_history::{ColumnDefinition, ColumnKind};
use catalog_metadata::integer_defaults::{decode_integer, IntegerDefault};
use catalog_metadata::native_table::{ColumnLifetime, VersionedColumns};
use catalog_metadata::{Column, ColumnType, ColumnVisibility};
use row_data::{ColumnDesc, OwnedRow, RowLayout, Value, ValueRef};
use sql_types::{column::ScalarType, CollationCoercibility, IntegerType, LobKind, SqlType};
use transaction::TabletId;

use crate::Error;

struct TableLayout {
    layout: RowLayout,
    columns: Vec<Column>,
    defaults: Vec<Option<Value>>,
}

// Unversioned rows begin with the first column's null/present tag (0 or 1).
const VERSIONED_ROW: u8 = 2;

struct StoredColumn {
    descriptor: ColumnDesc,
    lifetime: ColumnLifetime,
    visible: bool,
}

struct RowHistory {
    generation: u32,
    stored: Vec<StoredColumn>,
}

#[derive(Clone)]
pub struct Table {
    relation: native_catalog::RelationId,
    pub(super) tablet: TabletId,
    pub(super) write_target: transaction::WriteTarget,
    revision: i64,
    pub(super) indexes: Vec<native_catalog::Index>,
    layout: RowLayout,
    columns: Vec<Column>,
    defaults: Vec<Option<Value>>,
    history: Option<std::sync::Arc<RowHistory>>,
}

impl Table {
    pub fn new(table: native_catalog::Table, schema: VersionedColumns) -> Result<Self, Error> {
        let (
            TableLayout {
                layout,
                columns,
                defaults,
            },
            history,
        ) = Self::versioned_layout(schema)?;
        Ok(Table {
            relation: table.id,
            tablet: table.tablet,
            write_target: table.write_target(),
            revision: i64::try_from(table.revision.get()).map_err(|_| Error::InvalidRow)?,
            layout,
            columns,
            defaults,
            indexes: table.indexes,
            history: history.map(std::sync::Arc::new),
        })
    }

    pub fn layout(&self) -> &RowLayout {
        &self.layout
    }

    pub fn columns(&self) -> &[Column] {
        &self.columns
    }

    pub fn default_value(&self, slot: usize) -> Option<&Value> {
        self.defaults.get(slot)?.as_ref()
    }

    pub fn indexes(&self) -> &[native_catalog::Index] {
        &self.indexes
    }

    pub fn identity(&self) -> (TabletId, u64) {
        (self.tablet, self.revision as u64)
    }

    pub fn max_primary_key(&self) -> Option<u64> {
        match self.layout.column(0)?.ty {
            SqlType::Integer(IntegerType::Signed(width)) => Some(width.unsigned_max() >> 1),
            _ => None,
        }
    }

    pub fn validate_layout(columns: &[ColumnDefinition]) -> Result<(), Error> {
        Self::layout_for(columns).map(|_| ())
    }

    fn layout_for<'a>(
        columns: impl IntoIterator<Item = &'a ColumnDefinition>,
    ) -> Result<TableLayout, Error> {
        let mut typed = Vec::new();
        let mut metadata = Vec::new();
        let mut defaults = Vec::new();
        for (slot, c) in columns.into_iter().enumerate() {
            if c.key_position != i64::from(slot == 0)
                || c.generated
                || !c.visible
                || c.storage.autoincrement
                || c.storage.descending
                || c.storage.current_default_is_expression
            {
                return Err(Error::Unsupported);
            }
            let (scalar, collation, chars) = match c.data_type {
                ColumnKind::Signed(width) => {
                    (ScalarType::Integer(IntegerType::Signed(width)), 63, false)
                }
                ColumnKind::Utf8mb4 if slot != 0 => (ScalarType::Varchar, 45, true),
                ColumnKind::Utf8mb4Char if slot != 0 => (ScalarType::Character, 45, true),
                ColumnKind::Varbinary if slot != 0 => (ScalarType::Varchar, 63, false),
                ColumnKind::Text(kind) if slot != 0 => (lob_scalar(kind), 45, false),
                ColumnKind::Blob(kind) if slot != 0 => (lob_scalar(kind), 63, false),
                _ => return Err(Error::Unsupported),
            };
            let nullable = c.nullable && slot != 0;
            let ty = ColumnType {
                scalar,
                nullable,
                precision: c.storage.precision,
                scale: c.storage.scale,
                length: i32::try_from(c.size).map_err(|_| Error::Unsupported)?,
                length_in_characters: chars,
                collation,
            };
            let sql_type = ty
                .sql_type(CollationCoercibility::Implicit)
                .ok_or(Error::Unsupported)?;
            typed.push(ColumnDesc {
                ty: sql_type,
                nullable,
            });
            let default = if c.storage.has_current_default {
                let raw = &c.storage.current_default;
                let value = match sql_type {
                    SqlType::Integer(kind) => match decode_integer(kind, raw) {
                        Ok(IntegerDefault::Signed(value)) => Value::Signed(value),
                        _ => return Err(Error::Unsupported),
                    },
                    SqlType::Varchar(ty) | SqlType::Char(ty)
                        if std::str::from_utf8(raw).is_ok() =>
                    {
                        Value::Text(raw.as_slice().into(), ty.text)
                    }
                    _ => return Err(Error::Unsupported),
                };
                Some(value)
            } else {
                None
            };
            defaults.push(default);
            metadata.push(Column {
                id: c.storage.id,
                name: c.name.clone(),
                visibility: ColumnVisibility::Visible,
                not_null_for_read: !nullable,
                auto_increment: false,
                generated: false,
                ty,
            });
        }
        if typed.is_empty() {
            return Err(Error::Unsupported);
        }
        Ok(TableLayout {
            layout: RowLayout::new(typed),
            columns: metadata,
            defaults,
        })
    }

    pub fn catalog_identity(&self) -> (native_catalog::RelationId, std::num::NonZeroU64) {
        let revision = self
            .write_target
            .schema_version
            .expect("catalog tables have a revision");
        (self.relation, revision)
    }

    pub fn index_column(&self, name: &[u8]) -> Result<u64, Error> {
        for (slot, column) in self.columns.iter().enumerate().skip(1) {
            if catalog_metadata::name_matches(false, &column.name, name)
                && matches!(
                    self.layout.column(slot).map(|column| column.ty),
                    Some(SqlType::Integer(IntegerType::Signed(_)))
                )
            {
                return Ok(column.id);
            }
        }
        Err(Error::Unsupported)
    }

    pub fn backfill_key(
        &self,
        column: u64,
        unique: bool,
        primary: &[u8],
        row: &[u8],
    ) -> Result<Option<Vec<u8>>, Error> {
        let row = self.decode(row)?;
        self.index_key(column, unique, primary, row.values())
    }

    pub(super) fn index_key(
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

    pub fn metadata(&self) -> catalog_metadata::Table {
        catalog_metadata::Table {
            id: self.relation.0,
            version: self.revision,
            has_triggers: false,
            columns: self.columns.clone(),
        }
    }

    pub(super) fn encode(&self, values: &[Value]) -> Result<Vec<u8>, Error> {
        let mut encoded = Vec::new();
        if let Some(history) = &self.history {
            encoded.push(VERSIONED_ROW);
            encoded.extend_from_slice(&history.generation.to_le_bytes());
        }
        for (slot, value) in values.iter().enumerate() {
            let column = self.layout.column(slot).ok_or(Error::InvalidRow)?;
            if matches!(value, Value::Null) && column.nullable {
                encoded.push(0);
                continue;
            }
            encoded.push(1);
            match (column.ty, value) {
                (SqlType::Integer(IntegerType::Signed(width)), Value::Signed(value))
                    if (*value << (64 - width as u32)) >> (64 - width as u32) == *value =>
                {
                    encoded.extend_from_slice(&value.to_le_bytes());
                }
                (SqlType::Varchar(ty) | SqlType::Char(ty), Value::Text(value, _)) => {
                    let text = std::str::from_utf8(value).map_err(|_| Error::InvalidRow)?;
                    if text.chars().count() > ty.max_chars as usize {
                        return Err(Error::InvalidRow);
                    }
                    let stored = if matches!(column.ty, SqlType::Char(_)) {
                        text.trim_end_matches(' ')
                    } else {
                        text
                    };
                    append_bytes(&mut encoded, stored.as_bytes())?;
                }
                (SqlType::Text(ty), Value::Text(value, _))
                    if value.len() <= ty.kind.max_bytes() as usize
                        && std::str::from_utf8(value).is_ok() =>
                {
                    append_bytes(&mut encoded, value)?
                }
                (SqlType::Blob(kind), Value::Binary(value))
                    if value.len() <= kind.max_bytes() as usize =>
                {
                    append_bytes(&mut encoded, value)?
                }
                (SqlType::Varbinary(ty), Value::Binary(value))
                    if value.len() <= ty.max_bytes as usize =>
                {
                    append_bytes(&mut encoded, value)?
                }
                _ => return Err(Error::InvalidRow),
            }
            if encoded.len() > tablet_storage::MAX_ROW_BYTES {
                return Err(Error::RowTooLarge);
            }
        }
        Ok(encoded)
    }

    pub(super) fn decode(&self, mut bytes: &[u8]) -> Result<OwnedRow<'_>, Error> {
        let generation = match bytes.strip_prefix(&[VERSIONED_ROW]) {
            Some(rest) => {
                bytes = rest;
                u32::from_le_bytes(take(&mut bytes)?)
            }
            None => 0,
        };
        let mut values = Vec::with_capacity(self.layout.len());
        let current = self
            .history
            .as_ref()
            .map_or(0, |history| history.generation);
        if generation == current {
            for slot in 0..self.layout.len() {
                let column = self.layout.column(slot).ok_or(Error::InvalidRow)?;
                values.push(decode_value(&mut bytes, column)?.into_owned());
            }
        } else {
            let history = self
                .history
                .as_ref()
                .filter(|history| generation < history.generation)
                .ok_or(Error::InvalidRow)?;
            for column in &history.stored {
                if column.lifetime.contains(generation) {
                    let value = decode_value(&mut bytes, &column.descriptor)?;
                    if column.visible {
                        values.push(value.into_owned());
                    }
                } else if column.visible {
                    values.push(self.defaults[values.len()].clone().unwrap_or(Value::Null));
                }
            }
        }

        if !bytes.is_empty() {
            return Err(Error::InvalidRow);
        }
        OwnedRow::new(&self.layout, values).map_err(|_| Error::InvalidRow)
    }

    /// Convert the supported native physical representations at the DDL boundary.
    pub fn physical_layout(schema: &VersionedColumns) -> Result<storage_row::Layout, Error> {
        let full = Self::layout_for(schema.columns.iter().map(|c| &c.definition))?;
        Self::storage_layout(schema, &full)
    }

    fn storage_layout(schema: &VersionedColumns, full: &TableLayout) -> Result<storage_row::Layout, Error> {
        use storage_row::{Column, Kind, Layout};
        let mut columns = Vec::with_capacity(schema.columns.len());
        for (slot, column) in schema.columns.iter().enumerate() {
            let descriptor = full.layout.column(slot).ok_or(Error::InvalidRow)?;
            let kind = match descriptor.ty {
                SqlType::Integer(_) => Kind::Signed64,
                SqlType::Varchar(_) | SqlType::Char(_) | SqlType::Text(_) => Kind::Utf8,
                SqlType::Blob(_) | SqlType::Varbinary(_) => Kind::Bytes,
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
                        _ => return Err(Error::Unsupported),
                    },
                    SqlType::Char(_) => std::str::from_utf8(raw).map_err(|_| Error::InvalidRow)?
                        .trim_end_matches(' ').as_bytes().to_vec(),
                    _ => raw.clone(),
                })
            };
            columns.push(Column {
                id: u32::try_from(column.definition.storage.id).map_err(|_| Error::Unsupported)?,
                kind,
                nullable: descriptor.nullable,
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

    fn versioned_layout(
        schema: VersionedColumns,
    ) -> Result<(TableLayout, Option<RowHistory>), Error> {
        let full = Self::layout_for(schema.columns.iter().map(|column| &column.definition))?;
        if schema.generation == 0 {
            return Ok((full, None));
        }
        let mut descriptors = Vec::new();
        let mut columns = Vec::new();
        let mut defaults = Vec::new();
        let mut stored = Vec::new();
        for (slot, ((metadata, default), lifetime)) in full
            .columns
            .into_iter()
            .zip(full.defaults)
            .zip(schema.columns.into_iter().map(|column| column.lifetime))
            .enumerate()
        {
            let descriptor = *full.layout.column(slot).ok_or(Error::InvalidRow)?;
            let visible = lifetime.contains(schema.generation);
            stored.push(StoredColumn {
                descriptor,
                lifetime,
                visible,
            });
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
            Some(RowHistory {
                generation: schema.generation,
                stored,
            }),
        ))
    }
}

fn decode_value<'a>(bytes: &mut &'a [u8], column: &ColumnDesc) -> Result<ValueRef<'a>, Error> {
    let (&tag, rest) = bytes.split_first().ok_or(Error::InvalidRow)?;
    *bytes = rest;
    Ok(match (tag, column.ty) {
        (0, _) if column.nullable => ValueRef::Null,
        (1, SqlType::Integer(_)) => ValueRef::Signed(i64::from_le_bytes(take(bytes)?)),
        (1, SqlType::Varchar(ty) | SqlType::Char(ty)) => {
            ValueRef::Text(read_bytes(bytes)?, ty.text)
        }
        (1, SqlType::Text(ty)) => ValueRef::Text(read_bytes(bytes)?, ty.text),
        (1, SqlType::Blob(_) | SqlType::Varbinary(_)) => ValueRef::Binary(read_bytes(bytes)?),
        _ => return Err(Error::InvalidRow),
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

fn append_bytes(encoded: &mut Vec<u8>, value: &[u8]) -> Result<(), Error> {
    if encoded.len().saturating_add(4).saturating_add(value.len()) > tablet_storage::MAX_ROW_BYTES {
        return Err(Error::RowTooLarge);
    }
    let len = u32::try_from(value.len()).map_err(|_| Error::RowTooLarge)?;
    encoded.extend_from_slice(&len.to_le_bytes());
    encoded.extend_from_slice(value);
    Ok(())
}

fn read_bytes<'a>(bytes: &mut &'a [u8]) -> Result<&'a [u8], Error> {
    let size = u32::from_le_bytes(take(bytes)?) as usize;
    let (value, rest) = bytes.split_at_checked(size).ok_or(Error::InvalidRow)?;
    *bytes = rest;
    Ok(value)
}

fn take<const N: usize>(bytes: &mut &[u8]) -> Result<[u8; N], Error> {
    let (head, tail) = bytes.split_first_chunk().ok_or(Error::InvalidRow)?;
    *bytes = tail;
    Ok(*head)
}

pub(super) fn key(value: i64) -> [u8; 8] {
    ((value as u64) ^ (1 << 63)).to_be_bytes()
}

pub(super) fn row_key(row: &[Value]) -> Result<[u8; 8], Error> {
    match row.first() {
        Some(Value::Signed(value)) => Ok(key(*value)),
        _ => Err(Error::InvalidRow),
    }
}
