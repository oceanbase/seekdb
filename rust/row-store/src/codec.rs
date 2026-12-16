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

use catalog_types::column_history::ColumnDefinition;
use catalog_types::integer_defaults::{decode_integer, IntegerDefault};
use catalog_types::native_table::VersionedColumns;
use catalog_types::{Column, ColumnVisibility, ColumnWidth};
use storage_row::{Encoder, Layout, Selection, StorageType};
use types::{ColumnDesc, RowLayout};
use types::{IntegerWidth, SqlType};
use values::{Row, ScalarValue, ScalarValueView};

use super::Error;

struct TableLayout {
    layout: RowLayout,
    columns: Vec<Column>,
    defaults: Vec<Option<ScalarValue>>,
}

/// Column layout and value encoding independent of relation and tablet identity.
pub struct RowCodec {
    primary_slot: usize,
    layout: RowLayout,
    columns: Vec<Column>,
    defaults: Vec<Option<ScalarValue>>,
    physical: Layout,
}

impl RowCodec {
    pub fn new(schema: VersionedColumns) -> Result<Self, Error> {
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
        ) = Self::versioned_layout(schema)?;
        Ok(Self {
            primary_slot,
            layout,
            columns,
            defaults,
            physical,
        })
    }

    pub fn heap_bytes(&self) -> usize {
        self.layout.heap_bytes()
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

    pub(super) fn reads_all_values(&self, slots: &[usize]) -> bool {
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

    pub fn default_value(&self, slot: usize) -> Option<&ScalarValue> {
        self.defaults.get(slot)?.as_ref()
    }

    pub fn primary_slot(&self) -> usize {
        self.primary_slot
    }

    pub fn max_primary_key(&self) -> Option<u64> {
        let declaration = &self.layout.column(self.primary_slot)?.logical_type;
        declaration.integer_bounds()?.1.try_into().ok()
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
        let mut keys = 0;
        for c in columns {
            let key = c.key_position == 1;
            keys += usize::from(key);
            if !matches!(c.key_position, 0 | 1)
                || c.generated
                || c.storage.autoincrement
                || c.storage.descending
                || c.storage.current_default_is_expression
            {
                return Err(Error::Unsupported);
            }
            let nullable = c.nullable && !key;
            let length = i32::try_from(c.size).map_err(|_| Error::Unsupported)?;
            if key && !c.data_type.supports_native_index_key() {
                return Err(Error::Unsupported);
            }
            let storage_declaration = c.data_type.declared_type(c.size).ok_or(Error::Unsupported)?;
            let expected_storage_type = storage_type_for(&storage_declaration).ok_or(Error::Unsupported)?;
            // A catalog column can have more specific semantics than its
            // storage codec (e.g. regproc and oid share a signed carrier).
            let logical_type = match &c.logical_type {
                Some(declared) if storage_type_for(declared) != Some(expected_storage_type) => {
                    return Err(Error::Unsupported)
                }
                Some(declared) => declared.clone(),
                None => storage_declaration,
            };
            let column_type = ColumnDesc::new(logical_type.clone(), nullable);
            let default = if c.storage.has_current_default {
                let raw = &c.storage.current_default;
                let value = match &logical_type {
                    default_type if default_type.is_integer() => {
                        // A wider constant survives ALTER TYPE. Enforce the target width when used.
                        match decode_integer(IntegerWidth::I64, raw) {
                            Ok(IntegerDefault::Signed(value)) => ScalarValue::bigint(value),
                            _ => return Err(Error::Unsupported),
                        }
                    }
                    default_type if default_type.max_chars().is_some() => {
                        ScalarValue::from_bytes(default_type, raw)
                            .map_err(|_| Error::Unsupported)?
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
                visibility: if c.visible {
                    ColumnVisibility::Visible
                } else {
                    ColumnVisibility::Hidden
                },
                not_null_for_read: !nullable,
                auto_increment: false,
                generated: false,
                column_type,
                width: ColumnWidth::declared(c.storage.precision, length),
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
        match self.layout.column(slot).map(|column| &column.logical_type) {
            Some(declaration) if declaration.is_signed_integer() => Ok(column.id),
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
            let float;
            let logical_type = &column.logical_type;
            let bytes: Option<&[u8]> = match (
                storage_type_for(logical_type).ok_or(Error::Unsupported)?,
                value.view(),
            ) {
                (_, ScalarValueView::Null(_)) if column.nullable => None,
                (_, ScalarValueView::Null(_)) => return Err(Error::NotNull { slot }),
                (StorageType::F64, ScalarValueView::Float32 { value, .. })
                    if logical_type.is_f32() =>
                {
                    float = f64::from(value).to_le_bytes();
                    Some(&float)
                }
                (StorageType::F64, ScalarValueView::Float64 { value, .. })
                    if logical_type.is_f64() =>
                {
                    float = value.to_le_bytes();
                    Some(&float)
                }
                (StorageType::I64, ScalarValueView::Signed { value, .. })
                    if let Some(width) = logical_type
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
                (
                    StorageType::Bytes,
                    ScalarValueView::Text {
                        bytes, collation, ..
                    },
                ) if logical_type.text_collation() == Some(collation) => {
                    Some(stored_text(logical_type, bytes)?)
                }
                (StorageType::Bytes, ScalarValueView::Binary { bytes: value, .. }) => {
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
            if slot == self.primary_slot {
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
            .set_with_layout(
                &self.layout,
                self.primary_slot,
                ScalarValue::bigint((primary ^ (1 << 63)) as i64),
            )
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
        output: &mut values::DataChunkWriter,
        row_index: usize,
    ) -> Result<(), Error> {
        if output.column_count() != self.layout.len() {
            return Err(Error::InvalidRow);
        }
        let primary = u64::from_be_bytes(key.try_into().map_err(|_| Error::InvalidRow)?);
        output
            .column(self.primary_slot)
            .and_then(|c| c.set_i64(row_index, (primary ^ (1 << 63)) as i64))
            .map_err(|_| Error::InvalidRow)?;
        let mut next = 0;
        self.visit_values(row, selected, |slot, column, bytes| {
            for missing in next..slot {
                if missing == self.primary_slot {
                    continue;
                }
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
            if missing == self.primary_slot {
                continue;
            }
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
            let storage_type = storage_type_for(&descriptor.logical_type).ok_or(Error::Unsupported)?;
            let storage = &column.definition.storage;
            let missing = if column.lifetime.added == 0 || !storage.has_original_default {
                None
            } else {
                let raw = &storage.original_default;
                Some(match &descriptor.logical_type {
                    logical_type if let Some(kind) = logical_type.integer_width() => {
                        match decode_integer(kind, raw) {
                            Ok(IntegerDefault::Signed(v)) => v.to_le_bytes().to_vec(),
                            Err(catalog_types::integer_defaults::DecodeError::OutOfRange) => {
                                return Err(Error::NumericOverflow)
                            }
                            _ => return Err(Error::Unsupported),
                        }
                    }
                    logical_type if logical_type.text_collation().is_some() => {
                        stored_text(logical_type, raw)?.to_vec()
                    }
                    _ => raw.clone(),
                })
            };
            columns.push(Column {
                id: u32::try_from(column.definition.storage.id).map_err(|_| Error::Unsupported)?,
                storage_type,
                byte_constraint: match descriptor
                    .logical_type
                    .text_collation()
                    .map(|rule| rule.charset())
                {
                    None => storage_row::ByteConstraint::None,
                    Some(charset::CharacterSet::Utf8mb4) => storage_row::ByteConstraint::Utf8,
                },
                // Older images can still contain NULL before a later SET NOT NULL.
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
    let rule = declaration.text_collation().ok_or(Error::InvalidRow)?;
    ScalarValueView::try_bytes(declaration, bytes).map_err(|_| Error::InvalidRow)?;
    Ok(if declaration.is_char() {
        rule.charset().trim_end_spaces(bytes)
    } else {
        bytes
    })
}

// Map SQL declarations at the table/engine boundary. The storage engine
// uses the resulting layout and raw payloads independently of SQL.
fn storage_type_for(declaration: &SqlType) -> Option<StorageType> {
    if declaration.is_integer() {
        Some(StorageType::I64)
    } else if declaration.is_floating() {
        Some(StorageType::F64)
    } else if declaration.is_text() || declaration.is_binary_string() {
        Some(StorageType::Bytes)
    } else {
        None
    }
}

fn decode_value<'a>(
    bytes: Option<&'a [u8]>,
    column: &'a ColumnDesc,
) -> Option<ScalarValueView<'a>> {
    let declaration = &column.logical_type;
    match (bytes, storage_type_for(declaration)?) {
        (None, _) if column.nullable => Some(ScalarValueView::Null(declaration)),
        (Some(bytes), StorageType::I64) => ScalarValueView::signed_with_type(
            declaration,
            i64::from_le_bytes(bytes.try_into().ok()?),
        )
        .ok(),
        (Some(bytes), StorageType::F64) => {
            let stored = f64::from_le_bytes(bytes.try_into().ok()?);
            if declaration.is_f32() {
                let value = stored as f32;
                (f64::from(value) == stored || stored.is_nan())
                    .then_some(ScalarValueView::float32(value))
            } else {
                Some(ScalarValueView::float64(stored))
            }
        }
        (Some(bytes), StorageType::Bytes)
            if declaration.text_collation().is_some() || declaration.is_binary_string() =>
        {
            ScalarValueView::try_bytes(declaration, bytes).ok()
        }
        _ => None,
    }
}

pub fn key(value: i64) -> [u8; 8] {
    ((value as u64) ^ (1 << 63)).to_be_bytes()
}

pub(super) fn row_key(table: &RowCodec, row: &[ScalarValue]) -> Result<[u8; 8], Error> {
    match row.get(table.primary_slot).map(ScalarValue::view) {
        Some(ScalarValueView::Signed { value, .. }) => Ok(key(value)),
        Some(ScalarValueView::Null(_)) => Err(Error::NotNull {
            slot: table.primary_slot(),
        }),
        _ => Err(Error::InvalidRow),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use catalog_types::column_history::ColumnKind;
    use catalog_types::native_table::{ColumnLifetime, VersionedColumn};

    #[test]
    fn projected_chunks_keep_the_primary_key_in_its_declared_slot() {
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
        let text = &codec.layout().column(0).unwrap().logical_type;
        let mut writer = values::DataChunkWriter::with_types(
            2,
            codec
                .layout()
                .columns()
                .iter()
                .map(|c| Some(&c.logical_type)),
        );
        let mut expected = Vec::new();
        for (index, id) in [-7, 24].into_iter().enumerate() {
            let mut row = vec![
                ScalarValue::from_bytes(text, b"skip me").unwrap(),
                ScalarValue::integer(id),
                ScalarValue::bigint(i64::from(id) * 10),
            ];
            let image = codec.encode(&row, None).unwrap();
            let key = key(i64::from(id));
            assert_eq!(codec.decode(&key, &image, None).unwrap().values(), row);
            let mut ids = codec.projection(&[1, 2]).unwrap().unwrap();
            assert_eq!(ids, [18]);
            // A projected tablet read always carries the image generation.
            ids.push(storage_row::Layout::GENERATION);
            let projected =
                storage_row::project(&image, std::iter::empty(), &ids, image.len()).unwrap();
            codec
                .decode_into(&key, &projected, Some(&ids), &mut writer, index)
                .unwrap();
            row[0] = ScalarValue::null(text.clone());
            expected.push(row);
        }
        assert_eq!(writer.finish().unwrap().into_rows(), expected);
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
}
