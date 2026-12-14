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
    BinaryStringType, BitType, CharacterType, DecimalType, EnumSetKind, EnumSetType,
    FloatingAccuracy, FloatingType, FloatingWidth, FractionalSecondsPrecision, IntegerType,
    IntegerWidth, LobKind, TemporalType, TextLobType, TextType,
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
use physical_types::PhysicalType;

impl LogicalTypeId {
    pub const fn is_enum_or_set(self) -> bool {
        matches!(self, Id::Enum | Id::Set)
    }

    pub const fn is_numeric(self) -> bool {
        self.integer().is_some()
            || matches!(self, Id::Float | Id::Double | Id::UnsignedFloat | Id::UnsignedDouble | Id::Decimal)
    }

    pub const fn is_signed_integer(self) -> bool {
        matches!(self.integer(), Some(IntegerType::Signed(_)))
    }

    pub const fn is_unsigned_integer(self) -> bool {
        matches!(self.integer(), Some(IntegerType::Unsigned(_)))
    }

    pub const fn integer(self) -> Option<IntegerType> {
        use IntegerType::{Signed, Unsigned};
        use IntegerWidth::*;
        Some(match self {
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

    pub const fn physical_type(self) -> PhysicalType {
        use LogicalTypeId::*;
        match self {
            Null => PhysicalType::Null,
            TinyInt | SmallInt | MediumInt | Integer | BigInt => PhysicalType::I64,
            UnsignedTinyInt | UnsignedSmallInt | UnsignedMediumInt | UnsignedInteger
            | UnsignedBigInt | Bit => PhysicalType::U64,
            Float | UnsignedFloat => PhysicalType::F32,
            Double | UnsignedDouble => PhysicalType::F64,
            Decimal => PhysicalType::BigDecimal,
            // Native date offsets count days, times and timestamps use microseconds.
            Date => PhysicalType::I32,
            DateTime | Time | Timestamp => PhysicalType::I64,
            Year | Enum => PhysicalType::U16,
            Set => PhysicalType::U64,
            EnumInner | SetInner => PhysicalType::LabeledU64,
            Char | Varchar | TinyText | Text | MediumText | LongText => PhysicalType::Utf8,
            Binary | Varbinary | TinyBlob | Blob | MediumBlob | LongBlob
            | Json | Geometry => PhysicalType::Bytes,
        }
    }
}

mod definition;
use definition::{Definition, TypeRef};

/// Extra information associated with one SQL declaration. All parameters of a
/// kind live together, including string lengths and ordered ENUM/SET labels.
#[derive(Debug, Eq, PartialEq)]
enum LogicalTypeInfo {
    None,
    Bit(BitType),
    Decimal(DecimalType),
    Floating(FloatingAccuracy),
    Fraction(FractionalSecondsPrecision),
    Character(CharacterType),
    Binary(BinaryStringType),
    Text(TextType),
    EnumSet(EnumSetType),
}

/// An immutable SQL declaration. Built-ins borrow permanent definitions.
/// Cloning a parameterized type shares its definition across plans and threads.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct LogicalType {
    definition: TypeRef,
}

macro_rules! builtin {
    ($id:ident) => {{
        static DEFINITION: Definition = Definition::builtin(Id::$id);
        LogicalType {
            definition: TypeRef::builtin(&DEFINITION),
        }
    }};
}

impl LogicalType {
    pub const NULL: Self = builtin!(Null);
    pub const TINYINT: Self = builtin!(TinyInt);
    pub const SMALLINT: Self = builtin!(SmallInt);
    pub const MEDIUMINT: Self = builtin!(MediumInt);
    pub const INTEGER: Self = builtin!(Integer);
    pub const BIGINT: Self = builtin!(BigInt);
    pub const UNSIGNED_TINYINT: Self = builtin!(UnsignedTinyInt);
    pub const UNSIGNED_SMALLINT: Self = builtin!(UnsignedSmallInt);
    pub const UNSIGNED_MEDIUMINT: Self = builtin!(UnsignedMediumInt);
    pub const UNSIGNED_INTEGER: Self = builtin!(UnsignedInteger);
    pub const UNSIGNED_BIGINT: Self = builtin!(UnsignedBigInt);
    pub const FLOAT: Self = builtin!(Float);
    pub const DOUBLE: Self = builtin!(Double);
    pub const DATE: Self = builtin!(Date);
    pub const YEAR: Self = builtin!(Year);
    pub const JSON: Self = builtin!(Json);
    pub const GEOMETRY: Self = builtin!(Geometry);

    fn with_info(id: Id, info: LogicalTypeInfo) -> Self {
        Self {
            definition: TypeRef::shared(id, info),
        }
    }

    #[inline]
    pub const fn id(&self) -> LogicalTypeId {
        self.definition.get().id
    }

    pub const fn physical_type(&self) -> PhysicalType {
        self.id().physical_type()
    }

    pub const fn is_integer(&self) -> bool {
        self.as_integer().is_some()
    }

    pub const fn is_floating(&self) -> bool {
        matches!(
            self.id(),
            Id::Float | Id::Double | Id::UnsignedFloat | Id::UnsignedDouble
        )
    }

    pub const fn is_temporal(&self) -> bool {
        matches!(
            self.id(),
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

    /// Retain the shared descriptor when the expression already has the requested rank.
    pub fn with_coercibility(self, rank: crate::CollationCoercibility) -> Self {
        if let Some(mut c) = self.as_character().filter(|c| c.text.coercibility != rank) {
            c.text.coercibility = rank;
            if self.id() == Id::Char { Self::char(c) } else { Self::varchar(c) }
        } else if let Some(mut lob) = self.as_text_lob().filter(|lob| lob.text.coercibility != rank) {
            lob.text.coercibility = rank;
            Self::text(lob)
        } else if let Some(mut b) = self.as_binary().filter(|b| b.coercibility != rank) {
            b.coercibility = rank;
            if self.id() == Id::Binary { Self::binary(b) } else { Self::varbinary(b) }
        } else {
            self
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
        self.id().integer()
    }

    pub fn bit(bit_type: BitType) -> Self {
        Self::with_info(Id::Bit, LogicalTypeInfo::Bit(bit_type))
    }

    pub const fn as_bit(&self) -> Option<BitType> {
        match self.definition.get().info {
            LogicalTypeInfo::Bit(bit_type) => Some(bit_type),
            _ => None,
        }
    }

    pub fn decimal(decimal_type: DecimalType) -> Self {
        Self::with_info(Id::Decimal, LogicalTypeInfo::Decimal(decimal_type))
    }

    pub const fn as_decimal(&self) -> Option<DecimalType> {
        match self.definition.get().info {
            LogicalTypeInfo::Decimal(decimal_type) => Some(decimal_type),
            _ => None,
        }
    }

    pub fn floating(floating_type: FloatingType) -> Self {
        let id = match (floating_type.width, floating_type.unsigned) {
            (FloatingWidth::Single, false) => Id::Float,
            (FloatingWidth::Single, true) => Id::UnsignedFloat,
            (FloatingWidth::Double, false) => Id::Double,
            (FloatingWidth::Double, true) => Id::UnsignedDouble,
        };
        match (id, floating_type.accuracy) {
            (Id::Float, FloatingAccuracy::Unscaled) => Self::FLOAT,
            (Id::Double, FloatingAccuracy::Unscaled) => Self::DOUBLE,
            (Id::UnsignedFloat, FloatingAccuracy::Unscaled) => builtin!(UnsignedFloat),
            (Id::UnsignedDouble, FloatingAccuracy::Unscaled) => builtin!(UnsignedDouble),
            (_, accuracy) => Self::with_info(id, LogicalTypeInfo::Floating(accuracy)),
        }
    }

    pub const fn as_floating(&self) -> Option<FloatingType> {
        let accuracy = match self.definition.get().info {
            LogicalTypeInfo::None => FloatingAccuracy::Unscaled,
            LogicalTypeInfo::Floating(accuracy) => accuracy,
            _ => return None,
        };
        let (width, unsigned) = match self.id() {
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

    pub fn temporal(temporal_type: TemporalType) -> Self {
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
        Some(match (self.id(), &self.definition.get().info) {
            (Id::Date, _) => TemporalType::Date,
            (Id::Year, _) => TemporalType::Year,
            (Id::DateTime, LogicalTypeInfo::Fraction(p)) => TemporalType::DateTime(*p),
            (Id::Time, LogicalTypeInfo::Fraction(p)) => TemporalType::Time(*p),
            (Id::Timestamp, LogicalTypeInfo::Fraction(p)) => TemporalType::Timestamp(*p),
            _ => return None,
        })
    }

    pub fn char(character_type: CharacterType) -> Self {
        Self::with_info(Id::Char, LogicalTypeInfo::Character(character_type))
    }

    pub fn varchar(character_type: CharacterType) -> Self {
        Self::with_info(Id::Varchar, LogicalTypeInfo::Character(character_type))
    }

    pub const fn as_character(&self) -> Option<CharacterType> {
        match self.definition.get().info {
            LogicalTypeInfo::Character(character_type) => Some(character_type),
            _ => None,
        }
    }

    pub fn binary(binary_string_type: BinaryStringType) -> Self {
        Self::with_info(Id::Binary, LogicalTypeInfo::Binary(binary_string_type))
    }

    pub fn varbinary(binary_string_type: BinaryStringType) -> Self {
        Self::with_info(Id::Varbinary, LogicalTypeInfo::Binary(binary_string_type))
    }

    pub const fn as_binary(&self) -> Option<BinaryStringType> {
        match self.definition.get().info {
            LogicalTypeInfo::Binary(binary_string_type) => Some(binary_string_type),
            _ => None,
        }
    }

    pub fn text(text_lob_type: TextLobType) -> Self {
        let id = match text_lob_type.kind {
            LobKind::Tiny => Id::TinyText,
            LobKind::Regular => Id::Text,
            LobKind::Medium => Id::MediumText,
            LobKind::Long => Id::LongText,
        };
        Self::with_info(id, LogicalTypeInfo::Text(text_lob_type.text))
    }

    pub const fn as_text_lob(&self) -> Option<TextLobType> {
        let LogicalTypeInfo::Text(text) = self.definition.get().info else {
            return None;
        };
        let kind = match self.id() {
            Id::TinyText => LobKind::Tiny,
            Id::Text => LobKind::Regular,
            Id::MediumText => LobKind::Medium,
            Id::LongText => LobKind::Long,
            _ => return None,
        };
        Some(TextLobType { kind, text })
    }

    pub const fn blob(kind: LobKind) -> Self {
        match kind {
            LobKind::Tiny => builtin!(TinyBlob),
            LobKind::Regular => builtin!(Blob),
            LobKind::Medium => builtin!(MediumBlob),
            LobKind::Long => builtin!(LongBlob),
        }
    }

    pub const fn as_blob(&self) -> Option<LobKind> {
        Some(match self.id() {
            Id::TinyBlob => LobKind::Tiny,
            Id::Blob => LobKind::Regular,
            Id::MediumBlob => LobKind::Medium,
            Id::LongBlob => LobKind::Long,
            _ => return None,
        })
    }

    /// Own the entire domain. Ordinals and masks are interpreted in declaration order.
    pub fn enum_set(domain: EnumSetType) -> Self {
        let id = match domain.kind() {
            EnumSetKind::Enum => Id::Enum,
            EnumSetKind::Set => Id::Set,
        };
        Self::with_info(id, LogicalTypeInfo::EnumSet(domain))
    }

    /// Borrow the ordered definition without consulting a plan or cloning its labels.
    pub const fn as_enum_set(&self) -> Option<&EnumSetType> {
        match &self.definition.get().info {
            LogicalTypeInfo::EnumSet(domain) => Some(domain),
            _ => None,
        }
    }

    pub fn enum_set_inner(kind: EnumSetKind, text: TextType) -> Self {
        let id = match kind {
            EnumSetKind::Enum => Id::EnumInner,
            EnumSetKind::Set => Id::SetInner,
        };
        Self::with_info(id, LogicalTypeInfo::Text(text))
    }

    pub const fn as_enum_set_inner(&self) -> Option<(EnumSetKind, TextType)> {
        match (self.id(), &self.definition.get().info) {
            (Id::EnumInner, LogicalTypeInfo::Text(text)) => Some((EnumSetKind::Enum, *text)),
            (Id::SetInner, LogicalTypeInfo::Text(text)) => Some((EnumSetKind::Set, *text)),
            _ => None,
        }
    }
}

#[cfg(test)]
mod tests;
