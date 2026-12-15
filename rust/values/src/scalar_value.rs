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

//! Self-contained SQL scalars. Frequently used declarations fit in the tag's
//! padding. Large payloads and ordered label sets retain their own owners.

use crate::record::RecordData;
use crate::{scalar_value_view::ByteFormat, temporal::Encoding};
use crate::{Decimal, DecimalRef, Error, ScalarValueView, Temporal, Truth};
use charset::TextCollation;
use std::sync::Arc;
use types::postgres::{Builtin, Oid};
use types::{IntegerWidth, LobSize, LogicalType, PhysicalType};

#[derive(Clone, Debug)]
pub struct ScalarValue(Repr);

#[derive(Clone, Debug)]
#[repr(u8)]
enum Repr {
    Null(LogicalType),
    Signed(&'static LogicalType, i64),
    Unsigned(IntegerWidth, u64),
    Float32(crate::scalar_value_view::FloatFormat, f32),
    Float64(crate::scalar_value_view::FloatFormat, f64),
    Bit(u8, u64),
    Temporal(Encoding, u8, i64),
    Enum(u16, LogicalType),
    NamedEnum(Oid, LogicalType),
    Record(Arc<(LogicalType, RecordData)>),
    Set(Arc<(LogicalType, u64)>),
    Decimal(Arc<(LogicalType, Decimal)>),
    ShortBinary {
        len: u8,
        max_bytes: u16,
        fixed: bool,

        bytes: [u8; 10],
    },
    ShortBlob {
        len: u8,
        size: LobSize,
        bytes: [u8; 12],
    },
    ShortVarchar {
        len: u8,
        text: TextCollation,
        max_chars: u32,
        bytes: [u8; 8],
    },
    ShortChar {
        len: u8,
        text: TextCollation,
        max_chars: u32,
        bytes: [u8; 8],
    },
    // Unbounded PG strings and explicit catalog collations cannot be
    // reconstructed from a native width and comparison algorithm.
    DeclaredShort {
        len: u8,
        bytes: [u8; 6],
        declaration: LogicalType,
    },
    DeclaredBytes(Arc<(LogicalType, Arc<[u8]>)>),
    // The declaration attributes fit alongside the shared slice. Avoid a
    // second allocation for every materialized string, including sort keys.
    Long {
        format: ByteFormat,
        collation: Option<TextCollation>,
        width: u32,
        bytes: Arc<[u8]>,
    },
}

impl PartialEq for ScalarValue {
    fn eq(&self, other: &Self) -> bool {
        self.view() == other.view()
    }
}

fn inline<const N: usize>(value: &[u8]) -> [u8; N] {
    let mut bytes = [0; N];
    bytes[..value.len()].copy_from_slice(value);
    bytes
}

impl ScalarValue {
    pub const NULL: Self = Self::null(LogicalType::NULL);

    pub const fn null(declaration: LogicalType) -> Self {
        Self(Repr::Null(declaration))
    }
    pub const fn smallint(n: i16) -> Self {
        Self(Repr::Signed(&crate::scalar_value_view::INT2, n as i64))
    }
    pub const fn integer(n: i32) -> Self {
        Self(Repr::Signed(&crate::scalar_value_view::INT4, n as i64))
    }
    pub const fn bigint(n: i64) -> Self {
        Self(Repr::Signed(&crate::scalar_value_view::INT8, n))
    }
    pub const fn unsigned(n: u64) -> Self {
        Self(Repr::Unsigned(IntegerWidth::U64, n))
    }
    pub const fn float(n: f32) -> Self {
        Self(Repr::Float32(crate::scalar_value_view::FloatFormat::UNSCALED, n))
    }
    pub const fn double(n: f64) -> Self {
        Self(Repr::Float64(crate::scalar_value_view::FloatFormat::UNSCALED, n))
    }

    pub fn signed_integer(width: IntegerWidth, n: i64) -> Result<Self, Error> {
        Ok(ScalarValueView::signed_integer(width, n)?.into_owned())
    }

    pub fn unsigned_integer(width: IntegerWidth, n: u64) -> Result<Self, Error> {
        if !width.is_unsigned_integer() || i128::from(n) > width.bounds().1 {
            return Err(Error::TypeMismatch);
        }
        Ok(Self(Repr::Unsigned(width, n)))
    }

    pub fn bit_value(width: u8, n: u64) -> Result<Self, Error> {
        if n > LogicalType::bit_max(width).ok_or(Error::TypeMismatch)? {
            return Err(Error::TypeMismatch);
        }
        Ok(Self(Repr::Bit(width, n)))
    }

    pub fn named_enum(declaration: &LogicalType, member: Oid) -> Result<Self, Error> {
        Ok(ScalarValueView::named_enum(declaration, member)?.into_owned())
    }

    /// A present record can have no fields or exclusively NULL fields.
    /// Use ScalarValue::null for a NULL parent.
    pub fn record(declaration: &LogicalType, fields: Vec<Self>) -> Result<Self, Error> {
        let data = RecordData::values(declaration, fields)?;
        Ok(Self(Repr::Record(Arc::new((declaration.clone(), data)))))
    }

    pub fn enumeration(declaration: &LogicalType, index: u16) -> Result<Self, Error> {
        let domain = declaration.labels().ok_or(Error::TypeMismatch)?;
        if !declaration.is_enum() || usize::from(index) > domain.len() {
            return Err(Error::TypeMismatch);
        }
        Ok(Self(Repr::Enum(index, declaration.clone())))
    }

    pub fn set(declaration: &LogicalType, mask: u64) -> Result<Self, Error> {
        let domain = declaration.labels().ok_or(Error::TypeMismatch)?;
        if !declaration.is_set() || mask.checked_shr(domain.len() as u32).unwrap_or(0) != 0 {
            return Err(Error::TypeMismatch);
        }
        Ok(Self(Repr::Set(Arc::new((declaration.clone(), mask)))))
    }

    /// A scalar without a narrower bound, e.g. an exact intermediate.
    pub fn decimal(value: Decimal) -> Result<Self, Error> {
        Self::decimal_with_type(&Builtin::Numeric.logical_type(), value)
    }

    pub fn decimal_with_type(declaration: &LogicalType, value: Decimal) -> Result<Self, Error> {
        if declaration.is_dynamic_numeric() {
            if value.scale() > LogicalType::MAX_DECIMAL_SCALE
                || value.required_precision() > LogicalType::MAX_DECIMAL_PRECISION
            {
                return Err(Error::TypeMismatch);
            }
        } else if !declaration
            .decimal_parts()
            .is_some_and(|(precision, scale)| {
                value.scale() == scale && value.required_precision() <= precision
            })
        {
            return Err(Error::TypeMismatch);
        }
        Ok(Self(Repr::Decimal(Arc::new((declaration.clone(), value)))))
    }

    pub fn temporal(value: Temporal) -> Self {
        Self::temporal_at(value, 6).expect("valid temporal precision")
    }

    pub fn temporal_at(value: Temporal, precision: u8) -> Result<Self, Error> {
        value.check_precision(precision)?;
        let precision = if matches!(value.encoding(), Encoding::Date | Encoding::Year) {
            0
        } else {
            precision
        };
        Ok(Self(Repr::Temporal(
            value.encoding(),
            precision,
            value.encoded(),
        )))
    }

    pub fn binary(bytes: Arc<[u8]>) -> Self {
        let declaration = u32::try_from(bytes.len()).unwrap_or(u32::MAX);
        Self::binary_string(bytes, false, declaration)
    }

    fn binary_string(bytes: Arc<[u8]>, fixed: bool, declaration: u32) -> Self {
        if bytes.len() <= 10 && declaration <= u16::MAX.into() {
            return Self(Repr::ShortBinary {
                len: bytes.len() as u8,
                max_bytes: declaration as u16,
                fixed,

                bytes: inline(&bytes),
            });
        }
        let logical_type = if fixed {
            LogicalType::binary(declaration)
        } else {
            LogicalType::varbinary(declaration)
        };
        Self::shared_bytes(&logical_type, bytes)
    }

    /// Construct a VARCHAR without an explicit SQL length. Retain the original
    /// byte-length upper bound, but never admit an unvalidated payload.
    pub fn text(bytes: Arc<[u8]>, text: TextCollation) -> Result<Self, charset::EncodingError> {
        text.charset().validate(&bytes)?;
        let width = u32::try_from(bytes.len()).map_err(|_| charset::EncodingError::Capacity)?;
        Ok(Self::character(bytes, false, width, text))
    }

    fn character(bytes: Arc<[u8]>, fixed: bool, max_chars: u32, text: TextCollation) -> Self {
        if bytes.len() <= 8 {
            let len = bytes.len() as u8;
            let bytes = inline(&bytes);
            return Self(if fixed {
                Repr::ShortChar {
                    len,
                    text,
                    max_chars,
                    bytes,
                }
            } else {
                Repr::ShortVarchar {
                    len,
                    text,
                    max_chars,
                    bytes,
                }
            });
        }
        let logical_type = if fixed {
            LogicalType::char(max_chars, text)
        } else {
            LogicalType::varchar(max_chars, text)
        };
        Self::shared_bytes(&logical_type, bytes)
    }

    pub(crate) fn needs_byte_declaration(t: &LogicalType) -> bool {
        match t {
            _ if t.is_varchar() || t.is_char() => {
                t.max_chars().is_none() || t.collation_oid() != Oid::C_COLLATION
            }
            _ if t.is_text_lob() => t.collation_oid() != Oid::C_COLLATION,
            _ if t.is_varbinary() => t.binary_width().is_none(),
            _ => false,
        }
    }

    fn shared_bytes(declaration: &LogicalType, bytes: Arc<[u8]>) -> Self {
        if Self::needs_byte_declaration(declaration) {
            return Self(Repr::DeclaredBytes(Arc::new((declaration.clone(), bytes))));
        }
        Self(Repr::Long {
            format: ByteFormat::of(declaration),
            width: declaration
                .max_chars()
                .or(declaration.binary_width())
                .unwrap_or(0),
            collation: declaration.text_collation(),
            bytes,
        })
    }

    pub fn json(bytes: Arc<[u8]>) -> Self {
        Self::shared_bytes(&LogicalType::JSON, bytes)
    }
    pub fn geometry(bytes: Arc<[u8]>) -> Self {
        Self::shared_bytes(&LogicalType::GEOMETRY, bytes)
    }

    /// Construct an already converted SQL payload. Padding and truncation belong to assignment.
    pub(crate) fn validate_bytes(declaration: &LogicalType, bytes: &[u8]) -> Result<(), Error> {
        if let Some(rule) = declaration.text_collation() {
            let charset = rule.charset();
            if let Some(limit) = declaration.max_chars() {
                let count = charset.char_count(bytes).map_err(|_| Error::TypeMismatch)?;
                if count > limit as usize {
                    return Err(Error::TypeMismatch);
                }
            } else {
                if declaration
                    .max_bytes()
                    .is_some_and(|limit| bytes.len() > limit as usize)
                {
                    return Err(Error::TypeMismatch);
                }
                charset.validate(bytes).map_err(|_| Error::TypeMismatch)?;
            }
            return Ok(());
        }
        if declaration.is_varbinary() && declaration.binary_width().is_none() {
            return Ok(());
        }
        if let Some(b) = declaration.binary_width() {
            let fixed = declaration.is_fixed_binary();
            if bytes.len() > b as usize || fixed && bytes.len() != b as usize {
                return Err(Error::TypeMismatch);
            }
            return Ok(());
        }
        if let Some(limit) = declaration.lob_size().map(LobSize::max_bytes) {
            if !declaration.is_blob() || bytes.len() > limit as usize {
                return Err(Error::TypeMismatch);
            }
        } else if !declaration.is_json() && !declaration.is_geometry() {
            return Err(Error::TypeMismatch);
        }
        Ok(())
    }

    pub fn from_bytes(declaration: &LogicalType, bytes: &[u8]) -> Result<Self, Error> {
        Self::validate_bytes(declaration, bytes)?;
        Ok(ScalarValueView::from_bytes(declaration, bytes).into_owned())
    }

    fn fits_inline(t: &LogicalType, len: usize) -> bool {
        if Self::needs_byte_declaration(t) {
            return len <= 6;
        }
        (len <= 8 && t.max_chars().is_some())
            || (len <= 10 && t.binary_width().is_some_and(|b| b <= u16::MAX.into()))
            || (len <= 12 && t.is_blob())
    }

    pub fn bytes(declaration: &LogicalType, bytes: Arc<[u8]>) -> Result<Self, Error> {
        Self::validate_bytes(declaration, &bytes)?;
        if Self::fits_inline(declaration, bytes.len()) {
            return Ok(ScalarValueView::from_bytes(declaration, &bytes).into_owned());
        }
        Ok(Self::shared_bytes(declaration, bytes))
    }

    /// Reuse the payload when a SQL assignment needs to change its declaration.
    pub fn into_bytes(self) -> Result<Arc<[u8]>, Error> {
        match self.0 {
            Repr::Long { format, bytes, .. }
                if !matches!(format, ByteFormat::Json | ByteFormat::Geometry) =>
            {
                Ok(bytes)
            }
            Repr::DeclaredBytes(pair) => Ok(Arc::unwrap_or_clone(pair).1),
            _ => Ok(self.as_bytes()?.ok_or(Error::TypeMismatch)?.into()),
        }
    }

    /// CASE and coalescing expressions may change the comparison rule of
    /// validated text, but a different encoding needs an explicit conversion.
    pub fn with_text_type(self, target: Option<TextCollation>) -> Result<Self, Error> {
        let Some(target) = target else { return Ok(self) };
        match self.view() {
            ScalarValueView::Null(_) => Ok(self),
            ScalarValueView::Text { collation, .. } if collation == target => Ok(self),
            ScalarValueView::Text { collation, bytes, .. }
                if collation.charset() == target.charset() =>
            {
                let width = u32::try_from(bytes.len()).map_err(|_| Error::TypeMismatch)?;
                Ok(Self::character(self.into_bytes()?, false, width, target))
            }
            _ => Err(Error::TypeMismatch),
        }
    }

    /// Conservative retained heap charge for blocking operators. Shared
    /// buffers are charged per retained value. Inline payloads cost no extra.
    pub fn retained_payload_bytes(&self) -> usize {
        const HEADER: usize = 2 * size_of::<usize>();
        match &self.0 {
            Repr::Long { bytes, .. } => HEADER.saturating_add(bytes.len()),
            Repr::DeclaredBytes(pair) => {
                (2 * HEADER + size_of_val(&**pair)).saturating_add(pair.1.len())
            }
            Repr::Record(pair) => {
                (HEADER + size_of_val(&**pair)).saturating_add(pair.1.retained_payload_bytes())
            }
            Repr::Set(_) => HEADER + size_of::<(LogicalType, u64)>(),
            // The magnitude allocation represents at most 65 SQL digits.
            Repr::Decimal(_) => HEADER + size_of::<(LogicalType, Decimal)>() + 64,
            _ => 0,
        }
    }

    pub fn is_null(&self) -> bool {
        matches!(self.0, Repr::Null(_))
    }
    pub fn truth(&self) -> Result<Truth, Error> {
        self.view().truth()
    }
    /// Share an existing declaration or reconstruct it from an inline value.
    pub fn to_logical_type(&self) -> LogicalType {
        self.view().to_logical_type()
    }

    /// See [`ScalarValueView::physical_type`].
    pub fn physical_type(&self) -> Option<PhysicalType> {
        self.view().physical_type()
    }
    pub fn as_i64(&self) -> Result<Option<i64>, Error> {
        self.view().as_i64()
    }
    pub fn as_bytes(&self) -> Result<Option<&[u8]>, Error> {
        self.view().as_bytes()
    }
    pub fn as_decimal(&self) -> Result<Option<&Decimal>, Error> {
        match &self.0 {
            Repr::Decimal(pair) => Ok(Some(&pair.1)),
            Repr::Null(t) if t.is_decimal() => Ok(None),
            _ => Err(Error::TypeMismatch),
        }
    }
    pub fn as_temporal(&self) -> Result<Option<Temporal>, Error> {
        match self.view() {
            ScalarValueView::Temporal { value: v, .. } => Ok(Some(v)),
            ScalarValueView::Null(t) if t.is_temporal() => Ok(None),
            _ => Err(Error::TypeMismatch),
        }
    }

    #[inline]
    pub fn view(&self) -> ScalarValueView<'_> {
        use ScalarValueView as V;
        match &self.0 {
            Repr::Null(t) => V::Null(t),
            Repr::Signed(declaration, n) => V::Signed {
                value: *n,
                declaration,
            },
            Repr::Unsigned(w, n) => V::Unsigned {
                value: *n,
                width: *w,
            },
            Repr::Bit(t, n) => V::Bit {
                value: *n,
                width: *t,
            },
            Repr::Float32(t, n) => V::Float32 {
                value: *n,
                format: *t,
            },
            Repr::Float64(t, n) => V::Float64 {
                value: *n,
                format: *t,
            },
            Repr::Decimal(pair) => V::Decimal {
                value: DecimalRef::Scalar(&pair.1),
                declaration: &pair.0,
            },
            Repr::Record(pair) => pair.1.view(&pair.0, 0),
            Repr::NamedEnum(member, declaration) => V::NamedEnum {
                member: *member,
                declaration,
            },
            Repr::Enum(index, t) => V::Enum {
                index: *index,
                declaration: t,
            },
            Repr::Set(pair) => V::Set {
                mask: pair.1,
                declaration: &pair.0,
            },
            Repr::ShortBinary {
                len,
                max_bytes,
                fixed,
                bytes,
            } => V::Binary {
                bytes: &bytes[..*len as usize],
                format: if *fixed {
                    ByteFormat::Fixed
                } else {
                    ByteFormat::Varying
                },
                width: u32::from(*max_bytes),
                declaration: None,
            },
            Repr::ShortBlob { len, size, bytes } => V::Binary {
                bytes: &bytes[..*len as usize],
                format: ByteFormat::Lob(*size),
                width: 0,
                declaration: None,
            },
            Repr::ShortChar {
                len,
                text,
                max_chars,
                bytes,
            }
            | Repr::ShortVarchar {
                len,
                text,
                max_chars,
                bytes,
            } => V::Text {
                bytes: &bytes[..*len as usize],
                collation: *text,
                format: if matches!(self.0, Repr::ShortChar { .. }) {
                    ByteFormat::Fixed
                } else {
                    ByteFormat::Varying
                },
                width: *max_chars,
                declaration: None,
            },
            Repr::DeclaredShort {
                len,
                bytes,
                declaration,
            } => V::from_bytes(declaration, &bytes[..*len as usize]),
            Repr::DeclaredBytes(pair) => V::from_bytes(&pair.0, &pair.1),
            Repr::Long {
                format,
                width,
                collation,
                bytes,
            } => V::from_byte_parts(*format, *width, *collation, bytes, None),
            Repr::Temporal(encoding, precision, encoded) => V::Temporal {
                value: Temporal::validated(*encoding, *encoded),
                precision: *precision,
            },
        }
    }
}

impl ScalarValueView<'_> {
    #[inline]
    pub(crate) fn matches_declaration(self, t: &LogicalType) -> bool {
        match self {
            Self::Signed { declaration, .. } => declaration == t,
            Self::Unsigned { width: w, .. } => {
                t.integer_width() == Some(w) && w.is_unsigned_integer()
            }
            Self::Bit { width: b, .. } => t.bit_width() == Some(b),
            Self::Float32 { format, .. } => {
                t.is_f32() && format == crate::scalar_value_view::FloatFormat::from_type(t)
            }
            Self::Float64 { format, .. } => {
                t.is_f64() && format == crate::scalar_value_view::FloatFormat::from_type(t)
            }
            Self::Temporal {
                value: v,
                precision: p,
            } => v.matches_type(t) && p == t.fractional_seconds_precision().unwrap_or(0),
            Self::Decimal { declaration: d, .. }
            | Self::NamedEnum { declaration: d, .. }
            | Self::Record { declaration: d, .. } => t == d,
            Self::Enum {
                declaration: domain,
                ..
            }
            | Self::Set {
                declaration: domain,
                ..
            }
            | Self::Null(domain) => domain == t,
            Self::Text {
                declaration: Some(d),
                ..
            }
            | Self::Binary {
                declaration: Some(d),
                ..
            } => d == t,
            Self::Text {
                format,
                collation,
                width,
                ..
            } => {
                t.is_text()
                    && format == ByteFormat::of(t)
                    && t.text_collation() == Some(collation)
                    && !ScalarValue::needs_byte_declaration(t)
                    && t.max_chars().unwrap_or(0) == width
            }
            Self::Binary { format, width, .. } => {
                t.is_binary_string()
                    && format == ByteFormat::of(t)
                    && !ScalarValue::needs_byte_declaration(t)
                    && t.binary_width().unwrap_or(0) == width
            }
            Self::Json(_) => t.is_json(),
            Self::Geometry(_) => t.is_geometry(),
        }
    }
    /// Retain a borrowed value, including the original SQL width and domain.
    pub fn into_owned(self) -> ScalarValue {
        ScalarValue(match self {
            Self::Null(t) => Repr::Null(t.clone()),
            Self::Signed { value, declaration } => {
                // Signed declarations have no variable modifiers. Keep an
                // immutable constant alongside the payload, including OIDs.
                static BOOL: LogicalType = Builtin::Bool.logical_type();
                static OID: LogicalType = Builtin::Oid.logical_type();
                static REGPROC: LogicalType = Builtin::Regproc.logical_type();
                static REGTYPE: LogicalType = Builtin::Regtype.logical_type();
                let t = match declaration.builtin() {
                    Some(Builtin::Bool) => &BOOL,
                    Some(Builtin::Oid) => &OID,
                    Some(Builtin::Regproc) => &REGPROC,
                    Some(Builtin::Regtype) => &REGTYPE,
                    _ => crate::scalar_value_view::signed_declaration(
                        declaration.integer_width().expect("signed integer"),
                    )
                    .expect("checked signed integer"),
                };
                Repr::Signed(t, value)
            }
            Self::Unsigned { value: n, width: w } => Repr::Unsigned(w, n),
            Self::Bit { value: n, width: t } => Repr::Bit(t, n),
            Self::Float32 {
                value: n,
                format: t,
            } => Repr::Float32(t, n),
            Self::Float64 {
                value: n,
                format: t,
            } => Repr::Float64(t, n),
            Self::NamedEnum {
                member,
                declaration,
            } => Repr::NamedEnum(member, declaration.clone()),
            Self::Record { value, declaration } => {
                Repr::Record(Arc::new((declaration.clone(), value.into_owned())))
            }
            Self::Enum {
                index: n,
                declaration: t,
            } => Repr::Enum(n, t.clone()),
            Self::Set {
                mask: n,
                declaration: t,
            } => Repr::Set(Arc::new((t.clone(), n))),
            Self::Decimal {
                value,
                declaration: t,
            } => Repr::Decimal(Arc::new((t.clone(), value.as_decimal().into_owned()))),
            Self::Temporal {
                value,
                precision: t,
            } => return ScalarValue::temporal_at(value, t).expect("checked precision"),
            Self::Text {
                bytes,
                declaration: Some(t),
                ..
            }
            | Self::Binary {
                bytes,
                declaration: Some(t),
                ..
            } => {
                if bytes.len() <= 6 {
                    Repr::DeclaredShort {
                        len: bytes.len() as u8,
                        bytes: inline(bytes),
                        declaration: t.clone(),
                    }
                } else {
                    Repr::DeclaredBytes(Arc::new((t.clone(), bytes.into())))
                }
            }
            Self::Text {
                bytes,
                collation,
                format,
                width,
                ..
            } if bytes.len() <= 8 && matches!(format, ByteFormat::Fixed | ByteFormat::Varying) => {
                let len = bytes.len() as u8;
                let bytes = inline(bytes);
                if format == ByteFormat::Fixed {
                    Repr::ShortChar {
                        len,
                        text: collation,
                        max_chars: width,
                        bytes,
                    }
                } else {
                    Repr::ShortVarchar {
                        len,
                        text: collation,
                        max_chars: width,
                        bytes,
                    }
                }
            }
            Self::Binary {
                bytes,
                format,
                width,
                ..
            } if matches!(format, ByteFormat::Fixed | ByteFormat::Varying)
                && bytes.len() <= 10
                && width <= u16::MAX.into() =>
            {
                Repr::ShortBinary {
                    len: bytes.len() as u8,
                    fixed: format == ByteFormat::Fixed,
                    max_bytes: width as u16,
                    bytes: inline(bytes),
                }
            }
            Self::Binary {
                bytes,
                format: ByteFormat::Lob(size),
                ..
            } if bytes.len() <= 12 => Repr::ShortBlob {
                len: bytes.len() as u8,
                size,
                bytes: inline(bytes),
            },
            Self::Text {
                bytes,
                format,
                width,
                collation,
                ..
            } => Repr::Long {
                format,
                collation: Some(collation),
                width,
                bytes: bytes.into(),
            },
            Self::Binary {
                bytes,
                format,
                width,
                ..
            } => Repr::Long {
                format,
                collation: None,
                width,
                bytes: bytes.into(),
            },
            Self::Json(bytes) | Self::Geometry(bytes) => Repr::Long {
                format: if matches!(self, Self::Json(_)) {
                    ByteFormat::Json
                } else {
                    ByteFormat::Geometry
                },
                collation: None,
                width: 0,
                bytes: bytes.into(),
            },
        })
    }
}

impl ScalarValue {
    /// Check an already evaluated result against its bound declaration. This
    /// cannot convert between SQL families, round a decimal or change a domain.
    pub fn with_type(self, target: &LogicalType) -> Result<Self, Error> {
        if self.is_null() {
            return Ok(Self::null(target.clone()));
        }
        let mismatch = Error::TypeMismatch;
        match self.view() {
            ScalarValueView::Signed { value, .. } => {
                Ok(ScalarValueView::signed_with_type(target, value)?.into_owned())
            }
            ScalarValueView::Unsigned { value: n, .. }
                if let Some(width) = target
                    .integer_width()
                    .filter(|width| width.is_unsigned_integer()) =>
            {
                Self::unsigned_integer(width, n)
            }
            ScalarValueView::Bit { value: n, .. } => {
                Self::bit_value(target.bit_width().ok_or(mismatch)?, n)
            }
            ScalarValueView::Float32 { value: n, .. }
                if target.is_f32() && (!target.is_unsigned_float() || n >= 0.) =>
            {
                Ok(Self(Repr::Float32(
                    crate::scalar_value_view::FloatFormat::from_type(target),
                    n,
                )))
            }
            ScalarValueView::Float64 { value: n, .. }
                if target.is_f64() && (!target.is_unsigned_float() || n >= 0.) =>
            {
                Ok(Self(Repr::Float64(
                    crate::scalar_value_view::FloatFormat::from_type(target),
                    n,
                )))
            }
            ScalarValueView::Temporal { value: v, .. } if v.matches_type(target) => {
                Self::temporal_at(v, target.fractional_seconds_precision().unwrap_or(0))
            }
            ScalarValueView::Decimal { declaration, .. } if target.is_decimal() => {
                if declaration == target {
                    return Ok(self);
                }
                let Repr::Decimal(pair) = self.0 else {
                    unreachable!()
                };
                Self::decimal_with_type(target, Arc::unwrap_or_clone(pair).1)
            }
            ScalarValueView::Text {
                collation: actual, ..
            } if target.text_collation() == Some(actual) => self.bind_bytes(target),
            ScalarValueView::Binary { .. } if target.is_binary_string() => self.bind_bytes(target),
            ScalarValueView::NamedEnum { declaration: t, .. }
            | ScalarValueView::Record { declaration: t, .. }
            | ScalarValueView::Enum { declaration: t, .. }
            | ScalarValueView::Set { declaration: t, .. }
                if t == target =>
            {
                Ok(self)
            }
            ScalarValueView::Json(_) if target.is_json() => Ok(self),
            ScalarValueView::Geometry(_) if target.is_geometry() => Ok(self),
            _ => Err(mismatch),
        }
    }

    fn bind_bytes(self, target: &LogicalType) -> Result<Self, Error> {
        if self.view().matches_declaration(target) {
            return Ok(self);
        }
        match &self.0 {
            Repr::Long { bytes, .. } => Self::bytes(target, bytes.clone()),
            Repr::DeclaredBytes(pair) => Self::bytes(target, pair.1.clone()),
            _ => Self::from_bytes(target, self.as_bytes()?.ok_or(Error::TypeMismatch)?),
        }
    }
}
