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

use crate::{Error, LogicalType, Value, ValueRef};

/// Logical metadata for one slot, independent of how its value is stored.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ColumnDesc {
    pub logical_type: LogicalType,
    pub nullable: bool,
}

/// Columns in the slot order expected by a bound expression or its consumer.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct RowLayout {
    columns: Vec<ColumnDesc>,
}

impl RowLayout {
    pub fn new(columns: Vec<ColumnDesc>) -> Self {
        Self { columns }
    }

    pub fn len(&self) -> usize {
        self.columns.len()
    }

    pub fn is_empty(&self) -> bool {
        self.columns.is_empty()
    }

    pub fn column(&self, slot: usize) -> Option<&ColumnDesc> {
        self.columns.get(slot)
    }
}

/// A read-only row. Borrowed values stay valid for the borrow of this row.
/// A missing slot or failed read is distinct from a SQL NULL.
pub trait Row {
    fn layout(&self) -> &RowLayout;
    fn value(&self, slot: usize) -> Result<ValueRef<'_>, Error>;

    /// Move an owned cursor row or retain a borrowing cursor's values before it advances.
    fn into_row_values(self) -> Result<Vec<Value>, Error> where Self: Sized {
        (0..self.layout().len()).map(|i| self.value(i).map(ValueRef::into_owned)).collect()
    }
}

/// Owns the values, shares the layout, and can outlive its source row or cursor.
/// Assignment coercion and nullability checks belong to the caller's write path.
#[derive(Clone)]
pub struct OwnedRow<'layout> {
    layout: &'layout RowLayout,
    values: Vec<Value>,
}

impl<'layout> OwnedRow<'layout> {
    pub fn new(layout: &'layout RowLayout, values: Vec<Value>) -> Result<Self, Error> {
        if values.len() != layout.len() {
            return Err(Error::InvalidRow);
        }
        Ok(Self { layout, values })
    }

    /// Work buffer for a row under construction, prior to write validation.
    pub fn nulls(layout: &'layout RowLayout) -> Self {
        Self {
            layout,
            values: vec![Value::Null; layout.len()],
        }
    }

    pub fn materialize(layout: &'layout RowLayout, row: &impl Row) -> Result<Self, Error> {
        let source = row.layout();
        if !std::ptr::eq(layout, source) && layout != source {
            return Err(Error::InvalidRow);
        }
        let values = (0..layout.len())
            .map(|slot| row.value(slot).map(ValueRef::into_owned))
            .collect::<Result<_, _>>()?;
        Ok(Self { layout, values })
    }

    pub fn into_values(self) -> Vec<Value> {
        self.values
    }

    pub fn values(&self) -> &[Value] {
        &self.values
    }

    pub fn set(&mut self, slot: usize, value: Value) -> Result<(), Error> {
        *self.values.get_mut(slot).ok_or(Error::MissingInput)? = value;
        Ok(())
    }
}

impl Row for OwnedRow<'_> {
    fn into_row_values(self) -> Result<Vec<Value>, Error> { Ok(self.values) }

    fn layout(&self) -> &RowLayout {
        self.layout
    }

    fn value(&self, slot: usize) -> Result<ValueRef<'_>, Error> {
        self.values
            .get(slot)
            .map(Value::as_ref)
            .ok_or(Error::MissingInput)
    }
}
