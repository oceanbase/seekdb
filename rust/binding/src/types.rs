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
pub use ::types::{ColumnDesc, LogicalTypeId};
pub use catalog_metadata::{integer_display_precision, ColumnWidth};
use charset::TextCollation;

pub(crate) const NATIONAL_CHARSET: charset::CharacterSet = charset::CharacterSet::Utf8mb4;

/// String conversion of JSON yields UTF-8. Raw byte strings have no collation.
pub(crate) fn string_collation(declaration: &LogicalType) -> Option<TextCollation> {
    if declaration.id() == LogicalTypeId::Json {
        Some(TextCollation::DEFAULT)
    } else {
        declaration.collation()
    }
}

pub(crate) fn number(id: LogicalTypeId, precision: i16, scale: i16) -> Option<LogicalType> {
    use LogicalTypeId::*;
    match id {
        Decimal => LogicalType::decimal(precision.try_into().ok()?, scale.try_into().ok()?).ok(),
        F32 | UnsignedF32 | F64 | UnsignedF64 => {
            LogicalType::computed_floating(id, scale.try_into().ok())
        }
        _ => LogicalType::integer(id),
    }
}

pub(crate) fn temporal(id: LogicalTypeId, scale: i16) -> Option<LogicalType> {
    use LogicalTypeId::*;
    let temporal = match id {
        Date => LogicalType::DATE,
        DateTime => LogicalType::datetime(scale.try_into().ok()?)?,
        Timestamp => LogicalType::timestamp(scale.try_into().ok()?)?,
        Time => LogicalType::time(scale.try_into().ok()?)?,
        Year => LogicalType::YEAR,
        _ => return None,
    };
    Some(temporal)
}

pub(crate) fn string(
    id: LogicalTypeId,
    length: i32,
    collation: Option<TextCollation>,
) -> Option<LogicalType> {
    use LogicalTypeId::*;
    let binary = collation.is_none();
    let logical_type = match id {
        Char | Binary if binary => LogicalType::binary(length.try_into().ok()?),
        Varchar | Varbinary if binary => LogicalType::varbinary(length.try_into().ok()?),
        Char => LogicalType::char(length.try_into().ok()?, collation?),
        Varchar => LogicalType::varchar(length.try_into().ok()?, collation?),
        _ => {
            if binary {
                LogicalType::blob(id.blob_id()?)?
            } else {
                LogicalType::text(id, collation?)?
            }
        }
    };
    Some(logical_type)
}

pub(crate) fn label_string(declaration: &LogicalType) -> Option<LogicalType> {
    let labels = declaration.labels()?;
    let rule = declaration.collation()?;
    let mut width = 0usize;
    for (index, label) in labels.iter().enumerate() {
        let count = rule.charset().char_count(label).ok()?;
        width = match declaration.id() {
            LogicalTypeId::Enum => width.max(count),
            LogicalTypeId::Set => width.checked_add(usize::from(index > 0))?.checked_add(count)?,
            _ => return None,
        };
    }
    Some(LogicalType::varchar(width.try_into().ok()?, rule))
}
