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

use crate::{FloatingDeclarationError, PhysicalType};
use charset::{CharacterSet, TextCollation};
use std::sync::Arc;
use LogicalTypeId as Id;

/// A validated SQL declaration. Only ENUM and SET share an ordered label domain.
/// All other parameters travel with the value, including lengths and collations.
#[derive(Clone, Debug, Eq, PartialEq, Hash, serde::Serialize, serde::Deserialize)]
#[serde(try_from = "TypeRepr")]
pub struct LogicalType(TypeRepr);

// Declare each SQL kind once. The public ID omits the private declaration fields.
macro_rules! define_logical_types {
    ($(
        $kind:ident $(($payload:ty))? $({ $($fields:tt)* })?
    ),+ $(,)?) => {
        /// SQL kind without declaration parameters. VARCHAR(10) and VARCHAR(20) share an ID.
        #[derive(Clone, Copy, Debug, Eq, PartialEq, Hash, serde::Serialize, serde::Deserialize)]
        #[repr(u8)]
        pub enum LogicalTypeId {
            $($kind,)+
        }

        #[derive(Clone, Debug, Eq, PartialEq, Hash, serde::Serialize, serde::Deserialize)]
        enum TypeRepr {
            $($kind $(($payload))? $({ $($fields)* })?,)+
        }

        impl LogicalType {
            #[inline]
            pub const fn id(&self) -> LogicalTypeId {
                match &self.0 {
                    $(TypeRepr::$kind { .. } => LogicalTypeId::$kind,)+
                }
            }
        }
    };
}

define_logical_types! {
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
    Bit { width: u8 },
    Decimal { precision: u8, scale: u8 },
    F32(FloatSpec),
    F64(FloatSpec),
    UnsignedF32(FloatSpec),
    UnsignedF64(FloatSpec),
    Date,
    DateTime { precision: u8 },
    Time { precision: u8 },
    Timestamp { precision: u8 },
    Year,
    Char { max_chars: u32, collation: TextCollation },
    Varchar { max_chars: u32, collation: TextCollation },
    Binary { max_bytes: u32 },
    Varbinary { max_bytes: u32 },
    TinyText(TextCollation),
    Text(TextCollation),
    MediumText(TextCollation),
    LongText(TextCollation),
    TinyBlob,
    Blob,
    MediumBlob,
    LongBlob,
    Json,
    Geometry,
    Enum(Arc<LabelDomain>),
    Set(Arc<LabelDomain>),
}

impl LogicalTypeId {
    /// The physical layout, if the SQL kind alone determines it.
    /// DECIMAL returns None because its coefficient width depends on precision.
    #[inline]
    pub const fn physical_type(self) -> Option<PhysicalType> {
        use LogicalTypeId::*;
        Some(match self {
            Null => PhysicalType::Null,
            I8 | I16 | I24 | I32 | I64 => PhysicalType::I64,
            U8 | U16 | U24 | U32 | U64 | Bit | Set => PhysicalType::U64,
            F32 | UnsignedF32 => PhysicalType::F32,
            F64 | UnsignedF64 => PhysicalType::F64,
            Decimal => return None,
            // Native date offsets count days, times and timestamps use microseconds.
            Date => PhysicalType::I32,
            DateTime | Time | Timestamp => PhysicalType::I64,
            Year | Enum => PhysicalType::U16,
            Char | Varchar | TinyText | Text | MediumText | LongText | Binary | Varbinary
            | TinyBlob | Blob | MediumBlob | LongBlob | Json | Geometry => PhysicalType::Bytes,
        })
    }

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
        Self::lob_tier(
            chars,
            charset.max_bytes_per_char().into(),
            [Id::TinyText, Id::Text, Id::MediumText, Id::LongText],
        )
    }

    pub fn blob_for_width(bytes: u32) -> Result<Self, u32> {
        Self::lob_tier(
            bytes,
            1,
            [Id::TinyBlob, Id::Blob, Id::MediumBlob, Id::LongBlob],
        )
    }

    // Each declaration threshold includes one byte above the assignment limit.
    fn lob_tier(width: u32, unit: u32, tiers: [Id; 4]) -> Result<Self, u32> {
        if width == 0 {
            return Ok(tiers[1]);
        }
        let limit = (tiers[3].lob_max_bytes().unwrap() + 1) / unit;
        tiers
            .into_iter()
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

#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash, serde::Serialize, serde::Deserialize)]
enum FloatSpec {
    Unscaled,
    Fixed { digits: u8, scale: u8 },
    Computed { scale: u8 },
}

#[derive(Debug, Eq, PartialEq, Hash, serde::Serialize, serde::Deserialize)]
struct LabelDomain {
    labels: Box<[Arc<[u8]>]>,
    collation: TextCollation,
}

impl LabelDomain {
    fn new(labels: Vec<Arc<[u8]>>, collation: TextCollation, limit: usize) -> Option<Arc<Self>> {
        let domain = Self {
            labels: labels.into_boxed_slice(),
            collation,
        };
        domain.valid(limit).then(|| Arc::new(domain))
    }

    fn valid(&self, limit: usize) -> bool {
        !self.labels.is_empty()
            && self.labels.len() <= limit
            && self
                .labels
                .iter()
                .all(|label| self.collation.charset().validate(label).is_ok())
    }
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

    pub const NULL: Self = Self(TypeRepr::Null);
    pub const I8: Self = Self(TypeRepr::I8);
    pub const I16: Self = Self(TypeRepr::I16);
    pub const I24: Self = Self(TypeRepr::I24);
    pub const I32: Self = Self(TypeRepr::I32);
    pub const I64: Self = Self(TypeRepr::I64);
    pub const U8: Self = Self(TypeRepr::U8);
    pub const U16: Self = Self(TypeRepr::U16);
    pub const U24: Self = Self(TypeRepr::U24);
    pub const U32: Self = Self(TypeRepr::U32);
    pub const U64: Self = Self(TypeRepr::U64);
    pub const F32: Self = Self(TypeRepr::F32(FloatSpec::Unscaled));
    pub const F64: Self = Self(TypeRepr::F64(FloatSpec::Unscaled));
    pub const DATE: Self = Self(TypeRepr::Date);
    pub const YEAR: Self = Self(TypeRepr::Year);
    pub const JSON: Self = Self(TypeRepr::Json);
    pub const GEOMETRY: Self = Self(TypeRepr::Geometry);

    /// Choose a signed coefficient that holds every value of this declaration.
    const fn decimal_physical_type(precision: u8) -> PhysicalType {
        match precision {
            1..=9 => PhysicalType::I32,
            10..=18 => PhysicalType::I64,
            19..=38 => PhysicalType::I128,
            _ => PhysicalType::I256,
        }
    }

    #[inline]
    pub const fn physical_type(&self) -> PhysicalType {
        match &self.0 {
            TypeRepr::Decimal { precision, .. } => Self::decimal_physical_type(*precision),
            _ => self
                .id()
                .physical_type()
                .expect("only DECIMAL needs precision"),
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

    #[inline]
    pub const fn text_collation(&self) -> Option<TextCollation> {
        use TypeRepr::*;
        match &self.0 {
            Char { collation, .. }
            | Varchar { collation, .. }
            | TinyText(collation)
            | Text(collation)
            | MediumText(collation)
            | LongText(collation) => Some(*collation),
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
        Some(Self(TypeRepr::Bit { width }))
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
        match &self.0 {
            TypeRepr::Bit { width } => Some(*width),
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
        Ok(Self(TypeRepr::Decimal {
            precision,
            scale: scale as u8,
        }))
    }

    pub fn decimal(precision: u8, scale: u8) -> Result<Self, DecimalDeclarationError> {
        if precision == 0 {
            return Err(DecimalDeclarationError::ZeroPrecision);
        }
        Self::declare_decimal(precision.into(), scale.into())
    }

    #[inline]
    pub const fn decimal_parts(&self) -> Option<(u8, u8)> {
        match &self.0 {
            TypeRepr::Decimal { precision, scale } => Some((*precision, *scale)),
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

    pub const UNSIGNED_F32: Self = Self(TypeRepr::UnsignedF32(FloatSpec::Unscaled));
    pub const UNSIGNED_F64: Self = Self(TypeRepr::UnsignedF64(FloatSpec::Unscaled));
    pub const MAX_FLOATING_SCALE: u8 = 30;
    pub const MAX_FRACTIONAL_SECONDS: u8 = 6;

    fn floating(id: Id, spec: FloatSpec) -> Option<Self> {
        Some(Self(match id {
            Id::F32 => TypeRepr::F32(spec),
            Id::F64 => TypeRepr::F64(spec),
            Id::UnsignedF32 => TypeRepr::UnsignedF32(spec),
            Id::UnsignedF64 => TypeRepr::UnsignedF64(spec),
            _ => return None,
        }))
    }

    pub fn declare_floating(
        id: Id,
        precision: u64,
        scale: Option<u64>,
    ) -> Result<Self, FloatingDeclarationError> {
        use FloatingDeclarationError::*;
        let unscaled = Self::floating(id, FloatSpec::Unscaled).ok_or(BinaryPrecision)?;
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
            return Self::floating(
                id,
                FloatSpec::Fixed {
                    digits: precision as u8,
                    scale: scale as u8,
                },
            )
            .ok_or(BinaryPrecision);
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
        let spec = match scale {
            Some(scale) if scale <= Self::MAX_FLOATING_SCALE => FloatSpec::Computed { scale },
            _ => FloatSpec::Unscaled,
        };
        Self::floating(id, spec)
    }

    const fn float_spec(&self) -> Option<FloatSpec> {
        use TypeRepr::*;
        match &self.0 {
            F32(spec) | F64(spec) | UnsignedF32(spec) | UnsignedF64(spec) => Some(*spec),
            _ => None,
        }
    }

    pub const fn floating_scale(&self) -> Option<u8> {
        match self.float_spec() {
            Some(FloatSpec::Fixed { scale, .. } | FloatSpec::Computed { scale }) => Some(scale),
            _ => None,
        }
    }

    pub const fn floating_fixed_digits(&self) -> Option<u8> {
        match self.float_spec() {
            Some(FloatSpec::Fixed { digits, .. }) => Some(digits),
            _ => None,
        }
    }

    pub fn check_fractional_seconds(digits: u64) -> Option<u8> {
        (digits <= u64::from(Self::MAX_FRACTIONAL_SECONDS)).then_some(digits as u8)
    }

    pub fn datetime(digits: u64) -> Option<Self> {
        Some(Self(TypeRepr::DateTime {
            precision: Self::check_fractional_seconds(digits)?,
        }))
    }
    pub fn timestamp(digits: u64) -> Option<Self> {
        Some(Self(TypeRepr::Timestamp {
            precision: Self::check_fractional_seconds(digits)?,
        }))
    }
    pub fn time(digits: u64) -> Option<Self> {
        Some(Self(TypeRepr::Time {
            precision: Self::check_fractional_seconds(digits)?,
        }))
    }

    pub const fn fractional_seconds_precision(&self) -> Option<u8> {
        match &self.0 {
            TypeRepr::Time { precision }
            | TypeRepr::DateTime { precision }
            | TypeRepr::Timestamp { precision } => Some(*precision),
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
        Self(TypeRepr::Char {
            max_chars,
            collation,
        })
    }

    pub fn varchar(max_chars: u32, collation: TextCollation) -> Self {
        Self(TypeRepr::Varchar {
            max_chars,
            collation,
        })
    }

    #[inline]
    pub const fn max_chars(&self) -> Option<u32> {
        match &self.0 {
            TypeRepr::Char { max_chars, .. } | TypeRepr::Varchar { max_chars, .. } => {
                Some(*max_chars)
            }
            _ => None,
        }
    }

    pub fn binary(max_bytes: u32) -> Self {
        Self(TypeRepr::Binary { max_bytes })
    }

    pub fn varbinary(max_bytes: u32) -> Self {
        Self(TypeRepr::Varbinary { max_bytes })
    }

    /// Width of BINARY and VARBINARY, excluding large objects.
    #[inline]
    pub const fn binary_width(&self) -> Option<u32> {
        match &self.0 {
            TypeRepr::Binary { max_bytes } | TypeRepr::Varbinary { max_bytes } => Some(*max_bytes),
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
        match &self.0 {
            TypeRepr::Char {
                max_chars,
                collation,
            }
            | TypeRepr::Varchar {
                max_chars,
                collation,
            } => max_chars.checked_mul(collation.charset().max_bytes_per_char() as u32),
            TypeRepr::Binary { max_bytes } | TypeRepr::Varbinary { max_bytes } => Some(*max_bytes),
            _ => self.id().lob_max_bytes(),
        }
    }

    pub fn text(id: Id, collation: TextCollation) -> Option<Self> {
        Some(Self(match id {
            Id::TinyText => TypeRepr::TinyText(collation),
            Id::Text => TypeRepr::Text(collation),
            Id::MediumText => TypeRepr::MediumText(collation),
            Id::LongText => TypeRepr::LongText(collation),
            _ => return None,
        }))
    }

    pub const fn blob(id: Id) -> Option<Self> {
        Some(match id {
            Id::TinyBlob => Self(TypeRepr::TinyBlob),
            Id::Blob => Self(TypeRepr::Blob),
            Id::MediumBlob => Self(TypeRepr::MediumBlob),
            Id::LongBlob => Self(TypeRepr::LongBlob),
            _ => return None,
        })
    }

    pub fn enumeration(labels: Vec<Arc<[u8]>>, collation: TextCollation) -> Option<Self> {
        let domain = LabelDomain::new(labels, collation, u16::MAX as usize)?;
        Some(Self(TypeRepr::Enum(domain)))
    }

    pub fn set(labels: Vec<Arc<[u8]>>, collation: TextCollation) -> Option<Self> {
        let domain = LabelDomain::new(labels, collation, u64::BITS as usize)?;
        Some(Self(TypeRepr::Set(domain)))
    }

    /// Label positions are local to this ordered domain.
    pub fn labels(&self) -> Option<&[Arc<[u8]>]> {
        match &self.0 {
            TypeRepr::Enum(domain) | TypeRepr::Set(domain) => Some(&domain.labels),
            _ => None,
        }
    }

    pub fn collation(&self) -> Option<TextCollation> {
        match &self.0 {
            TypeRepr::Enum(domain) | TypeRepr::Set(domain) => Some(domain.collation),
            _ => self.text_collation(),
        }
    }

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

// A stored view must obey the same bounds as a freshly bound declaration.
impl TryFrom<TypeRepr> for LogicalType {
    type Error = &'static str;

    fn try_from(repr: TypeRepr) -> Result<Self, Self::Error> {
        use TypeRepr::*;
        let declaration = Self(repr);
        let valid = match &declaration.0 {
            Bit { width } => Self::bit(*width).is_some(),
            Decimal { precision, scale } => Self::decimal(*precision, *scale).is_ok(),
            DateTime { precision } | Timestamp { precision } | Time { precision } => {
                Self::check_fractional_seconds((*precision).into()).is_some()
            }
            F32(spec) | F64(spec) | UnsignedF32(spec) | UnsignedF64(spec) => match spec {
                FloatSpec::Unscaled => true,
                FloatSpec::Computed { scale } => *scale <= Self::MAX_FLOATING_SCALE,
                FloatSpec::Fixed { digits, scale } => Self::declare_floating(
                    declaration.id(),
                    (*digits).into(),
                    Some((*scale).into()),
                )
                .is_ok(),
            },
            Enum(domain) => domain.valid(u16::MAX as usize),
            Set(domain) => domain.valid(u64::BITS as usize),
            _ => true,
        };
        valid
            .then_some(declaration)
            .ok_or("invalid SQL type declaration")
    }
}

#[cfg(test)]
mod tests;
