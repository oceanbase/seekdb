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

use sql_types::{
    IntegerType::{self, Signed, Unsigned},
    IntegerWidth::{Bits8, Bits16, Bits24, Bits32, Bits64},
};

pub(crate) const BINARY_COLLATION: u16 = 63;
pub(crate) const UTF8MB4_GENERAL_CI: u16 = 45;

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
    Integer(IntegerType),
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
    HexString,
    DenseVector(u16),
    SparseVector,
}

impl ScalarType {
    pub(crate) fn is_numeric(self) -> bool {
        self.integer().is_some()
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

    pub(crate) fn integer(self) -> Option<IntegerType> {
        match self {
            Self::Integer(ty) => Some(ty),
            _ => None,
        }
    }
}

pub(crate) fn integer_display_precision(integer: IntegerType) -> i16 {
    match integer {
        Signed(Bits8) => 4,
        Signed(Bits16) => 6,
        Signed(Bits24) => 9,
        Signed(Bits32) => 11,
        Signed(Bits64) | Unsigned(Bits64) => 20,
        Unsigned(Bits8) => 3,
        Unsigned(Bits16) => 5,
        Unsigned(Bits24) => 8,
        Unsigned(Bits32) => 10,
    }
}
