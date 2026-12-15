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

//! A present record borrows one set of scalar fields or a row in child
//! vectors. The parent's NULL bit is checked before exposing this view.

use crate::{DataChunk, Error, ScalarValue, ScalarValueView};
use arrow_buffer::NullBuffer;
use types::{LogicalType, PhysicalType};

#[derive(Debug)]
pub(crate) enum RecordData {
    Values(Box<[ScalarValue]>),
    Columns {
        fields: DataChunk,
        validity: Option<NullBuffer>,
    },
}

impl RecordData {
    pub(crate) fn values(t: &LogicalType, mut values: Vec<ScalarValue>) -> Result<Self, Error> {
        let fields = t.fields().ok_or(Error::TypeMismatch)?;
        if fields.len() != values.len() || t.physical_type() != Some(PhysicalType::Struct) {
            return Err(Error::TypeMismatch);
        }
        for (v, field) in values.iter_mut().zip(fields) {
            if matches!(v.view(), ScalarValueView::Null(t) if t.is_null()) {
                *v = ScalarValue::null(field.logical_type.clone());
            } else if !v.view().matches_declaration(&field.logical_type) {
                return Err(Error::TypeMismatch);
            }
        }
        Ok(Self::Values(values.into_boxed_slice()))
    }

    pub(crate) fn columns(
        t: &LogicalType,
        fields: DataChunk,
        validity: Option<NullBuffer>,
    ) -> Result<Self, Error> {
        let expected = t.fields().ok_or(Error::TypeMismatch)?;
        if expected.len() != fields.column_count()
            || t.physical_type() != Some(PhysicalType::Struct)
        {
            return Err(Error::TypeMismatch);
        }
        if validity
            .as_ref()
            .is_some_and(|v| v.len() != fields.row_count())
        {
            return Err(Error::InvalidRow);
        }
        for (i, field) in expected.iter().enumerate() {
            if fields.column(i)?.logical_type() != &field.logical_type {
                return Err(Error::TypeMismatch);
            }
        }
        Ok(Self::Columns { fields, validity })
    }

    pub(crate) fn is_null(&self, row: usize) -> bool {
        matches!(self, Self::Columns { validity: Some(v), .. } if v.is_null(row))
    }

    pub(crate) fn view<'a>(
        &'a self,
        declaration: &'a LogicalType,
        row: usize,
    ) -> ScalarValueView<'a> {
        if self.is_null(row) {
            ScalarValueView::Null(declaration)
        } else {
            ScalarValueView::Record {
                declaration,
                value: RecordView { data: self, row },
            }
        }
    }

    pub(crate) fn retained_payload_bytes(&self) -> usize {
        let Self::Values(values) = self else { return 0 };
        values.iter().fold(size_of_val(&**values), |size, value| {
            size.saturating_add(value.retained_payload_bytes())
        })
    }
}

#[derive(Clone, Copy, Debug)]
pub struct RecordView<'a> {
    data: &'a RecordData,
    row: usize,
}

impl<'a> RecordView<'a> {
    pub fn len(self) -> usize {
        match self.data {
            RecordData::Values(values) => values.len(),
            RecordData::Columns { fields, .. } => fields.column_count(),
        }
    }

    pub fn is_empty(self) -> bool {
        self.len() == 0
    }

    pub fn get(self, index: usize) -> Result<ScalarValueView<'a>, Error> {
        match self.data {
            RecordData::Values(values) => values
                .get(index)
                .map(ScalarValue::view)
                .ok_or(Error::MissingInput),
            RecordData::Columns { fields, .. } => fields.column(index)?.get(self.row),
        }
    }

    pub(crate) fn into_owned(self) -> RecordData {
        match self.data {
            RecordData::Values(values) => RecordData::Values(values.clone()),
            RecordData::Columns { fields, .. } => {
                let row = fields
                    .row(self.row)
                    .and_then(|r| r.to_owned_row())
                    .expect("validated record row");
                RecordData::Values(row.into_values().into_boxed_slice())
            }
        }
    }
}

impl PartialEq for RecordView<'_> {
    fn eq(&self, other: &Self) -> bool {
        self.len() == other.len() && (0..self.len()).all(|i| self.get(i) == other.get(i))
    }
}

impl<'a> ScalarValueView<'a> {
    /// Field positions are bound once against the record declaration.
    /// A NULL parent hides even a physically present child.
    pub fn field(self, index: usize) -> Result<Self, Error> {
        match self {
            Self::Record { value, .. } => value.get(index),
            Self::Null(t) => {
                let fields = t.fields().ok_or(Error::TypeMismatch)?;
                let field = fields.get(index).ok_or(Error::MissingInput)?;
                Ok(Self::Null(&field.logical_type))
            }
            _ => Err(Error::TypeMismatch),
        }
    }
}

#[cfg(test)]
mod tests;
