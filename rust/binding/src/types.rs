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
pub use catalog_metadata::{ColumnWidth, integer_display_precision};
pub use charset::compat::{BINARY_COLLATION, BINARY_COLLATION_NAME, max_bytes_per_unit};
pub use ::types::{ColumnDesc, LogicalTypeId};
use ::types::LogicalType;
use charset::TextCollation;

pub(crate) fn collation_id(declaration: &LogicalType) -> u16 {
    if declaration.id() == LogicalTypeId::Json {
        TextCollation::Utf8mb4Bin.catalog_id()
    } else {
        declaration
            .collation()
            .map_or(BINARY_COLLATION, TextCollation::catalog_id)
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

pub(crate) fn string(id: LogicalTypeId, length: i32, collation: u16) -> Option<LogicalType> {
    use LogicalTypeId::*;
    let binary = collation == BINARY_COLLATION;
    let logical_type = match id {
        Char | Binary if binary => LogicalType::binary(length.try_into().ok()?),
        Varchar | Varbinary if binary => LogicalType::varbinary(length.try_into().ok()?),
        Char => LogicalType::char(
            length.try_into().ok()?,
            TextCollation::from_catalog_id(collation)?,
        ),
        Varchar => LogicalType::varchar(
            length.try_into().ok()?,
            TextCollation::from_catalog_id(collation)?,
        ),
        _ => {
            if binary {
                LogicalType::blob(id.blob_id()?)?
            } else {
                LogicalType::text(id, TextCollation::from_catalog_id(collation)?)?
            }
        }
    };
    Some(logical_type)
}

pub(crate) fn label_string(declaration: &LogicalType) -> Option<LogicalType> {
    let labels = declaration.labels()?;
    let width = |label: &std::sync::Arc<[u8]>| {
        std::str::from_utf8(label).map_or(label.len(), |text| text.chars().count())
    };
    let max_chars = match declaration.id() {
        LogicalTypeId::Enum => labels.iter().map(width).max().unwrap_or(0),
        LogicalTypeId::Set => labels.iter().map(width).sum::<usize>() + labels.len() - 1,
        _ => unreachable!(),
    };
    let collation = declaration.collation().expect("label collation");
    Some(LogicalType::varchar(
        max_chars.try_into().unwrap_or(u32::MAX),
        collation,
    ))
}
