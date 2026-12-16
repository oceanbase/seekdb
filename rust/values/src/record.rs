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

use crate::{Error, ScalarValue, ScalarValueView};
use types::SqlType;

#[derive(Debug)]
pub(crate) struct RecordData(Box<[ScalarValue]>);

impl RecordData {
    pub(crate) fn values(
        declaration: &SqlType,
        mut values: Vec<ScalarValue>,
    ) -> Result<Self, Error> {
        let fields = declaration.fields().ok_or(Error::TypeMismatch)?;
        if fields.len() != values.len() || !declaration.supports_value() {
            return Err(Error::TypeMismatch);
        }
        for (value, field) in values.iter_mut().zip(fields) {
            if matches!(value.view(), ScalarValueView::Null(t) if t.is_null()) {
                *value = ScalarValue::null(field.logical_type.clone());
            } else if !value.view().matches_declaration(&field.logical_type) {
                return Err(Error::TypeMismatch);
            }
        }
        Ok(Self(values.into_boxed_slice()))
    }

    pub(crate) fn view<'a>(&'a self, declaration: &'a SqlType) -> ScalarValueView<'a> {
        ScalarValueView::Record {
            declaration,
            value: RecordView(&self.0),
        }
    }

    pub(crate) fn retained_payload_bytes(&self) -> usize {
        self.0.iter().fold(size_of_val(&*self.0), |size, value| {
            size.saturating_add(value.retained_payload_bytes())
        })
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct RecordView<'a>(&'a [ScalarValue]);

impl<'a> RecordView<'a> {
    pub fn len(self) -> usize {
        self.0.len()
    }

    pub fn is_empty(self) -> bool {
        self.0.is_empty()
    }

    pub fn get(self, index: usize) -> Result<ScalarValueView<'a>, Error> {
        self.0
            .get(index)
            .map(ScalarValue::view)
            .ok_or(Error::MissingInput)
    }

    pub(crate) fn into_owned(self) -> RecordData {
        RecordData(self.0.into())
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
