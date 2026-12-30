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

use super::{columnar, ExecContext, ReadInterruption, Row};
use column_batch::DataChunk;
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

pub struct RowBatch {
    rows: Vec<Row>,
    required_rows: NonZeroUsize,
}

impl RowBatch {
    pub fn new(required_rows: NonZeroUsize) -> Self {
        Self {
            rows: Vec::new(),
            required_rows,
        }
    }

    pub fn required_rows(&self) -> NonZeroUsize {
        self.required_rows
    }
    pub fn set_required_rows(&mut self, demand: NonZeroUsize) {
        self.required_rows = demand;
    }
    pub fn rows(&self) -> &[Row] {
        &self.rows
    }
    pub fn len(&self) -> usize {
        self.rows.len()
    }
    pub fn is_empty(&self) -> bool {
        self.rows.is_empty()
    }
    pub fn take_rows(&mut self) -> Vec<Row> {
        std::mem::take(&mut self.rows)
    }
    pub fn drain(&mut self) -> std::vec::Drain<'_, Row> {
        self.rows.drain(..)
    }

    pub(super) fn clear(&mut self) {
        self.rows.clear();
    }

    pub(super) fn append(&mut self, mut rows: Vec<Row>) {
        debug_assert!(self.len() + rows.len() <= self.required_rows.get());
        if self.rows.capacity() < rows.len() && self.is_empty() {
            self.rows = rows;
        } else {
            self.rows.append(&mut rows);
        }
    }
}

#[derive(Clone, Copy)]
pub(super) struct Order {
    pub(super) operators: bool,
    consumer: bool,
    callback: bool,
    labels: bool,
}

impl Order {
    pub(super) fn bind<T, I>(root: &physical_plan::Operator<T, I>) -> Self {
        let operators = crate::operator::projection::needs_row_order(root);
        let consumer = operators || crate::operator::projection::ordered_consumer(root);
        // Text encoding resolves symbolic OIDs against the current session.
        // Deliver the row before later effects can change its search path.
        use sql_types::Oid;
        let labels = consumer && root.output.columns().iter().any(|column| matches!(
            column.sql_type.base_type().oid(),
            Oid::REGCLASS | Oid::REGPROC | Oid::REGPROCEDURE | Oid::REGTYPE | Oid::REGOPERATOR
                | Oid::REGCLASS_ARRAY | Oid::REGTYPE_ARRAY
                | Oid::REGOPER | Oid::REGCOLLATION | Oid::REGCONFIG | Oid::REGDICTIONARY
        ));
        let callback = consumer || crate::operator::projection::ordered_callback(root);
        Self { operators: operators || labels, consumer, callback, labels }
    }
}

pub struct QueryBatches<'a, E> {
    order: Order,
    layout: &'a RowLayout,
    root: Option<&'a mut ColumnPull<'a, E>>,
    chunk: DataChunk,
    control: ExecContext<'a>,
}

impl<'a, E: From<ReadInterruption> + From<physical_expr::Error>> QueryBatches<'a, E> {
    pub(super) fn new(
        layout: &'a RowLayout,
        root: &'a mut ColumnPull<'a, E>,
        control: ExecContext<'a>,
        order: Order,
    ) -> Self {
        Self {
            layout,
            root: Some(root),
            chunk: DataChunk::default(),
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

    pub fn layout(&self) -> &RowLayout {
        self.layout
    }

    /// A closed stream always yields an empty batch, even after cancellation.
    /// No partially produced rows escape on failure.
    pub fn read_into(&mut self, output: &mut RowBatch) -> Result<(), E> {
        output.clear();
        let Some(root) = &mut self.root else {
            return Ok(());
        };
        let request = if self.order.operators {
            NonZeroUsize::MIN
        } else {
            output.required_rows()
        };
        // Where diagnostics depend on row order, evaluate one row through all
        // stages before starting the next. Keep the consumer's batch size.
        let result = (|| {
            self.control.check()?;
            let mut bytes = 0usize;
            loop {
                let rows = columnar::read_rows(root, request, self.layout, &mut self.chunk)?;
                self.control.check()?;
                let Some(rows) = rows.filter(|rows| !rows.is_empty()) else {
                    return Ok(true);
                };
                if self.order.operators {
                    for row in &rows {
                        bytes = bytes.saturating_add(super::row_bytes(row));
                    }
                }
                output.append(rows);
                if !self.order.operators || self.order.labels
                    || bytes >= columnar::SCAN_BYTES
                    || output.len() == output.required_rows().get()
                {
                    return Ok(false);
                }
            }
        })();
        match result {
            Ok(false) => Ok(()),
            Ok(true) => {
                self.close();
                Ok(())
            }
            Err(error) => {
                output.clear();
                self.close();
                Err(error)
            }
        }
    }

    pub fn close(&mut self) {
        self.root = None;
    }

    /// Transfer the entire batch to a consumer that needs to keep it.
    pub fn next_batch(&mut self, max_rows: NonZeroUsize) -> Result<Option<Vec<Row>>, E> {
        let mut output = RowBatch::new(max_rows);
        self.read_into(&mut output)?;
        Ok((!output.is_empty()).then(|| output.take_rows()))
    }
}
