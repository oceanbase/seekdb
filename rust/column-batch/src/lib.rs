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
pub use view::{RowMaterializer, VectorRef};

pub use arrow_array::ArrayRef;
pub use cache::{
    BufferWriter, CacheStats, CapacityReservation, IdleCache, MemoryAccount, VectorCache,
    DEFAULT_IDLE_BYTES,
};
pub use column::{arrow_data_type, has_raw_bytes, ColumnWriter, Content};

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

    /// Borrow a byte payload for this operation. The caller supplies the
    /// source SQL declaration, including its character set.
    pub fn bytes(&self, declaration: &SqlType, index: usize) -> Result<Option<&[u8]>, Error> {
        match self {
            Self::Array(array) => column::bytes(array.as_ref(), declaration, index),
            Self::Constant(value) => value.as_bytes(),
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

    pub fn iter(&self, physical_len: usize) -> impl ExactSizeIterator<Item = usize> + Clone + '_ {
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
    physical_len: usize,
    columns: Vec<Vector>,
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
        Ok(())
    }

    /// A FIFO retains a projected literal once for a run of shared owners.
    /// Pass the previous batch on append and the next on removal. A batch
    /// that can be released independently must account for its own values.
    pub fn retained_metadata_bytes(&self, adjacent: Option<&Self>) -> usize {
        let mut bytes = self.columns.capacity().saturating_mul(size_of::<Vector>());
        for (slot, column) in self.columns.iter().enumerate() {
            let Vector::Constant(value) = column else {
                continue;
            };
            let size = value.retained_payload_bytes();
            if size == 0 {
                continue;
            }
            let shared = |other: &Vector| {
                matches!(other,
                Vector::Constant(prior) if value.shares_payload(prior))
            };
            if !self.columns[..slot].iter().any(shared)
                && !adjacent.is_some_and(|batch| batch.columns.iter().any(shared))
            {
                bytes = bytes.saturating_add(size);
            }
        }
        bytes
    }

    /// Arrow buffers already have a reservation. A local cache also
    /// needs their visible size to decide whether an entry fits.
    pub fn array_bytes(&self) -> usize {
        self.distinct_columns()
            .filter(|column| matches!(column, Vector::Array(_)))
            .fold(0usize, |bytes, column| {
                bytes.saturating_add(column.buffer_bytes())
            })
    }

    /// Physical payload for this batch. Repeated projection slots
    /// referencing the same array contribute just once.
    pub fn buffer_bytes(&self) -> usize {
        self.distinct_columns().fold(0usize, |bytes, column| {
            bytes.saturating_add(column.buffer_bytes())
        })
    }

    pub fn clear(&mut self) {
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
    pub fn value(
        &self,
        layout: &RowLayout,
        position: usize,
        slot: usize,
    ) -> Result<ScalarValue, Error> {
        if !self.rows.contains(position, self.physical_len) {
            return Err(Error::InvalidRow);
        }
        let field = layout.column(slot).ok_or(Error::MissingInput)?;
        self.columns
            .get(slot)
            .ok_or(Error::MissingInput)?
            .read(&field.sql_type, position)
    }
}
