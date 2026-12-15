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

//! Owned SQL declarations. Catalog identity, use-site modifiers and collations
//! travel together. Only variable-sized definitions require shared storage.

use crate::{Builtin, FloatingDeclarationError, IntegerWidth, LobSize, Oid, PhysicalType};
use charset::TextCollation;
use std::sync::Arc;

mod catalog;
mod info;
mod repr;
mod stored;
pub use catalog::NumericSpec;
pub use info::{EnumMembers, FieldError, RecordField, TypeInfo};
use repr::{Native, Repr};
use stored::Declaration;

/// A SQL declaration. Copies of variable-size definitions share ownership.
#[derive(Clone, Eq, PartialEq, Hash, serde::Deserialize)]
#[serde(try_from = "Declaration")]
#[repr(transparent)]
pub struct LogicalType(Repr);

#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash, serde::Serialize, serde::Deserialize)]
enum FloatSpec {
    Unscaled,
    Fixed { digits: u8, scale: u8 },
    Computed { scale: u8 },
}

impl FloatSpec {
    // One byte each for the mode, the display width and the scale.
    const fn encode(self) -> u32 {
        match self {
            Self::Unscaled => 0,
            Self::Fixed { digits, scale } => u32::from_le_bytes([1, digits, scale, 0]),
            Self::Computed { scale } => u32::from_le_bytes([2, 0, scale, 0]),
        }
    }

    const fn decode(data: u32) -> Self {
        match data.to_le_bytes() {
            [0, ..] => Self::Unscaled,
            [1, digits, scale, _] => Self::Fixed { digits, scale },
            [2, _, scale, _] => Self::Computed { scale },
            _ => unreachable!(),
        }
    }
}

#[derive(Debug, Eq, PartialEq, Hash, serde::Serialize, serde::Deserialize)]
struct LabelDomain {
    labels: Box<[Arc<[u8]>]>,
    collation: TextCollation,
}

impl LabelDomain {
    fn new(labels: Vec<Arc<[u8]>>, collation: TextCollation, limit: usize) -> Option<Self> {
        let domain = Self {
            labels: labels.into_boxed_slice(),
            collation,
        };
        domain.valid(limit).then_some(domain)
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
    const fn native(tag: Native, data: u32) -> Self {
        Self(Repr::native(tag, data))
    }

    // Only exact catalog declarations, never a native type's wire alias.
    const fn catalog_builtin(&self) -> Option<Builtin> {
        match self.0.builtin_oid() {
            Some(oid) => Builtin::from_oid(oid),
            None => None,
        }
    }

    pub const MAX_DECIMAL_PRECISION: u8 = 65;
    pub const MAX_DECIMAL_SCALE: u8 = 30;

    pub const NULL: Self = Self::native(Native::Null, 0);
    pub const NUMERIC: Self = Builtin::Numeric.logical_type();
    pub const I8: Self = Self::native(Native::I8, 0);
    pub const I16: Self = Builtin::Int2.logical_type();
    pub const I24: Self = Self::native(Native::I24, 0);
    pub const I32: Self = Builtin::Int4.logical_type();
    pub const I64: Self = Builtin::Int8.logical_type();
    pub const U8: Self = Self::native(Native::U8, 0);
    pub const U16: Self = Self::native(Native::U16, 0);
    pub const U24: Self = Self::native(Native::U24, 0);
    pub const U32: Self = Self::native(Native::U32, 0);
    pub const U64: Self = Self::native(Native::U64, 0);
    pub const F32: Self = Builtin::Float4.logical_type();
    pub const F64: Self = Builtin::Float8.logical_type();
    pub const DATE: Self = Self::native(Native::Date, 0);
    pub const DATETIME: Self = Self::native(Native::DateTime, 0);
    pub const TIMESTAMP: Self = Self::native(Native::Timestamp, 0);
    pub const TIME: Self = Self::native(Native::Time, 0);
    pub const YEAR: Self = Self::native(Native::Year, 0);
    pub const JSON: Self = Self::native(Native::Json, 0);
    pub const GEOMETRY: Self = Self::native(Native::Geometry, 0);

    /// Layout of one scalar payload. A record has a layout per field, and
    /// an opaque declaration has no known layout. Both return None here.
    #[inline]
    pub fn physical_type(&self) -> Option<PhysicalType> {
        use PhysicalType as P;
        if let Some(tag) = self.0.native_tag() {
            use Native::*;
            return Some(match tag {
                Null => P::Null,
                I8 | I24 | Time | Timestamp | DateTime => P::I64,
                U8 | U16 | U24 | U32 | U64 | Bit => P::U64,
                F32 | UnsignedF32 => P::F32,
                F64 | UnsignedF64 => P::F64,
                Date => P::I32,
                Year => P::U16,
                Char | Varchar | Binary | Varbinary | TinyText | Text | MediumText | LongText
                | TinyBlob | Blob | MediumBlob | LongBlob | Json | Geometry => P::Bytes,
            });
        }
        if let Some(builtin) = self.catalog_builtin() {
            use Builtin::*;
            return Some(match builtin {
                Bool | Int2 | Int4 | Int8 | Oid | Regproc | Regtype => P::I64,
                Float4 => P::F32,
                Float8 => P::F64,
                Numeric => match self.numeric_spec().map(|spec| spec.precision) {
                    Some(1..=9) => P::I32,
                    Some(10..=18) => P::I64,
                    Some(19..=38) => P::I128,
                    Some(39..=76) => P::I256,
                    _ => P::Bytes,
                },
                Bpchar | Bytea | Text | Name | Varchar | Char | Any | Unknown | PgNodeTree
                | Int2Vector | OidVector | Int4Array => P::Bytes,
            });
        }
        match self.0.definition()? {
            Declaration::Enum(_) => Some(P::U16),
            Declaration::Set(_) => Some(P::U64),
            Declaration::Shared(TypeInfo::NamedEnum { .. }) => Some(P::U32),
            _ => None,
        }
    }

    /// Check the whole declaration when building a value or projection.
    /// An empty ROW() is valid. An opaque field at any depth is not.
    pub fn has_value_layout(&self) -> bool {
        match self.fields() {
            Some(fields) => fields
                .iter()
                .all(|field| field.logical_type.has_value_layout()),
            None => self.physical_type().is_some(),
        }
    }

    /// Width and sign of the integer carrier used by scalar and column
    /// conversions. BOOL and OID aliases retain their own SQL domains.
    pub const fn integer_width(&self) -> Option<IntegerWidth> {
        use IntegerWidth as W;
        Some(match self.0.native_tag() {
            Some(Native::I8) => W::I8,
            Some(Native::I24) => W::I24,
            Some(Native::U8) => W::U8,
            Some(Native::U16) => W::U16,
            Some(Native::U24) => W::U24,
            Some(Native::U32) => W::U32,
            Some(Native::U64) => W::U64,
            Some(_) => return None,
            None => match self.catalog_builtin() {
                Some(Builtin::Bool) => W::I8,
                Some(Builtin::Int2) => W::I16,
                Some(Builtin::Int4) => W::I32,
                Some(Builtin::Int8 | Builtin::Oid | Builtin::Regproc | Builtin::Regtype) => W::I64,
                _ => return None,
            },
        })
    }

    pub const fn integer(width: IntegerWidth) -> Self {
        match width {
            IntegerWidth::I8 => Self::I8,
            IntegerWidth::I16 => Self::I16,
            IntegerWidth::I24 => Self::I24,
            IntegerWidth::I32 => Self::I32,
            IntegerWidth::I64 => Self::I64,
            IntegerWidth::U8 => Self::U8,
            IntegerWidth::U16 => Self::U16,
            IntegerWidth::U24 => Self::U24,
            IntegerWidth::U32 => Self::U32,
            IntegerWidth::U64 => Self::U64,
        }
    }

    pub fn integer_bits(&self) -> Option<u8> {
        self.integer_width().map(IntegerWidth::bits)
    }
    pub fn integer_bounds(&self) -> Option<(i128, i128)> {
        self.integer_width().map(IntegerWidth::bounds)
    }
    pub fn is_integer(&self) -> bool {
        self.integer_width().is_some()
    }
    pub fn is_signed_integer(&self) -> bool {
        self.integer_width()
            .is_some_and(IntegerWidth::is_signed_integer)
    }
    pub fn is_unsigned_integer(&self) -> bool {
        self.integer_width()
            .is_some_and(IntegerWidth::is_unsigned_integer)
    }
    pub const fn is_decimal(&self) -> bool {
        matches!(self.catalog_builtin(), Some(Builtin::Numeric))
    }
    pub fn is_numeric(&self) -> bool {
        self.is_integer() || self.is_decimal() || self.is_floating()
    }
    pub fn is_f32(&self) -> bool {
        matches!(self.0.native_tag(), Some(Native::F32 | Native::UnsignedF32))
            || matches!(self.catalog_builtin(), Some(Builtin::Float4))
    }
    pub fn is_f64(&self) -> bool {
        matches!(self.0.native_tag(), Some(Native::F64 | Native::UnsignedF64))
            || matches!(self.catalog_builtin(), Some(Builtin::Float8))
    }
    pub fn is_unsigned_float(&self) -> bool {
        matches!(
            self.0.native_tag(),
            Some(Native::UnsignedF32 | Native::UnsignedF64)
        )
    }
    pub fn is_floating(&self) -> bool {
        self.is_f32() || self.is_f64()
    }
    pub fn is_temporal(&self) -> bool {
        matches!(
            self.0.native_tag(),
            Some(Native::Date | Native::Time | Native::Timestamp | Native::DateTime | Native::Year)
        )
    }
    pub fn is_enum(&self) -> bool {
        matches!(self.0.definition(), Some(Declaration::Enum(_)))
    }
    pub fn is_set(&self) -> bool {
        matches!(self.0.definition(), Some(Declaration::Set(_)))
    }
    pub fn is_enum_or_set(&self) -> bool {
        self.labels().is_some()
    }
    pub fn is_named_enum(&self) -> bool {
        self.enum_members().is_some()
    }
    pub fn is_record(&self) -> bool {
        self.fields().is_some()
    }
    pub const fn is_date(&self) -> bool {
        matches!(self.0.native_tag(), Some(Native::Date))
    }
    pub const fn is_time(&self) -> bool {
        matches!(self.0.native_tag(), Some(Native::Time))
    }
    pub const fn is_timestamp(&self) -> bool {
        matches!(self.0.native_tag(), Some(Native::Timestamp))
    }
    pub const fn is_datetime(&self) -> bool {
        matches!(self.0.native_tag(), Some(Native::DateTime))
    }
    pub const fn is_year(&self) -> bool {
        matches!(self.0.native_tag(), Some(Native::Year))
    }
    pub const fn is_json(&self) -> bool {
        matches!(self.0.native_tag(), Some(Native::Json))
    }
    pub const fn is_geometry(&self) -> bool {
        matches!(self.0.native_tag(), Some(Native::Geometry))
    }
    pub const fn is_null(&self) -> bool {
        matches!(self.0.native_tag(), Some(Native::Null))
    }
    pub const fn is_bit(&self) -> bool {
        matches!(self.0.native_tag(), Some(Native::Bit))
    }
    pub const fn is_fixed_binary(&self) -> bool {
        matches!(self.0.native_tag(), Some(Native::Binary))
    }

    pub fn is_char(&self) -> bool {
        matches!(self.0.native_tag(), Some(Native::Char))
            || matches!(self.catalog_builtin(), Some(Builtin::Bpchar))
    }
    /// Variable character semantics, including catalog types such as
    /// NAME and TEXT. Inspect builtin() for their exact catalog identity.
    pub fn is_varchar(&self) -> bool {
        use Builtin::*;
        matches!(self.0.native_tag(), Some(Native::Varchar))
            || matches!(
                self.catalog_builtin(),
                Some(
                    Text | Name
                        | Varchar
                        | Char
                        | Any
                        | Unknown
                        | PgNodeTree
                        | Int2Vector
                        | OidVector
                        | Int4Array
                )
            )
    }
    pub fn is_varbinary(&self) -> bool {
        matches!(self.0.native_tag(), Some(Native::Varbinary))
            || matches!(self.catalog_builtin(), Some(Builtin::Bytea))
    }
    pub fn is_text(&self) -> bool {
        self.is_char() || self.is_varchar() || self.is_text_lob()
    }
    pub fn is_text_lob(&self) -> bool {
        matches!(
            self.0.native_tag(),
            Some(Native::TinyText | Native::Text | Native::MediumText | Native::LongText)
        )
    }
    pub fn is_blob(&self) -> bool {
        matches!(
            self.0.native_tag(),
            Some(Native::TinyBlob | Native::Blob | Native::MediumBlob | Native::LongBlob)
        )
    }
    pub fn is_lob(&self) -> bool {
        self.lob_size().is_some()
    }
    pub fn lob_size(&self) -> Option<LobSize> {
        use Native::*;
        Some(match self.0.native_tag()? {
            TinyText | TinyBlob => LobSize::Tiny,
            Text | Blob => LobSize::Normal,
            MediumText | MediumBlob => LobSize::Medium,
            LongText | LongBlob => LobSize::Long,
            _ => return None,
        })
    }
    pub fn is_binary_string(&self) -> bool {
        self.is_fixed_binary() || self.is_varbinary() || self.is_blob()
    }

    #[inline]
    pub fn text_collation(&self) -> Option<TextCollation> {
        self.is_text().then_some(TextCollation::C)
    }

    pub fn bit(width: u8) -> Option<Self> {
        Self::bit_max(width)?;
        Some(Self::native(Native::Bit, width.into()))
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
        match self.0.native_tag() {
            Some(Native::Bit) => Some(self.0.data() as u8),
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
        Self::numeric(precision.into(), scale as i16).ok_or(PrecisionTooLarge)
    }

    pub fn decimal(precision: u8, scale: u8) -> Result<Self, DecimalDeclarationError> {
        if precision == 0 {
            return Err(DecimalDeclarationError::ZeroPrecision);
        }
        Self::declare_decimal(precision.into(), scale.into())
    }

    #[inline]
    pub const fn decimal_parts(&self) -> Option<(u8, u8)> {
        let Some(spec) = self.numeric_spec() else {
            return None;
        };
        if spec.precision > Self::MAX_DECIMAL_PRECISION as u16
            || spec.scale < 0
            || spec.scale > Self::MAX_DECIMAL_SCALE as i16
            || spec.scale > spec.precision as i16
        {
            return None;
        }
        Some((spec.precision as u8, spec.scale as u8))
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

    pub const UNSIGNED_F32: Self = Self::native(Native::UnsignedF32, 0);
    pub const UNSIGNED_F64: Self = Self::native(Native::UnsignedF64, 0);
    pub const MAX_FLOATING_SCALE: u8 = 30;
    pub const MAX_FRACTIONAL_SECONDS: u8 = 6;

    fn floating(base: &Self, spec: FloatSpec) -> Option<Self> {
        let tag = match (base.is_f32(), base.is_f64(), base.is_unsigned_float()) {
            (true, _, true) => Native::UnsignedF32,
            (_, true, true) => Native::UnsignedF64,
            (true, _, false) if spec == FloatSpec::Unscaled => return Some(Self::F32),
            (_, true, false) if spec == FloatSpec::Unscaled => return Some(Self::F64),
            (true, _, false) => Native::F32,
            (_, true, false) => Native::F64,
            _ => return None,
        };
        Some(Self::native(tag, spec.encode()))
    }

    pub fn declare_floating(
        base: Self,
        precision: u64,
        scale: Option<u64>,
    ) -> Result<Self, FloatingDeclarationError> {
        use FloatingDeclarationError::*;
        let unscaled = Self::floating(&base, FloatSpec::Unscaled).ok_or(BinaryPrecision)?;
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
                &base,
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
        Ok(if unscaled == Self::F32 && precision > 24 {
            Self::F64
        } else {
            unscaled
        })
    }

    pub fn computed_floating(base: Self, scale: Option<u8>) -> Option<Self> {
        let spec = match scale {
            Some(scale) if scale <= Self::MAX_FLOATING_SCALE => FloatSpec::Computed { scale },
            _ => FloatSpec::Unscaled,
        };
        Self::floating(&base, spec)
    }

    const fn float_spec(&self) -> Option<FloatSpec> {
        match self.0.native_tag() {
            Some(Native::F32 | Native::F64 | Native::UnsignedF32 | Native::UnsignedF64) => {
                Some(FloatSpec::decode(self.0.data()))
            }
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
        Some(Self::native(
            Native::DateTime,
            Self::check_fractional_seconds(digits)?.into(),
        ))
    }
    pub fn timestamp(digits: u64) -> Option<Self> {
        Some(Self::native(
            Native::Timestamp,
            Self::check_fractional_seconds(digits)?.into(),
        ))
    }
    pub fn time(digits: u64) -> Option<Self> {
        Some(Self::native(
            Native::Time,
            Self::check_fractional_seconds(digits)?.into(),
        ))
    }

    pub const fn fractional_seconds_precision(&self) -> Option<u8> {
        match self.0.native_tag() {
            Some(Native::Time | Native::DateTime | Native::Timestamp) => Some(self.0.data() as u8),
            _ => None,
        }
    }

    pub fn common_temporal_type(&self, other: &Self) -> Option<Self> {
        use Native::*;
        let precision = self
            .fractional_seconds_precision()
            .max(other.fractional_seconds_precision())
            .unwrap_or(0);
        match (self.0.native_tag()?, other.0.native_tag()?) {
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
        Self::character(Builtin::Bpchar, max_chars, collation)
            .unwrap_or_else(|| Self::native(Native::Char, max_chars))
    }

    pub fn varchar(max_chars: u32, collation: TextCollation) -> Self {
        Self::character(Builtin::Varchar, max_chars, collation)
            .unwrap_or_else(|| Self::native(Native::Varchar, max_chars))
    }

    pub fn binary(max_bytes: u32) -> Self {
        Self::native(Native::Binary, max_bytes)
    }

    pub fn varbinary(max_bytes: u32) -> Self {
        Self::native(Native::Varbinary, max_bytes)
    }

    /// Width of BINARY and VARBINARY, excluding large objects.
    #[inline]
    pub const fn binary_width(&self) -> Option<u32> {
        match self.0.native_tag() {
            Some(Native::Binary | Native::Varbinary) => Some(self.0.data()),
            _ => None,
        }
    }

    /// Declared width of a single unit, independent of the total LOB limit.
    pub fn max_bytes_per_unit(&self) -> Option<u8> {
        if let Some(rule) = self.text_collation() {
            Some(rule.charset().max_bytes_per_char())
        } else if self.is_binary_string() {
            Some(1)
        } else {
            None
        }
    }

    pub fn max_bytes(&self) -> Option<u32> {
        if let Some(length) = self.max_chars() {
            return length.checked_mul(self.max_bytes_per_unit()?.into());
        }
        self.binary_width()
            .or_else(|| self.lob_size().map(LobSize::max_bytes))
    }

    pub fn text(size: LobSize, collation: TextCollation) -> Self {
        let oid = match collation {
            TextCollation::C => Oid::C_COLLATION,
        };
        Self::text_with_collation(size, oid).expect("valid native collation")
    }

    fn text_with_collation(size: LobSize, collation: Oid) -> Option<Self> {
        if !matches!(
            collation,
            Oid::C_COLLATION | Oid::DEFAULT_COLLATION | Oid::INVALID
        ) {
            return None;
        }
        let tag = match size {
            LobSize::Tiny => Native::TinyText,
            LobSize::Normal => Native::Text,
            LobSize::Medium => Native::MediumText,
            LobSize::Long => Native::LongText,
        };
        Some(Self::native(tag, collation.0))
    }

    pub const fn blob(size: LobSize) -> Self {
        let tag = match size {
            LobSize::Tiny => Native::TinyBlob,
            LobSize::Normal => Native::Blob,
            LobSize::Medium => Native::MediumBlob,
            LobSize::Long => Native::LongBlob,
        };
        Self::native(tag, 0)
    }

    pub fn enumeration(labels: Vec<Arc<[u8]>>, collation: TextCollation) -> Option<Self> {
        let domain = LabelDomain::new(labels, collation, u16::MAX as usize)?;
        Some(Self(Repr::shared(Declaration::Enum(domain))))
    }

    pub fn set(labels: Vec<Arc<[u8]>>, collation: TextCollation) -> Option<Self> {
        let domain = LabelDomain::new(labels, collation, u64::BITS as usize)?;
        Some(Self(Repr::shared(Declaration::Set(domain))))
    }

    /// Label positions are local to this ordered domain.
    pub fn labels(&self) -> Option<&[Arc<[u8]>]> {
        match self.0.definition() {
            Some(Declaration::Enum(domain) | Declaration::Set(domain)) => Some(&domain.labels),
            _ => None,
        }
    }

    pub fn collation(&self) -> Option<TextCollation> {
        match self.0.definition() {
            Some(Declaration::Enum(domain) | Declaration::Set(domain)) => Some(domain.collation),
            _ => self.text_collation(),
        }
    }

    /// Scale used by SQL numeric and temporal inference, or -1 when unspecified.
    pub fn scale(&self) -> i16 {
        if let Some(spec) = self.numeric_spec() {
            spec.scale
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

#[cfg(test)]
mod tests;
