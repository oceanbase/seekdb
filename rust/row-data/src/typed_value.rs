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

use crate::{CalendarDate, CalendarDateTime, DecimalRef, Error, ScalarView, Temporal, Truth};
use sql_decimal::Decimal;
use sql_types::{
    BinaryStringType, CharacterType, CollationCoercibility, FloatingType, FloatingWidth,
    FractionalSecondsPrecision, LobKind, LogicalType,
    LogicalTypeId as Id, PhysicalType, TemporalType, TextType,
};
use std::sync::Arc;

#[derive(Clone, Debug)]
pub struct TypedValue(Repr);

#[derive(Clone, Debug)]
#[repr(u8)]
enum Repr {
    Null(LogicalType),
    Signed(sql_types::LogicalTypeId, i64),
    Unsigned(sql_types::LogicalTypeId, u64),
    Float32(FloatingType, f32),
    Float64(FloatingType, f64),
    Bit(u8, u64),
    Date(Option<i32>),
    Year(u16),
    CalendarDate(CalendarDate),
    CalendarDateTime(FractionalSecondsPrecision, CalendarDateTime),
    DateTime(FractionalSecondsPrecision, i64),
    ZeroDateTime(FractionalSecondsPrecision),
    Timestamp(FractionalSecondsPrecision, i64),
    ZeroTimestamp(FractionalSecondsPrecision),
    Time(FractionalSecondsPrecision, i64),
    Enum(u16, LogicalType),
    Set(Arc<(LogicalType, u64)>),
    Decimal(Arc<(LogicalType, Decimal)>),
    ShortBinary {
        len: u8,
        max_bytes: u16,
        fixed: bool,
        coercibility: CollationCoercibility,
        bytes: [u8; 10],
    },
    ShortBlob {
        len: u8,
        kind: LobKind,
        bytes: [u8; 12],
    },
    ShortVarchar {
        len: u8,
        text: TextType,
        max_chars: u32,
        bytes: [u8; 8],
    },
    ShortChar {
        len: u8,
        text: TextType,
        max_chars: u32,
        bytes: [u8; 8],
    },
    Long(Arc<(LogicalType, Arc<[u8]>)>),
}

impl PartialEq for TypedValue {
    fn eq(&self, other: &Self) -> bool {
        self.view() == other.view()
    }
}

fn inline<const N: usize>(value: &[u8]) -> [u8; N] {
    let mut bytes = [0; N];
    bytes[..value.len()].copy_from_slice(value);
    bytes
}

impl TypedValue {
    pub const NULL: Self = Self::null(LogicalType::NULL);

    pub const fn null(declaration: LogicalType) -> Self {
        Self(Repr::Null(declaration))
    }
    pub const fn smallint(n: i16) -> Self {
        Self(Repr::Signed(sql_types::LogicalTypeId::I16, n as i64))
    }
    pub const fn integer(n: i32) -> Self {
        Self(Repr::Signed(sql_types::LogicalTypeId::I32, n as i64))
    }
    pub const fn bigint(n: i64) -> Self {
        Self(Repr::Signed(sql_types::LogicalTypeId::I64, n))
    }
    pub const fn unsigned(n: u64) -> Self {
        Self(Repr::Unsigned(sql_types::LogicalTypeId::U64, n))
    }
    pub const fn float(n: f32) -> Self {
        Self(Repr::Float32(FloatingType::SINGLE, n))
    }
    pub const fn double(n: f64) -> Self {
        Self(Repr::Float64(FloatingType::DOUBLE, n))
    }

    pub fn signed_integer(width: sql_types::LogicalTypeId, n: i64) -> Result<Self, Error> {
        Ok(ScalarView::signed_integer(width, n)?.into_owned())
    }

    pub fn unsigned_integer(width: sql_types::LogicalTypeId, n: u64) -> Result<Self, Error> {
        if !width.is_unsigned_integer() || i128::from(n) > width.integer_bounds().ok_or(Error::TypeMismatch)?.1 {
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
        let domain = declaration.as_enum_set().ok_or(Error::TypeMismatch)?;
        if declaration.id() != Id::Enum || usize::from(index) > domain.labels().len() {
            return Err(Error::TypeMismatch);
        }
        Ok(Self(Repr::Enum(index, declaration.clone())))
    }

    pub fn set(declaration: &LogicalType, mask: u64) -> Result<Self, Error> {
        let domain = declaration.as_enum_set().ok_or(Error::TypeMismatch)?;
        if declaration.id() != Id::Set
            || mask.checked_shr(domain.labels().len() as u32).unwrap_or(0) != 0
        {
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
        if value.scale() != scale || value.required_precision() > precision
        {
            return Err(Error::TypeMismatch);
        }
        Ok(Self(Repr::Decimal(Arc::new((declaration.clone(), value)))))
    }

    pub fn temporal(value: Temporal) -> Self {
        Self::temporal_at(value, FractionalSecondsPrecision::new(6).unwrap())
    }

    pub fn temporal_at(value: Temporal, precision: FractionalSecondsPrecision) -> Self {
        Self(match value {
            Temporal::Date(v) => Repr::Date(v),
            Temporal::CalendarDate(v) => Repr::CalendarDate(v),
            Temporal::CalendarDateTime(v) => Repr::CalendarDateTime(precision, v),
            Temporal::DateTime(None) => Repr::ZeroDateTime(precision),
            Temporal::DateTime(Some(v)) => Repr::DateTime(precision, v),
            Temporal::Timestamp(None) => Repr::ZeroTimestamp(precision),
            Temporal::Timestamp(Some(v)) => Repr::Timestamp(precision, v),
            Temporal::Time(v) => Repr::Time(precision, v),
            Temporal::Year(v) => Repr::Year(v),
        })
    }

    pub fn binary(bytes: Arc<[u8]>) -> Self {
        let declaration = BinaryStringType {
            max_bytes: u32::try_from(bytes.len()).unwrap_or(u32::MAX),
            coercibility: CollationCoercibility::Coercible,
        };
        Self::binary_string(bytes, false, declaration)
    }

    fn binary_string(bytes: Arc<[u8]>, fixed: bool, declaration: BinaryStringType) -> Self {
        if bytes.len() <= 10 && declaration.max_bytes <= u16::MAX.into() {
            return Self(Repr::ShortBinary {
                len: bytes.len() as u8,
                max_bytes: declaration.max_bytes as u16,
                fixed,
                coercibility: declaration.coercibility,
                bytes: inline(&bytes),
            });
        }
        let logical_type = if fixed {
            LogicalType::binary(declaration)
        } else {
            LogicalType::varbinary(declaration)
        };
        Self::shared_bytes(logical_type, bytes)
    }

    pub fn text(bytes: Arc<[u8]>, text: TextType) -> Self {
        let max_chars = u32::try_from(bytes.len()).unwrap_or(u32::MAX);
        Self::character(bytes, false, CharacterType { max_chars, text })
    }

    fn character(bytes: Arc<[u8]>, fixed: bool, declaration: CharacterType) -> Self {
        let CharacterType { max_chars, text } = declaration;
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
            LogicalType::char(declaration)
        } else {
            LogicalType::varchar(declaration)
        };
        Self::shared_bytes(logical_type, bytes)
    }

    fn shared_bytes(declaration: LogicalType, bytes: Arc<[u8]>) -> Self {
        Self(Repr::Long(Arc::new((declaration, bytes))))
    }

    pub fn json(bytes: Arc<[u8]>) -> Self {
        Self::shared_bytes(LogicalType::JSON, bytes)
    }
    pub fn geometry(bytes: Arc<[u8]>) -> Self {
        Self::shared_bytes(LogicalType::GEOMETRY, bytes)
    }

    /// Construct an already converted SQL payload. Padding and truncation belong to assignment.
    pub(crate) fn validate_bytes(declaration: &LogicalType, bytes: &[u8]) -> Result<(), Error> {
        if let Some(c) = declaration.as_character() {
            let text = std::str::from_utf8(bytes).map_err(|_| Error::TypeMismatch)?;
            if text.chars().count() > c.max_chars as usize {
                return Err(Error::TypeMismatch);
            }
            return Ok(());
        }
        if let Some(b) = declaration.as_binary() {
            let fixed = declaration.id() == Id::Binary;
            if bytes.len() > b.max_bytes as usize || fixed && bytes.len() != b.max_bytes as usize {
                return Err(Error::TypeMismatch);
            }
            return Ok(());
        }
        if let Some(kind) = declaration.as_blob() {
            if bytes.len() > kind.max_bytes() as usize {
                return Err(Error::TypeMismatch);
            }
        } else if let Some(lob) = declaration.as_text_lob() {
            if bytes.len() > lob.kind.max_bytes() as usize || std::str::from_utf8(bytes).is_err() {
                return Err(Error::TypeMismatch);
            }
        } else if !matches!(declaration.id(), Id::Json | Id::Geometry) {
            return Err(Error::TypeMismatch);
        }
        Ok(())
    }

    pub fn from_bytes(declaration: &LogicalType, bytes: &[u8]) -> Result<Self, Error> {
        Self::validate_bytes(declaration, bytes)?;
        Ok(Self::retain_bytes(declaration, bytes))
    }

    /// The caller already validated a byte column. Retain its declaration
    /// directly instead of allocating an equivalent type for every long value.
    pub(crate) fn retain_bytes(declaration: &LogicalType, bytes: &[u8]) -> Self {
        if Self::fits_inline(declaration, bytes.len()) {
            ScalarView::from_bytes(declaration, bytes).into_owned()
        } else {
            Self::shared_bytes(declaration.clone(), bytes.into())
        }
    }
    fn fits_inline(t: &LogicalType, len: usize) -> bool {
        (len <= 8 && t.as_character().is_some())
            || (len <= 10
                && t.as_binary()
                    .is_some_and(|b| b.max_bytes <= u16::MAX.into()))
            || (len <= 12 && t.as_blob().is_some())
    }

    pub fn bytes(declaration: &LogicalType, bytes: Arc<[u8]>) -> Result<Self, Error> {
        Self::validate_bytes(declaration, &bytes)?;
        if Self::fits_inline(declaration, bytes.len()) {
            return Ok(ScalarView::from_bytes(declaration, &bytes).into_owned());
        }
        Ok(Self::shared_bytes(declaration.clone(), bytes))
    }

    /// Reuse the payload when a SQL assignment needs to change its declaration.
    pub fn into_bytes(self) -> Result<Arc<[u8]>, Error> {
        match &self.0 {
            Repr::Long(pair) if pair.0.text_type().is_some() || pair.0.is_binary_string() => {
                Ok(pair.1.clone())
            }
            _ => Ok(self.as_bytes()?.ok_or(Error::TypeMismatch)?.into()),
        }
    }

    pub fn with_text_type(self, target: Option<TextType>) -> Self {
        if let (ScalarView::Text(bytes, actual, _), Some(text)) = (self.view(), target) {
            if actual != text {
                if let Repr::Long(pair) = &self.0 {
                    return Self::text(pair.1.clone(), text);
                }
                return Self::text(bytes.into(), text);
            }
        }
        self
    }

    /// Conservative retained heap charge for blocking operators. Shared
    /// buffers are charged per retained value. Inline payloads cost no extra.
    pub fn retained_payload_bytes(&self) -> usize {
        const HEADER: usize = 2 * size_of::<usize>();
        match &self.0 {
            Repr::Long(data) => data
                .1
                .len()
                .saturating_add(2 * HEADER + size_of::<(LogicalType, Arc<[u8]>)>()),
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
    pub fn logical_type(&self) -> LogicalType {
        if let Repr::Long(pair) = &self.0 {
            return pair.0.clone();
        }
        self.view().logical_type()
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
            ScalarView::Temporal(v, _) => Ok(Some(v)),
            ScalarView::Null(t) if t.is_temporal() => Ok(None),
            _ => Err(Error::TypeMismatch),
        }
    }

    pub fn view(&self) -> ScalarView<'_> {
        use ScalarView as V;
        match &self.0 {
            Repr::Null(t) => V::Null(t),
            Repr::Signed(w, n) => V::Signed(*n, *w),
            Repr::Unsigned(w, n) => V::Unsigned(*n, *w),
            Repr::Bit(t, n) => V::Bit(*n, *t),
            Repr::Float32(t, n) => V::Float32(*n, *t),
            Repr::Float64(t, n) => V::Float64(*n, *t),
            Repr::Decimal(pair) => V::Decimal(DecimalRef::Scalar(&pair.1), &pair.0),
            Repr::Enum(index, t) => V::Enum(*index, t),
            Repr::Set(pair) => V::Set(pair.1, &pair.0),
            Repr::ShortBinary {
                len,
                max_bytes,
                fixed,
                coercibility,
                bytes,
            } => V::Binary(
                &bytes[..*len as usize],
                BinaryKind::String {
                    fixed: *fixed,
                    declaration: BinaryStringType {
                        max_bytes: u32::from(*max_bytes),
                        coercibility: *coercibility,
                    },
                },
            ),
            Repr::ShortBlob { len, kind, bytes } => {
                V::Binary(&bytes[..*len as usize], BinaryKind::Blob(*kind))
            }
            Repr::ShortChar {
                len,
                text,
                max_chars,
                bytes,
            } => V::Text(&bytes[..*len as usize], *text, TextKind::Char(*max_chars)),
            Repr::ShortVarchar {
                len,
                text,
                max_chars,
                bytes,
            } => V::Text(
                &bytes[..*len as usize],
                *text,
                TextKind::Varchar(*max_chars),
            ),
            Repr::Long(pair) => V::from_bytes(&pair.0, &pair.1),
            Repr::Date(v) => V::Temporal(Temporal::Date(*v), TemporalType::Date),
            Repr::Year(v) => V::Temporal(Temporal::Year(*v), TemporalType::Year),
            Repr::CalendarDate(v) => V::Temporal(Temporal::CalendarDate(*v), TemporalType::Date),
            Repr::CalendarDateTime(f, v) => {
                V::Temporal(Temporal::CalendarDateTime(*v), TemporalType::DateTime(*f))
            }
            Repr::ZeroDateTime(f) => {
                V::Temporal(Temporal::DateTime(None), TemporalType::DateTime(*f))
            }
            Repr::DateTime(f, v) => {
                V::Temporal(Temporal::DateTime(Some(*v)), TemporalType::DateTime(*f))
            }
            Repr::ZeroTimestamp(f) => {
                V::Temporal(Temporal::Timestamp(None), TemporalType::Timestamp(*f))
            }
            Repr::Timestamp(f, v) => {
                V::Temporal(Temporal::Timestamp(Some(*v)), TemporalType::Timestamp(*f))
            }
            Repr::Time(f, v) => V::Temporal(Temporal::Time(*v), TemporalType::Time(*f)),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BinaryKind {
    String {
        fixed: bool,
        declaration: BinaryStringType,
    },
    Blob(LobKind),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TextKind {
    Char(u32),
    Varchar(u32),
    Text(LobKind),
}

impl ScalarView<'_> {
    pub(crate) fn matches_declaration(self, t: &LogicalType) -> bool {
        match self {
            Self::Signed(_, w) => t.id() == w && w.is_signed_integer(),
            Self::Unsigned(_, w) => t.id() == w && w.is_unsigned_integer(),
            Self::Bit(_, b) => t.bit_width() == Some(b),
            Self::Float32(_, f) | Self::Float64(_, f) => t.as_floating() == Some(f),
            Self::Temporal(_, dt) => t.as_temporal() == Some(dt),
            Self::Decimal(_, d) => t == d,
            Self::Enum(_, domain) | Self::Set(_, domain) | Self::Null(domain) => domain == t,
            Self::Text(_, text, TextKind::Varchar(max_chars)) => {
                t.id() == Id::Varchar && t.as_character() == Some(CharacterType { max_chars, text })
            }
            Self::Text(_, text, TextKind::Char(max_chars)) => {
                t.id() == Id::Char && t.as_character() == Some(CharacterType { max_chars, text })
            }
            Self::Binary(_, BinaryKind::String { fixed, declaration }) => {
                (t.id() == Id::Binary) == fixed && t.as_binary() == Some(declaration)
            }
            _ => &self.logical_type() == t,
        }
    }
    /// Retain a borrowed value, including the original SQL width and domain.
    pub fn into_owned(self) -> TypedValue {
        TypedValue(match self {
            Self::Null(t) => Repr::Null(t.clone()),
            Self::Signed(n, w) => Repr::Signed(w, n),
            Self::Unsigned(n, w) => Repr::Unsigned(w, n),
            Self::Bit(n, t) => Repr::Bit(t, n),
            Self::Float32(n, t) => Repr::Float32(t, n),
            Self::Float64(n, t) => Repr::Float64(t, n),
            Self::Enum(n, t) => Repr::Enum(n, t.clone()),
            Self::Set(n, t) => Repr::Set(Arc::new((t.clone(), n))),
            Self::Decimal(value, t) => {
                Repr::Decimal(Arc::new((t.clone(), value.as_decimal().into_owned())))
            }
            Self::Temporal(value, t) => {
                return TypedValue::temporal_at(value, temporal_precision(t))
            }
            Self::Text(bytes, text, TextKind::Varchar(max_chars)) if bytes.len() <= 8 => {
                Repr::ShortVarchar {
                    len: bytes.len() as u8,
                    text,
                    max_chars,
                    bytes: inline(bytes),
                }
            }
            Self::Text(bytes, text, TextKind::Char(max_chars)) if bytes.len() <= 8 => {
                Repr::ShortChar {
                    len: bytes.len() as u8,
                    text,
                    max_chars,
                    bytes: inline(bytes),
                }
            }
            Self::Binary(bytes, BinaryKind::String { fixed, declaration })
                if bytes.len() <= 10 && declaration.max_bytes <= u16::MAX.into() =>
            {
                Repr::ShortBinary {
                    len: bytes.len() as u8,
                    fixed,
                    max_bytes: declaration.max_bytes as u16,
                    coercibility: declaration.coercibility,
                    bytes: inline(bytes),
                }
            }
            Self::Binary(bytes, BinaryKind::Blob(kind)) if bytes.len() <= 12 => Repr::ShortBlob {
                len: bytes.len() as u8,
                kind,
                bytes: inline(bytes),
            },
            Self::Text(bytes, ..)
            | Self::Binary(bytes, ..)
            | Self::Json(bytes)
            | Self::Geometry(bytes) => {
                return TypedValue::shared_bytes(self.logical_type(), bytes.into())
            }
        })
    }
}

fn temporal_precision(t: TemporalType) -> FractionalSecondsPrecision {
    match t {
        TemporalType::DateTime(p) | TemporalType::Timestamp(p) | TemporalType::Time(p) => p,
        _ => FractionalSecondsPrecision::new(0).unwrap(),
    }
}

impl TypedValue {
    /// Check an already evaluated result against its bound declaration. This
    /// cannot convert between SQL families, round a decimal or change a domain.
    pub fn with_type(self, target: &LogicalType) -> Result<Self, Error> {
        if self.is_null() {
            return Ok(Self::null(target.clone()));
        }
        let mismatch = Error::TypeMismatch;
        match self.view() {
            ScalarView::Signed(n, _)
                if let Some(width) = target.integer_id().filter(|id| id.is_signed_integer()) =>
            {
                Self::signed_integer(width, n)
            }
            ScalarView::Unsigned(n, _)
                if let Some(width) = target.integer_id().filter(|id| id.is_unsigned_integer()) =>
            {
                Self::unsigned_integer(width, n)
            }
            ScalarView::Bit(n, _) => Self::bit_value(target.bit_width().ok_or(mismatch)?, n),
            ScalarView::Float32(n, _)
                if let Some(t) = target.as_floating()
                    && t.width == FloatingWidth::Single
                    && (!t.unsigned || n >= 0.) =>
            {
                Ok(Self(Repr::Float32(t, n)))
            }
            ScalarView::Float64(n, _)
                if let Some(t) = target.as_floating()
                    && t.width == FloatingWidth::Double
                    && (!t.unsigned || n >= 0.) =>
            {
                Ok(Self(Repr::Float64(t, n)))
            }
            ScalarView::Temporal(v, _) if self.type_id() == target.id() => Ok(Self::temporal_at(
                v,
                temporal_precision(target.as_temporal().ok_or(mismatch)?),
            )),
            ScalarView::Decimal(_, declaration) if target.id() == Id::Decimal => {
                if declaration == target {
                    return Ok(self);
                }
                let Repr::Decimal(pair) = self.0 else {
                    unreachable!()
                };
                Self::decimal_with_type(target, Arc::unwrap_or_clone(pair).1)
            }
            ScalarView::Text(_, actual, _) if target.text_type() == Some(actual) => {
                self.bind_bytes(target)
            }
            ScalarView::Binary(..)
                if target.as_blob().is_some() || target.as_binary().is_some() =>
            {
                self.bind_bytes(target)
            }
            ScalarView::Enum(_, t) | ScalarView::Set(_, t) if t == target => Ok(self),
            ScalarView::Json(_) | ScalarView::Geometry(_) if self.type_id() == target.id() => {
                Ok(self)
            }
            _ => Err(mismatch),
        }
    }

    fn bind_bytes(self, target: &LogicalType) -> Result<Self, Error> {
        if let Repr::Long(pair) = &self.0 {
            if &pair.0 == target {
                return Ok(self);
            }
            return Self::bytes(target, pair.1.clone());
        }
        Self::from_bytes(target, self.as_bytes()?.ok_or(Error::TypeMismatch)?)
    }
}
