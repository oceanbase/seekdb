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

use super::{ExecContext, Pull, ReadInterruption, Row};
use sql_types::RowLayout;
use std::num::NonZeroUsize;

pub struct RowBatch {
    rows: Vec<Row>,
    required_rows: NonZeroUsize,
}

impl RowBatch {
    pub fn new(required_rows: NonZeroUsize) -> Self {
        Self { rows: Vec::new(), required_rows }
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

    fn accept(&mut self, mut rows: Vec<Row>) {
        debug_assert!(self.is_empty());
        debug_assert!(rows.len() <= self.required_rows.get());
        if self.rows.capacity() < rows.len() {
            self.rows = rows;
        } else {
            self.rows.append(&mut rows);
        }
    }
}

pub struct QueryBatches<'a, E> {
    pub(super) layout: &'a RowLayout,
    pub(super) root: Option<&'a mut Pull<'a, E>>,
    pub(super) control: ExecContext<'a>,
}

impl<E: From<ReadInterruption>> QueryBatches<'_, E> {
    pub fn layout(&self) -> &RowLayout {
        self.layout
    }

    /// A closed stream always yields an empty batch, even after cancellation.
    /// No partially produced rows escape on failure.
    pub fn read_into(&mut self, output: &mut RowBatch) -> Result<(), E> {
        output.rows.clear();
        let Some(root) = &mut self.root else {
            return Ok(());
        };
        let result = (|| {
            self.control.check()?;
            let rows = root(output.required_rows())?;
            self.control.check()?;
            Ok(rows)
        })();
        match result {
            Ok(Some(rows)) if !rows.is_empty() => output.accept(rows),
            Ok(_) => self.close(),
            Err(error) => {
                self.close();
                return Err(error);
            }
        }
        Ok(())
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
