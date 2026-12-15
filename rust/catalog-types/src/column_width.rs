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

use types::{LogicalType, LogicalTypeId};

/// Display information that survives column aliases. Never copied to an
/// execution slot or used to determine the storage or arithmetic range.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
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

pub fn integer_display_precision(integer: LogicalTypeId) -> i16 {
    match integer {
        LogicalTypeId::I8 => 4,
        LogicalTypeId::I16 => 6,
        LogicalTypeId::I24 => 9,
        LogicalTypeId::I32 => 11,
        LogicalTypeId::I64 | LogicalTypeId::U64 => 20,
        LogicalTypeId::U8 => 3,
        LogicalTypeId::U16 => 5,
        LogicalTypeId::U24 => 8,
        LogicalTypeId::U32 => 10,
        _ => -1,
    }
}
