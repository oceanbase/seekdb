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

//! Physical types describe stored bytes. SQL names and expressions stay above storage.

use crate::{Fields, RowInput, RowView, Selection};

/// Payload encoding shared by table rows and storage blocks.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum StorageType {
    I64,
    F64,
    Bytes,
}

// Persist the codec tags independently of the Rust enum.
fn storage_tag(storage_type: StorageType) -> u8 {
    match storage_type {
        StorageType::Bytes => 1,
        StorageType::I64 => 2,
        StorageType::F64 => 3,
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Column {
    pub id: u32,
    pub storage_type: StorageType,
    pub nullable: bool,
    pub added: u32,
    pub dropped: Option<u32>,
    /// Physical value for rows that predate this column. None means NULL.
    pub missing: Option<Vec<u8>>,
}

impl Column {
    #[inline]
    pub fn present(&self, generation: u32) -> bool {
        self.added <= generation && self.dropped.is_none_or(|end| generation < end)
    }

    #[inline]
    fn accepts(&self, value: Option<&[u8]>) -> bool {
        match value {
            None => self.nullable,
            Some(bytes) => match self.storage_type {
                StorageType::Bytes => true,
                StorageType::I64 | StorageType::F64 => bytes.len() == 8,
            },
        }
    }
}

/// The first column is the ordered key. Remaining columns are stored by ID.
/// An incarnation's history is append-only, including closed lifetimes.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Layout {
    generation: u32,
    columns: Box<[Column]>,
}

enum ImageRead {
    Complete,
    Projected,
    // A pinned complete image may carry a validated directory.
    Resident,
}

impl Layout {
    // Written with each base row and column delta. The newest writer wins
    // independently of the schema generation inherited from the base.
    pub const WRITER_XID: u32 = u32::MAX - 1;
    pub const GENERATION: u32 = u32::MAX;

    pub fn new(generation: u32, columns: Vec<Column>) -> Option<Self> {
        let key = columns.first()?;
        if key.nullable || key.added != 0 || key.dropped.is_some() {
            return None;
        }
        let mut previous = 0;
        for c in &columns {
            if c.id <= previous
                || c.id >= Self::WRITER_XID
                || c.added > generation
                || c.dropped
                    .is_some_and(|end| end <= c.added || end > generation)
                || (c.added == 0 && c.missing.is_some())
                || (c.added != 0 && !c.accepts(c.missing.as_deref()))
            {
                return None;
            }
            previous = c.id;
        }
        Some(Self {
            generation,
            columns: columns.into(),
        })
    }

    pub fn generation(&self) -> u32 {
        self.generation
    }
    pub fn columns(&self) -> &[Column] {
        &self.columns
    }

    pub fn encode(&self) -> Vec<u8> {
        let mut bytes = self.generation.to_le_bytes().to_vec();
        bytes.extend_from_slice(&(self.columns.len() as u32).to_le_bytes());
        for c in &self.columns {
            bytes.extend_from_slice(&c.id.to_le_bytes());
            let tag = storage_tag(c.storage_type);
            bytes.extend_from_slice(&[tag, c.nullable as u8]);
            bytes.extend_from_slice(&c.added.to_le_bytes());
            bytes.extend_from_slice(&c.dropped.unwrap_or_default().to_le_bytes());
            let len = c.missing.as_ref().map_or(0, |v| v.len() as u32 + 1);
            bytes.extend_from_slice(&len.to_le_bytes());
            bytes.extend_from_slice(c.missing.as_deref().unwrap_or_default());
        }
        bytes
    }

    pub fn decode(mut bytes: &[u8]) -> Option<Self> {
        fn number(bytes: &mut &[u8]) -> Option<u32> {
            let (n, rest) = bytes.split_first_chunk()?;
            *bytes = rest;
            Some(u32::from_le_bytes(*n))
        }
        let generation = number(&mut bytes)?;
        let count = number(&mut bytes)? as usize;
        if count > bytes.len() / 18 {
            return None;
        }
        let mut columns = Vec::with_capacity(count);
        for _ in 0..count {
            let id = number(&mut bytes)?;
            let storage_type = match bytes.split_off_first()? {
                1 => StorageType::Bytes,
                2 => StorageType::I64,
                3 => StorageType::F64,
                _ => return None,
            };
            let nullable = match bytes.split_off_first()? {
                0 => false,
                1 => true,
                _ => return None,
            };
            let added = number(&mut bytes)?;
            let dropped = std::num::NonZeroU32::new(number(&mut bytes)?).map(|n| n.get());
            let missing = match number(&mut bytes)? {
                0 => None,
                n => Some(bytes.split_off(..n as usize - 1)?.to_vec()),
            };
            columns.push(Column {
                id,
                storage_type,
                nullable,
                added,
                dropped,
                missing,
            });
        }
        if !bytes.is_empty() {
            return None;
        }
        Self::new(generation, columns)
    }

    /// Resolve complete images only. Deltas must inherit from their base first.
    /// The final field records the writer's generation for evolved layouts.
    pub fn visit<'a>(
        &'a self,
        row: &'a [u8],
        selection: Selection<'_>,
        emit: impl FnMut(u32, Option<&'a [u8]>) -> Option<()>,
    ) -> Option<()> {
        self.visit_image(row, selection, ImageRead::Complete, emit).map(drop)
    }

    /// Visit an image where unselected fields were omitted by the reader.
    pub fn visit_projected<'a>(
        &'a self, row: &'a [u8], ids: &[u32],
        emit: impl FnMut(u32, Option<&'a [u8]>) -> Option<()>,
    ) -> Option<()> {
        self.visit_image(row, Selection::Only(ids), ImageRead::Projected, emit).map(drop)
    }

    /// Decode the stored columns and the originating transaction, if selected.
    /// Covering indexes contain column projections without transaction IDs.
    pub fn visit_with_writer<'a>(
        &'a self, row: RowInput<'a>, selected: Option<&[u32]>,
        emit: impl FnMut(u32, Option<&'a [u8]>) -> Option<()>,
    ) -> Option<Option<u32>> {
        let selection = selected.map_or(Selection::All, Selection::Only);
        let writer = match row {
            RowInput::Image(view) => {
                let mode = match (selected, view) {
                    (None, _) => ImageRead::Complete,
                    (Some(_), RowView::Unprojected(_)) => ImageRead::Resident,
                    (Some(_), _) => ImageRead::Projected,
                };
                self.visit_image(view.bytes(), selection, mode, emit)?
            }
            RowInput::Columns { generation, writer, fields } => {
                let mut fields = fields.iter().copied();
                self.visit_columns(generation, selection, selected.is_some(), |_| fields.next(), emit)?;
                if fields.next().is_some() { return None; }
                writer
            }
        };
        Some(writer.filter(|_| selection.includes(Self::WRITER_XID)))
    }

    fn visit_image<'a>(
        &'a self, row: &'a [u8], selection: Selection<'_>, mode: ImageRead,
        emit: impl FnMut(u32, Option<&'a [u8]>) -> Option<()>,
    ) -> Option<Option<u32>> {
        let mut fields = Fields::new(row)?;
        let generation = if self.generation == 0 {
            0
        } else {
            // Every complete image carries a fixed-width generation trailer.
            fields.generation()?
        };
        let mut trailer = if matches!(mode, ImageRead::Resident) && !fields.directory.is_empty() {
            self.visit_columns(generation, selection, true, |id| fields.advance_to(id), emit)?;
            fields.advance_to(Self::WRITER_XID)?
        } else {
            self.visit_columns(generation, selection, matches!(mode, ImageRead::Projected),
                |_| fields.next_value().flatten(), emit)?;
            fields.next_value()??
        };
        let writer = if trailer.0 == Self::WRITER_XID {
            let xid = match trailer.1 {
                Some(bytes) => Some(u32::from_le_bytes(bytes.try_into().ok()?)),
                None => None,
            };
            trailer = fields.next_value()??;
            xid
        } else {
            None
        };
        if trailer != (Self::GENERATION, Some(&generation.to_le_bytes()[..]))
            || fields.next_value()?.is_some()
        {
            return None;
        }
        Some(writer)
    }

    // Apply the same schema history and type checks to both sources.
    #[inline]
    fn visit_columns<'a>(
        &'a self, generation: u32, selection: Selection<'_>, projected: bool,
        mut next: impl FnMut(u32) -> Option<(u32, Option<&'a [u8]>)>,
        mut emit: impl FnMut(u32, Option<&'a [u8]>) -> Option<()>,
    ) -> Option<()> {
        if generation > self.generation {
            return None;
        }
        let mut visit = |c: &'a Column, selected: bool| {
            let value = if c.present(generation) {
                let (id, value) = next(c.id)?;
                if id != c.id || !c.accepts(value) {
                    return None;
                }
                value
            } else {
                c.missing.as_deref()
            };
            if selected && c.present(self.generation) {
                emit(c.id, value)?;
            }
            Some(())
        };
        let mut columns = &self.columns[1..];
        // A projected source has already omitted the other fields. Jump
        // over gaps in physical ID order, consuming a repeated ID only once.
        // Complete images still require validation of every stored field.
        if let (true, Selection::Only(ids)) = (projected, selection) {
            if ids.is_sorted() {
                for &id in ids {
                    if let Some(first) = columns.first().filter(|c| c.id < id) {
                        let offset = (id - first.id) as usize;
                        let skip = if columns.get(offset).is_some_and(|c| c.id == id) {
                            offset
                        } else {
                            columns.partition_point(|c| c.id < id)
                        };
                        columns = &columns[skip..];
                    }
                    let Some((c, rest)) = columns.split_first() else { break };
                    if c.id == id {
                        visit(c, true)?;
                        columns = rest;
                    }
                }
                return Some(());
            }
        }
        for c in columns {
            let selected = selection.includes(c.id);
            if !projected || selected {
                visit(c, selected)?;
            }
        }
        Some(())
    }
}
