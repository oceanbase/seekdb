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

//! Column layout and display widths shared by the catalog and binder.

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
        Self {
            logical_type,
            nullable,
        }
    }

    pub const fn id(&self) -> LogicalTypeId {
        self.logical_type.id()
    }

    pub fn collation(&self) -> u16 {
        self.logical_type
            .collation()
            .map_or(BINARY_COLLATION, TextCollation::catalog_id)
    }
}

/// Display information that survives column aliases. Never copied to an
/// execution slot or used to determine the storage or arithmetic range.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ColumnWidth {
    #[default]
    Default,
    Numeric {
        precision: i16,
        length: i32,
    },
    Length(i32),
}

impl ColumnWidth {
    pub fn declared(precision: i16, length: i32) -> Self {
        if precision >= 0 {
            Self::Numeric { precision, length }
        } else if length >= 0 {
            Self::Length(length)
        } else {
            Self::Default
        }
    }
}

impl ColumnWidth {
    pub fn precision(self, declaration: &LogicalType) -> i16 {
        if let Some(precision) = declaration.decimal_precision() {
            return i16::from(precision);
        }
        match self {
            Self::Numeric { precision, .. } => precision,
            Self::Default => integer_display_precision(declaration.id()),
            Self::Length(_) => -1,
        }
    }

    pub fn length(self, declaration: &LogicalType) -> i32 {
        if let Some(limit) = declaration
            .max_chars()
            .or_else(|| declaration.binary_width())
        {
            return i32::try_from(limit).unwrap_or(i32::MAX);
        }
        match self {
            Self::Numeric { length, .. } | Self::Length(length) => length,
            Self::Default => i32::from(integer_display_precision(declaration.id())),
        }
    }

    /// Merge only display attributes. String bounds belong to the declaration.
    pub fn widest(self, other: Self, declaration: &LogicalType) -> Self {
        Self::declared(
            self.precision(declaration)
                .max(other.precision(declaration)),
            self.length(declaration).max(other.length(declaration)),
        )
    }
}

impl LogicalType {
    /// Scale used by SQL numeric and temporal inference, or -1 when unspecified.
    pub fn scale(&self) -> i16 {
        if let Some(decimal) = self.decimal_parts() {
            i16::from(decimal.1)
        } else if self.is_temporal() {
            i16::from(self.fractional_seconds_precision().unwrap_or(0))
        } else if self.is_floating() {
            self.floating_scale().map_or(-1, i16::from)
        } else if let Some(bit) = self.bit_width() {
            i16::from(bit)
        } else if self.is_integer() {
            0
        } else {
            -1
        }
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
