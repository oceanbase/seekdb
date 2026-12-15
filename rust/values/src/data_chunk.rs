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

use crate::{Error, RowView, ScalarValue, ScalarValueView};

pub mod arrow;
mod decimal_view;
#[cfg(test)]
mod tests;
mod vector;
mod writer;

pub use decimal_view::{DecimalRef, DecimalView};
use vector::VectorRepr;
pub use vector::{I64View, NumericView, Vector};
pub use writer::{DataChunkWriter, I64Output, NumericOutput, VectorWriter};

/// Immutable data in logical row order. Columns may reference different backing
/// allocations and selections. A zero-column chunk still has a cardinality.
#[derive(Clone, Debug)]
pub struct DataChunk {
    row_count: usize,
    columns: Vec<Vector>,
}

impl DataChunk {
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
        let mut out = DataChunkWriter::new(rows.len(), width);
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
            chunk: self,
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
        let indices: Arc<[usize]> = indices.into();
        for column in &mut self.columns {
            column.select(&indices);
        }
        Ok(self)
    }

    pub fn concat(mut chunks: Vec<Self>) -> Result<Self, Error> {
        if chunks.len() == 1 {
            return Ok(chunks.pop().unwrap());
        }
        let width = chunks.first().map_or(0, Self::column_count);
        let row_count = chunks
            .iter()
            .try_fold(0usize, |n, b| n.checked_add(b.row_count))
            .ok_or(Error::InvalidRow)?;
        let Some(first) = chunks.first() else {
            return Ok(Self::empty_columns(0));
        };
        for chunk in &chunks[1..] {
            if chunk.column_count() != width {
                return Err(Error::InvalidRow);
            }
            if chunk
                .columns
                .iter()
                .zip(&first.columns)
                .any(|(a, b)| a.logical_type() != b.logical_type())
            {
                return Err(Error::TypeMismatch);
            }
        }
        let mut out = DataChunkWriter::with_types(
            row_count,
            first.columns.iter().map(|v| Some(v.logical_type())),
        );
        for (slot, column) in first.columns.iter().enumerate() {
            if let VectorRepr::Constant(value) = column.repr() {
                if chunks[1..].iter().all(|chunk| {
                    matches!(
                        chunk.columns[slot].repr(),
                        VectorRepr::Constant(other) if identical_constant(value, other)
                    )
                }) {
                    out.attach(slot, Vector::constant(value.clone(), row_count))?;
                    continue;
                }
            }
            let dst = out.column(slot)?;
            let mut offset = 0;
            for chunk in &chunks {
                let src = &chunk.columns[slot];
                for row in 0..chunk.row_count() {
                    dst.set_view(offset + row, src.get(row)?)?;
                }
                offset += chunk.row_count();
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
