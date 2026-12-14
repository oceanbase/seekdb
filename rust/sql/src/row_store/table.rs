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
use catalog_metadata::native_table::VersionedColumns;
use catalog_metadata::{Column, ColumnWidth, ColumnVisibility};
use types::{ColumnDesc, RowLayout};
use values::{Row, ScalarValue, ScalarValueView};
use types::{LogicalType, LogicalTypeId, PhysicalType};
use storage_row::{Encoder, Layout, Selection};
use engine::TabletId;

use super::Error;

struct TableLayout {
    layout: RowLayout,
    columns: Vec<Column>,
    defaults: Vec<Option<ScalarValue>>,
}

#[derive(Clone)]
pub struct Table {
    pub(crate) name: std::sync::Arc<str>,
    relation: native_catalog::RelationId,
    pub(super) tablet: TabletId,
    pub(super) write_target: engine::WriteTarget,
    revision: i64,
    pub(super) indexes: Vec<native_catalog::Index>,
    layout: RowLayout,
    columns: Vec<Column>,
    defaults: Vec<Option<ScalarValue>>,
    physical: std::sync::Arc<Layout>,
}

impl Table {
    pub(crate) fn new(name: &str, table: native_catalog::Table) -> Result<Self, Error> {
        let schema = table.columns().map_err(|_| Error::InvalidRow)?;
        let (
            TableLayout {
                layout,
                columns,
                defaults,
            },
            physical,
        ) = Self::versioned_layout(schema)?;
        Ok(Table {
            name: name.into(),
            relation: table.id,
            tablet: table.tablet,
            write_target: table.write_target(),
            revision: i64::try_from(table.revision.get()).map_err(|_| Error::InvalidRow)?,
            layout,
            columns,
            defaults,
            indexes: table.indexes,
            physical: std::sync::Arc::new(physical),
        })
    }

    pub fn layout(&self) -> &RowLayout {
        &self.layout
    }

    pub fn columns(&self) -> &[Column] {
        &self.columns
    }

    pub(super) fn reads_all_values(&self, slots: &[usize]) -> bool {
        // The key travels separately. A dropped column may still own an LOB
        // in older images, so keep pruning when physical and live widths differ.
        let width = self.columns.len();
        self.physical.columns().len() == width
            && slots.strip_prefix(&[0]).unwrap_or(slots).iter().copied().eq(1..width)
    }

    pub fn default_value(&self, slot: usize) -> Option<&ScalarValue> {
        self.defaults.get(slot)?.as_ref()
    }

    pub fn indexes(&self) -> &[native_catalog::Index] {
        &self.indexes
    }

    pub fn identity(&self) -> (TabletId, u64) {
        (self.tablet, self.revision as u64)
    }

    pub fn max_primary_key(&self) -> Option<u64> {
        match self.layout.column(0)?.logical_type.integer_id()? {
            id if id.is_signed_integer() => Some(id.integer_bounds()?.1 as u64),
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
            let nullable = c.nullable && slot != 0;
            let length = i32::try_from(c.size).map_err(|_| Error::Unsupported)?;
            let logical_type = match c.data_type {
                ColumnKind::Signed(id) if id.is_signed_integer() => {
                    LogicalType::integer(id).ok_or(Error::Unsupported)?
                }
                ColumnKind::Utf8mb4(rule) | ColumnKind::Utf8mb4Char(rule) if slot != 0 => {
                    let max_chars = length.try_into().map_err(|_| Error::Unsupported)?;
                    if matches!(c.data_type, ColumnKind::Utf8mb4Char(_)) {
                        LogicalType::char(max_chars, rule)
                    } else {
                        LogicalType::varchar(max_chars, rule)
                    }
                }
                ColumnKind::Varbinary if slot != 0 => {
                    LogicalType::varbinary(length.try_into().map_err(|_| Error::Unsupported)?)
                }
                ColumnKind::Text(id, rule) if slot != 0 => {
                    LogicalType::text(id, rule).ok_or(Error::Unsupported)?
                }
                ColumnKind::Blob(id) if slot != 0 => {
                    LogicalType::blob(id).ok_or(Error::Unsupported)?
                }
                _ => return Err(Error::Unsupported),
            };
            let column_type = ColumnDesc::new(logical_type.clone(), nullable);
            let default = if c.storage.has_current_default {
                let raw = &c.storage.current_default;
                let value = match &logical_type {
                    default_type if let Some(kind) = default_type.integer_id() => {
                        match decode_integer(kind, raw) {
                            Ok(IntegerDefault::Signed(value)) => ScalarValue::bigint(value),
                            _ => return Err(Error::Unsupported),
                        }
                    }
                    default_type if default_type.max_chars().is_some() => {
                        std::str::from_utf8(raw).map_err(|_| Error::Unsupported)?;
                        ScalarValue::from_bytes(default_type, raw).map_err(|_| Error::Unsupported)?
                    }
                    _ => return Err(Error::Unsupported),
                };
                Some(value)
            } else {
                None
            };
            typed.push(ColumnDesc {
                logical_type,
                nullable,
            });
            defaults.push(default);
            metadata.push(Column {
                id: c.storage.id,
                name: c.name.clone(),
                visibility: ColumnVisibility::Visible,
                not_null_for_read: !nullable,
                auto_increment: false,
                generated: false,
                column_type,
                width: ColumnWidth::declared(c.storage.precision, length),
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
                    self.layout.column(slot).and_then(|column| column.logical_type.integer_id()),
                    Some(id) if id.is_signed_integer()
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
        let row = self.decode(primary, row, None)?;
        self.index_key(column, unique, primary, row.values())
    }

    pub(super) fn index_key(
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
        match row.get(slot).map(ScalarValue::view) {
            Some(ScalarValueView::Null(_)) => Ok(None),
            Some(ScalarValueView::Signed { value, .. }) => {
                let mut encoded = Vec::with_capacity(16);
                encoded.extend_from_slice(&key(value));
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

    pub(super) fn encode(
        &self,
        values: &[ScalarValue],
        assigned: Option<&[u64]>,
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
            let column = self.layout.column(slot).ok_or(Error::InvalidRow)?;
            let integer;
            let logical_type = &column.logical_type;
            let bytes: Option<&[u8]> = match (logical_type.physical_type(), value.view()) {
                (_, ScalarValueView::Null(_)) if column.nullable => None,
                (_, ScalarValueView::Null(_)) => return Err(Error::NotNull { slot }),
                (PhysicalType::I64, ScalarValueView::Signed { value, .. })
                    if let Some(width) = logical_type
                        .integer_id()
                        .filter(|id| id.is_signed_integer()) =>
                {
                    let shift = 64 - u32::from(width.integer_bits().expect("signed integer"));
                    if (value << shift) >> shift != value {
                        return Err(Error::InvalidRow);
                    }
                    integer = value.to_le_bytes();
                    Some(&integer)
                }
                (PhysicalType::Bytes, ScalarValueView::Text { bytes: value, .. })
                    if let Some(max_chars) = logical_type.max_chars() =>
                {
                    let text = std::str::from_utf8(value).map_err(|_| Error::InvalidRow)?;
                    if text.chars().count() > max_chars as usize {
                        return Err(Error::InvalidRow);
                    }
                    Some(
                        if logical_type.id() == LogicalTypeId::Char {
                            text.trim_end_matches(' ')
                        } else {
                            text
                        }
                        .as_bytes(),
                    )
                }
                (PhysicalType::Bytes, ScalarValueView::Text { bytes: value, .. })
                    if logical_type.id().is_text_lob() =>
                {
                    if value.len() > logical_type.max_bytes().ok_or(Error::InvalidRow)? as usize
                        || std::str::from_utf8(value).is_err()
                    {
                        return Err(Error::InvalidRow);
                    }
                    Some(value)
                }
                (PhysicalType::Bytes, ScalarValueView::Binary { bytes: value, .. }) => {
                    let limit = logical_type
                        .max_bytes()
                        .filter(|_| logical_type.is_binary_string())
                        .ok_or(Error::InvalidRow)?;
                    if value.len() > limit as usize {
                        return Err(Error::InvalidRow);
                    }
                    Some(value)
                }
                _ => return Err(Error::InvalidRow),
            };
            // The ordered primary key already travels with every mutation.
            if slot == 0 {
                continue;
            }
            size += storage_row::field_size(bytes);
            if size > engine::MAX_ROW_BYTES {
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

    pub(super) fn decode(
        &self,
        key: &[u8],
        row: &[u8],
        selected: Option<&[u32]>,
    ) -> Result<Row, Error> {
        let primary = u64::from_be_bytes(key.try_into().map_err(|_| Error::InvalidRow)?);
        let mut values = Row::nulls(&self.layout);
        values
            .set(0, ScalarValue::bigint((primary ^ (1 << 63)) as i64))
            .map_err(|_| Error::InvalidRow)?;
        self.visit_values(row, selected, |slot, column, bytes| {
            values
                .set(slot, decode_value(bytes, column)?.into_owned())
                .ok()
        })?;
        Ok(values)
    }

    /// The storage row is borrowed until this call returns. Missing projected
    /// slots keep their positions for expressions, without visiting their data.
    pub(super) fn decode_into(
        &self,
        key: &[u8],
        row: &[u8],
        selected: Option<&[u32]>,
        output: &mut values::ColumnarBatchWriter,
        row_index: usize,
    ) -> Result<(), Error> {
        if output.column_count() != self.layout.len() {
            return Err(Error::InvalidRow);
        }
        let primary = u64::from_be_bytes(key.try_into().map_err(|_| Error::InvalidRow)?);
        output
            .column(0)
            .and_then(|c| c.set_i64(row_index, (primary ^ (1 << 63)) as i64))
            .map_err(|_| Error::InvalidRow)?;
        let mut next = 1;
        self.visit_values(row, selected, |slot, column, bytes| {
            for missing in next..slot {
                output.column(missing).ok()?.set_null(row_index).ok()?;
            }
            next = slot + 1;
            output
                .column(slot)
                .ok()?
                .set_view(row_index, decode_value(bytes, column)?)
                .ok()
        })?;
        for missing in next..self.layout.len() {
            output
                .column(missing)
                .and_then(|c| c.set_null(row_index))
                .map_err(|_| Error::InvalidRow)?;
        }
        Ok(())
    }

    fn visit_values(
        &self,
        row: &[u8],
        selected: Option<&[u32]>,
        mut write: impl FnMut(usize, &ColumnDesc, Option<&[u8]>) -> Option<()>,
    ) -> Result<(), Error> {
        let mut slot = 1;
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
        match selected {
            Some(ids) => self.physical.visit_projected(row, ids, emit),
            None => self.physical.visit(row, Selection::All, emit),
        }
        .ok_or(Error::InvalidRow)
    }

    /// Convert the supported native physical representations at the DDL boundary.
    pub fn physical_layout(schema: &VersionedColumns) -> Result<storage_row::Layout, Error> {
        let full = Self::layout_for(schema.columns.iter().map(|c| &c.definition))?;
        Self::storage_layout(schema, &full)
    }

    fn storage_layout(
        schema: &VersionedColumns,
        full: &TableLayout,
    ) -> Result<storage_row::Layout, Error> {
        use storage_row::{Column, Layout};
        let mut columns = Vec::with_capacity(schema.columns.len());
        for (slot, column) in schema.columns.iter().enumerate() {
            let descriptor = full.layout.column(slot).ok_or(Error::InvalidRow)?;
            let physical_type = descriptor.logical_type.physical_type();
            let storage = &column.definition.storage;
            let missing = if column.lifetime.added == 0 || !storage.has_original_default {
                None
            } else {
                let raw = &storage.original_default;
                Some(match &descriptor.logical_type {
                    logical_type if let Some(kind) = logical_type.integer_id() => {
                        match decode_integer(kind, raw) {
                            Ok(IntegerDefault::Signed(v)) => v.to_le_bytes().to_vec(),
                            _ => return Err(Error::Unsupported),
                        }
                    }
                    logical_type if logical_type.id() == LogicalTypeId::Char => {
                        std::str::from_utf8(raw)
                            .map_err(|_| Error::InvalidRow)?
                            .trim_end_matches(' ')
                            .as_bytes()
                            .to_vec()
                    }
                    _ => raw.clone(),
                })
            };
            columns.push(Column {
                id: u32::try_from(column.definition.storage.id).map_err(|_| Error::Unsupported)?,
                physical_type,
                validate_utf8: descriptor.logical_type.text_collation().is_some(),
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
            let descriptor = full.layout.column(slot).ok_or(Error::InvalidRow)?;
            let visible = lifetime.contains(schema.generation);
            if visible {
                descriptors.push(descriptor.clone());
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

fn decode_value<'a>(bytes: Option<&'a [u8]>, column: &'a ColumnDesc) -> Option<ScalarValueView<'a>> {
    let declaration = &column.logical_type;
    match (bytes, declaration.physical_type()) {
        (None, _) if column.nullable => Some(ScalarValueView::Null(declaration)),
        (Some(bytes), PhysicalType::I64)
            if let Some(width) = declaration.integer_id().filter(|id| id.is_signed_integer()) =>
        {
            ScalarValueView::signed_integer(width, i64::from_le_bytes(bytes.try_into().ok()?)).ok()
        }
        (Some(bytes), PhysicalType::Bytes)
            if declaration.text_collation().is_some()
                || declaration.id().is_blob()
                || declaration.id() == LogicalTypeId::Varbinary =>
        {
            ScalarValueView::try_bytes(declaration, bytes).ok()
        }
        _ => None,
    }
}

pub(super) fn key(value: i64) -> [u8; 8] {
    ((value as u64) ^ (1 << 63)).to_be_bytes()
}

pub(super) fn row_key(row: &[ScalarValue]) -> Result<[u8; 8], Error> {
    match row.first().map(ScalarValue::view) {
        Some(ScalarValueView::Signed { value, .. }) => Ok(key(value)),
        _ => Err(Error::InvalidRow),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use catalog_metadata::native_table::{ColumnLifetime, VersionedColumn};

    #[test]
    fn default_changes_do_not_reinterpret_older_images() {
        let column = |id, key| {
            ColumnDefinition::for_create(
                id,
                vec![b'x'],
                ColumnKind::Signed(types::LogicalTypeId::I64),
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
        let schema = VersionedColumns::decode(&schema.encode().unwrap()).unwrap();
        let (logical, layout) = Table::versioned_layout(schema).unwrap();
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
                ColumnKind::Signed(types::LogicalTypeId::I64),
                8,
                1,
                false,
            );
            assert!(matches!(
                Table::physical_layout(&VersionedColumns::initial(vec![column])),
                Err(Error::Unsupported)
            ));
        }
    }
}
