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

#[derive(Clone, Copy, PartialEq)]
pub struct ColumnType {
    pub scalar: ScalarType,
    pub nullable: bool,
    pub precision: i16,
    pub scale: i16,
    pub length: i32,
    pub length_in_characters: bool,
    pub collation: u16,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum ScalarType {
    Untyped,
    Signed8,
    Signed16,
    Signed24,
    Signed32,
    Signed64,
    Unsigned8,
    Unsigned16,
    Unsigned24,
    Unsigned32,
    Unsigned64,
    Float32,
    Float64,
    UnsignedFloat32,
    UnsignedFloat64,
    Decimal,
    UnsignedDecimal,
    CompactDecimal,
    DateTime,
    Timestamp,
    Date,
    Time,
    Year,
    MysqlDate,
    MysqlDateTime,
    Character,
    Varchar,
    TinyText,
    Text,
    MediumText,
    LongText,
    Bit,
    Json,
}

impl ScalarType {
    pub(crate) fn promote_small_integer(self) -> Self {
        match self {
            Self::Signed8 | Self::Signed16 | Self::Signed24 => Self::Signed32,
            Self::Unsigned8 | Self::Unsigned16 | Self::Unsigned24 => Self::Unsigned32,
            scalar => scalar,
        }
    }

    pub(crate) fn is_numeric(self) -> bool {
        self.integer_signedness().is_some()
            || matches!(
                self,
                Self::Float32
                    | Self::Float64
                    | Self::UnsignedFloat32
                    | Self::UnsignedFloat64
                    | Self::Decimal
                    | Self::UnsignedDecimal
                    | Self::CompactDecimal
            )
    }

    pub(crate) fn integer_signedness(self) -> Option<bool> {
        match self {
            Self::Signed8 | Self::Signed16 | Self::Signed24 | Self::Signed32 | Self::Signed64 => {
                Some(true)
            }
            Self::Unsigned8
            | Self::Unsigned16
            | Self::Unsigned24
            | Self::Unsigned32
            | Self::Unsigned64 => Some(false),
            _ => None,
        }
    }
}
