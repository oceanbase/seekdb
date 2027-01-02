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

use crate::{Error, ScalarValue, ScalarValueView};

use sql_types::{RowLayout, SqlType};

/// A JSONB document and, for a dynamic lookup, the JSONPath column.
/// Bind slots once and lend their binary images only for the current row.
#[derive(Clone, Copy)]
pub struct JsonFields<T> {
    pub document: T,
    pub path: Option<T>,
}

/// The decoded and borrowed views are mutually exclusive. A consumer
/// can decline the borrowed view to request decoding of this same row.
pub enum BatchRow<'a> {
    Decoded(&'a mut [ScalarValue]),
    Json(JsonFields<&'a [u8]>),
}

/// A read-only row. Borrowed values stay valid for the borrow of this row.
/// A missing slot or failed read is distinct from a SQL NULL.
pub trait RowAccess {
    fn column_count(&self) -> usize;
    fn value<'a>(
        &'a self,
        slot: usize,
        declaration: &'a SqlType,
    ) -> Result<ScalarValueView<'a>, Error>;

    /// Move an owned cursor row or retain a borrowing cursor's values before it advances.
    fn into_row_values(self, layout: &RowLayout) -> Result<Vec<ScalarValue>, Error>
    where
        Self: Sized,
    {
        if self.column_count() != layout.len() {
            return Err(Error::InvalidRow);
        }
        layout
            .columns()
            .iter()
            .enumerate()
            .map(|(slot, column)| {
                self.value(slot, &column.sql_type)
                    .map(ScalarValueView::into_owned)
            })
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
        for (value, column) in values.iter().zip(layout.columns()) {
            value.validate_type(&column.sql_type)?;
        }
        Ok(Self::from_values(values))
    }

    /// Take ownership of layout-ordered payloads validated by the caller.
    pub fn from_values(values: Vec<ScalarValue>) -> Self {
        Self { values }
    }

    /// Work buffer for a row under construction, prior to write validation.
    pub fn nulls(layout: &RowLayout) -> Self {
        Self {
            values: vec![ScalarValue::NULL; layout.len()],
        }
    }

    pub fn materialize(layout: &RowLayout, row: &impl RowAccess) -> Result<Self, Error> {
        if row.column_count() != layout.len() {
            return Err(Error::InvalidRow);
        }
        let values = layout
            .columns()
            .iter()
            .enumerate()
            .map(|(slot, column)| {
                row.value(slot, &column.sql_type)
                    .map(ScalarValueView::into_owned)
            })
            .collect::<Result<_, _>>()?;
        Self::new(layout, values)
    }

    pub fn into_values(self) -> Vec<ScalarValue> {
        self.values
    }

    pub fn values(&self) -> &[ScalarValue] {
        &self.values
    }

    /// Validate and replace a slot using the table's declaration.
    pub fn set_with_layout(
        &mut self,
        layout: &RowLayout,
        slot: usize,
        value: ScalarValue,
    ) -> Result<(), Error> {
        let cell = self.values.get_mut(slot).ok_or(Error::MissingInput)?;
        let target = &layout.column(slot).ok_or(Error::MissingInput)?.sql_type;
        value.validate_type(target)?;
        *cell = value;
        Ok(())
    }
}

impl RowAccess for Row {
    fn into_row_values(self, layout: &RowLayout) -> Result<Vec<ScalarValue>, Error> {
        if self.column_count() != layout.len() {
            return Err(Error::InvalidRow);
        }
        Ok(self.values)
    }

    fn column_count(&self) -> usize {
        self.values.len()
    }

    fn value<'a>(
        &'a self,
        slot: usize,
        declaration: &'a SqlType,
    ) -> Result<ScalarValueView<'a>, Error> {
        self.values
            .get(slot)
            .ok_or(Error::MissingInput)
            .and_then(|value| value.view(declaration))
    }
}
