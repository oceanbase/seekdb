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

use crate::FloatingDeclarationError;
use charset::{CharacterSet, TextCollation};

/// SQL identity, independent of a plan's type table and of the execution layout.
/// For example, VARCHAR(10) and VARCHAR(20) have the same id.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash)]
#[repr(u8)]
pub enum LogicalTypeId {
    Null,
    I8,
    I16,
    I24,
    I32,
    I64,
    U8,
    U16,
    U24,
    U32,
    U64,
    Bit,
    Decimal,
    F32,
    F64,
    UnsignedF32,
    UnsignedF64,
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
}

use LogicalTypeId as Id;
use std::sync::Arc;
use crate::PhysicalType;

impl LogicalTypeId {
    pub const fn is_text(self) -> bool {
        matches!(self, Id::Char | Id::Varchar) || self.is_text_lob()
    }

    pub const fn is_text_lob(self) -> bool {
        matches!(
            self,
            Id::TinyText | Id::Text | Id::MediumText | Id::LongText
        )
    }

    pub const fn is_blob(self) -> bool {
        matches!(
            self,
            Id::TinyBlob | Id::Blob | Id::MediumBlob | Id::LongBlob
        )
    }

    pub const fn lob_max_bytes(self) -> Option<u32> {
        Some(match self {
            Id::TinyText | Id::TinyBlob => (1 << 8) - 1,
            Id::Text | Id::Blob => (1 << 16) - 1,
            Id::MediumText | Id::MediumBlob => (1 << 24) - 1,
            Id::LongText | Id::LongBlob => (1 << 29) - 2,
            _ => return None,
        })
    }

    pub fn text_for_width(chars: u32, charset: CharacterSet) -> Result<Self, u32> {
        Self::lob_tier(chars, charset.max_bytes_per_char().into(),
            [Id::TinyText, Id::Text, Id::MediumText, Id::LongText])
    }

    pub fn blob_for_width(bytes: u32) -> Result<Self, u32> {
        Self::lob_tier(bytes, 1, [Id::TinyBlob, Id::Blob, Id::MediumBlob, Id::LongBlob])
    }

    // Each declaration threshold includes one byte above the assignment limit.
    fn lob_tier(width: u32, unit: u32, tiers: [Id; 4]) -> Result<Self, u32> {
        if width == 0 {
            return Ok(tiers[1]);
        }
        let limit = (tiers[3].lob_max_bytes().unwrap() + 1) / unit;
        tiers.into_iter()
            .find(|id| width <= (id.lob_max_bytes().unwrap() + 1) / unit)
            .ok_or(limit)
    }

    pub const fn blob_id(self) -> Option<Self> {
        Some(match self {
            Id::TinyText | Id::TinyBlob => Id::TinyBlob,
            Id::Text | Id::Blob => Id::Blob,
            Id::MediumText | Id::MediumBlob => Id::MediumBlob,
            Id::LongText | Id::LongBlob => Id::LongBlob,
            _ => return None,
        })
    }

    pub const fn is_enum_or_set(self) -> bool {
        matches!(self, Id::Enum | Id::Set)
    }

    pub const fn is_numeric(self) -> bool {
        self.integer_id().is_some()
            || matches!(
                self,
                Id::F32 | Id::F64 | Id::UnsignedF32 | Id::UnsignedF64 | Id::Decimal
            )
    }

    pub const fn is_signed_integer(self) -> bool {
        matches!(self, Id::I8 | Id::I16 | Id::I24 | Id::I32 | Id::I64)
    }

    pub const fn is_unsigned_integer(self) -> bool {
        matches!(self, Id::U8 | Id::U16 | Id::U24 | Id::U32 | Id::U64)
    }

    pub const fn integer_bits(self) -> Option<u8> {
        Some(match self {
            Self::I8 | Self::U8 => 8,
            Self::I16 | Self::U16 => 16,
            Self::I24 | Self::U24 => 24,
            Self::I32 | Self::U32 => 32,
            Self::I64 | Self::U64 => 64,
            _ => return None,
        })
    }

    pub const fn from_integer_bits(bits: u8, unsigned: bool) -> Option<Self> {
        Some(match (bits, unsigned) {
            (8, false) => Self::I8,
            (16, false) => Self::I16,
            (24, false) => Self::I24,
            (32, false) => Self::I32,
            (64, false) => Self::I64,
            (8, true) => Self::U8,
            (16, true) => Self::U16,
            (24, true) => Self::U24,
            (32, true) => Self::U32,
            (64, true) => Self::U64,
            _ => return None,
        })
    }

    pub const fn integer_bounds(self) -> Option<(i128, i128)> {
        let Some(bits) = self.integer_bits() else {
            return None;
        };
        let limit = 1_i128 << bits;
        Some(if self.is_signed_integer() {
            (-limit / 2, limit / 2 - 1)
        } else {
            (0, limit - 1)
        })
    }

    pub const fn integer_id(self) -> Option<Self> {
        if self.integer_bits().is_some() {
            Some(self)
        } else {
            None
        }
    }
}

mod definition;
use definition::{Definition, TypeRef};

/// Extra information associated with one SQL declaration. All parameters of a
/// kind live together, including string lengths and ordered ENUM/SET labels.
#[derive(Debug, Eq, PartialEq, Hash)]
enum LogicalTypeInfo {
    None,
    Bit {
        width: u8,
    },
    Decimal {
        precision: u8,
        scale: u8,
    },
    FloatingFixed {
        digits: u8,
        scale: u8,
    },
    FloatingExpression {
        scale: u8,
    },
    FractionalSeconds {
        precision: u8,
    },
    Character {
        max_chars: u32,
        collation: TextCollation,
    },
    Binary {
        max_bytes: u32,
    },
    Text {
        collation: TextCollation,
    },
    EnumSet {
        labels: Arc<[Arc<[u8]>]>,
        collation: TextCollation,
    },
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

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum DecimalDeclarationError {
    ZeroPrecision,
    PrecisionTooLarge,
    ScaleTooLarge,
    ScaleExceedsPrecision,
}

impl LogicalType {
    pub const MAX_DECIMAL_PRECISION: u8 = 65;
    pub const MAX_DECIMAL_SCALE: u8 = 30;

    pub const NULL: Self = builtin!(Null);
    pub const I8: Self = builtin!(I8);
    pub const I16: Self = builtin!(I16);
    pub const I24: Self = builtin!(I24);
    pub const I32: Self = builtin!(I32);
    pub const I64: Self = builtin!(I64);
    pub const U8: Self = builtin!(U8);
    pub const U16: Self = builtin!(U16);
    pub const U24: Self = builtin!(U24);
    pub const U32: Self = builtin!(U32);
    pub const U64: Self = builtin!(U64);
    pub const F32: Self = builtin!(F32);
    pub const F64: Self = builtin!(F64);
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

    /// Choose a signed coefficient that holds every value of this declaration.
    const fn decimal_physical_type(precision: u8) -> PhysicalType {
        match precision {
            1..=9 => PhysicalType::I32,
            10..=18 => PhysicalType::I64,
            19..=38 => PhysicalType::I128,
            _ => PhysicalType::I256,
        }
    }

    pub const fn physical_type(&self) -> PhysicalType {
        use LogicalTypeId::*;
        match self.id() {
            Null => PhysicalType::Null,
            I8 | I16 | I24 | I32 | I64 => PhysicalType::I64,
            U8 | U16 | U24 | U32 | U64 | Bit => PhysicalType::U64,
            F32 | UnsignedF32 => PhysicalType::F32,
            F64 | UnsignedF64 => PhysicalType::F64,
            Decimal => Self::decimal_physical_type(
                self.decimal_precision().expect("DECIMAL has a declaration"),
            ),
            // Native date offsets count days, times and timestamps use microseconds.
            Date => PhysicalType::I32,
            DateTime | Time | Timestamp => PhysicalType::I64,
            Year | Enum => PhysicalType::U16,
            Set => PhysicalType::U64,
            Char | Varchar | TinyText | Text | MediumText | LongText | Binary | Varbinary
            | TinyBlob | Blob | MediumBlob | LongBlob | Json | Geometry => PhysicalType::Bytes,
        }
    }

    pub const fn is_integer(&self) -> bool {
        self.integer_id().is_some()
    }

    pub const fn is_floating(&self) -> bool {
        matches!(
            self.id(),
            Id::F32 | Id::F64 | Id::UnsignedF32 | Id::UnsignedF64
        )
    }

    pub const fn is_temporal(&self) -> bool {
        matches!(
            self.id(),
            Id::Date | Id::DateTime | Id::Time | Id::Timestamp | Id::Year
        )
    }

    pub const fn is_lob(&self) -> bool {
        self.id().lob_max_bytes().is_some()
    }
    pub const fn is_binary_string(&self) -> bool {
        self.binary_width().is_some() || self.id().is_blob()
    }

    pub const fn text_collation(&self) -> Option<TextCollation> {
        match self.definition.get().info {
            LogicalTypeInfo::Character { collation, .. } | LogicalTypeInfo::Text { collation } => {
                Some(collation)
            }
            _ => None,
        }
    }

    pub const fn integer_bits(&self) -> Option<u8> {
        self.id().integer_bits()
    }
    pub const fn integer_bounds(&self) -> Option<(i128, i128)> {
        self.id().integer_bounds()
    }

    pub const fn integer(id: LogicalTypeId) -> Option<Self> {
        Some(match id {
            Id::I8 => Self::I8,
            Id::I16 => Self::I16,
            Id::I24 => Self::I24,
            Id::I32 => Self::I32,
            Id::I64 => Self::I64,
            Id::U8 => Self::U8,
            Id::U16 => Self::U16,
            Id::U24 => Self::U24,
            Id::U32 => Self::U32,
            Id::U64 => Self::U64,
            _ => return None,
        })
    }

    pub const fn integer_id(&self) -> Option<LogicalTypeId> {
        self.id().integer_id()
    }

    pub fn bit(width: u8) -> Option<Self> {
        Self::bit_max(width)?;
        Some(Self::with_info(Id::Bit, LogicalTypeInfo::Bit { width }))
    }

    pub fn declare_bit(width: u64) -> Option<Self> {
        Self::bit(u8::try_from(width.max(1)).ok()?)
    }

    pub const fn bit_max(width: u8) -> Option<u64> {
        if width == 0 || width > 64 {
            None
        } else {
            Some(u64::MAX >> (64 - width))
        }
    }

    pub const fn bit_width(&self) -> Option<u8> {
        match self.definition.get().info {
            LogicalTypeInfo::Bit { width } => Some(width),
            _ => None,
        }
    }

    /// Normalize the SQL spelling DECIMAL(0,0) and retain diagnostic order.
    pub fn declare_decimal(precision: u64, scale: u64) -> Result<Self, DecimalDeclarationError> {
        use DecimalDeclarationError::*;
        if precision > u64::from(Self::MAX_DECIMAL_PRECISION) {
            return Err(PrecisionTooLarge);
        }
        if scale > u64::from(Self::MAX_DECIMAL_SCALE) {
            return Err(ScaleTooLarge);
        }
        if scale > precision {
            return Err(ScaleExceedsPrecision);
        }
        let precision = if precision == 0 { 10 } else { precision as u8 };
        Ok(Self::with_info(
            Id::Decimal,
            LogicalTypeInfo::Decimal {
                precision,
                scale: scale as u8,
            },
        ))
    }

    pub fn decimal(precision: u8, scale: u8) -> Result<Self, DecimalDeclarationError> {
        if precision == 0 {
            return Err(DecimalDeclarationError::ZeroPrecision);
        }
        Self::declare_decimal(precision.into(), scale.into())
    }

    pub const fn decimal_parts(&self) -> Option<(u8, u8)> {
        match self.definition.get().info {
            LogicalTypeInfo::Decimal { precision, scale } => Some((precision, scale)),
            _ => None,
        }
    }

    pub const fn decimal_precision(&self) -> Option<u8> {
        match self.decimal_parts() {
            Some((precision, _)) => Some(precision),
            None => None,
        }
    }

    pub fn decimal_scale(&self) -> Option<u8> {
        self.decimal_parts().map(|(_, scale)| scale)
    }

    pub const UNSIGNED_F32: Self = builtin!(UnsignedF32);
    pub const UNSIGNED_F64: Self = builtin!(UnsignedF64);
    pub const MAX_FLOATING_SCALE: u8 = 30;
    pub const MAX_FRACTIONAL_SECONDS: u8 = 6;

    fn unscaled_float(id: Id) -> Option<Self> {
        Some(match id {
            Id::F32 => Self::F32,
            Id::F64 => Self::F64,
            Id::UnsignedF32 => Self::UNSIGNED_F32,
            Id::UnsignedF64 => Self::UNSIGNED_F64,
            _ => return None,
        })
    }

    pub fn declare_floating(
        id: Id,
        precision: u64,
        scale: Option<u64>,
    ) -> Result<Self, FloatingDeclarationError> {
        use FloatingDeclarationError::*;
        let unscaled = Self::unscaled_float(id).ok_or(BinaryPrecision)?;
        if let Some(scale) = scale {
            if scale > u64::from(Self::MAX_FLOATING_SCALE) {
                return Err(ScaleTooLarge);
            }
            if precision > u64::from(u8::MAX) || precision == 0 && scale == 0 {
                return Err(DisplayWidth);
            }
            if precision < scale {
                return Err(ScaleExceedsPrecision);
            }
            return Ok(Self::with_info(
                id,
                LogicalTypeInfo::FloatingFixed {
                    digits: precision as u8,
                    scale: scale as u8,
                },
            ));
        }
        if precision > 53 {
            return Err(BinaryPrecision);
        }
        Ok(if id == Id::F32 && precision > 24 {
            Self::F64
        } else {
            unscaled
        })
    }

    pub fn computed_floating(id: Id, scale: Option<u8>) -> Option<Self> {
        let unscaled = Self::unscaled_float(id)?;
        Some(
            if let Some(scale) = scale.filter(|&s| s <= Self::MAX_FLOATING_SCALE) {
                Self::with_info(id, LogicalTypeInfo::FloatingExpression { scale })
            } else {
                unscaled
            },
        )
    }

    pub const fn floating_scale(&self) -> Option<u8> {
        match self.definition.get().info {
            LogicalTypeInfo::FloatingFixed { scale, .. }
            | LogicalTypeInfo::FloatingExpression { scale } => Some(scale),
            _ => None,
        }
    }

    pub const fn floating_fixed_digits(&self) -> Option<u8> {
        match self.definition.get().info {
            LogicalTypeInfo::FloatingFixed { digits, .. } => Some(digits),
            _ => None,
        }
    }

    pub fn check_fractional_seconds(digits: u64) -> Option<u8> {
        (digits <= u64::from(Self::MAX_FRACTIONAL_SECONDS)).then_some(digits as u8)
    }

    fn fractional(id: Id, digits: u64) -> Option<Self> {
        let precision = Self::check_fractional_seconds(digits)?;
        Some(Self::with_info(
            id,
            LogicalTypeInfo::FractionalSeconds { precision },
        ))
    }

    pub fn datetime(digits: u64) -> Option<Self> {
        Self::fractional(Id::DateTime, digits)
    }
    pub fn timestamp(digits: u64) -> Option<Self> {
        Self::fractional(Id::Timestamp, digits)
    }
    pub fn time(digits: u64) -> Option<Self> {
        Self::fractional(Id::Time, digits)
    }

    pub const fn fractional_seconds_precision(&self) -> Option<u8> {
        match self.definition.get().info {
            LogicalTypeInfo::FractionalSeconds { precision } => Some(precision),
            _ => None,
        }
    }

    pub fn common_temporal_type(&self, other: &Self) -> Option<Self> {
        use LogicalTypeId::*;
        let precision = self
            .fractional_seconds_precision()
            .max(other.fractional_seconds_precision())
            .unwrap_or(0);
        match (self.id(), other.id()) {
            (Date, Date) | (Year, Year) => Some(self.clone()),
            (Time, Time) => Self::time(precision.into()),
            (Timestamp, Timestamp) => Self::timestamp(precision.into()),
            (Date | DateTime | Timestamp, Date | DateTime | Timestamp) => {
                Self::datetime(precision.into())
            }
            _ => None,
        }
    }

    pub const MAX_CHAR_WIDTH: u32 = 256;
    pub const MAX_VARBINARY_BYTES: u32 = 65_535;

    pub fn char(max_chars: u32, collation: TextCollation) -> Self {
        Self::with_info(
            Id::Char,
            LogicalTypeInfo::Character {
                max_chars,
                collation,
            },
        )
    }

    pub fn varchar(max_chars: u32, collation: TextCollation) -> Self {
        Self::with_info(
            Id::Varchar,
            LogicalTypeInfo::Character {
                max_chars,
                collation,
            },
        )
    }

    pub const fn max_chars(&self) -> Option<u32> {
        match self.definition.get().info {
            LogicalTypeInfo::Character { max_chars, .. } => Some(max_chars),
            _ => None,
        }
    }

    pub fn binary(max_bytes: u32) -> Self {
        Self::with_info(Id::Binary, LogicalTypeInfo::Binary { max_bytes })
    }

    pub fn varbinary(max_bytes: u32) -> Self {
        Self::with_info(Id::Varbinary, LogicalTypeInfo::Binary { max_bytes })
    }

    /// Width of BINARY and VARBINARY, excluding large objects.
    pub const fn binary_width(&self) -> Option<u32> {
        match self.definition.get().info {
            LogicalTypeInfo::Binary { max_bytes } => Some(max_bytes),
            _ => None,
        }
    }

    /// Declared width of a single unit, independent of the total LOB limit.
    pub const fn max_bytes_per_unit(&self) -> Option<u8> {
        if let Some(rule) = self.text_collation() {
            Some(rule.charset().max_bytes_per_char())
        } else if self.is_binary_string() {
            Some(1)
        } else {
            None
        }
    }

    pub const fn max_bytes(&self) -> Option<u32> {
        match self.definition.get().info {
            LogicalTypeInfo::Character { max_chars, collation, .. } => {
                max_chars.checked_mul(collation.charset().max_bytes_per_char() as u32)
            }
            LogicalTypeInfo::Binary { max_bytes } => Some(max_bytes),
            _ => self.id().lob_max_bytes(),
        }
    }

    pub fn text(id: Id, collation: TextCollation) -> Option<Self> {
        id.is_text_lob()
            .then(|| Self::with_info(id, LogicalTypeInfo::Text { collation }))
    }

    pub const fn blob(id: Id) -> Option<Self> {
        Some(match id {
            Id::TinyBlob => builtin!(TinyBlob),
            Id::Blob => builtin!(Blob),
            Id::MediumBlob => builtin!(MediumBlob),
            Id::LongBlob => builtin!(LongBlob),
            _ => return None,
        })
    }

    pub fn enumeration(labels: Vec<Arc<[u8]>>, collation: TextCollation) -> Option<Self> {
        if labels.is_empty() || labels.len() > u16::MAX as usize
            || labels.iter().any(|label| collation.charset().validate(label).is_err())
        {
            return None;
        }
        Some(Self::with_info(
            Id::Enum,
            LogicalTypeInfo::EnumSet {
                labels: labels.into(),
                collation,
            },
        ))
    }

    pub fn set(labels: Vec<Arc<[u8]>>, collation: TextCollation) -> Option<Self> {
        if labels.is_empty() || labels.len() > u64::BITS as usize
            || labels.iter().any(|label| collation.charset().validate(label).is_err())
        {
            return None;
        }
        Some(Self::with_info(
            Id::Set,
            LogicalTypeInfo::EnumSet {
                labels: labels.into(),
                collation,
            },
        ))
    }

    /// Label positions are local to this ordered domain.
    pub fn labels(&self) -> Option<&[Arc<[u8]>]> {
        if let LogicalTypeInfo::EnumSet { labels, .. } = &self.definition.get().info {
            Some(labels)
        } else {
            None
        }
    }

    pub fn collation(&self) -> Option<TextCollation> {
        match self.definition.get().info {
            LogicalTypeInfo::EnumSet { collation, .. } => Some(collation),
            _ => self.text_collation(),
        }
    }
}

#[cfg(test)]
mod tests;

impl std::hash::Hash for LogicalType {
    fn hash<H: std::hash::Hasher>(&self, state: &mut H) {
        self.id().hash(state);
        self.definition.get().info.hash(state);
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
