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

//! Borrowed row changes and their before-images.

use std::ops::Deref;

/// The payload of a row version.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RowData<T> {
    /// A complete row.
    Value(T),
    /// Assigned columns. Omitted columns inherit from earlier visible versions.
    Delta(T),
    /// A deletion with optional lossless storage rowkey bytes.
    Delete(Option<T>),
}

impl<T> RowData<T> {
    pub fn map<U>(self, f: impl FnOnce(T) -> U) -> RowData<U> {
        match self {
            Self::Value(value) => RowData::Value(f(value)),
            Self::Delta(value) => RowData::Delta(f(value)),
            Self::Delete(row_key) => RowData::Delete(row_key.map(f)),
        }
    }

    pub fn value(self) -> Option<T> {
        match self {
            Self::Value(value) => Some(value),
            Self::Delta(_) | Self::Delete(_) => None,
        }
    }

    pub fn is_present(&self) -> bool {
        !matches!(self, Self::Delete(_))
    }

    pub fn payload(self) -> Option<T> {
        match self {
            Self::Value(value) | Self::Delta(value) => Some(value),
            Self::Delete(row_key) => row_key,
        }
    }
}

impl<T: Deref> RowData<T> {
    pub fn as_deref(&self) -> RowData<&T::Target> {
        match self {
            Self::Value(value) => RowData::Value(value),
            Self::Delta(value) => RowData::Delta(value),
            Self::Delete(row_key) => RowData::Delete(row_key.as_deref()),
        }
    }
}

/// Typed DML asserts whether the key existed before the mutation. A
/// before-image uses the caller's row encoding.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Dml<T> {
    Insert,
    Update {
        before: T,
    },
    /// A column-ID delta paired with a complete column-ID row before the update.
    UpdateColumns {
        before: T,
    },
    Delete {
        before: T,
    },
}

impl<T> Dml<T> {
    pub fn map<U>(self, f: impl FnOnce(T) -> U) -> Dml<U> {
        match self {
            Self::Insert => Dml::Insert,
            Self::Update { before } => Dml::Update { before: f(before) },
            Self::UpdateColumns { before } => Dml::UpdateColumns { before: f(before) },
            Self::Delete { before } => Dml::Delete { before: f(before) },
        }
    }
}

#[derive(Clone, Copy, Debug)]
pub struct Mutation<'a> {
    /// The ordered key used for comparison and conflict detection.
    key: &'a [u8],
    data: RowData<&'a [u8]>,
    dml: Option<Dml<&'a [u8]>>,
}

impl<'a> Mutation<'a> {
    /// Reconstruct a row change from a persisted image, checking the DML shape.
    pub fn from_parts(
        key: &'a [u8],
        data: RowData<&'a [u8]>,
        dml: Option<Dml<&'a [u8]>>,
    ) -> Option<Self> {
        let row = Self { key, data, dml };
        row.is_valid().then_some(row)
    }

    pub fn is_valid(&self) -> bool {
        match (self.dml, self.data) {
            (None, RowData::Value(_) | RowData::Delete(_))
            | (Some(Dml::Insert | Dml::Update { .. }), RowData::Value(_))
            | (Some(Dml::Delete { .. }), RowData::Delete(_)) => true,
            (Some(Dml::Update { before }), RowData::Delta(delta)) => {
                crate::valid_delta(delta) && crate::valid_update(before, delta)
            }
            (Some(Dml::UpdateColumns { before }), RowData::Value(delta)) => {
                crate::valid_update(before, delta)
            }
            _ => false,
        }
    }

    pub fn data(&self) -> RowData<&'a [u8]> {
        self.data
    }

    pub fn dml(&self) -> Option<Dml<&'a [u8]>> {
        self.dml
    }

    pub fn key(&self) -> &'a [u8] {
        self.key
    }

    /// Inserts must check the physical base as well as resident versions.
    pub fn is_insert(&self) -> bool {
        matches!(self.dml, Some(Dml::Insert))
    }

    pub fn full_value(&self) -> Option<&'a [u8]> {
        self.data.value()
    }

    pub fn insert(key: &'a [u8], value: &'a [u8]) -> Self {
        Self {
            dml: Some(Dml::Insert),
            ..Self::put(key, value)
        }
    }

    pub fn update(key: &'a [u8], value: &'a [u8], before: &'a [u8]) -> Self {
        Self {
            dml: Some(Dml::Update { before }),
            ..Self::put(key, value)
        }
    }

    /// Update only the encoded columns in `delta`. The complete `before` image
    /// makes the update independently replayable after its base is flushed.
    pub fn update_columns(key: &'a [u8], delta: &'a [u8], before: &'a [u8]) -> Self {
        Self {
            dml: Some(Dml::UpdateColumns { before }),
            ..Self::put(key, delta)
        }
    }

    /// Update the assigned columns. The storage reader supplies inherited
    /// columns from earlier visible versions. The before image is for CDC.
    pub fn patch_columns(key: &'a [u8], delta: &'a [u8], before: &'a [u8]) -> Self {
        Self {
            key,
            data: RowData::Delta(delta),
            dml: Some(Dml::Update { before }),
        }
    }

    pub fn delete_row(key: &'a [u8], row_key: Option<&'a [u8]>, before: &'a [u8]) -> Self {
        Self {
            key,
            data: RowData::Delete(row_key),
            dml: Some(Dml::Delete { before }),
        }
    }

    pub fn put(key: &'a [u8], value: &'a [u8]) -> Self {
        Self {
            key,
            data: RowData::Value(value),
            dml: None,
        }
    }

    /// Delete an ordered byte key whose storage rowkey is the same byte string.
    pub fn delete_storage_key(key: &'a [u8]) -> Self {
        Self {
            key,
            data: RowData::Delete(Some(key)),
            dml: None,
        }
    }

    pub fn delete(key: &'a [u8]) -> Self {
        Self {
            key,
            data: RowData::Delete(None),
            dml: None,
        }
    }
}
