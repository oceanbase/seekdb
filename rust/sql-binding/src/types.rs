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
    Array { element: ArrayElement, depth: u8 },
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum ArrayElement {
    Integer(IntegerType),
    Float32,
    Float64,
    UnsignedFloat32,
    UnsignedFloat64,
    Varchar(u32),
    Vector(u16),
}

pub(crate) fn collection_column_type(type_name: &[u8]) -> Option<ScalarType> {
    if type_name == b"SPARSEVECTOR" {
        return Some(ScalarType::SparseVector);
    }
    let mut element = type_name;
    let mut depth = 0u8;
    while let Some(inner) = element
        .strip_prefix(b"ARRAY(")
        .and_then(|name| name.strip_suffix(b")"))
    {
        depth = depth.checked_add(1)?;
        element = inner;
    }
    if depth != 0 {
        use ArrayElement as Element;
        let element_type = match element {
            b"TINYINT" => Element::Integer(Signed(Bits8)),
            b"SMALLINT" => Element::Integer(Signed(Bits16)),
            b"INT" => Element::Integer(Signed(Bits32)),
            b"BIGINT" => Element::Integer(Signed(Bits64)),
            b"TINYINT UNSIGNED" => Element::Integer(Unsigned(Bits8)),
            b"SMALLINT UNSIGNED" => Element::Integer(Unsigned(Bits16)),
            b"INT UNSIGNED" => Element::Integer(Unsigned(Bits32)),
            b"BIGINT UNSIGNED" => Element::Integer(Unsigned(Bits64)),
            b"FLOAT" => Element::Float32,
            b"DOUBLE" => Element::Float64,
            b"FLOAT UNSIGNED" => Element::UnsignedFloat32,
            b"DOUBLE UNSIGNED" => Element::UnsignedFloat64,
            _ => {
                if let Some(width) = element
                    .strip_prefix(b"VARCHAR(")
                    .and_then(|name| name.strip_suffix(b")"))
                {
                    if !width.iter().all(u8::is_ascii_digit) {
                        return None;
                    }
                    let width = str::from_utf8(width).ok()?.parse::<u32>().ok()?;
                    if width > 262_144 {
                        return None;
                    }
                    Element::Varchar(width)
                } else if let Some(ScalarType::DenseVector(dimensions)) = vector_column_type(element) {
                    Element::Vector(dimensions)
                } else {
                    return None;
                }
            }
        };
        return Some(ScalarType::Array { element: element_type, depth });
    }
    vector_column_type(type_name)
}

fn vector_column_type(type_name: &[u8]) -> Option<ScalarType> {
    let dimension = type_name.strip_prefix(b"VECTOR(")?.strip_suffix(b")")?;
    if dimension.is_empty() || !dimension.iter().all(u8::is_ascii_digit) {
        return None;
    }
    let dimension = str::from_utf8(dimension).ok()?.parse::<u16>().ok()?;
    (1..=16_000).contains(&dimension).then_some(ScalarType::DenseVector(dimension))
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
