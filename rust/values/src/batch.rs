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

use arrow_array::{types::ArrowPrimitiveType, Array, BinaryArray, PrimitiveArray};
use arrow_buffer::NullBuffer;

use crate::{Error, LogicalType, RowView, ScalarValueView, Temporal, ScalarValue};
use types::{LogicalTypeId, PhysicalType};

mod bytes;
use bytes::ByteKind;
mod decimal_view;
pub use decimal_view::{DecimalRef, DecimalView};
mod numeric;
use numeric::NumberArray;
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
    data: Arc<ColumnData>,
    // A slice of either the backing values or the shared selection.
    start: usize,
    len: usize,
    indices: Option<Arc<[usize]>>,
}

#[derive(Debug)]
enum ColumnData {
    Numeric(NumberArray),
    Bytes(ByteKind, BinaryArray),
    Constant(ScalarValue),
    Calendar(Box<[Option<Temporal>]>),
    Decimal(Box<[Option<crate::decimal::Decimal>]>),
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
                ColumnData::Constant(v) => match v.view() {
                    ScalarValueView::$kind { value: x, .. } => Some(NumericView::Constant(Some(x))),
                    ScalarValueView::Null(t)
                        if matches!(
                            numeric::Numbers::for_type(t),
                            Some(numeric::Numbers::$kind(_))
                        ) =>
                    {
                        Some(NumericView::Constant(None))
                    }
                    _ => None,
                },
                _ => None,
            }
        }
    };
}

impl Vector {
    fn new(data: ColumnData, len: usize, logical_type: LogicalType) -> Self {
        Self {
            logical_type,
            data: Arc::new(data),
            start: 0,
            len,
            indices: None,
        }
    }

    pub fn constant(value: ScalarValue, row_count: usize) -> Self {
        let declaration = value.to_logical_type();
        Self::new(ColumnData::Constant(value), row_count, declaration)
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

    pub fn get(&self, row: usize) -> Result<ScalarValueView<'_>, Error> {
        let i = self.index(row)?;
        Ok(match self.data.as_ref() {
            ColumnData::Numeric(array) => array.get(i, &self.logical_type),
            ColumnData::Bytes(_, a) if a.is_null(i) => ScalarValueView::Null(&self.logical_type),
            ColumnData::Bytes(_, a) => ScalarValueView::from_bytes(&self.logical_type, a.value(i)),
            ColumnData::Constant(value) => value.view(),
            ColumnData::Calendar(values) => {
                values[i].map_or(ScalarValueView::Null(&self.logical_type), |v| {
                    ScalarValueView::Temporal {
                        value: v,
                        precision: self
                            .logical_type
                            .fractional_seconds_precision()
                            .unwrap_or(0),
                    }
                })
            }
            ColumnData::Decimal(values) => {
                values[i]
                    .as_ref()
                    .map_or(ScalarValueView::Null(&self.logical_type), |v| {
                        ScalarValueView::Decimal {
                            value: DecimalRef::Scalar(v),
                            declaration: &self.logical_type,
                        }
                    })
            }
        })
    }

    pub fn read_i64(&self, row: usize) -> Result<Option<i64>, Error> {
        self.get(row)?.as_i64()
    }
    pub fn read_bytes(&self, row: usize) -> Result<Option<&[u8]>, Error> {
        self.get(row)?.as_bytes()
    }
    pub fn is_null(&self, row: usize) -> Result<bool, Error> {
        Ok(self.get(row)?.is_null())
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

    pub fn get_value(&self, row: usize) -> Result<ScalarValue, Error> {
        match self.data.as_ref() {
            ColumnData::Constant(value) => {
                self.index(row)?;
                Ok(value.clone())
            }
            ColumnData::Bytes(_, array) => {
                let index = self.index(row)?;
                if array.is_null(index) {
                    Ok(ScalarValue::null(self.logical_type.clone()))
                } else {
                    Ok(ScalarValue::retain_bytes(
                        &self.logical_type,
                        array.value(index),
                    ))
                }
            }
            _ => Ok(self.get(row)?.into_owned()),
        }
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
    pub fn column(&self, slot: usize) -> Result<&Vector, Error> {
        self.columns.get(slot).ok_or(Error::MissingInput)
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

    pub fn row(&self, row: usize) -> Result<RowView<'_>, Error> {
        if row >= self.row_count {
            return Err(Error::InvalidRow);
        }
        Ok(RowView {
            batch: self,
            row_index: row,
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

    pub fn prefix(mut self, width: usize) -> Result<Self, Error> {
        if width > self.column_count() {
            return Err(Error::MissingInput);
        }
        self.columns.truncate(width);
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
                col.start += first;
                col.len = self.row_count;
            }
            return Ok(self);
        }
        let indices: Arc<[usize]> = indices.into();
        for col in &mut self.columns {
            if matches!(&*col.data, ColumnData::Constant(_)) {
                col.start = 0;
            } else if col.indices.is_none() && col.start == 0 {
                col.indices = Some(indices.clone());
            } else {
                let composed = indices
                    .iter()
                    .map(|&i| col.index(i))
                    .collect::<Result<Vec<_>, _>>()?;
                col.indices = Some(composed.into());
                col.start = 0;
            }
            col.len = self.row_count;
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
            if let ColumnData::Constant(value) = column.data.as_ref() {
                if batches[1..].iter().all(|batch| {
                    matches!(batch.columns[slot].data.as_ref(),
                    ColumnData::Constant(other) if identical_constant(value,other))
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
