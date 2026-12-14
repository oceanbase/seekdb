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

//! SQL expression properties shared by catalog columns and the binder.

pub use crate::LogicalTypeId;
use crate::{LogicalType, TextCollation};

/// Catalog marker for opaque bytes and values without a text collation.
pub const BINARY_COLLATION: u16 = 63;
pub const BINARY_COLLATION_NAME: &str = "binary";

pub fn max_bytes_per_unit(collation: u16) -> Option<u8> {
    if collation == BINARY_COLLATION {
        Some(1)
    } else {
        Some(crate::CharacterSet::from_collation_id(collation)?.max_bytes_per_char())
    }
}

/// A catalog column or execution slot, independent of the value buffer.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ColumnDesc {
    pub logical_type: LogicalType,
    pub nullable: bool,
}

impl ColumnDesc {
    pub const fn new(logical_type: LogicalType, nullable: bool) -> Self {
        Self { logical_type, nullable }
    }

    pub const fn id(&self) -> LogicalTypeId { self.logical_type.id() }

    pub fn collation(&self) -> u16 {
        self.logical_type.collation().map_or(BINARY_COLLATION, TextCollation::catalog_id)
    }
}

/// Display information that survives column aliases. Never copied to an
/// execution slot or used to determine the storage or arithmetic range.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ColumnWidth {
    #[default]
    Default,
    Numeric { precision: i16, length: i32 },
    Length(i32),
}

impl ColumnWidth {
    pub fn declared(precision: i16, length: i32) -> Self {
        if precision >= 0 { Self::Numeric { precision, length } }
        else if length >= 0 { Self::Length(length) }
        else { Self::Default }
    }
}

/// A value's SQL type and the properties of this particular occurrence.
/// For example, 1 and 001 have the same type but different display widths.
/// Decimal precision, scale, string bounds and collation live in LogicalType.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ExpressionType {
    pub logical_type: LogicalType,
    pub nullable: bool,
    display_length: i32,
    pub display_precision: i16,
}

impl ExpressionType {
    pub fn from_column(column: &ColumnDesc, width: ColumnWidth) -> Self {
        Self::from_parts(column.logical_type.clone(), column.nullable, width)
    }
    pub fn from_parts(logical_type: LogicalType, nullable: bool, width: ColumnWidth) -> Self {
        let value = Self::new(logical_type, nullable);
        match width {
            ColumnWidth::Default => value,
            ColumnWidth::Numeric { precision, length } => value.with_display(precision, length),
            ColumnWidth::Length(length) => value.with_display(-1, length),
        }
    }
    pub fn width(&self) -> ColumnWidth {
        ColumnWidth::declared(self.display_precision, self.display_length)
    }
    pub fn into_column(self) -> ColumnDesc { ColumnDesc::new(self.logical_type, self.nullable) }

    pub fn new(logical_type: LogicalType, nullable: bool) -> Self {
        let display_precision = logical_type.integer_id().map_or(-1, integer_display_precision);
        Self {
            logical_type,
            nullable,
            display_length: i32::from(display_precision),
            display_precision,
        }
    }

    pub fn with_display(mut self, precision: i16, length: i32) -> Self {
        self.display_precision = precision;
        self.display_length = length;
        self
    }

    /// Preserve the widest display and the longest compatible string bound.
    pub fn widen_display(&mut self, other: &Self) {
        self.display_precision = self.display_precision.max(other.display_precision);
        self.display_length = self.display_length.max(other.display_length);
        if other.length() > self.length()
            && self.id() == other.id()
            && self.text_collation() == other.text_collation()
        {
            self.logical_type = other.logical_type.clone();
        }
    }

    pub fn id(&self) -> LogicalTypeId {
        self.logical_type.id()
    }

    pub fn precision(&self) -> i16 {
        self.logical_type
            .decimal_parts()
            .map_or(self.display_precision, |decimal| i16::from(decimal.0))
    }

    pub fn scale(&self) -> i16 {
        if let Some(decimal) = self.logical_type.decimal_parts() {
            i16::from(decimal.1)
        } else if self.logical_type.is_temporal() {
            i16::from(self.logical_type.fractional_seconds_precision().unwrap_or(0))
        } else if self.logical_type.is_floating() {
            self.logical_type.floating_scale().map_or(-1, i16::from)
        } else if let Some(bit) = self.logical_type.bit_width() {
            i16::from(bit)
        } else if self.logical_type.is_integer() {
            0
        } else {
            -1
        }
    }

    pub fn length(&self) -> i32 {
        let bound = self.logical_type.max_chars().or_else(|| self.logical_type.binary_width());
        bound.map_or(self.display_length, |limit| {
            i32::try_from(limit).unwrap_or(i32::MAX)
        })
    }

    pub fn length_in_characters(&self) -> bool {
        self.logical_type.max_chars().is_some()
    }

    pub fn text_collation(&self) -> Option<TextCollation> {
        if let Some(rule) = self.logical_type.collation() {
            Some(rule)
        } else if self.id() == LogicalTypeId::Json {
            Some(TextCollation::Utf8mb4Bin)
        } else {
            None
        }
    }

    pub fn collation(&self) -> u16 {
        self.text_collation()
            .map_or(BINARY_COLLATION, TextCollation::catalog_id)
    }

    pub fn integer(integer: crate::LogicalTypeId, precision: i16, nullable: bool) -> Self {
        Self::new(LogicalType::integer(integer).expect("integer declaration"), nullable).with_display(precision, i32::from(precision))
    }

    pub fn number(id: LogicalTypeId, precision: i16, scale: i16, nullable: bool) -> Option<Self> {
        use LogicalTypeId::*;
        let logical_type = match id {
            Decimal => {
                let decimal = LogicalType::decimal(precision.try_into().ok()?, scale.try_into().ok()?).ok()?;
                return Some(
                    Self::new(decimal, nullable).with_display(-1, i32::from(precision)),
                );
            }
            F32 | UnsignedF32 | F64 | UnsignedF64 => {
                LogicalType::computed_floating(id, scale.try_into().ok())?
            }
            _ => return Some(Self::integer(id.integer_id()?, precision, nullable)),
        };
        Some(Self::new(logical_type, nullable).with_display(precision, i32::from(precision)))
    }

    pub fn temporal(id: LogicalTypeId, scale: i16, nullable: bool) -> Option<Self> {
        use LogicalTypeId::*;
        let temporal = match id {
            Date => LogicalType::DATE,
            DateTime => LogicalType::datetime(scale.try_into().ok()?)?,
            Timestamp => LogicalType::timestamp(scale.try_into().ok()?)?,
            Time => LogicalType::time(scale.try_into().ok()?)?,
            Year => LogicalType::YEAR,
            _ => return None,
        };
        Some(Self::new(temporal, nullable))
    }

    pub fn string(id: LogicalTypeId, length: i32, collation: u16, nullable: bool) -> Option<Self> {
        use LogicalTypeId::*;
        let binary = collation == BINARY_COLLATION;
        let logical_type = match id {
            Char | Binary if binary => LogicalType::binary(length.try_into().ok()?),
            Varchar | Varbinary if binary => LogicalType::varbinary(length.try_into().ok()?),
            Char => LogicalType::char(length.try_into().ok()?, TextCollation::from_catalog_id(collation)?),
            Varchar => LogicalType::varchar(length.try_into().ok()?, TextCollation::from_catalog_id(collation)?),
            _ => {
                let lob = if binary { LogicalType::blob(id.blob_id()?)? }
                    else { LogicalType::text(id, TextCollation::from_catalog_id(collation)?)? };
                return Some(Self::new(lob, nullable).with_display(-1, length));
            }
        };
        Some(Self::new(logical_type, nullable))
    }

    pub fn enum_set_labels(self) -> Self {
        let Some(labels) = self.logical_type.labels() else {
            return self;
        };
        let width = |label: &std::sync::Arc<[u8]>| {
            std::str::from_utf8(label).map_or(label.len(), |text| text.chars().count())
        };
        let max_chars = match self.id() {
            LogicalTypeId::Enum => labels.iter().map(width).max().unwrap_or(0),
            LogicalTypeId::Set => {
                labels.iter().map(width).sum::<usize>() + labels.len() - 1
            }
            _ => unreachable!(),
        };
        let collation = self.logical_type.collation().expect("label collation");
        Self::new(LogicalType::varchar(max_chars.try_into().unwrap_or(u32::MAX), collation), self.nullable)
    }
}

pub fn integer_display_precision(integer: crate::LogicalTypeId) -> i16 {
    match integer {
        crate::LogicalTypeId::I8 => 4,
        crate::LogicalTypeId::I16 => 6,
        crate::LogicalTypeId::I24 => 9,
        crate::LogicalTypeId::I32 => 11,
        crate::LogicalTypeId::I64 | crate::LogicalTypeId::U64 => 20,
        crate::LogicalTypeId::U8 => 3,
        crate::LogicalTypeId::U16 => 5,
        crate::LogicalTypeId::U24 => 8,
        crate::LogicalTypeId::U32 => 10,
        _ => -1,
    }
}
