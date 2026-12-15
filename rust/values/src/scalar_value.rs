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

use crate::{DecimalRef, Error, ScalarValueView, Temporal, Truth};
use crate::decimal::Decimal;
use charset::TextCollation;
use types::{LogicalType, LogicalTypeId as Id, PhysicalType};
use std::sync::Arc;

#[derive(Clone, Debug)]
pub struct ScalarValue(Repr);

#[derive(Clone, Debug)]
#[repr(u8)]
enum Repr {
    Null(LogicalType),
    Signed(types::LogicalTypeId, i64),
    Unsigned(types::LogicalTypeId, u64),
    Float32(crate::scalar_value_view::FloatFormat, f32),
    Float64(crate::scalar_value_view::FloatFormat, f64),
    Bit(u8, u64),
    Temporal(Id, u8, i64),
    Enum(u16, LogicalType),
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
        kind: Id,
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
    // The declaration attributes fit alongside the shared slice. Avoid a
    // second allocation for every materialized string, including sort keys.
    Long {
        kind: Id,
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
        Self(Repr::Signed(types::LogicalTypeId::I16, n as i64))
    }
    pub const fn integer(n: i32) -> Self {
        Self(Repr::Signed(types::LogicalTypeId::I32, n as i64))
    }
    pub const fn bigint(n: i64) -> Self {
        Self(Repr::Signed(types::LogicalTypeId::I64, n))
    }
    pub const fn unsigned(n: u64) -> Self {
        Self(Repr::Unsigned(types::LogicalTypeId::U64, n))
    }
    pub const fn float(n: f32) -> Self {
        Self(Repr::Float32(crate::scalar_value_view::FloatFormat::UNSCALED, n))
    }
    pub const fn double(n: f64) -> Self {
        Self(Repr::Float64(crate::scalar_value_view::FloatFormat::UNSCALED, n))
    }

    pub fn signed_integer(width: types::LogicalTypeId, n: i64) -> Result<Self, Error> {
        Ok(ScalarValueView::signed_integer(width, n)?.into_owned())
    }

    pub fn unsigned_integer(width: types::LogicalTypeId, n: u64) -> Result<Self, Error> {
        if !width.is_unsigned_integer()
            || i128::from(n) > width.integer_bounds().ok_or(Error::TypeMismatch)?.1
        {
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

    pub fn enumeration(declaration: &LogicalType, index: u16) -> Result<Self, Error> {
        let domain = declaration.labels().ok_or(Error::TypeMismatch)?;
        if declaration.id() != Id::Enum || usize::from(index) > domain.len() {
            return Err(Error::TypeMismatch);
        }
        Ok(Self(Repr::Enum(index, declaration.clone())))
    }

    pub fn set(declaration: &LogicalType, mask: u64) -> Result<Self, Error> {
        let domain = declaration.labels().ok_or(Error::TypeMismatch)?;
        if declaration.id() != Id::Set || mask.checked_shr(domain.len() as u32).unwrap_or(0) != 0 {
            return Err(Error::TypeMismatch);
        }
        Ok(Self(Repr::Set(Arc::new((declaration.clone(), mask)))))
    }

    /// A scalar without a narrower bound, e.g. an exact intermediate.
    pub fn decimal(value: Decimal) -> Result<Self, Error> {
        let declaration = LogicalType::decimal(value.required_precision(), value.scale())
            .map_err(|_| Error::TypeMismatch)?;
        Ok(Self(Repr::Decimal(Arc::new((declaration, value)))))
    }

    pub fn decimal_with_type(declaration: &LogicalType, value: Decimal) -> Result<Self, Error> {
        let (precision, scale) = declaration.decimal_parts().ok_or(Error::TypeMismatch)?;
        if value.scale() != scale || value.required_precision() > precision {
            return Err(Error::TypeMismatch);
        }
        Ok(Self(Repr::Decimal(Arc::new((declaration.clone(), value)))))
    }

    pub fn temporal(value: Temporal) -> Self {
        Self::temporal_at(value, 6).expect("valid temporal precision")
    }

    pub fn temporal_at(value: Temporal, precision: u8) -> Result<Self, Error> {
        value.check_precision(precision)?;
        let precision = if matches!(value.id(), Id::Date | Id::Year) { 0 } else { precision };
        Ok(Self(Repr::Temporal(value.id(), precision, value.encoded())))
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

    fn shared_bytes(declaration: &LogicalType, bytes: Arc<[u8]>) -> Self {
        Self(Repr::Long {
            kind: declaration.id(),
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
                if bytes.len() > declaration.max_bytes().ok_or(Error::TypeMismatch)? as usize {
                    return Err(Error::TypeMismatch);
                }
                charset.validate(bytes).map_err(|_| Error::TypeMismatch)?;
            }
            return Ok(());
        }
        if let Some(b) = declaration.binary_width() {
            let fixed = declaration.id() == Id::Binary;
            if bytes.len() > b as usize || fixed && bytes.len() != b as usize {
                return Err(Error::TypeMismatch);
            }
            return Ok(());
        }
        if let Some(limit) = declaration.id().lob_max_bytes() {
            if !declaration.id().is_blob() || bytes.len() > limit as usize {
                return Err(Error::TypeMismatch);
            }
        } else if !matches!(declaration.id(), Id::Json | Id::Geometry) {
            return Err(Error::TypeMismatch);
        }
        Ok(())
    }

    pub fn from_bytes(declaration: &LogicalType, bytes: &[u8]) -> Result<Self, Error> {
        Self::validate_bytes(declaration, bytes)?;
        Ok(ScalarValueView::from_bytes(declaration, bytes).into_owned())
    }

    fn fits_inline(t: &LogicalType, len: usize) -> bool {
        (len <= 8 && t.max_chars().is_some())
            || (len <= 10 && t.binary_width().is_some_and(|b| b <= u16::MAX.into()))
            || (len <= 12 && t.id().is_blob())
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
            Repr::Long { kind, bytes, .. } if !matches!(kind, Id::Json | Id::Geometry) => Ok(bytes),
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
    pub fn type_id(&self) -> Id {
        self.view().type_id()
    }
    pub fn physical_type(&self) -> PhysicalType {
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
            Repr::Null(t) if t.id() == Id::Decimal => Ok(None),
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
            Repr::Signed(w, n) => V::Signed { value: *n, id: *w },
            Repr::Unsigned(w, n) => V::Unsigned { value: *n, id: *w },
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
                kind: BinaryKind::String {
                    fixed: *fixed,
                    declaration: u32::from(*max_bytes),
                },
            },
            Repr::ShortBlob { len, kind, bytes } => V::Binary {
                bytes: &bytes[..*len as usize],
                kind: BinaryKind::Blob(*kind),
            },
            Repr::ShortChar {
                len,
                text,
                max_chars,
                bytes,
            } => V::Text {
                bytes: &bytes[..*len as usize],
                collation: *text,
                kind: TextKind::Char(*max_chars),
            },
            Repr::ShortVarchar {
                len,
                text,
                max_chars,
                bytes,
            } => V::Text {
                bytes: &bytes[..*len as usize],
                collation: *text,
                kind: TextKind::Varchar(*max_chars),
            },
            Repr::Long {
                kind,
                width,
                collation,
                bytes,
            } => V::from_byte_parts(*kind, *width, *collation, bytes),
            Repr::Temporal(id, precision, encoded) => V::Temporal {
                value: Temporal::validated(*id, *encoded),
                precision: *precision,
            },
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BinaryKind {
    String { fixed: bool, declaration: u32 },
    Blob(Id),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TextKind {
    Char(u32),
    Varchar(u32),
    Text(Id),
}

impl ScalarValueView<'_> {
    #[inline]
    pub(crate) fn matches_declaration(self, t: &LogicalType) -> bool {
        match self {
            Self::Signed { id: w, .. } => t.id() == w && w.is_signed_integer(),
            Self::Unsigned { id: w, .. } => t.id() == w && w.is_unsigned_integer(),
            Self::Bit { width: b, .. } => t.bit_width() == Some(b),
            Self::Float32 { format: f, .. } | Self::Float64 { format: f, .. } => {
                self.type_id() == t.id() && f == crate::scalar_value_view::FloatFormat::from_type(t)
            }
            Self::Temporal {
                value: v,
                precision: p,
            } => v.id() == t.id() && p == t.fractional_seconds_precision().unwrap_or(0),
            Self::Decimal { declaration: d, .. } => t == d,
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
                collation: text,
                kind: TextKind::Varchar(max_chars),
                ..
            } => {
                t.id() == Id::Varchar
                    && t.max_chars() == Some(max_chars)
                    && t.collation() == Some(text)
            }
            Self::Text {
                collation: text,
                kind: TextKind::Char(max_chars),
                ..
            } => {
                t.id() == Id::Char
                    && t.max_chars() == Some(max_chars)
                    && t.collation() == Some(text)
            }
            Self::Text {
                collation: text,
                kind: TextKind::Text(id),
                ..
            } => t.id() == id && t.text_collation() == Some(text),
            Self::Binary {
                kind: BinaryKind::Blob(id),
                ..
            } => t.id() == id,
            Self::Binary {
                kind: BinaryKind::String { fixed, declaration },
                ..
            } => (t.id() == Id::Binary) == fixed && t.binary_width() == Some(declaration),
            Self::Json(_) => t.id() == Id::Json,
            Self::Geometry(_) => t.id() == Id::Geometry,
        }
    }
    /// Retain a borrowed value, including the original SQL width and domain.
    pub fn into_owned(self) -> ScalarValue {
        ScalarValue(match self {
            Self::Null(t) => Repr::Null(t.clone()),
            Self::Signed { value: n, id: w } => Repr::Signed(w, n),
            Self::Unsigned { value: n, id: w } => Repr::Unsigned(w, n),
            Self::Bit { value: n, width: t } => Repr::Bit(t, n),
            Self::Float32 {
                value: n,
                format: t,
            } => Repr::Float32(t, n),
            Self::Float64 {
                value: n,
                format: t,
            } => Repr::Float64(t, n),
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
                collation: text,
                kind: TextKind::Varchar(max_chars),
            } if bytes.len() <= 8 => Repr::ShortVarchar {
                len: bytes.len() as u8,
                text,
                max_chars,
                bytes: inline(bytes),
            },
            Self::Text {
                bytes,
                collation: text,
                kind: TextKind::Char(max_chars),
            } if bytes.len() <= 8 => Repr::ShortChar {
                len: bytes.len() as u8,
                text,
                max_chars,
                bytes: inline(bytes),
            },
            Self::Binary {
                bytes,
                kind: BinaryKind::String { fixed, declaration },
            } if bytes.len() <= 10 && declaration <= u16::MAX.into() => Repr::ShortBinary {
                len: bytes.len() as u8,
                fixed,
                max_bytes: declaration as u16,

                bytes: inline(bytes),
            },
            Self::Binary {
                bytes,
                kind: BinaryKind::Blob(kind),
            } if bytes.len() <= 12 => Repr::ShortBlob {
                len: bytes.len() as u8,
                kind,
                bytes: inline(bytes),
            },
            // The view already has the attributes needed by the owned value.
            // Keep them without reconstructing a declaration for every row.
            Self::Text {
                bytes,
                kind,
                collation,
            } => Repr::Long {
                kind: self.type_id(),
                collation: Some(collation),
                width: match kind {
                    TextKind::Char(width) | TextKind::Varchar(width) => width,
                    TextKind::Text(_) => 0,
                },
                bytes: bytes.into(),
            },
            Self::Binary { bytes, .. } | Self::Json(bytes) | Self::Geometry(bytes) => Repr::Long {
                kind: self.type_id(),
                collation: None,
                width: match self {
                    Self::Binary {
                        kind: BinaryKind::String { declaration, .. },
                        ..
                    } => declaration,
                    _ => 0,
                },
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
            ScalarValueView::Signed { value: n, .. }
                if let Some(width) = target.integer_id().filter(|id| id.is_signed_integer()) =>
            {
                Self::signed_integer(width, n)
            }
            ScalarValueView::Unsigned { value: n, .. }
                if let Some(width) = target.integer_id().filter(|id| id.is_unsigned_integer()) =>
            {
                Self::unsigned_integer(width, n)
            }
            ScalarValueView::Bit { value: n, .. } => {
                Self::bit_value(target.bit_width().ok_or(mismatch)?, n)
            }
            ScalarValueView::Float32 { value: n, .. }
                if target.id() == Id::F32 || target.id() == Id::UnsignedF32 && n >= 0. =>
            {
                Ok(Self(Repr::Float32(
                    crate::scalar_value_view::FloatFormat::from_type(target),
                    n,
                )))
            }
            ScalarValueView::Float64 { value: n, .. }
                if target.id() == Id::F64 || target.id() == Id::UnsignedF64 && n >= 0. =>
            {
                Ok(Self(Repr::Float64(
                    crate::scalar_value_view::FloatFormat::from_type(target),
                    n,
                )))
            }
            ScalarValueView::Temporal { value: v, .. } if v.id() == target.id() => {
                Self::temporal_at(v, target.fractional_seconds_precision().unwrap_or(0))
            }
            ScalarValueView::Decimal { declaration, .. } if target.id() == Id::Decimal => {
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
            ScalarValueView::Binary { .. }
                if target.id().is_blob() || target.binary_width().is_some() =>
            {
                self.bind_bytes(target)
            }
            ScalarValueView::Enum { declaration: t, .. } | ScalarValueView::Set { declaration: t, .. }
                if t == target =>
            {
                Ok(self)
            }
            ScalarValueView::Json(_) | ScalarValueView::Geometry(_) if self.type_id() == target.id() => {
                Ok(self)
            }
            _ => Err(mismatch),
        }
    }

    fn bind_bytes(self, target: &LogicalType) -> Result<Self, Error> {
        if let Repr::Long { bytes, .. } = &self.0 {
            if self.view().matches_declaration(target) {
                return Ok(self);
            }
            return Self::bytes(target, bytes.clone());
        }
        Self::from_bytes(target, self.as_bytes()?.ok_or(Error::TypeMismatch)?)
    }
}
