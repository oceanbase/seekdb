// Copyright (c) 2025 OceanBase.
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

//! Borrow a result until the receiver returns. Cursors may also keep
//! Arrow batches indexed by their absolute logical positions.
use column_batch::{DataChunk, Vector};
use sql_types::{RowLayout, SqlType};
use std::collections::VecDeque;
use values::{ScalarValue, ScalarValueView};

/// A result row can refer to the selected position of a live batch or to
/// an already materialized result. The receiver sees only the projection.
#[derive(Clone, Copy)]
pub struct OutputRow<'a> {
    source: Source<'a>,
    width: usize,
}

#[derive(Clone, Copy)]
enum Source<'a> {
    Materialized(&'a [ScalarValue]),
    Batch(&'a DataChunk, &'a RowLayout, usize),
}

impl<'a> OutputRow<'a> {
    pub(super) fn materialized(values: &'a [ScalarValue]) -> Self {
        Self {
            source: Source::Materialized(values),
            width: values.len(),
        }
    }

    pub(super) fn selected(
        chunk: &'a DataChunk,
        layout: &'a RowLayout,
        width: usize,
    ) -> error::Result<impl ExactSizeIterator<Item = Self> + Clone + 'a> {
        if layout.len() != chunk.columns().len() || width > layout.len() {
            return Err(sql_error::invalid_row());
        }
        Ok(chunk
            .rows()
            .iter(chunk.physical_len())
            .map(move |position| Self {
                source: Source::Batch(chunk, layout, position),
                width,
            }))
    }

    pub(super) fn prefix(self, width: usize) -> error::Result<Self> {
        if width > self.width {
            return Err(sql_error::invalid_row());
        }
        Ok(Self { width, ..self })
    }

    pub fn len(self) -> usize {
        self.width
    }
    pub fn is_empty(self) -> bool {
        self.width == 0
    }

    /// Lend one field to the encoder. Byte payloads stay in the input
    /// array. A decoded numeric need only live until this call returns.
    pub fn with_field(
        self,
        slot: usize,
        declaration: &SqlType,
        consume: impl FnOnce(ScalarValueView<'_>) -> error::Result<()>,
    ) -> error::Result<()> {
        if slot >= self.width {
            return Err(sql_error::invalid_row());
        }
        let base = declaration.base_type();
        let decoded;
        let value = match self.source {
            Source::Materialized(values) => &values[slot],
            Source::Batch(chunk, layout, position) => {
                let vector = &chunk.columns()[slot];
                let source = &layout.columns()[slot].sql_type;
                if let Vector::Constant(value) = vector {
                    value
                } else if base.is_text() || base.is_binary_string() {
                    let view = match vector
                        .bytes(source, position)
                        .map_err(physical_expr::Error::from)?
                    {
                        Some(bytes) => ScalarValueView::try_bytes(base, bytes)
                            .map_err(physical_expr::Error::from)?,
                        None => ScalarValueView::Null(base),
                    };
                    return consume(view);
                } else {
                    decoded = vector
                        .read(source, position)
                        .map_err(physical_expr::Error::from)?;
                    &decoded
                }
            }
        };
        consume(value.view(base).map_err(|_| sql_error::invalid_row())?)
    }

    pub(super) fn is_null(self, slot: usize) -> error::Result<bool> {
        if slot >= self.width {
            return Err(sql_error::invalid_row());
        }
        Ok(match self.source {
            Source::Materialized(values) => values[slot].is_null(),
            Source::Batch(chunk, _, position) => chunk.columns()[slot]
                .is_null(position)
                .map_err(physical_expr::Error::from)?,
        })
    }

    pub(super) fn value(self, slot: usize) -> error::Result<ScalarValue> {
        if slot >= self.width {
            return Err(sql_error::invalid_row());
        }
        Ok(match self.source {
            Source::Materialized(values) => values[slot].clone(),
            Source::Batch(chunk, layout, position) => chunk
                .value(layout, position, slot)
                .map_err(physical_expr::Error::from)?,
        })
    }

    /// Only consumers which outlive the callback take ownership.
    pub(super) fn retain(self) -> error::Result<Vec<ScalarValue>> {
        Ok(match self.source {
            Source::Materialized(values) => values[..self.width].to_vec(),
            Source::Batch(chunk, layout, position) => chunk
                .materializer(layout)
                .and_then(|input| input.retain_range(position, 0..self.width))
                .map_err(physical_expr::Error::from)?,
        })
    }
}

pub(super) struct Batches {
    layout: RowLayout,
    chunks: VecDeque<(usize, DataChunk)>,
    held: executor::Reservation,
    end: usize,
}

impl Batches {
    pub(super) fn new(layout: RowLayout, budget: executor::MemoryBudget) -> Self {
        Self {
            layout,
            held: budget.reserve(),
            chunks: VecDeque::new(),
            end: 0,
        }
    }

    pub(super) fn len(&self) -> usize {
        self.end
    }

    /// Already emitted rows advance the absolute position without pinning arrays.
    pub(super) fn consumed(&mut self, count: usize) -> error::Result<()> {
        self.end = self.end.checked_add(count).ok_or(executor::MemoryLimit)?;
        Ok(())
    }

    pub(super) fn append(&mut self, batch: DataChunk) -> error::Result<()> {
        if batch.columns().len() != self.layout.len() || batch.logical_len() == 0 {
            return Err(sql_error::invalid_row());
        }
        let next = self
            .end
            .checked_add(batch.logical_len())
            .ok_or(executor::MemoryLimit)?;
        self.chunks
            .try_reserve(1)
            .map_err(|_| executor::MemoryLimit)?;
        self.held
            .grow(Self::added_bytes(&batch, self.chunks.back()))?;
        self.chunks.push_back((self.end, batch));
        self.end = next;
        Ok(())
    }

    fn added_bytes(batch: &DataChunk, adjacent: Option<&(usize, DataChunk)>) -> usize {
        size_of::<(usize, DataChunk)>()
            + batch.retained_metadata_bytes(adjacent.map(|(_, batch)| batch))
    }

    pub(super) fn discard_before(&mut self, first: usize) {
        while self
            .chunks
            .front()
            .is_some_and(|(base, chunk)| *base + chunk.logical_len() <= first)
        {
            if let Some((_, batch)) = self.chunks.pop_front() {
                self.held
                    .release(Self::added_bytes(&batch, self.chunks.front()));
            }
        }
    }

    pub(super) fn at(&self, index: usize) -> error::Result<OutputRow<'_>> {
        let after = self.chunks.partition_point(|(start, _)| *start <= index);
        let (base, chunk) = self
            .chunks
            .get(after.checked_sub(1).ok_or_else(sql_error::invalid_row)?)
            .ok_or_else(sql_error::invalid_row)?;
        // The directory counts delivered rows. Only the retained batch
        // knows the physical positions selected by its producer.
        let position = chunk
            .rows()
            .position(index - base, chunk.physical_len())
            .ok_or_else(sql_error::invalid_row)?;
        Ok(OutputRow {
            source: Source::Batch(chunk, &self.layout, position),
            width: self.layout.len(),
        })
    }
}
