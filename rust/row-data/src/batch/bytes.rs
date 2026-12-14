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

//! One offsets buffer, one data buffer and optional validity. The column tag
//! determines how to expose a slice to SQL, independently of its byte layout.

use crate::{Value, ValueRef};
use arrow_array::{builder::BinaryBuilder, Array, BinaryArray};
use sql_types::{LogicalType, LogicalTypeId, PhysicalType, TextType};

#[derive(Clone, Copy, Debug)]
pub(super) enum ByteKind {
    Binary,
    Text(TextType),
    Json,
    Geometry,
}

impl ByteKind {
    fn for_type(declaration: &LogicalType) -> Option<Self> {
        if declaration.physical_type() != PhysicalType::Bytes {
            return None;
        }
        Some(match declaration.id() {
            LogicalTypeId::Json => Self::Json,
            LogicalTypeId::Geometry => Self::Geometry,
            _ => declaration.text_type().map_or(Self::Binary, Self::Text),
        })
    }

    pub(super) fn start(
        declaration: Option<&LogicalType>,
        value: &Value,
        nulls: usize,
        capacity: usize,
    ) -> Option<(Self, BinaryBuilder)> {
        let kind = Self::for_type(declaration?)?;
        let mut data = BinaryBuilder::with_capacity(capacity, 0);
        data.append_nulls(nulls);
        kind.push(&mut data, value).then_some((kind, data))
    }

    pub(super) fn push(self, data: &mut BinaryBuilder, value: &Value) -> bool {
        let bytes = match (self, value) {
            (_, Value::Null) => {
                data.append_null();
                return true;
            }
            (Self::Binary, Value::Binary(bytes))
            | (Self::Json, Value::Json(bytes))
            | (Self::Geometry, Value::Geometry(bytes)) => bytes,
            (Self::Text(text), Value::Text(bytes, actual))
                if text == *actual && std::str::from_utf8(bytes).is_ok() =>
            {
                bytes
            }
            _ => return false,
        };
        // A larger column remains representable as separate scalar values.
        if bytes.len() > i32::MAX as usize - data.values_slice().len() {
            return false;
        }
        data.append_value(bytes);
        true
    }

    pub(super) fn get(self, data: &BinaryArray, row: usize) -> ValueRef<'_> {
        if data.is_null(row) {
            return ValueRef::Null;
        }
        let bytes = data.value(row);
        match self {
            Self::Binary => ValueRef::Binary(bytes),
            Self::Text(text) => ValueRef::Text(bytes, text),
            Self::Json => ValueRef::Json(bytes),
            Self::Geometry => ValueRef::Geometry(bytes),
        }
    }
}
