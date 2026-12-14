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

use crate::ScalarValueView;
use arrow_array::builder::BinaryBuilder;
use charset::TextCollation;
use types::{LogicalType, LogicalTypeId, PhysicalType};

#[derive(Clone, Copy, Debug)]
pub(super) enum ByteKind {
    Binary,
    Text(TextCollation),
    Json,
    Geometry,
}

impl ByteKind {
    pub(super) fn for_type(declaration: &LogicalType) -> Option<Self> {
        if declaration.physical_type() != PhysicalType::Bytes {
            return None;
        }
        Some(match declaration.id() {
            LogicalTypeId::Json => Self::Json,
            LogicalTypeId::Geometry => Self::Geometry,
            _ => declaration
                .text_collation()
                .map_or(Self::Binary, Self::Text),
        })
    }

    pub(super) fn push(self, data: &mut BinaryBuilder, value: ScalarValueView<'_>) -> bool {
        let bytes = match (self, value) {
            (_, ScalarValueView::Null(_)) => {
                data.append_null();
                return true;
            }
            (Self::Binary, ScalarValueView::Binary { bytes, .. })
            | (Self::Json, ScalarValueView::Json(bytes))
            | (Self::Geometry, ScalarValueView::Geometry(bytes)) => bytes,
            (
                Self::Text(text),
                ScalarValueView::Text {
                    bytes,
                    collation: actual,
                    ..
                },
            ) if text == actual && std::str::from_utf8(bytes).is_ok() => bytes,
            _ => return false,
        };
        // Reject overflow before BinaryBuilder updates its i32 offsets.
        if bytes.len() > i32::MAX as usize - data.values_slice().len() {
            return false;
        }
        data.append_value(bytes);
        true
    }
}
