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

//! Arrow storage for operator output. SQL declarations belong to the caller.

mod cache;
mod collect;
mod column;
mod view;

pub use collect::RowCollector;
pub use view::VectorRef;

pub use arrow_array::ArrayRef;
pub use cache::{
    BufferWriter, CacheStats, CapacityReservation, IdleCache, MemoryAccount, VectorCache,
    DEFAULT_IDLE_BYTES,
};
pub use column::{arrow_data_type, ColumnWriter, Content};

use arrow_array::Array;
use arrow_buffer::ScalarBuffer;
use arrow_schema::DataType;
use sql_types::{RowLayout, SqlType};
use std::ops::Range;
use values::{Error, ScalarValue};

pub const MAX_ROWS: usize = 1024;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BatchError {
    Value(Error),
    CapacityOverflow,
    MemoryLimit,
    Closed,
}

impl From<Error> for BatchError {
    fn from(error: Error) -> Self {
        Self::Value(error)
    }
}

#[derive(Clone)]
pub enum Vector {
    Array(ArrayRef),
    Constant(ScalarValue),
}

impl Vector {
    fn matches(&self, declaration: &SqlType, physical_len: usize) -> bool {
        match self {
            Self::Array(array) => {
                array.len() == physical_len && arrow_data_type(declaration) == array.data_type()
            }
            Self::Constant(value) => value.validate_type(declaration).is_ok(),
        }
    }

    pub fn is_null(&self, physical_index: usize) -> Result<bool, Error> {
        match self {
            Self::Array(array) if physical_index < array.len() => {
                Ok(array.data_type() == &DataType::Null || array.is_null(physical_index))
            }
            Self::Array(_) => Err(Error::MissingInput),
            Self::Constant(value) => Ok(value.is_null()),
        }
    }

    pub fn read(&self, declaration: &SqlType, physical_index: usize) -> Result<ScalarValue, Error> {
        match self {
            Self::Array(array) => column::read(array.as_ref(), declaration, physical_index),
            Self::Constant(value) => Ok(value.clone()),
        }
    }

    /// Visible buffer sizes for deciding whether to keep a shared result.
    /// Custom Arrow owners can report zero capacity. The actual reservation
    /// always belongs to the owner and is independent of this estimate.
    pub fn buffer_bytes(&self) -> usize {
        match self {
            Self::Constant(value) => value.retained_payload_bytes(),
            Self::Array(array) => array
                .to_data()
                .get_slice_memory_size()
                .unwrap_or(usize::MAX),
        }
    }

    pub fn slice(&self, offset: usize, len: usize) -> Self {
        match self {
            Self::Array(array) => Self::Array(array.slice(offset, len)),
            Self::Constant(value) => Self::Constant(value.clone()),
        }
    }
}

#[derive(Clone, Default)]
pub enum RowSet {
    #[default]
    All,
    Range(Range<usize>),
    Selection(ScalarBuffer<u32>),
}

impl RowSet {
    pub fn len(&self, physical_len: usize) -> usize {
        match self {
            Self::All => physical_len,
            Self::Range(range) => range.len(),
            Self::Selection(indices) => indices.len(),
        }
    }

    pub fn iter(&self, physical_len: usize) -> impl ExactSizeIterator<Item = usize> + '_ {
        let start = match self {
            Self::Range(range) => range.start,
            _ => 0,
        };
        (0..self.len(physical_len)).map(move |index| match self {
            Self::Selection(indices) => indices[index] as usize,
            _ => start + index,
        })
    }
}

#[derive(Default)]
pub struct DataChunk {
    copied_bytes: usize,
    physical_len: usize,
    columns: Vec<Vector>,
    // Indices only. Never retain a plan declaration or an extra array here.
    aliases: Vec<usize>,
    rows: RowSet,
}

impl DataChunk {
    pub fn replace(
        &mut self,
        layout: &RowLayout,
        physical_len: usize,
        columns: impl IntoIterator<Item = Vector>,
        rows: RowSet,
    ) -> Result<(), Error> {
        self.clear();
        self.columns.extend(columns);
        let valid = physical_len <= MAX_ROWS
            && layout.columns().len() == self.columns.len()
            && Self::valid_rows(&rows, physical_len)
            && layout
                .columns()
                .iter()
                .zip(&self.columns)
                .all(|(column, vector)| vector.matches(&column.sql_type, physical_len));
        if !valid {
            self.clear();
            return Err(Error::InvalidRow);
        }
        self.physical_len = physical_len;
        self.rows = rows;
        self.find_aliases();
        Ok(())
    }

    fn find_aliases(&mut self) {
        use std::sync::Arc;
        if self.columns.len() <= 1 {
            return;
        }
        let mut seen = std::collections::HashMap::new();
        for (slot, vector) in self.columns.iter().enumerate() {
            let Vector::Array(array) = vector else {
                continue;
            };
            if Arc::strong_count(array) < 2 {
                continue;
            }
            let owner = *seen.entry(Arc::as_ptr(array).cast::<()>()).or_insert(slot);
            if owner != slot {
                if self.aliases.is_empty() {
                    self.aliases.extend(0..self.columns.len());
                }
                self.aliases[slot] = owner;
            }
        }
    }

    /// Additional storage held when a consumer queues this chunk. The
    /// vector cache already accounts for Arrow data and selection buffers.
    pub fn retained_metadata_bytes(&self) -> usize {
        let slots = self
            .columns
            .capacity()
            .saturating_mul(size_of::<Vector>())
            .saturating_add(self.aliases.capacity().saturating_mul(size_of::<usize>()));
        self.columns
            .iter()
            .fold(slots, |bytes, vector| match vector {
                Vector::Constant(value) => bytes.saturating_add(value.retained_payload_bytes()),
                Vector::Array(_) => bytes,
            })
    }

    /// Physical payload for this batch. Repeated projection slots
    /// referencing the same array contribute just once.
    pub fn buffer_bytes(&self) -> usize {
        self.columns
            .iter()
            .enumerate()
            .fold(0usize, |bytes, (slot, column)| {
                if self.aliases.get(slot).is_some_and(|owner| *owner != slot) {
                    bytes
                } else {
                    bytes.saturating_add(column.buffer_bytes())
                }
            })
    }

    /// Consume the logical bytes copied to make this delivery dense.
    /// Slices and forwarded aliases contribute no additional bytes.
    pub fn take_copied_bytes(&mut self) -> usize {
        std::mem::take(&mut self.copied_bytes)
    }

    pub fn clear(&mut self) {
        self.copied_bytes = 0;
        self.aliases.clear();
        self.columns.clear();
        self.rows = RowSet::All;
        self.physical_len = 0;
    }

    pub fn select(&mut self, rows: RowSet) -> Result<(), Error> {
        if !Self::valid_rows(&rows, self.physical_len)
            || !rows
                .iter(self.physical_len)
                .all(|index| self.rows.contains(index, self.physical_len))
        {
            return Err(Error::InvalidRow);
        }
        self.rows = rows;
        Ok(())
    }

    fn valid_rows(rows: &RowSet, physical_len: usize) -> bool {
        match rows {
            RowSet::All => true,
            RowSet::Range(range) => range.start <= range.end && range.end <= physical_len,
            RowSet::Selection(indices) => {
                indices
                    .last()
                    .is_none_or(|last| (*last as usize) < physical_len)
                    && indices.windows(2).all(|pair| pair[0] < pair[1])
            }
        }
    }

    pub fn physical_len(&self) -> usize {
        self.physical_len
    }

    pub fn logical_len(&self) -> usize {
        self.rows.len(self.physical_len)
    }

    pub fn rows(&self) -> &RowSet {
        &self.rows
    }

    pub fn columns(&self) -> &[Vector] {
        &self.columns
    }

    /// Read a requested field using its source declaration, even when a
    /// comparison uses a different (e.g. anonymous record) descriptor.
    pub fn value(&self, layout: &RowLayout, position: usize, slot: usize) -> Result<ScalarValue, Error> {
        if !self.rows.contains(position, self.physical_len) {
            return Err(Error::InvalidRow);
        }
        let field = layout.column(slot).ok_or(Error::MissingInput)?;
        self.columns.get(slot).ok_or(Error::MissingInput)?.read(&field.sql_type, position)
    }

    pub fn row(
        &self,
        layout: &RowLayout,
        index: usize,
        output: &mut Vec<ScalarValue>,
    ) -> Result<(), Error> {
        if !self.rows.contains(index, self.physical_len)
            || layout.columns().len() != self.columns.len()
        {
            return Err(Error::InvalidRow);
        }
        output.clear();
        output.reserve_exact(self.columns.len());
        for (slot, (column, vector)) in layout.columns().iter().zip(&self.columns).enumerate() {
            let value = match self.alias(layout, slot) {
                Some(owner) => output[owner].clone(),
                None => vector.read(&column.sql_type, index)?,
            };
            output.push(value);
        }
        Ok(())
    }
}
