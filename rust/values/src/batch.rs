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

use arrow_array::{
    types::ArrowPrimitiveType, Array, ArrayRef, Float32Array, Float64Array, Int64Array,
    PrimitiveArray, UInt64Array,
};
use arrow_buffer::NullBuffer;

use crate::{Error, LogicalType, RowView, ScalarValue, ScalarValueView};
use types::{LogicalTypeId, PhysicalType};

mod array;
mod decimal_view;
pub use decimal_view::{DecimalRef, DecimalView};
mod writer;
pub use writer::{ColumnarBatchWriter, I64Output, NumericOutput, VectorWriter};
pub mod arrow;
#[cfg(test)]
mod tests;

/// Immutable data in logical row order. Columns may reference different backing
/// allocations and selections. A zero-column batch still has a cardinality.
#[derive(Clone, Debug)]
pub struct ColumnarBatch {
    row_count: usize,
    columns: Vec<Vector>,
}

#[derive(Clone, Debug)]
pub struct Vector {
    logical_type: LogicalType,
    row_count: usize,
    repr: VectorRepr,
}

/// Row layout is independent of SQL semantics. Selections point directly into
/// the backing array, never into a chain of other vectors.
#[derive(Clone, Debug)]
enum VectorRepr {
    Flat(ArrayRef),
    Constant(ScalarValue),
    Selected {
        array: ArrayRef,
        indices: Arc<[usize]>,
        index_offset: usize,
    },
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
    ($method:ident, $native:ty, $kind:ident, $array:ty, $allowed:expr) => {
        /// Borrow the existing buffers or a broadcast constant without gathering.
        pub fn $method(&self) -> Option<NumericView<'_, $native>> {
            if !($allowed)(self.type_id()) {
                return None;
            }
            if let VectorRepr::Constant(value) = &self.repr {
                return Some(NumericView::Constant(match value.view() {
                    ScalarValueView::$kind { value, .. } => Some(value),
                    ScalarValueView::Null(_) => None,
                    _ => return None,
                }));
            }
            Some(self.numeric_view(self.typed_array::<$array>()?))
        }
    };
}

impl Vector {
    pub fn constant(value: ScalarValue, row_count: usize) -> Self {
        Self {
            logical_type: value.to_logical_type(),
            row_count,
            repr: VectorRepr::Constant(value),
        }
    }

    fn array(&self) -> Option<&ArrayRef> {
        match &self.repr {
            VectorRepr::Flat(array) | VectorRepr::Selected { array, .. } => Some(array),
            VectorRepr::Constant(_) => None,
        }
    }

    fn typed_array<A: Array + 'static>(&self) -> Option<&A> {
        self.array()?.as_any().downcast_ref()
    }

    fn selection(&self) -> Option<&[usize]> {
        match &self.repr {
            VectorRepr::Selected {
                indices,
                index_offset,
                ..
            } => Some(&indices[*index_offset..*index_offset + self.row_count]),
            _ => None,
        }
    }

    pub fn logical_type(&self) -> &LogicalType {
        &self.logical_type
    }
    pub fn type_id(&self) -> LogicalTypeId {
        self.logical_type.id()
    }
    pub fn physical_type(&self) -> PhysicalType {
        self.logical_type.physical_type()
    }
    pub fn row_count(&self) -> usize {
        self.row_count
    }
    pub fn is_empty(&self) -> bool {
        self.row_count == 0
    }

    fn index(&self, row_index: usize) -> Result<usize, Error> {
        if row_index >= self.row_count {
            return Err(Error::InvalidRow);
        }
        Ok(self
            .selection()
            .map_or(row_index, |indices| indices[row_index]))
    }

    pub fn get(&self, row_index: usize) -> Result<ScalarValueView<'_>, Error> {
        let index = self.index(row_index)?;
        match &self.repr {
            VectorRepr::Constant(value) => Ok(value.view()),
            VectorRepr::Flat(array) | VectorRepr::Selected { array, .. } => {
                array::read(array, &self.logical_type, index)
            }
        }
    }

    pub fn read_i64(&self, row_index: usize) -> Result<Option<i64>, Error> {
        let index = self.index(row_index)?;
        if !self.type_id().is_signed_integer() {
            return Err(Error::TypeMismatch);
        }
        if let VectorRepr::Constant(value) = &self.repr {
            return value.as_i64();
        }
        let array = self
            .typed_array::<Int64Array>()
            .ok_or(Error::TypeMismatch)?;
        Ok(array.is_valid(index).then(|| array.value(index)))
    }
    pub fn read_bytes(&self, row_index: usize) -> Result<Option<&[u8]>, Error> {
        self.get(row_index)?.as_bytes()
    }
    pub fn is_null(&self, row_index: usize) -> Result<bool, Error> {
        let index = self.index(row_index)?;
        Ok(match &self.repr {
            VectorRepr::Constant(value) => value.view().is_null(),
            VectorRepr::Flat(array) | VectorRepr::Selected { array, .. } => array.is_null(index),
        })
    }

    fn numeric_view<'a, T: ArrowPrimitiveType>(
        &'a self,
        array: &'a PrimitiveArray<T>,
    ) -> NumericView<'a, T::Native> {
        match self.selection() {
            None => NumericView::Dense {
                values: array.values(),
                validity: array.nulls().cloned(),
            },
            Some(indices) => NumericView::Indexed {
                values: array.values(),
                validity: array.nulls(),
                indices,
            },
        }
    }

    numeric_reader!(
        i64_view,
        i64,
        Signed,
        Int64Array,
        LogicalTypeId::is_signed_integer
    );
    numeric_reader!(
        u64_view,
        u64,
        Unsigned,
        UInt64Array,
        LogicalTypeId::is_unsigned_integer
    );
    numeric_reader!(f32_view, f32, Float32, Float32Array, |id| matches!(
        id,
        LogicalTypeId::F32 | LogicalTypeId::UnsignedF32
    ));
    numeric_reader!(f64_view, f64, Float64, Float64Array, |id| matches!(
        id,
        LogicalTypeId::F64 | LogicalTypeId::UnsignedF64
    ));

    pub fn get_value(&self, row_index: usize) -> Result<ScalarValue, Error> {
        if let VectorRepr::Constant(value) = &self.repr {
            self.index(row_index)?;
            return Ok(value.clone());
        }
        let view = self.get(row_index)?;
        Ok(match view {
            ScalarValueView::Text { bytes, .. }
            | ScalarValueView::Binary { bytes, .. }
            | ScalarValueView::Json(bytes)
            | ScalarValueView::Geometry(bytes) => {
                ScalarValue::retain_bytes(&self.logical_type, bytes)
            }
            _ => view.into_owned(),
        })
    }

    fn slice(&mut self, offset: usize, row_count: usize) -> Result<(), Error> {
        if offset
            .checked_add(row_count)
            .is_none_or(|end| end > self.row_count)
        {
            return Err(Error::InvalidRow);
        }
        match &mut self.repr {
            VectorRepr::Constant(_) => {}
            VectorRepr::Flat(array) => *array = array.slice(offset, row_count),
            VectorRepr::Selected {
                index_offset,
                indices,
                ..
            } => {
                let start = index_offset.checked_add(offset).ok_or(Error::InvalidRow)?;
                if start
                    .checked_add(row_count)
                    .is_none_or(|end| end > indices.len())
                {
                    return Err(Error::InvalidRow);
                }
                *index_offset = start;
            }
        }
        self.row_count = row_count;
        Ok(())
    }
}

impl ColumnarBatch {
    pub fn empty_columns(row_count: usize) -> Self {
        Self {
            row_count,
            columns: Vec::new(),
        }
    }

    pub fn row_count(&self) -> usize {
        self.row_count
    }
    pub fn column_count(&self) -> usize {
        self.columns.len()
    }
    pub fn column(&self, column_index: usize) -> Result<&Vector, Error> {
        self.columns.get(column_index).ok_or(Error::MissingInput)
    }

    pub fn from_rows(rows: Vec<Vec<ScalarValue>>) -> Result<Self, Error> {
        let width = rows.first().map_or(0, Vec::len);
        let mut out = ColumnarBatchWriter::new(rows.len(), width);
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

    pub fn row(&self, row_index: usize) -> Result<RowView<'_>, Error> {
        if row_index >= self.row_count {
            return Err(Error::InvalidRow);
        }
        Ok(RowView {
            batch: self,
            row_index,
        })
    }

    pub fn into_rows(self) -> Vec<Vec<ScalarValue>> {
        (0..self.row_count)
            .map(|row| {
                self.row(row)
                    .and_then(RowView::to_owned_row)
                    .expect("validated batch dimensions")
                    .into_values()
            })
            .collect()
    }

    pub fn prefix(mut self, column_count: usize) -> Result<Self, Error> {
        if column_count > self.column_count() {
            return Err(Error::MissingInput);
        }
        self.columns.truncate(column_count);
        Ok(self)
    }

    /// Select logical rows, including reordered or repeated positions. Each
    /// reader keeps its backing allocation alive after the input is dropped.
    pub fn select(mut self, indices: Vec<usize>) -> Result<Self, Error> {
        if indices.iter().any(|&i| i >= self.row_count) {
            return Err(Error::InvalidRow);
        }
        self.row_count = indices.len();
        let first = indices.first().copied().unwrap_or(0);
        let contiguous = first
            .checked_add(indices.len())
            .is_some_and(|end| indices.iter().copied().eq(first..end));
        if contiguous {
            for col in &mut self.columns {
                col.slice(first, self.row_count)?;
            }
            return Ok(self);
        }
        // All flat columns share the checked indices. For a selection of a
        // selection, both source ranges are already bounded by construction.
        let indices: Arc<[usize]> = indices.into();
        for column in &mut self.columns {
            if let Some(array) = column.array() {
                let physical = match column.selection() {
                    None => indices.clone(),
                    Some(previous) => indices.iter().map(|&i| previous[i]).collect(),
                };
                column.repr = VectorRepr::Selected {
                    array: array.clone(),
                    indices: physical,
                    index_offset: 0,
                };
            }
            column.row_count = self.row_count;
        }
        Ok(self)
    }

    pub fn concat(mut batches: Vec<Self>) -> Result<Self, Error> {
        if batches.len() == 1 {
            return Ok(batches.pop().unwrap());
        }
        let width = batches.first().map_or(0, Self::column_count);
        let row_count = batches
            .iter()
            .try_fold(0usize, |n, b| n.checked_add(b.row_count))
            .ok_or(Error::InvalidRow)?;
        let Some(first) = batches.first() else {
            return Ok(Self::empty_columns(0));
        };
        for batch in &batches[1..] {
            if batch.column_count() != width {
                return Err(Error::InvalidRow);
            }
            if batch
                .columns
                .iter()
                .zip(&first.columns)
                .any(|(a, b)| a.logical_type() != b.logical_type())
            {
                return Err(Error::TypeMismatch);
            }
        }
        let mut out = ColumnarBatchWriter::with_types(
            row_count,
            first.columns.iter().map(|v| Some(v.logical_type())),
        );
        for (slot, column) in first.columns.iter().enumerate() {
            if let VectorRepr::Constant(value) = &column.repr {
                if batches[1..].iter().all(|batch| {
                    matches!(&batch.columns[slot].repr,
                    VectorRepr::Constant(other) if identical_constant(value,other))
                }) {
                    out.attach(slot, Vector::constant(value.clone(), row_count))?;
                    continue;
                }
            }
            let dst = out.column(slot)?;
            let mut offset = 0;
            for batch in &batches {
                let src = &batch.columns[slot];
                for row in 0..batch.row_count() {
                    dst.set_view(offset + row, src.get(row)?)?;
                }
                offset += batch.row_count();
            }
        }
        out.finish()
    }
}

// SQL equality would collapse distinct payloads such as -0.0 and +0.0.
fn identical_constant(left: &ScalarValue, right: &ScalarValue) -> bool {
    match (left.view(), right.view()) {
        (ScalarValueView::Float32 { value: x, .. }, ScalarValueView::Float32 { value: y, .. }) => {
            x.to_bits() == y.to_bits()
        }
        (ScalarValueView::Float64 { value: x, .. }, ScalarValueView::Float64 { value: y, .. }) => {
            x.to_bits() == y.to_bits()
        }
        _ => left == right,
    }
}
