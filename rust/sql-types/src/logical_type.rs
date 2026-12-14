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

//! A SQL kind for dispatch and a complete, owned type for expressions.

use crate::{
    BinaryStringType, BitType, CharacterType, CollationCoercibility, DecimalType, EnumSetId,
    EnumSetKind, FloatingAccuracy, FloatingType, FloatingWidth, FractionalSecondsPrecision,
    IntegerType, IntegerWidth, LobKind, TemporalType, TextLobType, TextType,
};

/// SQL identity, independent of a plan's type table and of the execution layout.
/// For example, VARCHAR(10) and VARCHAR(20) have the same id.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash)]
#[repr(u8)]
pub enum LogicalTypeId {
    Null,
    TinyInt,
    SmallInt,
    MediumInt,
    Integer,
    BigInt,
    UnsignedTinyInt,
    UnsignedSmallInt,
    UnsignedMediumInt,
    UnsignedInteger,
    UnsignedBigInt,
    Bit,
    Decimal,
    Float,
    Double,
    UnsignedFloat,
    UnsignedDouble,
    Date,
    DateTime,
    Time,
    Timestamp,
    Year,
    Char,
    Varchar,
    Binary,
    Varbinary,
    TinyText,
    Text,
    MediumText,
    LongText,
    TinyBlob,
    Blob,
    MediumBlob,
    LongBlob,
    Json,
    Geometry,
    Enum,
    Set,
    /// Internal ordinal and mask values passed to embedded SQL.
    EnumInner,
    SetInner,
}

use LogicalTypeId as Id;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum PhysicalType {
    Null,
    I64,
    U64,
    F32,
    F64,
    Decimal,
    Temporal,
    Bytes,
    EnumSet,
}

impl LogicalTypeId {
    pub const fn physical_type(self) -> PhysicalType {
        use LogicalTypeId::*;
        match self {
            Null => PhysicalType::Null,
            TinyInt | SmallInt | MediumInt | Integer | BigInt => PhysicalType::I64,
            UnsignedTinyInt | UnsignedSmallInt | UnsignedMediumInt | UnsignedInteger
            | UnsignedBigInt | Bit => PhysicalType::U64,
            Float | UnsignedFloat => PhysicalType::F32,
            Double | UnsignedDouble => PhysicalType::F64,
            Decimal => PhysicalType::Decimal,
            Date | DateTime | Time | Timestamp | Year => PhysicalType::Temporal,
            Enum | Set | EnumInner | SetInner => PhysicalType::EnumSet,
            Char | Varchar | Binary | Varbinary | TinyText | Text | MediumText | LongText
            | TinyBlob | Blob | MediumBlob | LongBlob | Json | Geometry => PhysicalType::Bytes,
        }
    }
}

/// Type-specific metadata stored inline in a `LogicalType`. Several SQL kinds
/// can use the same information, e.g. CHAR and VARCHAR both carry `TextType`.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum LogicalTypeInfo {
    None,
    Bit(BitType),
    Decimal(DecimalType),
    Floating(FloatingAccuracy),
    Fraction(FractionalSecondsPrecision),
    Text(TextType),
    Binary(CollationCoercibility),
}

/// A resolved SQL type. The id selects the SQL kind. Equality also includes
/// its inline metadata and any declared length or definition index.
/// Large definitions (currently ENUM and SET labels) live in the owning
/// compilation. Copying a type never allocates or touches a reference count.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct LogicalType {
    id: LogicalTypeId,
    info: LogicalTypeInfo,
    /// Character count for CHAR/VARCHAR, byte count for BINARY/VARBINARY,
    /// definition index for ENUM/SET, or zero for all other types.
    length_or_index: u32,
}

impl LogicalType {
    pub const NULL: Self = Self::plain(Id::Null);
    pub const TINYINT: Self = Self::plain(Id::TinyInt);
    pub const SMALLINT: Self = Self::plain(Id::SmallInt);
    pub const MEDIUMINT: Self = Self::plain(Id::MediumInt);
    pub const INTEGER: Self = Self::plain(Id::Integer);
    pub const BIGINT: Self = Self::plain(Id::BigInt);
    pub const UNSIGNED_TINYINT: Self = Self::plain(Id::UnsignedTinyInt);
    pub const UNSIGNED_SMALLINT: Self = Self::plain(Id::UnsignedSmallInt);
    pub const UNSIGNED_MEDIUMINT: Self = Self::plain(Id::UnsignedMediumInt);
    pub const UNSIGNED_INTEGER: Self = Self::plain(Id::UnsignedInteger);
    pub const UNSIGNED_BIGINT: Self = Self::plain(Id::UnsignedBigInt);
    pub const FLOAT: Self = Self::floating(FloatingType::SINGLE);
    pub const DOUBLE: Self = Self::floating(FloatingType::DOUBLE);
    pub const DATE: Self = Self::plain(Id::Date);
    pub const YEAR: Self = Self::plain(Id::Year);
    pub const JSON: Self = Self::plain(Id::Json);
    pub const GEOMETRY: Self = Self::plain(Id::Geometry);

    const fn plain(id: Id) -> Self {
        Self::with_info(id, LogicalTypeInfo::None)
    }

    const fn with_info(id: Id, info: LogicalTypeInfo) -> Self {
        Self {
            id,
            info,
            length_or_index: 0,
        }
    }

    pub const fn id(&self) -> LogicalTypeId {
        self.id
    }

    pub const fn physical_type(&self) -> PhysicalType {
        self.id.physical_type()
    }

    pub const fn is_integer(&self) -> bool {
        self.as_integer().is_some()
    }

    pub const fn is_floating(&self) -> bool {
        matches!(
            self.id,
            Id::Float | Id::Double | Id::UnsignedFloat | Id::UnsignedDouble
        )
    }

    pub const fn is_temporal(&self) -> bool {
        matches!(
            self.id,
            Id::Date | Id::DateTime | Id::Time | Id::Timestamp | Id::Year
        )
    }

    pub const fn is_lob(&self) -> bool {
        self.as_text_lob().is_some() || self.as_blob().is_some()
    }

    /// Collation and coercibility of CHAR, VARCHAR and the TEXT family.
    pub const fn text_type(&self) -> Option<TextType> {
        if let Some(c) = self.as_character() {
            Some(c.text)
        } else if let Some(lob) = self.as_text_lob() {
            Some(lob.text)
        } else {
            None
        }
    }

    pub const fn is_binary_string(&self) -> bool {
        self.as_binary().is_some() || self.as_blob().is_some()
    }

    pub const fn integer(integer_type: IntegerType) -> Self {
        use IntegerType::{Signed, Unsigned};
        use IntegerWidth::*;
        match integer_type {
            Signed(Bits8) => Self::TINYINT,
            Signed(Bits16) => Self::SMALLINT,
            Signed(Bits24) => Self::MEDIUMINT,
            Signed(Bits32) => Self::INTEGER,
            Signed(Bits64) => Self::BIGINT,
            Unsigned(Bits8) => Self::UNSIGNED_TINYINT,
            Unsigned(Bits16) => Self::UNSIGNED_SMALLINT,
            Unsigned(Bits24) => Self::UNSIGNED_MEDIUMINT,
            Unsigned(Bits32) => Self::UNSIGNED_INTEGER,
            Unsigned(Bits64) => Self::UNSIGNED_BIGINT,
        }
    }

    pub const fn as_integer(&self) -> Option<IntegerType> {
        use IntegerType::{Signed, Unsigned};
        use IntegerWidth::*;
        Some(match self.id {
            Id::TinyInt => Signed(Bits8),
            Id::SmallInt => Signed(Bits16),
            Id::MediumInt => Signed(Bits24),
            Id::Integer => Signed(Bits32),
            Id::BigInt => Signed(Bits64),
            Id::UnsignedTinyInt => Unsigned(Bits8),
            Id::UnsignedSmallInt => Unsigned(Bits16),
            Id::UnsignedMediumInt => Unsigned(Bits24),
            Id::UnsignedInteger => Unsigned(Bits32),
            Id::UnsignedBigInt => Unsigned(Bits64),
            _ => return None,
        })
    }

    pub const fn bit(bit_type: BitType) -> Self {
        Self::with_info(Id::Bit, LogicalTypeInfo::Bit(bit_type))
    }

    pub const fn as_bit(&self) -> Option<BitType> {
        match self.info {
            LogicalTypeInfo::Bit(bit_type) => Some(bit_type),
            _ => None,
        }
    }

    pub const fn decimal(decimal_type: DecimalType) -> Self {
        Self::with_info(Id::Decimal, LogicalTypeInfo::Decimal(decimal_type))
    }

    pub const fn as_decimal(&self) -> Option<DecimalType> {
        match self.info {
            LogicalTypeInfo::Decimal(decimal_type) => Some(decimal_type),
            _ => None,
        }
    }

    pub const fn floating(floating_type: FloatingType) -> Self {
        let id = match (floating_type.width, floating_type.unsigned) {
            (FloatingWidth::Single, false) => Id::Float,
            (FloatingWidth::Single, true) => Id::UnsignedFloat,
            (FloatingWidth::Double, false) => Id::Double,
            (FloatingWidth::Double, true) => Id::UnsignedDouble,
        };
        Self::with_info(id, LogicalTypeInfo::Floating(floating_type.accuracy))
    }

    pub const fn as_floating(&self) -> Option<FloatingType> {
        let LogicalTypeInfo::Floating(accuracy) = self.info else {
            return None;
        };
        let (width, unsigned) = match self.id {
            Id::Float => (FloatingWidth::Single, false),
            Id::UnsignedFloat => (FloatingWidth::Single, true),
            Id::Double => (FloatingWidth::Double, false),
            Id::UnsignedDouble => (FloatingWidth::Double, true),
            _ => return None,
        };
        Some(FloatingType {
            width,
            unsigned,
            accuracy,
        })
    }

    pub const fn temporal(temporal_type: TemporalType) -> Self {
        match temporal_type {
            TemporalType::Date => Self::DATE,
            TemporalType::Year => Self::YEAR,
            TemporalType::DateTime(p) => {
                Self::with_info(Id::DateTime, LogicalTypeInfo::Fraction(p))
            }
            TemporalType::Time(p) => Self::with_info(Id::Time, LogicalTypeInfo::Fraction(p)),
            TemporalType::Timestamp(p) => {
                Self::with_info(Id::Timestamp, LogicalTypeInfo::Fraction(p))
            }
        }
    }

    pub const fn as_temporal(&self) -> Option<TemporalType> {
        Some(match (self.id, self.info) {
            (Id::Date, _) => TemporalType::Date,
            (Id::Year, _) => TemporalType::Year,
            (Id::DateTime, LogicalTypeInfo::Fraction(p)) => TemporalType::DateTime(p),
            (Id::Time, LogicalTypeInfo::Fraction(p)) => TemporalType::Time(p),
            (Id::Timestamp, LogicalTypeInfo::Fraction(p)) => TemporalType::Timestamp(p),
            _ => return None,
        })
    }

    pub const fn char(character_type: CharacterType) -> Self {
        Self::character(Id::Char, character_type)
    }

    pub const fn varchar(character_type: CharacterType) -> Self {
        Self::character(Id::Varchar, character_type)
    }

    const fn character(id: Id, character_type: CharacterType) -> Self {
        Self {
            id,
            info: LogicalTypeInfo::Text(character_type.text),
            length_or_index: character_type.max_chars,
        }
    }

    pub const fn as_character(&self) -> Option<CharacterType> {
        match (self.id, self.info) {
            (Id::Char | Id::Varchar, LogicalTypeInfo::Text(text)) => Some(CharacterType {
                max_chars: self.length_or_index,
                text,
            }),
            _ => None,
        }
    }

    pub const fn binary(binary_string_type: BinaryStringType) -> Self {
        Self::binary_string(Id::Binary, binary_string_type)
    }

    pub const fn varbinary(binary_string_type: BinaryStringType) -> Self {
        Self::binary_string(Id::Varbinary, binary_string_type)
    }

    const fn binary_string(id: Id, binary_string_type: BinaryStringType) -> Self {
        Self {
            id,
            info: LogicalTypeInfo::Binary(binary_string_type.coercibility),
            length_or_index: binary_string_type.max_bytes,
        }
    }

    pub const fn as_binary(&self) -> Option<BinaryStringType> {
        match self.info {
            LogicalTypeInfo::Binary(coercibility) => Some(BinaryStringType {
                max_bytes: self.length_or_index,
                coercibility,
            }),
            _ => None,
        }
    }

    pub const fn text(text_lob_type: TextLobType) -> Self {
        let id = match text_lob_type.kind {
            LobKind::Tiny => Id::TinyText,
            LobKind::Regular => Id::Text,
            LobKind::Medium => Id::MediumText,
            LobKind::Long => Id::LongText,
        };
        Self::with_info(id, LogicalTypeInfo::Text(text_lob_type.text))
    }

    pub const fn as_text_lob(&self) -> Option<TextLobType> {
        let LogicalTypeInfo::Text(text) = self.info else {
            return None;
        };
        let kind = match self.id {
            Id::TinyText => LobKind::Tiny,
            Id::Text => LobKind::Regular,
            Id::MediumText => LobKind::Medium,
            Id::LongText => LobKind::Long,
            _ => return None,
        };
        Some(TextLobType { kind, text })
    }

    pub const fn blob(kind: LobKind) -> Self {
        Self::plain(match kind {
            LobKind::Tiny => Id::TinyBlob,
            LobKind::Regular => Id::Blob,
            LobKind::Medium => Id::MediumBlob,
            LobKind::Long => Id::LongBlob,
        })
    }

    pub const fn as_blob(&self) -> Option<LobKind> {
        Some(match self.id {
            Id::TinyBlob => LobKind::Tiny,
            Id::Blob => LobKind::Regular,
            Id::MediumBlob => LobKind::Medium,
            Id::LongBlob => LobKind::Long,
            _ => return None,
        })
    }

    pub const fn enum_set(domain: EnumSetId) -> Self {
        let id = match domain.kind {
            EnumSetKind::Enum => Id::Enum,
            EnumSetKind::Set => Id::Set,
        };
        Self {
            id,
            info: LogicalTypeInfo::None,
            length_or_index: domain.index,
        }
    }

    pub const fn as_enum_set(&self) -> Option<EnumSetId> {
        let kind = match self.id {
            Id::Enum => EnumSetKind::Enum,
            Id::Set => EnumSetKind::Set,
            _ => return None,
        };
        Some(EnumSetId {
            kind,
            index: self.length_or_index,
        })
    }

    pub const fn enum_set_inner(kind: EnumSetKind, text: TextType) -> Self {
        let id = match kind {
            EnumSetKind::Enum => Id::EnumInner,
            EnumSetKind::Set => Id::SetInner,
        };
        Self::with_info(id, LogicalTypeInfo::Text(text))
    }

    pub const fn as_enum_set_inner(&self) -> Option<(EnumSetKind, TextType)> {
        match (self.id, self.info) {
            (Id::EnumInner, LogicalTypeInfo::Text(text)) => Some((EnumSetKind::Enum, text)),
            (Id::SetInner, LogicalTypeInfo::Text(text)) => Some((EnumSetKind::Set, text)),
            _ => None,
        }
    }
}

#[cfg(test)]
mod tests;
