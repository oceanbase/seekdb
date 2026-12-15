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

use crate::{Builtin, FloatingDeclarationError, Oid, PhysicalType, ValueKind};
use charset::TextCollation;
use std::sync::Arc;

mod catalog;
mod info;
mod repr;
mod stored;
pub use catalog::NumericSpec;
pub use info::{EnumMembers, FieldError, RecordField, TypeInfo};
use repr::Repr;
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
    /// Native operations can share a value family even when SQL identities
    /// differ. Check the full declaration before forwarding a typed value.
    #[inline]
    pub fn value_kind(&self) -> ValueKind {
        match self.0.definition() {
            Some(Declaration::Shared(info)) => info.kind(),
            Some(Declaration::Enum(_)) => ValueKind::Enum,
            Some(Declaration::Set(_)) => ValueKind::Set,
            Some(_) => unreachable!("only variable-size declarations are shared"),
            None => self.0.inline_kind(),
        }
    }

    const fn native(kind: ValueKind, data: u32) -> Self {
        Self(Repr::native(kind, data))
    }

    const fn native_kind(&self) -> Option<ValueKind> {
        if self.0.is_native() {
            Some(self.0.inline_kind())
        } else {
            None
        }
    }

    pub const MAX_DECIMAL_PRECISION: u8 = 65;
    pub const MAX_DECIMAL_SCALE: u8 = 30;

    pub const NULL: Self = Self::native(ValueKind::Null, 0);
    pub const I8: Self = Self::native(ValueKind::I8, 0);
    pub const I16: Self = Builtin::Int2.logical_type();
    pub const I24: Self = Self::native(ValueKind::I24, 0);
    pub const I32: Self = Builtin::Int4.logical_type();
    pub const I64: Self = Builtin::Int8.logical_type();
    pub const U8: Self = Self::native(ValueKind::U8, 0);
    pub const U16: Self = Self::native(ValueKind::U16, 0);
    pub const U24: Self = Self::native(ValueKind::U24, 0);
    pub const U32: Self = Self::native(ValueKind::U32, 0);
    pub const U64: Self = Self::native(ValueKind::U64, 0);
    pub const F32: Self = Builtin::Float4.logical_type();
    pub const F64: Self = Builtin::Float8.logical_type();
    pub const DATE: Self = Self::native(ValueKind::Date, 0);
    pub const YEAR: Self = Self::native(ValueKind::Year, 0);
    pub const JSON: Self = Self::native(ValueKind::Json, 0);
    pub const GEOMETRY: Self = Self::native(ValueKind::Geometry, 0);

    /// None means the catalog knows this declaration but this engine has
    /// no representation for its values. Check once when building a plan.
    #[inline]
    pub fn physical_type(&self) -> Option<PhysicalType> {
        match self.value_kind() {
            ValueKind::Decimal => Some(match self.numeric_spec().map(|spec| spec.precision) {
                Some(1..=9) => PhysicalType::I32,
                Some(10..=18) => PhysicalType::I64,
                Some(19..=38) => PhysicalType::I128,
                Some(39..=76) => PhysicalType::I256,
                _ => PhysicalType::Bytes,
            }),
            ValueKind::Record => {
                self.fields()?
                    .iter()
                    .try_for_each(|field| field.logical_type.physical_type().map(|_| ()))?;
                Some(PhysicalType::Struct)
            }
            other => other.physical_type(),
        }
    }

    pub fn is_integer(&self) -> bool {
        self.integer_kind().is_some()
    }

    pub fn is_floating(&self) -> bool {
        matches!(
            self.value_kind(),
            ValueKind::F32 | ValueKind::F64 | ValueKind::UnsignedF32 | ValueKind::UnsignedF64
        )
    }

    pub fn is_temporal(&self) -> bool {
        matches!(
            self.value_kind(),
            ValueKind::Date
                | ValueKind::DateTime
                | ValueKind::Time
                | ValueKind::Timestamp
                | ValueKind::Year
        )
    }

    pub fn is_lob(&self) -> bool {
        self.value_kind().lob_max_bytes().is_some()
    }
    pub fn is_binary_string(&self) -> bool {
        matches!(self.value_kind(), ValueKind::Binary | ValueKind::Varbinary)
            || self.value_kind().is_blob()
    }

    #[inline]
    pub fn text_collation(&self) -> Option<TextCollation> {
        self.value_kind().is_text().then_some(TextCollation::C)
    }

    pub fn integer_bits(&self) -> Option<u8> {
        self.value_kind().integer_bits()
    }
    pub fn integer_bounds(&self) -> Option<(i128, i128)> {
        self.value_kind().integer_bounds()
    }

    pub const fn integer(id: ValueKind) -> Option<Self> {
        Some(match id {
            ValueKind::I8 => Self::I8,
            ValueKind::I16 => Self::I16,
            ValueKind::I24 => Self::I24,
            ValueKind::I32 => Self::I32,
            ValueKind::I64 => Self::I64,
            ValueKind::U8 => Self::U8,
            ValueKind::U16 => Self::U16,
            ValueKind::U24 => Self::U24,
            ValueKind::U32 => Self::U32,
            ValueKind::U64 => Self::U64,
            _ => return None,
        })
    }

    pub fn integer_kind(&self) -> Option<ValueKind> {
        self.value_kind().integer_kind()
    }

    pub fn bit(width: u8) -> Option<Self> {
        Self::bit_max(width)?;
        Some(Self::native(ValueKind::Bit, width.into()))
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
        match self.native_kind() {
            Some(ValueKind::Bit) => Some(self.0.data() as u8),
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

    pub const UNSIGNED_F32: Self = Self::native(ValueKind::UnsignedF32, 0);
    pub const UNSIGNED_F64: Self = Self::native(ValueKind::UnsignedF64, 0);
    pub const MAX_FLOATING_SCALE: u8 = 30;
    pub const MAX_FRACTIONAL_SECONDS: u8 = 6;

    fn floating(id: ValueKind, spec: FloatSpec) -> Option<Self> {
        match id {
            ValueKind::F32 if spec == FloatSpec::Unscaled => Some(Self::F32),
            ValueKind::F64 if spec == FloatSpec::Unscaled => Some(Self::F64),
            ValueKind::F32 | ValueKind::F64 | ValueKind::UnsignedF32 | ValueKind::UnsignedF64 => {
                Some(Self::native(id, spec.encode()))
            }
            _ => None,
        }
    }

    pub fn declare_floating(
        id: ValueKind,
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
        Ok(if id == ValueKind::F32 && precision > 24 {
            Self::F64
        } else {
            unscaled
        })
    }

    pub fn computed_floating(id: ValueKind, scale: Option<u8>) -> Option<Self> {
        let spec = match scale {
            Some(scale) if scale <= Self::MAX_FLOATING_SCALE => FloatSpec::Computed { scale },
            _ => FloatSpec::Unscaled,
        };
        Self::floating(id, spec)
    }

    const fn float_spec(&self) -> Option<FloatSpec> {
        match self.native_kind() {
            Some(
                ValueKind::F32 | ValueKind::F64 | ValueKind::UnsignedF32 | ValueKind::UnsignedF64,
            ) => Some(FloatSpec::decode(self.0.data())),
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
            ValueKind::DateTime,
            Self::check_fractional_seconds(digits)?.into(),
        ))
    }
    pub fn timestamp(digits: u64) -> Option<Self> {
        Some(Self::native(
            ValueKind::Timestamp,
            Self::check_fractional_seconds(digits)?.into(),
        ))
    }
    pub fn time(digits: u64) -> Option<Self> {
        Some(Self::native(
            ValueKind::Time,
            Self::check_fractional_seconds(digits)?.into(),
        ))
    }

    pub const fn fractional_seconds_precision(&self) -> Option<u8> {
        match self.native_kind() {
            Some(ValueKind::Time | ValueKind::DateTime | ValueKind::Timestamp) => {
                Some(self.0.data() as u8)
            }
            _ => None,
        }
    }

    pub fn common_temporal_type(&self, other: &Self) -> Option<Self> {
        use ValueKind::*;
        let precision = self
            .fractional_seconds_precision()
            .max(other.fractional_seconds_precision())
            .unwrap_or(0);
        match (self.value_kind(), other.value_kind()) {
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
            .unwrap_or_else(|| Self::native(ValueKind::Char, max_chars))
    }

    pub fn varchar(max_chars: u32, collation: TextCollation) -> Self {
        Self::character(Builtin::Varchar, max_chars, collation)
            .unwrap_or_else(|| Self::native(ValueKind::Varchar, max_chars))
    }

    pub fn binary(max_bytes: u32) -> Self {
        Self::native(ValueKind::Binary, max_bytes)
    }

    pub fn varbinary(max_bytes: u32) -> Self {
        Self::native(ValueKind::Varbinary, max_bytes)
    }

    /// Width of BINARY and VARBINARY, excluding large objects.
    #[inline]
    pub const fn binary_width(&self) -> Option<u32> {
        match self.native_kind() {
            Some(ValueKind::Binary | ValueKind::Varbinary) => Some(self.0.data()),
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
            .or_else(|| self.value_kind().lob_max_bytes())
    }

    pub fn text(id: ValueKind, collation: TextCollation) -> Option<Self> {
        let oid = match collation {
            TextCollation::C => Oid::C_COLLATION,
        };
        Self::text_with_collation(id, oid)
    }

    fn text_with_collation(tier: ValueKind, collation: Oid) -> Option<Self> {
        if !tier.is_text_lob()
            || !matches!(
                collation,
                Oid::C_COLLATION | Oid::DEFAULT_COLLATION | Oid::INVALID
            )
        {
            return None;
        }
        Some(Self::native(tier, collation.0))
    }

    pub const fn blob(id: ValueKind) -> Option<Self> {
        Some(match id {
            ValueKind::TinyBlob => Self::native(ValueKind::TinyBlob, 0),
            ValueKind::Blob => Self::native(ValueKind::Blob, 0),
            ValueKind::MediumBlob => Self::native(ValueKind::MediumBlob, 0),
            ValueKind::LongBlob => Self::native(ValueKind::LongBlob, 0),
            _ => return None,
        })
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
