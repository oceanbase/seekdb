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
use crate::scalar_value_view::ByteFormat;
use crate::{Decimal, DecimalRef, Error, ScalarValueView, Truth};
use charset::TextCollation;
use std::sync::Arc;
use types::postgres::Oid;
use types::{IntegerWidth, LobSize, LogicalType, PhysicalType};

#[derive(Clone, Debug)]
pub struct ScalarValue(Repr);

#[derive(Clone, Debug)]
#[repr(u8)]
enum Repr {
    Null(LogicalType),
    Signed(LogicalType, i64),
    Float32(f32),
    Float64(f64),
    NamedEnum(Oid, LogicalType),
    Record(Arc<(LogicalType, RecordData)>),
    Decimal(Arc<(LogicalType, Decimal)>),
    ShortBinary {
        len: u8,
        max_bytes: u16,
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
    // reconstructed from a width and comparison algorithm.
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
        Self(Repr::Signed(LogicalType::I16, n as i64))
    }
    pub const fn integer(n: i32) -> Self {
        Self(Repr::Signed(LogicalType::I32, n as i64))
    }
    pub const fn bigint(n: i64) -> Self {
        Self(Repr::Signed(LogicalType::I64, n))
    }
    pub const fn boolean(value: bool) -> Self {
        Self(Repr::Signed(LogicalType::BOOL, value as i64))
    }
    pub const fn float(n: f32) -> Self {
        Self(Repr::Float32(n))
    }
    pub const fn double(n: f64) -> Self {
        Self(Repr::Float64(n))
    }

    pub fn signed_integer(width: IntegerWidth, n: i64) -> Result<Self, Error> {
        Ok(ScalarValueView::signed_integer(width, n)?.into_owned())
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

    /// A scalar without a narrower bound, e.g. an exact intermediate.
    pub fn decimal(value: Decimal) -> Result<Self, Error> {
        Self::decimal_with_type(&LogicalType::NUMERIC, value)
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

    pub fn binary(bytes: Arc<[u8]>) -> Self {
        if bytes.len() <= 10 {
            return Self(Repr::ShortBinary {
                len: bytes.len() as u8,
                max_bytes: bytes.len() as u16,
                bytes: inline(&bytes),
            });
        }
        let width = u32::try_from(bytes.len()).unwrap_or(u32::MAX);
        Self::shared_bytes(&LogicalType::varbinary(width), bytes)
    }

    /// Construct a VARCHAR without an explicit SQL length. Retain the original
    /// byte-length upper bound, but never admit an unvalidated payload.
    pub fn text(bytes: Arc<[u8]>, text: TextCollation) -> Result<Self, charset::EncodingError> {
        text.charset().validate(&bytes)?;
        let width = u32::try_from(bytes.len()).map_err(|_| charset::EncodingError::Capacity)?;
        Ok(Self::character(bytes, width, text))
    }

    fn character(bytes: Arc<[u8]>, max_chars: u32, text: TextCollation) -> Self {
        if bytes.len() <= 8 {
            return Self(Repr::ShortVarchar {
                len: bytes.len() as u8,
                text,
                max_chars,
                bytes: inline(&bytes),
            });
        }
        Self::shared_bytes(&LogicalType::varchar(max_chars, text), bytes)
    }

    pub(crate) fn needs_byte_declaration(t: &LogicalType) -> bool {
        if t.is_text() {
            t.collation_oid() != Oid::C_COLLATION || !t.is_lob() && t.max_chars().is_none()
        } else {
            t.is_varbinary() && t.binary_width().is_none()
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
        if !declaration.is_binary_string()
            || declaration
                .max_bytes()
                .is_some_and(|limit| bytes.len() > limit as usize)
        {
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
            Repr::Long { bytes, .. } => Ok(bytes),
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
            ScalarValueView::Text {
                collation, bytes, ..
            } if collation.charset() == target.charset() => {
                let width = u32::try_from(bytes.len()).map_err(|_| Error::TypeMismatch)?;
                Ok(Self::character(self.into_bytes()?, width, target))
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

    #[inline]
    pub fn view(&self) -> ScalarValueView<'_> {
        use ScalarValueView as V;
        match &self.0 {
            Repr::Null(t) => V::Null(t),
            Repr::Signed(declaration, n) => V::Signed {
                value: *n,
                declaration,
            },
            Repr::Float32(n) => V::Float32 { value: *n },
            Repr::Float64(n) => V::Float64 { value: *n },
            Repr::Decimal(pair) => V::Decimal {
                value: DecimalRef::Scalar(&pair.1),
                declaration: &pair.0,
            },
            Repr::Record(pair) => pair.1.view(&pair.0, 0),
            Repr::NamedEnum(member, declaration) => V::NamedEnum {
                member: *member,
                declaration,
            },
            Repr::ShortBinary {
                len,
                max_bytes,
                bytes,
            } => V::Binary {
                bytes: &bytes[..*len as usize],
                format: ByteFormat::Varying,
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
        }
    }
}

impl ScalarValueView<'_> {
    #[inline]
    pub(crate) fn matches_declaration(self, t: &LogicalType) -> bool {
        match self {
            Self::Float32 { .. } => t == &LogicalType::F32,
            Self::Float64 { .. } => t == &LogicalType::F64,
            Self::Null(d)
            | Self::Signed { declaration: d, .. }
            | Self::Decimal { declaration: d, .. }
            | Self::NamedEnum { declaration: d, .. }
            | Self::Record { declaration: d, .. }
            | Self::Text {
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
        }
    }
    /// Retain a borrowed value, including the original SQL width and domain.
    pub fn into_owned(self) -> ScalarValue {
        ScalarValue(match self {
            Self::Null(t) => Repr::Null(t.clone()),
            Self::Signed { value, declaration } => Repr::Signed(declaration.clone(), value),
            Self::Float32 { value } => Repr::Float32(value),
            Self::Float64 { value } => Repr::Float64(value),
            Self::NamedEnum {
                member,
                declaration,
            } => Repr::NamedEnum(member, declaration.clone()),
            Self::Record { value, declaration } => {
                Repr::Record(Arc::new((declaration.clone(), value.into_owned())))
            }
            Self::Decimal {
                value,
                declaration: t,
            } => Repr::Decimal(Arc::new((t.clone(), value.as_decimal().into_owned()))),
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
                format: ByteFormat::Varying,
                width,
                ..
            } if bytes.len() <= 10 && width <= u16::MAX.into() => Repr::ShortBinary {
                len: bytes.len() as u8,
                max_bytes: width as u16,
                bytes: inline(bytes),
            },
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
            ScalarValueView::Float32 { .. } if target == &LogicalType::F32 => Ok(self),
            ScalarValueView::Float64 { .. } if target == &LogicalType::F64 => Ok(self),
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
                if t == target =>
            {
                Ok(self)
            }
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
