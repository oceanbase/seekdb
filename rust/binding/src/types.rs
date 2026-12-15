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

//! Binding rules for computed declarations. Width and nullability remain
//! properties of the source expression or output column.
use ::types::LogicalType;
pub use ::types::ColumnDesc;
use ::types::LobSize;
pub use catalog_types::{integer_display_precision, ColumnWidth};
use charset::TextCollation;

pub(crate) const NATIONAL_CHARSET: charset::CharacterSet = charset::CharacterSet::Utf8mb4;

pub(crate) fn number(base: LogicalType, precision: i16, scale: i16) -> Option<LogicalType> {
    if base.is_decimal() && scale == -1 {
        Some(LogicalType::NUMERIC)
    } else if base.is_decimal() {
        LogicalType::decimal(precision.try_into().ok()?, scale.try_into().ok()?).ok()
    } else {
        (base.is_integer() || base.is_floating()).then_some(base)
    }
}

/// String result inference decides the length class before resolving
/// collation. A missing collation requests a binary string.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum StringShape {
    Fixed,
    Varying,
    Lob(LobSize),
}

pub(crate) fn string(
    shape: StringShape,
    length: i32,
    collation: Option<TextCollation>,
) -> Option<LogicalType> {
    use StringShape::*;
    Some(match (shape, collation) {
        (Fixed, None) => return None,
        (Varying, None) => LogicalType::varbinary(length.try_into().ok()?),
        (Fixed, Some(rule)) => LogicalType::char(length.try_into().ok()?, rule),
        (Varying, Some(rule)) => LogicalType::varchar(length.try_into().ok()?, rule),
        (Lob(size), None) => LogicalType::blob(size),
        (Lob(size), Some(rule)) => LogicalType::text(size, rule),
    })
}
