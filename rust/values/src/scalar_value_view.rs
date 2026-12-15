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

use crate::{BinaryKind, DecimalRef, Error, ScalarValue, Temporal, TextKind};
use charset::TextCollation;
use std::cmp::Ordering;
use types::{LogicalType, LogicalTypeId as Id, PhysicalType};

/// Inline attributes of an evaluated floating value. Its payload fixes the width.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct FloatFormat {
    unsigned: bool,
    digits: Option<u8>,
    scale: Option<u8>,
}

impl FloatFormat {
    pub(crate) const UNSCALED: Self = Self {
        unsigned: false,
        digits: None,
        scale: None,
    };
    pub(crate) fn from_type(t: &LogicalType) -> Self {
        Self {
            unsigned: matches!(t.id(), Id::UnsignedF32 | Id::UnsignedF64),
            digits: t.floating_fixed_digits(),
            scale: t.floating_scale(),
        }
    }
    fn declaration(self, id: Id) -> LogicalType {
        if let Some(digits) = self.digits {
            LogicalType::declare_floating(id, digits.into(), self.scale.map(u64::from))
                .expect("checked float")
        } else {
            LogicalType::computed_floating(id, self.scale).expect("float payload")
        }
    }
}

/// A borrowed scalar. Match payloads by name. Obtain a checked value with
/// a constructor or borrow one from a typed value or a column.
///
/// ```
/// use values::{ScalarValue, ScalarValueView};
/// let value = ScalarValue::bit_value(3, 5).unwrap();
/// assert!(matches!(value.view(), ScalarValueView::Bit { width: 3, value: 5, .. }));
/// ```
///
/// Only checked constructors can create a constrained payload.
/// ```compile_fail,E0639
/// use values::ScalarValueView;
/// let invalid = ScalarValueView::Bit { value: 0, width: 65 };
/// ```
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum ScalarValueView<'a> {
    Null(&'a LogicalType),
    #[non_exhaustive]
    Signed {
        value: i64,
        id: types::LogicalTypeId,
    },
    #[non_exhaustive]
    Unsigned {
        value: u64,
        id: types::LogicalTypeId,
    },
    #[non_exhaustive]
    Bit {
        value: u64,
        width: u8,
    },
    #[non_exhaustive]
    Float32 {
        value: f32,
        format: FloatFormat,
    },
    #[non_exhaustive]
    Float64 {
        value: f64,
        format: FloatFormat,
    },
    #[non_exhaustive]
    Temporal {
        value: Temporal,
        precision: u8,
    },
    #[non_exhaustive]
    Decimal {
        value: DecimalRef<'a>,
        declaration: &'a LogicalType,
    },
    #[non_exhaustive]
    Enum {
        index: u16,
        declaration: &'a LogicalType,
    },
    #[non_exhaustive]
    Set {
        mask: u64,
        declaration: &'a LogicalType,
    },
    #[non_exhaustive]
    Binary {
        bytes: &'a [u8],
        kind: BinaryKind,
    },
    #[non_exhaustive]
    Text {
        bytes: &'a [u8],
        collation: TextCollation,
        kind: TextKind,
    },
    Json(&'a [u8]),
    Geometry(&'a [u8]),
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum NullOrder {
    First,
    Last,
}

impl<'a> ScalarValueView<'a> {
    pub fn try_bytes(declaration: &LogicalType, bytes: &'a [u8]) -> Result<Self, Error> {
        ScalarValue::validate_bytes(declaration, bytes)?;
        Ok(Self::from_bytes(declaration, bytes))
    }

    pub fn signed_integer(width: types::LogicalTypeId, value: i64) -> Result<Self, Error> {
        let (min, max) = width.integer_bounds().ok_or(Error::TypeMismatch)?;
        if !width.is_signed_integer() || !(min..=max).contains(&i128::from(value)) {
            return Err(Error::TypeMismatch);
        }
        Ok(Self::Signed { value, id: width })
    }

    pub fn is_null(self) -> bool {
        matches!(self, Self::Null(_))
    }

    #[inline]
    pub(crate) fn from_bytes(t: &LogicalType, bytes: &'a [u8]) -> Self {
        Self::from_byte_parts(
            t.id(),
            t.max_chars().or(t.binary_width()).unwrap_or(0),
            t.text_collation(),
            bytes,
        )
    }

    /// Only CHAR/VARCHAR and BINARY/VARBINARY use the declared width.
    #[inline]
    pub(crate) fn from_byte_parts(
        id: Id,
        width: u32,
        collation: Option<TextCollation>,
        bytes: &'a [u8],
    ) -> Self {
        match id {
            Id::Char | Id::Varchar => Self::Text {
                bytes,
                collation: collation.expect("character"),
                kind: if id == Id::Char {
                    TextKind::Char(width)
                } else {
                    TextKind::Varchar(width)
                },
            },
            id if id.is_text_lob() => Self::Text {
                bytes,
                collation: collation.expect("TEXT"),
                kind: TextKind::Text(id),
            },
            Id::Binary | Id::Varbinary => Self::Binary {
                bytes,
                kind: BinaryKind::String {
                    fixed: id == Id::Binary,
                    declaration: width,
                },
            },
            id if id.is_blob() => Self::Binary {
                bytes,
                kind: BinaryKind::Blob(id),
            },
            Id::Json => Self::Json(bytes),
            Id::Geometry => Self::Geometry(bytes),
            _ => unreachable!("byte storage requires a byte declaration"),
        }
    }

    /// Return an independent declaration, rebuilding inline metadata if needed.
    pub fn to_logical_type(self) -> LogicalType {
        match self {
            Self::Null(t)
            | Self::Enum { declaration: t, .. }
            | Self::Set { declaration: t, .. } => t.clone(),
            Self::Signed { id: w, .. } => LogicalType::integer(w).expect("signed integer"),
            Self::Unsigned { id: w, .. } => LogicalType::integer(w).expect("unsigned integer"),
            Self::Float32 { format: t, .. } | Self::Float64 { format: t, .. } => {
                t.declaration(self.type_id())
            }
            Self::Temporal {
                value,
                precision: p,
            } => match value.id() {
                Id::Year => LogicalType::YEAR,
                Id::Date => LogicalType::DATE,
                Id::DateTime => LogicalType::datetime(p.into()).expect("checked precision"),
                Id::Time => LogicalType::time(p.into()).expect("checked precision"),
                Id::Timestamp => LogicalType::timestamp(p.into()).expect("checked precision"),
                _ => unreachable!(),
            },
            Self::Decimal { declaration: t, .. } => t.clone(),
            Self::Bit { width: t, .. } => LogicalType::bit(t).expect("BIT width"),
            Self::Text {
                collation: text,
                kind: TextKind::Char(max_chars),
                ..
            } => LogicalType::char(max_chars, text),
            Self::Text {
                collation: text,
                kind: TextKind::Varchar(max_chars),
                ..
            } => LogicalType::varchar(max_chars, text),
            Self::Text {
                collation: text,
                kind: TextKind::Text(kind),
                ..
            } => LogicalType::text(kind, text).expect("TEXT"),
            Self::Binary {
                kind:
                    BinaryKind::String {
                        fixed: true,
                        declaration,
                    },
                ..
            } => LogicalType::binary(declaration),
            Self::Binary {
                kind:
                    BinaryKind::String {
                        fixed: false,
                        declaration,
                    },
                ..
            } => LogicalType::varbinary(declaration),
            Self::Binary {
                kind: BinaryKind::Blob(kind),
                ..
            } => LogicalType::blob(kind).expect("BLOB"),
            Self::Json(_) => LogicalType::JSON,
            Self::Geometry(_) => LogicalType::GEOMETRY,
        }
    }

    pub fn type_id(self) -> Id {
        match self {
            Self::Null(t)
            | Self::Enum { declaration: t, .. }
            | Self::Set { declaration: t, .. } => t.id(),
            Self::Bit { .. } => Id::Bit,
            Self::Decimal { .. } => Id::Decimal,
            Self::Float32 { format: t, .. } => {
                if t.unsigned {
                    Id::UnsignedF32
                } else {
                    Id::F32
                }
            }
            Self::Float64 { format: t, .. } => {
                if t.unsigned {
                    Id::UnsignedF64
                } else {
                    Id::F64
                }
            }
            Self::Temporal { value, .. } => value.id(),
            Self::Binary {
                kind: BinaryKind::String { fixed, .. },
                ..
            } => {
                if fixed {
                    Id::Binary
                } else {
                    Id::Varbinary
                }
            }
            Self::Text {
                kind: TextKind::Char(_),
                ..
            } => Id::Char,
            Self::Text {
                kind: TextKind::Varchar(_),
                ..
            } => Id::Varchar,
            Self::Text {
                kind: TextKind::Text(id),
                ..
            }
            | Self::Binary {
                kind: BinaryKind::Blob(id),
                ..
            } => id,
            Self::Signed { id, .. } | Self::Unsigned { id, .. } => id,
            Self::Json(_) => Id::Json,
            Self::Geometry(_) => Id::Geometry,
        }
    }

    pub fn physical_type(self) -> PhysicalType {
        match self {
            Self::Null(t) => t.physical_type(),
            Self::Signed { .. } => PhysicalType::I64,
            Self::Unsigned { .. } | Self::Bit { .. } | Self::Set { .. } => PhysicalType::U64,
            Self::Float32 { .. } => PhysicalType::F32,
            Self::Float64 { .. } => PhysicalType::F64,
            Self::Enum { .. } => PhysicalType::U16,
            Self::Temporal { value, .. } => match value.id() {
                Id::Year => PhysicalType::U16,
                Id::Date => PhysicalType::I32,
                _ => PhysicalType::I64,
            },
            Self::Decimal { declaration: t, .. } => t.physical_type(),
            Self::Binary { .. } | Self::Text { .. } | Self::Json(_) | Self::Geometry(_) => {
                PhysicalType::Bytes
            }
        }
    }

    pub fn as_i64(self) -> Result<Option<i64>, Error> {
        match self {
            Self::Signed { value: n, .. } => Ok(Some(n)),
            Self::Null(t) if t.id().is_signed_integer() => Ok(None),
            _ => Err(Error::TypeMismatch),
        }
    }
    pub fn as_bytes(self) -> Result<Option<&'a [u8]>, Error> {
        match self {
            Self::Binary { bytes, .. } | Self::Text { bytes, .. } => Ok(Some(bytes)),
            Self::Null(t)
                if t.text_collation().is_some()
                    || t.binary_width().is_some()
                    || t.id().is_blob() =>
            {
                Ok(None)
            }
            _ => Err(Error::TypeMismatch),
        }
    }

    pub fn truth(self) -> Result<Truth, Error> {
        match self {
            Self::Null(_) => Ok(Truth::Unknown),
            Self::Signed { value, .. } => Ok(Truth::from(value != 0)),
            Self::Unsigned { value, .. } | Self::Bit { value, .. } => Ok(Truth::from(value != 0)),
            Self::Float32 { value, .. } => Ok(Truth::from(value != 0.0)),
            Self::Float64 { value, .. } => Ok(Truth::from(value != 0.0)),
            Self::Decimal { value, .. } => Ok(Truth::from(!value.is_zero())),
            _ => Err(Error::TypeMismatch),
        }
    }

    /// The binder has resolved coercibility. Only two CHAR operands use
    /// space-insensitive comparison, even when they share a rule with VARCHAR.
    #[inline]
    pub fn compare_text(
        self,
        right: ScalarValueView<'_>,
        rule: TextCollation,
    ) -> Result<Ordering, Error> {
        use charset::Padding;
        let (
            Self::Text { bytes: a, collation: left_rule, kind: left_kind },
            ScalarValueView::Text { bytes: b, collation: right_rule, kind: right_kind },
        ) = (self, right) else { return Err(Error::TypeMismatch) };
        if left_rule.charset() != rule.charset() || right_rule.charset() != rule.charset() {
            return Err(Error::TypeMismatch);
        }
        let padding = match (left_kind, right_kind) {
            (TextKind::Char(_), TextKind::Char(_)) => Padding::TrimTrailingSpaces,
            _ => Padding::Preserve,
        };
        Ok(rule.compare_with_padding(a, b, padding))
    }

    /// Compare resolved non-NULL values. Arithmetic coercion and NULL placement
    /// belong to the consuming operator.
    pub fn compare(self, right: ScalarValueView<'_>) -> Result<Ordering, Error> {
        Ok(match (self, right) {
            (Self::Signed { value: left, .. }, ScalarValueView::Signed { value: right, .. }) => {
                left.cmp(&right)
            }
            (
                Self::Unsigned { value: left, .. } | Self::Bit { value: left, .. },
                ScalarValueView::Unsigned { value: right, .. }
                | ScalarValueView::Bit { value: right, .. },
            ) => left.cmp(&right),
            (
                Self::Signed { value: left, .. },
                ScalarValueView::Unsigned { value: right, .. }
                | ScalarValueView::Bit { value: right, .. },
            ) => compare_signed_unsigned(left, right),
            (
                Self::Unsigned { value: left, .. } | Self::Bit { value: left, .. },
                ScalarValueView::Signed { value: right, .. },
            ) => compare_signed_unsigned(right, left).reverse(),
            (Self::Float32 { value: left, .. }, ScalarValueView::Float32 { value: right, .. }) => {
                compare_float(f64::from(left), f64::from(right))
            }
            (Self::Float64 { value: left, .. }, ScalarValueView::Float64 { value: right, .. }) => {
                compare_float(left, right)
            }
            (
                Self::Temporal { value: left, .. },
                ScalarValueView::Temporal { value: right, .. },
            ) => left.compare(right).ok_or(Error::TypeMismatch)?,
            (Self::Decimal { value: left, .. }, ScalarValueView::Decimal { value: right, .. }) => {
                left.compare(right)
            }
            (Self::Binary { bytes: left, .. }, ScalarValueView::Binary { bytes: right, .. }) => {
                left.cmp(right)
            }
            (Self::Text { collation: left_rule, .. },
             ScalarValueView::Text { collation: right_rule, .. }) if left_rule == right_rule => {
                self.compare_text(right, left_rule)?
            }
            _ => return Err(Error::TypeMismatch),
        })
    }

    /// Compare SQL sort keys with explicit NULL placement. Text collation can
    /// order two different byte sequences as equal.
    #[inline]
    pub fn compare_for_ordering(
        self,
        right: ScalarValueView<'_>,
        nulls: NullOrder,
    ) -> Result<Ordering, Error> {
        let null_order = match nulls {
            NullOrder::First => Ordering::Less,
            NullOrder::Last => Ordering::Greater,
        };
        match (self, right) {
            (Self::Null(_), ScalarValueView::Null(_)) => Ok(Ordering::Equal),
            (Self::Null(_), _) => Ok(null_order),
            (_, ScalarValueView::Null(_)) => Ok(null_order.reverse()),
            _ => self.compare(right),
        }
    }

    pub fn to_double(self) -> Result<f64, Error> {
        match self {
            Self::Signed { value, .. } => Ok(value as f64),
            Self::Unsigned { value, .. }
            | Self::Bit { value, .. }
            | Self::Set { mask: value, .. } => Ok(value as f64),
            Self::Enum { index: value, .. } => Ok(f64::from(value)),
            Self::Float32 { value, .. } => Ok(f64::from(value)),
            Self::Float64 { value, .. } => Ok(value),
            Self::Decimal { value, .. } => value
                .as_decimal()
                .to_sql_text()
                .parse()
                .map_err(|_| Error::FloatOutOfRange),
            _ => Err(Error::TypeMismatch),
        }
    }

    pub fn integer_bits(self) -> Result<u64, Error> {
        match self {
            Self::Signed { value, .. } => Ok(value as u64),
            Self::Unsigned { value, .. } | Self::Bit { value, .. } => Ok(value),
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

impl From<Truth> for ScalarValue {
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
