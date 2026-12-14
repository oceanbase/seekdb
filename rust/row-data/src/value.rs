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

//! A borrowed read retains the complete SQL declaration. It can refer to an
//! inline scalar or a native vector without allocating another owned value.

use crate::{BinaryKind, DecimalRef, Error, Temporal, TextKind, TypedValue};
use sql_types::{CharacterType, LogicalType,
    LogicalTypeId as Id, PhysicalType, TextLobType, TextType,
};
use std::cmp::Ordering;

/// Inline attributes of an evaluated floating value. Its payload fixes the width.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct FloatFormat {
    unsigned: bool,
    digits: Option<u8>,
    scale: Option<u8>,
}

impl FloatFormat {
    pub(crate) const UNSCALED: Self = Self { unsigned: false, digits: None, scale: None };
    pub(crate) fn from_type(t: &LogicalType) -> Self {
        Self {
            unsigned: matches!(t.id(), Id::UnsignedF32 | Id::UnsignedF64),
            digits: t.floating_fixed_digits(),
            scale: t.floating_scale(),
        }
    }
    fn declaration(self, id: Id) -> LogicalType {
        if let Some(digits) = self.digits {
            LogicalType::declare_floating(id, digits.into(), self.scale.map(u64::from)).expect("checked float")
        } else {
            LogicalType::computed_floating(id, self.scale).expect("float payload")
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum ScalarView<'a> {
    Null(&'a LogicalType),
    Signed(i64, sql_types::LogicalTypeId),
    Unsigned(u64, sql_types::LogicalTypeId),
    Bit(u64, u8),
    Float32(f32, FloatFormat),
    Float64(f64, FloatFormat),
    Temporal(Temporal, u8),
    Decimal(DecimalRef<'a>, &'a LogicalType),
    Enum(u16, &'a LogicalType),
    Set(u64, &'a LogicalType),
    Binary(&'a [u8], BinaryKind),
    Text(&'a [u8], TextType, TextKind),
    Json(&'a [u8]),
    Geometry(&'a [u8]),
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum NullOrder {
    First,
    Last,
}

impl<'a> ScalarView<'a> {
    pub fn try_bytes(declaration: &LogicalType, bytes: &'a [u8]) -> Result<Self, Error> {
        TypedValue::validate_bytes(declaration, bytes)?;
        Ok(Self::from_bytes(declaration, bytes))
    }

    pub fn signed_integer(width: sql_types::LogicalTypeId, value: i64) -> Result<Self, Error> {
        let (min, max) = width.integer_bounds().ok_or(Error::TypeMismatch)?;
        if !width.is_signed_integer() || !(min..=max).contains(&i128::from(value)) {
            return Err(Error::TypeMismatch);
        }
        Ok(Self::Signed(value, width))
    }

    pub fn is_null(self) -> bool {
        matches!(self, Self::Null(_))
    }

    pub(crate) fn from_bytes(t: &LogicalType, bytes: &'a [u8]) -> Self {
        if let Some(c) = t.as_character() {
            let kind = if t.id() == Id::Char {
                TextKind::Char(c.max_chars)
            } else {
                TextKind::Varchar(c.max_chars)
            };
            return Self::Text(bytes, c.text, kind);
        }
        if let Some(lob) = t.as_text_lob() {
            return Self::Text(bytes, lob.text, TextKind::Text(lob.kind));
        }
        if let Some(declaration) = t.as_binary() {
            return Self::Binary(
                bytes,
                BinaryKind::String {
                    fixed: t.id() == Id::Binary,
                    declaration,
                },
            );
        }
        if let Some(kind) = t.as_blob() {
            return Self::Binary(bytes, BinaryKind::Blob(kind));
        }
        match t.id() {
            Id::Json => Self::Json(bytes),
            Id::Geometry => Self::Geometry(bytes),
            _ => unreachable!("byte storage requires a byte declaration"),
        }
    }

    pub fn logical_type(self) -> LogicalType {
        match self {
            Self::Null(t) | Self::Enum(_, t) | Self::Set(_, t) => t.clone(),
            Self::Signed(_, w) => LogicalType::integer(w).expect("signed integer"),
            Self::Unsigned(_, w) => LogicalType::integer(w).expect("unsigned integer"),
            Self::Float32(_, t) | Self::Float64(_, t) => t.declaration(self.type_id()),
            Self::Temporal(value, p) => match value.id() {
                Id::Year => LogicalType::YEAR,
                Id::Date => LogicalType::DATE,
                Id::DateTime => LogicalType::datetime(p.into()).expect("checked precision"),
                Id::Time => LogicalType::time(p.into()).expect("checked precision"),
                Id::Timestamp => LogicalType::timestamp(p.into()).expect("checked precision"),
                _ => unreachable!(),
            },
            Self::Decimal(_, t) => t.clone(),
            Self::Bit(_, t) => LogicalType::bit(t).expect("BIT width"),
            Self::Text(_, text, TextKind::Char(max_chars)) => {
                LogicalType::char(CharacterType { max_chars, text })
            }
            Self::Text(_, text, TextKind::Varchar(max_chars)) => {
                LogicalType::varchar(CharacterType { max_chars, text })
            }
            Self::Text(_, text, TextKind::Text(kind)) => {
                LogicalType::text(TextLobType { kind, text })
            }
            Self::Binary(
                _,
                BinaryKind::String {
                    fixed: true,
                    declaration,
                },
            ) => LogicalType::binary(declaration),
            Self::Binary(
                _,
                BinaryKind::String {
                    fixed: false,
                    declaration,
                },
            ) => LogicalType::varbinary(declaration),
            Self::Binary(_, BinaryKind::Blob(kind)) => LogicalType::blob(kind),
            Self::Json(_) => LogicalType::JSON,
            Self::Geometry(_) => LogicalType::GEOMETRY,
        }
    }

    pub fn type_id(self) -> Id {
        match self {
            Self::Null(t) | Self::Enum(_, t) | Self::Set(_, t) => t.id(),
            Self::Bit(..) => Id::Bit,
            Self::Decimal(..) => Id::Decimal,
            Self::Float32(_, t) => {
                if t.unsigned {
                    Id::UnsignedF32
                } else {
                    Id::F32
                }
            }
            Self::Float64(_, t) => {
                if t.unsigned {
                    Id::UnsignedF64
                } else {
                    Id::F64
                }
            }
            Self::Temporal(value, _) => value.id(),
            Self::Binary(_, BinaryKind::String { fixed, .. }) => {
                if fixed {
                    Id::Binary
                } else {
                    Id::Varbinary
                }
            }
            Self::Text(_, _, TextKind::Char(_)) => Id::Char,
            Self::Text(_, _, TextKind::Varchar(_)) => Id::Varchar,
            Self::Text(_, _, TextKind::Text(kind)) => match kind {
                sql_types::LobKind::Tiny => Id::TinyText,
                sql_types::LobKind::Regular => Id::Text,
                sql_types::LobKind::Medium => Id::MediumText,
                sql_types::LobKind::Long => Id::LongText,
            },
            _ => self.logical_type().id(),
        }
    }

    pub fn physical_type(self) -> PhysicalType {
        match self {
            Self::Null(t) => t.physical_type(),
            Self::Signed(..) => PhysicalType::I64,
            Self::Unsigned(..) | Self::Bit(..) | Self::Set(..) => PhysicalType::U64,
            Self::Float32(..) => PhysicalType::F32,
            Self::Float64(..) => PhysicalType::F64,
            Self::Enum(..) | Self::Temporal(Temporal::Year(_), _) => PhysicalType::U16,
            Self::Temporal(Temporal::Date(_) | Temporal::CalendarDate(_), _) => PhysicalType::I32,
            Self::Temporal(..) => PhysicalType::I64,
            Self::Decimal(_, t) => t.physical_type(),
            _ => PhysicalType::Bytes,
        }
    }

    pub fn as_i64(self) -> Result<Option<i64>, Error> {
        match self {
            Self::Signed(n, _) => Ok(Some(n)),
            Self::Null(t) if t.id().is_signed_integer() => Ok(None),
            _ => Err(Error::TypeMismatch),
        }
    }
    pub fn as_bytes(self) -> Result<Option<&'a [u8]>, Error> {
        match self {
            Self::Binary(bytes, _) | Self::Text(bytes, ..) => Ok(Some(bytes)),
            Self::Null(t)
                if t.text_type().is_some() || t.as_binary().is_some() || t.as_blob().is_some() =>
            {
                Ok(None)
            }
            _ => Err(Error::TypeMismatch),
        }
    }

    pub fn truth(self) -> Result<Truth, Error> {
        match self {
            Self::Null(_) => Ok(Truth::Unknown),
            Self::Signed(value, _) => Ok(Truth::from(value != 0)),
            Self::Unsigned(value, _) | Self::Bit(value, _) => Ok(Truth::from(value != 0)),
            Self::Float32(value, _) => Ok(Truth::from(value != 0.0)),
            Self::Float64(value, _) => Ok(Truth::from(value != 0.0)),
            Self::Decimal(value, _) => Ok(Truth::from(!value.is_zero())),
            _ => Err(Error::TypeMismatch),
        }
    }

    /// Compare resolved non-NULL values. Arithmetic coercion and NULL placement
    /// belong to the consuming operator.
    pub fn compare(self, right: ScalarView<'_>) -> Result<Ordering, Error> {
        Ok(match (self, right) {
            (Self::Signed(left, _), ScalarView::Signed(right, _)) => left.cmp(&right),
            (
                Self::Unsigned(left, _) | Self::Bit(left, _),
                ScalarView::Unsigned(right, _) | ScalarView::Bit(right, _),
            ) => left.cmp(&right),
            (Self::Signed(left, _), ScalarView::Unsigned(right, _) | ScalarView::Bit(right, _)) => {
                compare_signed_unsigned(left, right)
            }
            (Self::Unsigned(left, _) | Self::Bit(left, _), ScalarView::Signed(right, _)) => {
                compare_signed_unsigned(right, left).reverse()
            }
            (Self::Float32(left, _), ScalarView::Float32(right, _)) => {
                compare_float(f64::from(left), f64::from(right))
            }
            (Self::Float64(left, _), ScalarView::Float64(right, _)) => compare_float(left, right),
            (Self::Temporal(left, _), ScalarView::Temporal(right, _)) => {
                left.compare(right).ok_or(Error::TypeMismatch)?
            }
            (Self::Decimal(left, _), ScalarView::Decimal(right, _)) => left.compare(right),
            (Self::Binary(left, _), ScalarView::Binary(right, _)) => left.cmp(right),
            (Self::Text(left, left_text_type, _), ScalarView::Text(right, right_text_type, _))
                if left_text_type.collation == right_text_type.collation =>
            {
                left_text_type.collation.compare(left, right)
            }
            _ => return Err(Error::TypeMismatch),
        })
    }

    /// Compare SQL sort keys with explicit NULL placement. Text collation can
    /// order two different byte sequences as equal.
    pub fn compare_for_ordering(
        self,
        right: ScalarView<'_>,
        nulls: NullOrder,
    ) -> Result<Ordering, Error> {
        let null_order = match nulls {
            NullOrder::First => Ordering::Less,
            NullOrder::Last => Ordering::Greater,
        };
        match (self, right) {
            (Self::Null(_), ScalarView::Null(_)) => Ok(Ordering::Equal),
            (Self::Null(_), _) => Ok(null_order),
            (_, ScalarView::Null(_)) => Ok(null_order.reverse()),
            _ => self.compare(right),
        }
    }

    pub fn to_double(self) -> Result<f64, Error> {
        match self {
            Self::Signed(value, _) => Ok(value as f64),
            Self::Unsigned(value, _) | Self::Bit(value, _) | Self::Set(value, _) => {
                Ok(value as f64)
            }
            Self::Enum(value, _) => Ok(f64::from(value)),
            Self::Float32(value, _) => Ok(f64::from(value)),
            Self::Float64(value, _) => Ok(value),
            Self::Decimal(value, _) => value
                .as_decimal()
                .to_sql_text()
                .parse()
                .map_err(|_| Error::FloatOutOfRange),
            _ => Err(Error::TypeMismatch),
        }
    }

    pub fn integer_bits(self) -> Result<u64, Error> {
        match self {
            Self::Signed(value, _) => Ok(value as u64),
            Self::Unsigned(value, _) | Self::Bit(value, _) => Ok(value),
            _ => Err(Error::TypeMismatch),
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Truth {
    False,
    True,
    Unknown,
}

impl Truth {
    pub fn negated(self) -> Self {
        match self {
            Self::False => Self::True,
            Self::True => Self::False,
            Self::Unknown => Self::Unknown,
        }
    }
}

impl From<bool> for Truth {
    fn from(value: bool) -> Self {
        if value {
            Self::True
        } else {
            Self::False
        }
    }
}

impl From<Truth> for TypedValue {
    fn from(truth: Truth) -> Self {
        match truth {
            Truth::False => Self::bigint(0),
            Truth::True => Self::bigint(1),
            Truth::Unknown => Self::NULL,
        }
    }
}

fn compare_signed_unsigned(left: i64, right: u64) -> Ordering {
    match u64::try_from(left) {
        Ok(left) => left.cmp(&right),
        Err(_) => Ordering::Less,
    }
}

fn compare_float(left: f64, right: f64) -> Ordering {
    left.partial_cmp(&right)
        .unwrap_or_else(|| left.is_nan().cmp(&right.is_nan()))
}

#[cfg(test)]
mod tests;
