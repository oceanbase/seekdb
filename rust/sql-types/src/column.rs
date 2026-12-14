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

pub use crate::LogicalTypeId;
use crate::{
    LobKind, TextLobType, BinaryStringType, CharacterType, CollationCoercibility, DecimalType, FractionalSecondsPrecision,
    LogicalType, TemporalType, TextCollation, TextType,
    IntegerType::{self, Signed, Unsigned},
    IntegerWidth::{Bits8, Bits16, Bits24, Bits32, Bits64},
};

/// Catalog marker for opaque bytes and values without a text collation.
pub const BINARY_COLLATION: u16 = 63;
pub const BINARY_COLLATION_NAME: &str = "binary";

/// Byte-oriented input is measured in bytes. Text widths count characters.
pub fn max_bytes_per_unit(collation: u16) -> Option<u8> {
    if collation == BINARY_COLLATION {
        Some(1)
    } else {
        Some(crate::CharacterSet::from_collation_id(collation)?.max_bytes_per_char())
    }
}

#[derive(Clone, Copy, PartialEq)]
pub struct ColumnType {
    pub scalar: LogicalTypeId,
    pub nullable: bool,
    pub precision: i16,
    pub scale: i16,
    pub length: i32,
    pub length_in_characters: bool,
    pub collation: u16,
}

impl ColumnType {
    /// Translate a declaration when its value type is representable by `LogicalType`.
    pub fn logical_type(self, coercibility: CollationCoercibility) -> Option<LogicalType> {
        Some(match self.scalar {
            id if let Some(integer_type) = id.integer() => LogicalType::integer(integer_type),
            LogicalTypeId::Decimal => LogicalType::decimal(DecimalType::new(
                u8::try_from(self.precision).ok()?,
                u8::try_from(self.scale).ok()?,
            ).ok()?),
            LogicalTypeId::DateTime => LogicalType::temporal(TemporalType::DateTime(
                FractionalSecondsPrecision::new(u64::try_from(self.scale).ok()?)?,
            )),
            LogicalTypeId::Timestamp => LogicalType::temporal(TemporalType::Timestamp(
                FractionalSecondsPrecision::new(u64::try_from(self.scale).ok()?)?,
            )),
            LogicalTypeId::Char | LogicalTypeId::Varchar => {
                let length = u32::try_from(self.length).ok()?;
                if self.collation == BINARY_COLLATION {
                    let binary_string_type = BinaryStringType { max_bytes: length, coercibility };
                    if self.scalar == LogicalTypeId::Char {
                        LogicalType::binary(binary_string_type)
                    } else {
                        LogicalType::varbinary(binary_string_type)
                    }
                } else {
                    if !self.length_in_characters {
                        return None;
                    }
                    let collation = TextCollation::from_catalog_id(self.collation)?;
                    let character_type = CharacterType {
                        max_chars: length,
                        text: TextType {
                            collation,
                            coercibility,
                        },
                    };
                    if self.scalar == LogicalTypeId::Char {
                        LogicalType::char(character_type)
                    } else {
                        LogicalType::varchar(character_type)
                    }
                }
            }
            LogicalTypeId::TinyText | LogicalTypeId::Text | LogicalTypeId::MediumText | LogicalTypeId::LongText => {
                let kind = match self.scalar {
                    LogicalTypeId::TinyText => LobKind::Tiny,
                    LogicalTypeId::Text => LobKind::Regular,
                    LogicalTypeId::MediumText => LobKind::Medium,
                    _ => LobKind::Long,
                };
                if self.collation == BINARY_COLLATION {
                    LogicalType::blob(kind)
                } else {
                    let collation = TextCollation::from_catalog_id(self.collation)?;
                    LogicalType::text(TextLobType { kind, text: TextType { collation, coercibility } })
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
            scalar: LogicalTypeId::Varchar,
            precision: -1,
            scale: -1,
            length_in_characters: self.collation != BINARY_COLLATION,
            ..self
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
