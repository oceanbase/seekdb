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

//! A parameter can be a broadcast constant, a full column, or a column
//! evaluated on a different subset from its siblings.

use crate::{BatchError, ColumnWriter, DataChunk, RowSet, Vector, VectorCache, MAX_ROWS};
use arrow_buffer::ScalarBuffer;
use sql_types::{RowLayout, SqlType};
use values::{Error, ScalarValue};

impl RowSet {
    pub fn is_valid(&self, physical_len: usize) -> bool {
        physical_len <= MAX_ROWS && DataChunk::valid_rows(self, physical_len)
    }

    /// Keep source positions in order. A contiguous result needs no scratch
    /// allocation, even when it starts in the middle of a large batch.
    pub fn filter<E: From<BatchError>>(
        &self,
        physical_len: usize,
        cache: &VectorCache,
        mut keep: impl FnMut(usize) -> Result<bool, E>,
    ) -> Result<Self, E> {
        if !self.is_valid(physical_len) {
            return Err(BatchError::Value(Error::InvalidRow).into());
        }
        let mut start = 0;
        let mut count = 0;
        let mut selection = None;
        for (ordinal, position) in self.iter(physical_len).enumerate() {
            if !keep(position)? {
                continue;
            }
            if count == 0 {
                start = ordinal;
            } else if selection.is_none() && ordinal != start + count {
                let mut block = cache.borrow(self.len(physical_len) * size_of::<u32>())?;
                for prior in self.iter(physical_len).skip(start).take(count) {
                    block.extend(&(prior as u32).to_ne_bytes())?;
                }
                selection = Some(block);
            }
            if let Some(block) = &mut selection {
                block.extend(&(position as u32).to_ne_bytes())?;
            }
            count += 1;
        }
        Ok(if count == self.len(physical_len) {
            self.clone()
        } else if let Some(block) = selection {
            Self::Selection(ScalarBuffer::new(block.seal(), 0, count))
        } else if count == 0 {
            Self::Range(0..0)
        } else if let Self::Selection(indices) = self {
            let first = indices[start] as usize;
            if indices[start + count - 1] as usize == first + count - 1 {
                Self::Range(first..first + count)
            } else {
                Self::Selection(indices.slice(start, count))
            }
        } else {
            let first = self.position(start, physical_len).unwrap();
            Self::Range(first..first + count)
        })
    }

    /// A logical subrange of this view, preserving every physical index.
    pub fn window(
        &self,
        physical_len: usize,
        range: std::ops::Range<usize>,
    ) -> Result<Self, Error> {
        if !self.is_valid(physical_len)
            || range.start > range.end
            || range.end > self.len(physical_len)
        {
            return Err(Error::InvalidRow);
        }
        if range.start == 0 && range.end == self.len(physical_len) {
            return Ok(self.clone());
        }
        Ok(match self {
            Self::All => Self::Range(range),
            Self::Range(base) => Self::Range(base.start + range.start..base.start + range.end),
            Self::Selection(indices) => Self::Selection(indices.slice(range.start, range.len())),
        })
    }

    pub fn position(&self, logical: usize, physical_len: usize) -> Option<usize> {
        if logical >= self.len(physical_len) {
            return None;
        }
        let index = match self {
            Self::All => logical,
            Self::Range(range) => range.start.checked_add(logical)?,
            Self::Selection(indices) => indices[logical] as usize,
        };
        (index < physical_len).then_some(index)
    }

    pub fn contains(&self, index: usize, physical_len: usize) -> bool {
        index < physical_len
            && match self {
                Self::All => true,
                Self::Range(range) => range.contains(&index),
                Self::Selection(indices) => indices.binary_search(&(index as u32)).is_ok(),
            }
    }

    pub fn contiguous(&self, physical_len: usize) -> Option<std::ops::Range<usize>> {
        match self {
            Self::All => Some(0..physical_len),
            Self::Range(range) => Some(range.clone()),
            Self::Selection(indices) if indices.len() == 1 => {
                let index = indices[0] as usize;
                Some(index..index + 1)
            }
            Self::Selection(_) => None,
        }
    }
}

// Cloned anonymous records share a descriptor. Traversing its complete
// graph can visit exponentially many paths. The other SQL types cannot
// contain anonymous records, and compare by value across catalog lookups.
#[derive(PartialEq, Eq)]
enum ArgumentType<'a> {
    Declared(&'a SqlType),
    Record(*const sql_types::TypeInfo),
}

impl<'a> ArgumentType<'a> {
    fn of(declaration: &'a SqlType) -> Self {
        match declaration.type_info() {
            Some(info @ sql_types::TypeInfo::AnonymousRecord(_)) => {
                Self::Record(std::ptr::from_ref(info))
            }
            _ => Self::Declared(declaration),
        }
    }
}

impl std::hash::Hash for ArgumentType<'_> {
    fn hash<H: std::hash::Hasher>(&self, state: &mut H) {
        match self {
            Self::Record(identity) => identity.hash(state),
            Self::Declared(declaration) => {
                let base = declaration.base_type();
                // Keep typmods in the hash, but skip the enum member catalog.
                // Equality still checks the full SQL definition on collisions.
                if base.is_named_enum() || base.enum_element().is_some() {
                    declaration.oid().hash(state);
                } else {
                    declaration.hash(state);
                }
            }
        }
    }
}

#[derive(Clone, Copy)]
pub struct VectorRef<'a> {
    vector: &'a Vector,
    declaration: &'a SqlType,
    rows: &'a RowSet,
    physical_len: usize,
}

impl<'a> VectorRef<'a> {
    pub fn new(
        vector: &'a Vector,
        declaration: &'a SqlType,
        rows: &'a RowSet,
        physical_len: usize,
    ) -> Result<Self, Error> {
        if physical_len > MAX_ROWS
            || !DataChunk::valid_rows(rows, physical_len)
            || !vector.matches(declaration, physical_len)
        {
            return Err(Error::InvalidRow);
        }
        Ok(Self {
            vector,
            declaration,
            rows,
            physical_len,
        })
    }

    /// The key borrows this array, mapping and complete declaration. It
    /// remains valid only for this evaluation.
    pub fn source_key(self) -> Option<impl Eq + std::hash::Hash + 'a> {
        let Vector::Array(array) = self.vector else {
            return None;
        };
        Some((
            std::sync::Arc::as_ptr(array).cast::<()>(),
            std::ptr::from_ref(self.rows),
            ArgumentType::of(self.declaration),
            self.physical_len,
        ))
    }

    pub fn constant(self) -> Option<&'a ScalarValue> {
        match self.vector {
            Vector::Constant(value) => Some(value),
            Vector::Array(_) => None,
        }
    }

    pub fn sql_type(self) -> &'a SqlType {
        self.declaration
    }
    pub fn len(self) -> usize {
        self.rows.len(self.physical_len)
    }
    pub fn is_empty(self) -> bool {
        self.len() == 0
    }
    pub fn position(self, logical: usize) -> Result<usize, Error> {
        self.rows
            .position(logical, self.physical_len)
            .ok_or(Error::MissingInput)
    }
    pub fn read(self, logical: usize) -> Result<ScalarValue, Error> {
        self.vector.read(self.declaration, self.position(logical)?)
    }
    pub fn is_null(self, logical: usize) -> Result<bool, Error> {
        self.vector.is_null(self.position(logical)?)
    }

    pub fn bytes(self, logical: usize) -> Result<Option<&'a [u8]>, Error> {
        self.vector.bytes(self.declaration, self.position(logical)?)
    }

    pub fn doubles(self) -> Option<&'a [f64]> {
        let Vector::Array(array) = self.vector else {
            return None;
        };
        let values = array.as_any().downcast_ref::<arrow_array::Float64Array>()?;
        values
            .values()
            .get(self.rows.contiguous(self.physical_len)?)
    }
}

/// Preparing a row for a consumer that keeps it is an explicit boundary.
/// Keep the projection map here, only for the lifetime of this read.
pub struct RowMaterializer<'a> {
    chunk: &'a DataChunk,
    layout: &'a RowLayout,
    sources: Vec<usize>,
}

impl RowMaterializer<'_> {
    pub fn append(
        &self,
        position: usize,
        slots: std::ops::Range<usize>,
        output: &mut Vec<ScalarValue>,
    ) -> Result<(), Error> {
        if !self.chunk.rows.contains(position, self.chunk.physical_len)
            || slots.end > self.layout.len()
            || slots.start > slots.end
        {
            return Err(Error::InvalidRow);
        }
        let base = output.len();
        let first = slots.start;
        output.reserve_exact(slots.len());
        for slot in slots {
            let source = self.sources.get(slot).copied().unwrap_or(slot);
            // The first alias may precede a requested subrange. Use the
            // first copy inside the range in that case.
            let prior = if source < first {
                (first..slot).find(|&prior| self.sources[prior] == source)
            } else {
                (source < slot).then_some(source)
            };
            let value = if let Some(prior) = prior {
                output[base + (prior - first)].clone()
            } else {
                self.chunk.columns[slot].read(&self.layout.columns()[slot].sql_type, position)?
            };
            output.push(value);
        }
        Ok(())
    }

    pub fn retain(&self, position: usize) -> Result<Vec<ScalarValue>, Error> {
        self.retain_range(position, 0..self.layout.len())
    }

    pub fn retain_range(
        &self,
        position: usize,
        slots: std::ops::Range<usize>,
    ) -> Result<Vec<ScalarValue>, Error> {
        let mut values = Vec::new();
        self.append(position, slots, &mut values)?;
        Ok(values)
    }
}

impl DataChunk {
    // Sharing an array is free. Only consumers about to charge, decode or
    // rewrite it need to identify repeated sources. Different slices of
    // the same buffer are distinct arrays and can hold different values.
    fn sources(&self) -> impl Iterator<Item = usize> + '_ {
        use std::sync::Arc;
        let mut seen = std::collections::HashMap::new();
        self.columns.iter().enumerate().map(move |(slot, column)| {
            let Vector::Array(array) = column else {
                return slot;
            };
            if self.columns.len() == 1 || Arc::strong_count(array) == 1 {
                return slot;
            }
            if self.columns.len() <= 8 {
                return self.columns[..slot]
                    .iter()
                    .position(|prior| matches!(prior, Vector::Array(a) if Arc::ptr_eq(a, array)))
                    .unwrap_or(slot);
            }
            *seen.entry(Arc::as_ptr(array).cast::<()>()).or_insert(slot)
        })
    }

    /// Turn the only logical row into broadcast columns. A binding may be
    /// replayed against many batches, so decode each distinct value once.
    pub fn broadcast(&mut self, layout: &RowLayout) -> Result<(), Error> {
        if self.logical_len() != 1 || layout.len() != self.columns.len() {
            return Err(Error::InvalidRow);
        }
        let position = self.rows.position(0, self.physical_len).ok_or(Error::InvalidRow)?;
        let shared = self.shared_slots(layout);
        for (slot, column) in layout.columns().iter().enumerate() {
            self.columns[slot] = match shared.get(slot) {
                Some(&prior) if prior != slot => self.columns[prior].clone(),
                _ => Vector::Constant(self.columns[slot].read(&column.sql_type, position)?),
            };
        }
        self.physical_len = 1;
        self.rows = RowSet::All;
        Ok(())
    }

    /// Append a one-position view, preserving repeated projections when
    /// slicing creates a new Arrow array object.
    pub fn share_position(&self, position: usize, output: &mut Vec<Vector>) -> Result<(), Error> {
        if !self.rows.contains(position, self.physical_len) {
            return Err(Error::InvalidRow);
        }
        if self.physical_len == 1 {
            output.extend_from_slice(&self.columns);
        } else {
            let base = output.len();
            for (slot, source) in self.sources().enumerate() {
                output.push(if slot == source {
                    self.columns[slot].slice(position, 1)
                } else {
                    output[base + source].clone()
                });
            }
        }
        Ok(())
    }

    pub(super) fn distinct_columns(&self) -> impl Iterator<Item = &Vector> {
        self.sources()
            .enumerate()
            .filter(|(slot, source)| slot == source)
            .map(|(slot, _)| &self.columns[slot])
    }

    pub(super) fn shared_slots(&self, layout: &RowLayout) -> Vec<usize> {
        let mut slots = Vec::new();
        let declaration = |i: usize| ArgumentType::of(&layout.columns()[i].sql_type);
        for (slot, source) in self.sources().enumerate() {
            if slot != source && declaration(source) == declaration(slot) {
                if slots.is_empty() {
                    slots.extend(0..self.columns.len());
                }
                slots[slot] = source;
            }
        }
        slots
    }

    pub fn materializer<'a>(&'a self, layout: &'a RowLayout) -> Result<RowMaterializer<'a>, Error> {
        if self.columns.len() != layout.len() {
            return Err(Error::InvalidRow);
        }
        Ok(RowMaterializer {
            chunk: self,
            layout,
            sources: self.shared_slots(layout),
        })
    }

    pub fn retained_rows<'a>(
        &'a self,
        layout: &'a RowLayout,
    ) -> impl ExactSizeIterator<Item = Result<Vec<ScalarValue>, Error>> + 'a {
        let reader = self.materializer(layout);
        self.rows
            .iter(self.physical_len)
            .map(move |position| reader.as_ref().map_err(|error| *error)?.retain(position))
    }

    /// Preserve contiguity by slicing. Sparse selections require one gather
    /// into the result buffers. Return the logical bytes rewritten here.
    pub fn compact(
        &self,
        layout: &RowLayout,
        cache: &VectorCache,
    ) -> Result<(Self, usize), BatchError> {
        self.collect_columns(layout, cache, true)
    }

    /// Copy to a different memory account. Even a contiguous slice must
    /// release the sender's buffers before the next worker request.
    pub fn copy_to(
        &self,
        layout: &RowLayout,
        cache: &VectorCache,
    ) -> Result<(Self, usize), BatchError> {
        self.collect_columns(layout, cache, false)
    }

    fn collect_columns(
        &self,
        layout: &RowLayout,
        cache: &VectorCache,
        share: bool,
    ) -> Result<(Self, usize), BatchError> {
        if layout.len() != self.columns.len() {
            return Err(Error::InvalidRow.into());
        }
        let count = self.logical_len();
        let mut columns: Vec<Vector> = Vec::new();
        let mut copied_bytes = 0usize;
        columns
            .try_reserve_exact(layout.len())
            .map_err(|_| BatchError::MemoryLimit)?;
        let sources = self.shared_slots(layout);
        for (slot, (column, vector)) in layout.columns().iter().zip(&self.columns).enumerate() {
            if let Some(&owner) = sources.get(slot).filter(|&&owner| owner != slot) {
                columns.push(columns[owner].clone());
                continue;
            }
            if !vector.matches(&column.sql_type, self.physical_len) {
                return Err(Error::TypeMismatch.into());
            }
            columns.push(match (vector, self.rows.contiguous(self.physical_len)) {
                (Vector::Constant(_), _) => vector.clone(),
                (_, Some(range)) if share => vector.slice(range.start, range.len()),
                _ => {
                    let mut output = ColumnWriter::new(&column.sql_type, count, cache)?;
                    for index in self.rows.iter(self.physical_len) {
                        output.append_from(vector, index)?;
                    }
                    copied_bytes = copied_bytes.saturating_add(output.bytes_written());
                    output.seal_written()?
                }
            });
        }
        Ok((
            Self {
                columns,
                physical_len: count,
                rows: RowSet::All,
            },
            copied_bytes,
        ))
    }
}
