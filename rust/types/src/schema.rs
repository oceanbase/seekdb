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

use crate::{LogicalType, ValueKind};

/// A catalog column or execution slot, independent of the value buffer.
#[derive(Clone, Debug, Eq, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct ColumnDesc {
    pub logical_type: LogicalType,
    pub nullable: bool,
}

impl ColumnDesc {
    pub const fn new(logical_type: LogicalType, nullable: bool) -> Self {
        Self {
            logical_type,
            nullable,
        }
    }

    pub fn value_kind(&self) -> ValueKind {
        self.logical_type.value_kind()
    }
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

    pub fn columns(&self) -> &[ColumnDesc] {
        &self.columns
    }

    pub fn heap_bytes(&self) -> usize {
        self.columns.capacity() * size_of::<ColumnDesc>()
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
