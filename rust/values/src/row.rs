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

use crate::{Error, ScalarValueView, ScalarValue};

use types::RowLayout;

/// A read-only row. Borrowed values stay valid for the borrow of this row.
/// A missing slot or failed read is distinct from a SQL NULL.
pub trait RowAccess {
    fn column_count(&self) -> usize;
    fn value(&self, slot: usize) -> Result<ScalarValueView<'_>, Error>;

    /// Move an owned cursor row or retain a borrowing cursor's values before it advances.
    fn into_row_values(self) -> Result<Vec<ScalarValue>, Error>
    where
        Self: Sized,
    {
        (0..self.column_count())
            .map(|i| self.value(i).map(ScalarValueView::into_owned))
            .collect()
    }
}

/// Owns the values and can outlive its source row, layout or cursor.
/// Assignment coercion and nullability checks belong to the caller's write path.
#[derive(Clone, Debug, PartialEq)]
pub struct Row {
    values: Vec<ScalarValue>,
}

impl Row {
    pub fn new(layout: &RowLayout, values: Vec<ScalarValue>) -> Result<Self, Error> {
        if values.len() != layout.len() {
            return Err(Error::InvalidRow);
        }
        let values = values
            .into_iter()
            .zip(layout.columns())
            .map(|(value, column)| value.with_type(&column.logical_type))
            .collect::<Result<_, _>>()?;
        Ok(Self { values })
    }

    /// Work buffer for a row under construction, prior to write validation.
    pub fn nulls(layout: &RowLayout) -> Self {
        Self {
            values: layout
                .columns()
                .iter()
                .map(|c| ScalarValue::null(c.logical_type.clone()))
                .collect(),
        }
    }

    pub fn materialize(layout: &RowLayout, row: &impl RowAccess) -> Result<Self, Error> {
        if row.column_count() != layout.len() {
            return Err(Error::InvalidRow);
        }
        let values = (0..layout.len())
            .map(|slot| row.value(slot).map(ScalarValueView::into_owned))
            .collect::<Result<_, _>>()?;
        Self::new(layout, values)
    }

    pub fn into_values(self) -> Vec<ScalarValue> {
        self.values
    }

    pub fn values(&self) -> &[ScalarValue] {
        &self.values
    }

    /// Borrow the table declaration during writes. A stale layout must not
    /// silently change the type of an existing slot.
    pub fn set_with_layout(
        &mut self,
        layout: &RowLayout,
        slot: usize,
        value: ScalarValue,
    ) -> Result<(), Error> {
        let cell = self.values.get_mut(slot).ok_or(Error::MissingInput)?;
        let target = &layout.column(slot).ok_or(Error::MissingInput)?.logical_type;
        if !cell.view().matches_declaration(target) {
            return Err(Error::TypeMismatch);
        }
        *cell = value.with_type(target)?;
        Ok(())
    }

    pub fn set(&mut self, slot: usize, value: ScalarValue) -> Result<(), Error> {
        let cell = self.values.get_mut(slot).ok_or(Error::MissingInput)?;
        *cell = value.with_type(&cell.to_logical_type())?;
        Ok(())
    }
}

impl RowAccess for Row {
    fn into_row_values(self) -> Result<Vec<ScalarValue>, Error> {
        Ok(self.values)
    }

    fn column_count(&self) -> usize {
        self.values.len()
    }

    fn value(&self, slot: usize) -> Result<ScalarValueView<'_>, Error> {
        self.values
            .get(slot)
            .map(ScalarValue::view)
            .ok_or(Error::MissingInput)
    }
}

/// An index in a live chunk. Each vector resolves its own selection.
#[derive(Clone, Copy, Debug)]
pub struct RowView<'a> {
    pub(crate) chunk: &'a crate::DataChunk,
    pub(crate) row_index: usize,
}

impl<'a> RowView<'a> {
    pub fn column_count(self) -> usize {
        self.chunk.column_count()
    }
    pub fn value(self, column_index: usize) -> Result<ScalarValueView<'a>, Error> {
        self.chunk.column(column_index)?.get(self.row_index)
    }
    pub fn to_owned_row(self) -> Result<Row, Error> {
        let mut values = Vec::with_capacity(self.column_count());
        for index in 0..self.column_count() {
            values.push(self.chunk.column(index)?.get_value(self.row_index)?);
        }
        Ok(Row { values })
    }
}

impl RowAccess for RowView<'_> {
    fn column_count(&self) -> usize {
        self.chunk.column_count()
    }
    fn value(&self, column_index: usize) -> Result<ScalarValueView<'_>, Error> {
        (*self).value(column_index)
    }
}
