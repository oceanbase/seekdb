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

//! SQL type declarations and their qualifiers, shared by schemas and expressions.

use crate::{
    LobKind, TextLobType, BinaryStringType, CharacterType, CollationCoercibility, DecimalType,
    FloatingType, FloatingWidth, FractionalSecondsPrecision,
    SqlCollation, SqlType, TemporalType, TextCollation, TextType,
    IntegerType::{self, Signed, Unsigned},
    IntegerWidth::{Bits8, Bits16, Bits24, Bits32, Bits64},
};

pub const BINARY_COLLATION: u16 = 63;
pub const UTF8MB4_GENERAL_CI: u16 = 45;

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

impl ColumnType {
    /// Translate a declaration when its value type is representable by `SqlType`.
    pub fn sql_type(self, coercibility: CollationCoercibility) -> Option<SqlType> {
        Some(match self.scalar {
            ScalarType::Json => SqlType::Json,
            ScalarType::Integer(ty) => SqlType::Integer(ty),
            ScalarType::Float32 | ScalarType::Float64 | ScalarType::UnsignedFloat32 | ScalarType::UnsignedFloat64
                if self.precision < 0 && self.scale < 0 =>
            {
                let width = if matches!(self.scalar, ScalarType::Float32 | ScalarType::UnsignedFloat32) {
                    FloatingWidth::Single
                } else {
                    FloatingWidth::Double
                };
                let unsigned = matches!(self.scalar, ScalarType::UnsignedFloat32 | ScalarType::UnsignedFloat64);
                SqlType::Floating(FloatingType::unscaled(width, unsigned))
            }
            ScalarType::Decimal => SqlType::Decimal(DecimalType::new(
                u8::try_from(self.precision).ok()?,
                u8::try_from(self.scale).ok()?,
            ).ok()?),
            ScalarType::DateTime | ScalarType::MysqlDateTime => SqlType::Temporal(TemporalType::DateTime(
                FractionalSecondsPrecision::new(u64::try_from(self.scale).ok()?)?,
            )),
            ScalarType::Timestamp => SqlType::Temporal(TemporalType::Timestamp(
                FractionalSecondsPrecision::new(u64::try_from(self.scale).ok()?)?,
            )),
            ScalarType::Character | ScalarType::Varchar => {
                let length = u32::try_from(self.length).ok()?;
                if self.collation == BINARY_COLLATION {
                    let ty = BinaryStringType { max_bytes: length, coercibility };
                    if self.scalar == ScalarType::Character {
                        SqlType::Binary(ty)
                    } else {
                        SqlType::Varbinary(ty)
                    }
                } else {
                    if !self.length_in_characters {
                        return None;
                    }
                    let collation = TextCollation::from_catalog_id(self.collation)
                        .map_or(SqlCollation::Other(self.collation), SqlCollation::Supported);
                    let ty = CharacterType { max_chars: length, text: TextType { collation, coercibility } };
                    if self.scalar == ScalarType::Character {
                        SqlType::Char(ty)
                    } else {
                        SqlType::Varchar(ty)
                    }
                }
            }
            ScalarType::TinyText | ScalarType::Text | ScalarType::MediumText | ScalarType::LongText => {
                let kind = match self.scalar {
                    ScalarType::TinyText => LobKind::Tiny,
                    ScalarType::Text => LobKind::Regular,
                    ScalarType::MediumText => LobKind::Medium,
                    _ => LobKind::Long,
                };
                if self.collation == BINARY_COLLATION {
                    SqlType::Blob(kind)
                } else {
                    let collation = TextCollation::from_catalog_id(self.collation)
                        .map_or(SqlCollation::Other(self.collation), SqlCollation::Supported);
                    SqlType::Text(TextLobType { kind, text: TextType { collation, coercibility } })
                }
            }
            _ => return None,
        })
    }

    pub fn enum_set_labels(self) -> Self {
        if !self.scalar.is_enum_or_set() {
            return self;
        }
        Self {
            scalar: ScalarType::Varchar,
            precision: -1,
            scale: -1,
            length_in_characters: self.collation != BINARY_COLLATION,
            ..self
        }
    }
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
    Enum,
    Set,
    Json,
    HexString,
    DenseVector(u16),
    SparseVector,
    Array { element: ArrayElement, depth: u8 },
    Map {
        key: ArrayElement,
        value: ArrayElement,
        // Includes the outer array returned by MAP_VALUES.
        value_depth: u8,
    },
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

pub fn collection_column_type(type_name: &[u8]) -> Option<ScalarType> {
    if type_name == b"SPARSEVECTOR" {
        return Some(ScalarType::SparseVector);
    }
    if let Some(parts) = type_name.strip_prefix(b"MAP(").and_then(|name| name.strip_suffix(b")")) {
        let (key, value) = map_components(parts)?;
        let key = collection_element(key)?;
        if matches!(key, ArrayElement::Vector(_)) {
            return None;
        }
        let (value, depth) = array_shape(value)?;
        return Some(ScalarType::Map { key, value, value_depth: depth.checked_add(1)? });
    }
    let (element, depth) = array_shape(type_name)?;
    if depth != 0 {
        Some(ScalarType::Array { element, depth })
    } else if let ArrayElement::Vector(dimensions) = element {
        Some(ScalarType::DenseVector(dimensions))
    } else {
        None
    }
}

fn map_components(definition: &[u8]) -> Option<(&[u8], &[u8])> {
    let mut nesting = 0u8;
    for (index, &byte) in definition.iter().enumerate() {
        match byte {
            b'(' => nesting = nesting.checked_add(1)?,
            b')' => nesting = nesting.checked_sub(1)?,
            b',' if nesting == 0 => {
                return Some((definition[..index].trim_ascii(), definition[index + 1..].trim_ascii()));
            }
            _ => {}
        }
    }
    None
}

fn array_shape(mut name: &[u8]) -> Option<(ArrayElement, u8)> {
    let mut depth = 0u8;
    while let Some(inner) = name.strip_prefix(b"ARRAY(").and_then(|name| name.strip_suffix(b")")) {
        depth = depth.checked_add(1)?;
        name = inner;
    }
    Some((collection_element(name)?, depth))
}

fn collection_element(name: &[u8]) -> Option<ArrayElement> {
    use ArrayElement as Element;
    Some(match name {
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
            if let Some(width) = name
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
            } else if let Some(ScalarType::DenseVector(dimensions)) = vector_column_type(name) {
                Element::Vector(dimensions)
            } else {
                return None;
            }
        }
    })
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
    pub fn is_enum_or_set(self) -> bool {
        matches!(self, Self::Enum | Self::Set)
    }

    pub fn is_numeric(self) -> bool {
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

    pub fn integer(self) -> Option<IntegerType> {
        match self {
            Self::Integer(ty) => Some(ty),
            _ => None,
        }
    }
}

pub fn integer_display_precision(integer: IntegerType) -> i16 {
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
