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

//! The consumer owns the demand and the buffer. A large demand does not
//! reserve memory until rows arrive, including for a point lookup that misses.

use super::{columnar, ExecContext, ReadInterruption};
use column_batch::{DataChunk, VectorCache};
use physical_expr::Error;
use sql_types::RowLayout;
use std::num::NonZeroUsize;

#[derive(Clone, Copy, PartialEq, Eq)]
pub(in crate::operator) enum PullResult {
    Data,
    End,
}

pub(in crate::operator) type ColumnPull<'a, E> =
    dyn FnMut(NonZeroUsize, &mut DataChunk) -> Result<PullResult, E> + 'a;

pub(in crate::operator) type ColumnRun<'a, E> =
    dyn FnMut(&mut ColumnPull<'_, E>) -> Result<(), E> + 'a;

#[derive(Clone, Copy)]
pub(super) struct Order {
    pub(super) operators: bool,
    consumer: bool,
    callback: bool,
    pub(super) labels: bool,
    stream_first: bool,
}

fn symbolic(oid: sql_types::Oid) -> bool {
    use sql_types::Oid;
    matches!(
        oid,
        Oid::REGCLASS
            | Oid::REGPROC
            | Oid::REGPROCEDURE
            | Oid::REGTYPE
            | Oid::REGOPERATOR
            | Oid::REGCLASS_ARRAY
            | Oid::REGTYPE_ARRAY
            | Oid::REGOPER
            | Oid::REGCOLLATION
            | Oid::REGCONFIG
            | Oid::REGDICTIONARY
    )
}

// A NULL needs no catalog lookup. Preserve the original batch boundary
// until a row actually depends on the current namespace.
fn needs_display(layout: &RowLayout, row: &DataChunk) -> Result<bool, Error> {
    let Some(index) = row.rows().iter(row.physical_len()).next() else {
        return Ok(false);
    };
    for (column, value) in layout.columns().iter().zip(row.columns()) {
        if symbolic(column.sql_type.base_type().oid()) && !value.is_null(index)? {
            return Ok(true);
        }
    }
    Ok(false)
}

impl Order {
    pub(super) fn bind<T, I>(root: &physical_plan::Operator<T, I>) -> Self {
        let operators = crate::operator::order::needs_row_order(root);
        let consumer = operators || crate::operator::order::ordered_consumer(root);
        // Text encoding resolves symbolic OIDs against the current session.
        // Deliver the row before later effects can change its search path.
        let labels = consumer
            && root
                .output
                .columns()
                .iter()
                .any(|column| symbolic(column.sql_type.base_type().oid()));
        let callback = consumer || crate::operator::order::ordered_callback(root);
        Self {
            operators: operators || labels,
            consumer,
            callback,
            labels,
            stream_first: crate::operator::order::stream_first(root),
        }
    }
}

pub struct QueryBatches<'a, E> {
    order: Order,
    layout: &'a RowLayout,
    root: Option<&'a mut ColumnPull<'a, E>>,
    cache: &'a VectorCache,
    pending: Option<Box<DataChunk>>,
    control: ExecContext<'a>,
}

impl<'a, E: From<ReadInterruption> + From<physical_expr::Error>> QueryBatches<'a, E> {
    pub(super) fn new(
        layout: &'a RowLayout,
        root: &'a mut ColumnPull<'a, E>,
        control: ExecContext<'a>,
        order: Order,
        cache: &'a VectorCache,
    ) -> Self {
        Self {
            layout,
            root: Some(root),
            cache,
            pending: None,
            control,
            order,
        }
    }

    /// A consumer that performs effects between rows must finish the current
    /// row before advancing an ordered source.
    pub fn requires_row_order(&self) -> bool {
        self.order.consumer
    }

    pub fn requires_ordered_callback(&self) -> bool {
        self.order.callback
    }

    /// Initial demand for a live result stream. Subsequent pulls use its normal limit.
    pub fn initial_demand(&self, limit: NonZeroUsize) -> NonZeroUsize {
        if self.order.stream_first {
            NonZeroUsize::MIN
        } else {
            limit
        }
    }

    pub fn layout(&self) -> &RowLayout {
        self.layout
    }

    /// A closed stream always yields an empty batch, even after cancellation.
    /// No partially produced rows escape on failure.
    pub fn next(&mut self, max: NonZeroUsize, output: &mut DataChunk) -> Result<bool, E> {
        output.clear();
        let Some(root) = &mut self.root else {
            return Ok(false);
        };
        let result = (|| {
            self.control.check()?;
            let produced = if self.order.operators
                && !self.order.labels
                && (max.get() > 1 || self.pending.is_some())
            {
                collect_ordered(
                    self.layout,
                    self.cache,
                    self.control.memory_budget_bytes(),
                    max,
                    false,
                    &mut self.pending,
                    output,
                    |chunk| root(NonZeroUsize::MIN, chunk),
                )?
            } else {
                let request = if self.order.operators {
                    NonZeroUsize::MIN
                } else {
                    max
                };
                root(request, output)? == PullResult::Data
            };
            self.control.check()?;
            Ok(produced)
        })();
        if !matches!(result, Ok(true)) {
            output.clear();
            self.close();
        }
        result
    }

    pub fn close(&mut self) {
        self.root = None;
        self.pending = None;
    }
}

/// Preserve effect order while returning a bounded chunk to the consumer.
/// A wide row that would overfill the prefix is delivered exactly once.
pub(super) fn collect_ordered<E: From<Error>>(
    layout: &RowLayout,
    cache: &VectorCache,
    bytes_limit: usize,
    max: NonZeroUsize,
    labels: bool,
    pending: &mut Option<Box<DataChunk>>,
    output: &mut DataChunk,
    mut pull: impl FnMut(&mut DataChunk) -> Result<PullResult, E>,
) -> Result<bool, E> {
    if let Some(row) = pending.take() {
        *output = *row;
        return Ok(true);
    }
    let mut chunk = DataChunk::default();
    if pull(&mut chunk)? == PullResult::End {
        return Ok(false);
    }
    // A retained row can already be a complete byte-limited
    // batch. Forward it without creating another payload.
    let target = columnar::SCAN_BYTES.min(bytes_limit / 4).max(1);
    let bytes = chunk.buffer_bytes();
    let capacity = max
        .get()
        .min(column_batch::MAX_ROWS)
        .min((target / bytes.max(1)).max(1));
    if capacity == 1 || labels && needs_display(layout, &chunk)? {
        *output = if matches!(chunk.rows(), column_batch::RowSet::All) {
            chunk
        } else {
            chunk.compact(layout, cache).map_err(Error::from)?
        };

        return Ok(true);
    }
    let mut columns = column_batch::RowCollector::new(layout, cache, capacity);
    for offset in 0..capacity {
        if offset != 0 && pull(&mut chunk)? == PullResult::End {
            break;
        }
        if offset != 0 && columns.append_bytes(&chunk) >= target {
            let row = if matches!(chunk.rows(), column_batch::RowSet::All) {
                chunk
            } else {
                chunk.compact(layout, cache).map_err(Error::from)?
            };
            *pending = Some(Box::new(row));
            break;
        }
        let display = labels && offset != 0 && needs_display(layout, &chunk)?;
        let (next, bytes) = columns.append(&chunk).map_err(Error::from)?;
        chunk.clear();
        columns = next;
        if display || bytes >= target {
            break;
        }
    }

    columns.finish(output).map_err(Error::from)?;
    Ok(true)
}
