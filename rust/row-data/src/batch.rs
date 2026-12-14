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

use std::sync::Arc;

use arrow_array::{types::ArrowPrimitiveType, Array, BinaryArray, PrimitiveArray, StringArray};
use arrow_buffer::NullBuffer;

use crate::{Error, Value, ValueRef};

mod decimal;
pub use decimal::{DecimalRef, DecimalView};
mod numeric;
use numeric::NumberArray;
mod writer;
pub use writer::{BatchWriter, ColumnWriter, I64Output, NumericOutput};
pub mod arrow;
#[cfg(test)]
mod tests;

/// Immutable data in logical row order. Columns may reference different backing
/// allocations and selections. A zero-column batch still has a cardinality.
#[derive(Clone, Debug)]
pub struct Batch {
    rows: usize,
    columns: Vec<ColumnReader>,
}

#[derive(Clone, Debug)]
pub struct ColumnReader {
    data: Arc<ColumnData>,
    // A slice of either the backing values or the shared selection.
    start: usize,
    len: usize,
    indices: Option<Arc<[usize]>>,
}

#[derive(Debug)]
enum ColumnData {
    Numeric(NumberArray),
    Binary(BinaryArray),
    Utf8(StringArray, sql_types::CharacterType),
    Constant(Value),
    Values(Box<[Value]>),
}

pub type I64View<'a> = NumericView<'a, i64>;

pub enum NumericView<'a, T> {
    Dense {
        values: &'a [T],
        validity: Option<NullBuffer>,
    },
    Indexed {
        values: &'a [T],
        validity: Option<&'a NullBuffer>,
        indices: &'a [usize],
    },
    Constant(Option<T>),
}

macro_rules! numeric_reader {
    ($method:ident, $native:ty, $kind:ident) => {
        /// Borrow the existing buffers or a broadcast constant without gathering.
        pub fn $method(&self) -> Option<NumericView<'_, $native>> {
            match self.data.as_ref() {
                ColumnData::Numeric(NumberArray::$kind(a)) => Some(self.numeric_view(a)),
                ColumnData::Constant(Value::$kind(x)) => Some(NumericView::Constant(Some(*x))),
                ColumnData::Constant(Value::Null) => Some(NumericView::Constant(None)),
                _ => None,
            }
        }
    };
}

impl ColumnReader {
    fn new(data: ColumnData, len: usize) -> Self {
        Self {
            data: Arc::new(data),
            start: 0,
            len,
            indices: None,
        }
    }

    pub fn constant(value: Value, rows: usize) -> Self {
        Self::new(ColumnData::Constant(value), rows)
    }

    pub fn len(&self) -> usize {
        self.len
    }
    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    fn index(&self, row: usize) -> Result<usize, Error> {
        if row >= self.len {
            return Err(Error::InvalidRow);
        }
        let i = self.start + row;
        Ok(self.indices.as_ref().map_or(i, |indices| indices[i]))
    }

    pub fn get(&self, row: usize) -> Result<ValueRef<'_>, Error> {
        let i = self.index(row)?;
        Ok(match self.data.as_ref() {
            ColumnData::Numeric(array) => array.get(i),
            ColumnData::Binary(a) if a.is_valid(i) => ValueRef::Binary(a.value(i)),
            ColumnData::Utf8(a, c) if a.is_valid(i) => {
                ValueRef::Text(a.value(i).as_bytes(), c.text)
            }
            ColumnData::Binary(_) | ColumnData::Utf8(..) => ValueRef::Null,
            ColumnData::Constant(value) => value.as_ref(),
            ColumnData::Values(values) => values[i].as_ref(),
        })
    }

    pub fn read_i64(&self, row: usize) -> Result<Option<i64>, Error> {
        match self.get(row)? {
            ValueRef::Signed(x) => Ok(Some(x)),
            ValueRef::Null => Ok(None),
            _ => Err(Error::TypeMismatch),
        }
    }

    fn numeric_view<'a, T: ArrowPrimitiveType>(
        &'a self,
        array: &'a PrimitiveArray<T>,
    ) -> NumericView<'a, T::Native> {
        let range = self.start..self.start + self.len;
        match &self.indices {
            None => NumericView::Dense {
                values: &array.values()[range],
                validity: array.nulls().map(|n| n.slice(self.start, self.len)),
            },
            Some(index) => NumericView::Indexed {
                values: array.values(),
                validity: array.nulls(),
                indices: &index[range],
            },
        }
    }

    numeric_reader!(i64_view, i64, Signed);
    numeric_reader!(u64_view, u64, Unsigned);
    numeric_reader!(f32_view, f32, Float32);
    numeric_reader!(f64_view, f64, Float64);

    pub fn get_owned(&self, row: usize) -> Result<Value, Error> {
        match self.data.as_ref() {
            ColumnData::Values(values) => Ok(values[self.index(row)?].clone()),
            ColumnData::Constant(value) => {
                self.index(row)?;
                Ok(value.clone())
            }
            _ => Ok(self.get(row)?.into_owned()),
        }
    }
}

impl Batch {
    pub fn empty_columns(rows: usize) -> Self {
        Self {
            rows,
            columns: Vec::new(),
        }
    }

    pub fn row_count(&self) -> usize {
        self.rows
    }
    pub fn width(&self) -> usize {
        self.columns.len()
    }
    pub fn column(&self, slot: usize) -> Result<&ColumnReader, Error> {
        self.columns.get(slot).ok_or(Error::MissingInput)
    }

    pub fn from_rows(rows: Vec<Vec<Value>>) -> Result<Self, Error> {
        let width = rows.first().map_or(0, Vec::len);
        let mut out = BatchWriter::new(rows.len(), width);
        for (i, row) in rows.into_iter().enumerate() {
            if row.len() != width {
                return Err(Error::InvalidRow);
            }
            for (slot, value) in row.into_iter().enumerate() {
                out.column(slot)?.set(i, value)?;
            }
        }
        out.finish()
    }

    pub fn row(&self, row: usize) -> Result<Vec<Value>, Error> {
        if row >= self.rows {
            return Err(Error::InvalidRow);
        }
        self.columns.iter().map(|col| col.get_owned(row)).collect()
    }

    pub fn into_rows(self) -> Vec<Vec<Value>> {
        (0..self.rows)
            .map(|row| self.row(row).expect("validated batch dimensions"))
            .collect()
    }

    pub fn prefix(mut self, width: usize) -> Result<Self, Error> {
        if width > self.width() {
            return Err(Error::MissingInput);
        }
        self.columns.truncate(width);
        Ok(self)
    }

    /// Select logical rows, including reordered or repeated positions. Each
    /// reader keeps its backing allocation alive after the input is dropped.
    pub fn select(mut self, indices: Vec<usize>) -> Result<Self, Error> {
        if indices.iter().any(|&i| i >= self.rows) {
            return Err(Error::InvalidRow);
        }
        self.rows = indices.len();
        let first = indices.first().copied().unwrap_or(0);
        let contiguous = first
            .checked_add(indices.len())
            .is_some_and(|end| indices.iter().copied().eq(first..end));
        if contiguous {
            for col in &mut self.columns {
                col.start += first;
                col.len = self.rows;
            }
            return Ok(self);
        }
        let indices: Arc<[usize]> = indices.into();
        for col in &mut self.columns {
            if col.indices.is_none() && col.start == 0 {
                col.indices = Some(indices.clone());
            } else {
                let composed = indices
                    .iter()
                    .map(|&i| col.index(i))
                    .collect::<Result<Vec<_>, _>>()?;
                col.indices = Some(composed.into());
                col.start = 0;
            }
            col.len = self.rows;
        }
        Ok(self)
    }

    pub fn concat(mut batches: Vec<Self>) -> Result<Self, Error> {
        if batches.len() == 1 {
            return Ok(batches.pop().unwrap());
        }
        let width = batches.first().map_or(0, Self::width);
        let rows = batches
            .iter()
            .try_fold(0usize, |n, b| n.checked_add(b.rows))
            .ok_or(Error::InvalidRow)?;
        let mut out = BatchWriter::new(rows, width);
        let mut offset = 0;
        for batch in batches {
            if batch.width() != width {
                return Err(Error::InvalidRow);
            }
            for (slot, col) in batch.columns.iter().enumerate() {
                let dst = out.column(slot)?;
                for i in 0..batch.rows {
                    dst.set(offset + i, col.get_owned(i)?)?;
                }
            }
            offset += batch.rows;
        }
        out.finish()
    }
}
