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

use crate::{DecimalRef, Error, ScalarValue, Temporal};
use charset::TextCollation;
use std::cmp::Ordering;
use types::postgres::{Builtin, Oid};
use types::{LogicalType, PhysicalType, ValueKind};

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
            unsigned: matches!(
                t.value_kind(),
                ValueKind::UnsignedF32 | ValueKind::UnsignedF64
            ),
            digits: t.floating_fixed_digits(),
            scale: t.floating_scale(),
        }
    }
    fn declaration(self, id: ValueKind) -> LogicalType {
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
        declaration: &'a LogicalType,
    },
    #[non_exhaustive]
    Unsigned {
        value: u64,
        id: types::ValueKind,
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
    NamedEnum {
        member: Oid,
        declaration: &'a LogicalType,
    },
    #[non_exhaustive]
    Record {
        value: crate::RecordView<'a>,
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
        id: ValueKind,
        width: u32,
        declaration: Option<&'a LogicalType>,
    },
    #[non_exhaustive]
    Text {
        bytes: &'a [u8],
        collation: TextCollation,
        id: ValueKind,
        width: u32,
        declaration: Option<&'a LogicalType>,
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
    pub fn try_bytes(declaration: &'a LogicalType, bytes: &'a [u8]) -> Result<Self, Error> {
        ScalarValue::validate_bytes(declaration, bytes)?;
        Ok(Self::from_bytes(declaration, bytes))
    }

    pub const fn float32(value: f32) -> Self {
        Self::Float32 {
            value,
            format: FloatFormat::UNSCALED,
        }
    }

    pub fn signed_integer(width: ValueKind, value: i64) -> Result<Self, Error> {
        Self::signed_with_type(signed_declaration(width)?, value)
    }

    /// The signed carrier also holds booleans and catalog object numbers.
    /// Check their domains before publishing a borrowed value.
    pub fn signed_with_type(declaration: &'a LogicalType, value: i64) -> Result<Self, Error> {
        let valid = match declaration.builtin() {
            Some(Builtin::Bool) => matches!(value, 0 | 1),
            Some(Builtin::Oid | Builtin::Regproc | Builtin::Regtype) => {
                u32::try_from(value).is_ok()
            }
            _ => {
                declaration.value_kind().is_signed_integer()
                    && declaration
                        .integer_bounds()
                        .is_some_and(|(min, max)| (min..=max).contains(&i128::from(value)))
            }
        };
        if !valid {
            return Err(Error::TypeMismatch);
        }
        Ok(Self::Signed { value, declaration })
    }

    pub fn named_enum(declaration: &'a LogicalType, member: Oid) -> Result<Self, Error> {
        declaration
            .enum_members()
            .and_then(|members| members.rank(member))
            .ok_or(Error::TypeMismatch)?;
        Ok(Self::NamedEnum {
            declaration,
            member,
        })
    }

    pub fn named_enum_label(self) -> Result<&'a str, Error> {
        let Self::NamedEnum {
            declaration,
            member,
        } = self
        else {
            return Err(Error::TypeMismatch);
        };
        declaration
            .enum_members()
            .and_then(|members| members.label(member))
            .ok_or(Error::TypeMismatch)
    }

    /// Hash the typed member identity. A rank can change after inserting
    /// another label and is only used for ordering.
    pub fn hash_named_enum(self, state: &mut impl std::hash::Hasher) -> Result<(), Error> {
        use std::hash::Hash;
        let Self::NamedEnum {
            declaration,
            member,
        } = self
        else {
            return Err(Error::TypeMismatch);
        };
        (declaration.oid(), member).hash(state);
        Ok(())
    }

    pub fn is_null(self) -> bool {
        matches!(self, Self::Null(_))
    }

    #[inline]
    pub(crate) fn from_bytes(t: &'a LogicalType, bytes: &'a [u8]) -> Self {
        Self::from_byte_parts(
            t.value_kind(),
            t.max_chars().or(t.binary_width()).unwrap_or(0),
            t.text_collation(),
            bytes,
            ScalarValue::needs_byte_declaration(t).then_some(t),
        )
    }

    /// A catalog declaration must survive a round trip through a borrowed read.
    /// Native inline strings carry just their width, kind and comparison rule.
    #[inline]
    pub(crate) fn from_byte_parts(
        id: ValueKind,
        width: u32,
        collation: Option<TextCollation>,
        bytes: &'a [u8],
        declaration: Option<&'a LogicalType>,
    ) -> Self {
        match id {
            ValueKind::Json => Self::Json(bytes),
            ValueKind::Geometry => Self::Geometry(bytes),
            _ if let Some(collation) = collation => Self::Text {
                bytes,
                collation,
                id,
                width,
                declaration,
            },
            _ => Self::Binary {
                bytes,
                id,
                width,
                declaration,
            },
        }
    }

    /// Return an independent declaration, rebuilding inline metadata if needed.
    pub fn to_logical_type(self) -> LogicalType {
        match self {
            Self::Null(t)
            | Self::Signed { declaration: t, .. }
            | Self::Text {
                declaration: Some(t),
                ..
            }
            | Self::Binary {
                declaration: Some(t),
                ..
            }
            | Self::Decimal { declaration: t, .. }
            | Self::NamedEnum { declaration: t, .. }
            | Self::Record { declaration: t, .. }
            | Self::Enum { declaration: t, .. }
            | Self::Set { declaration: t, .. } => t.clone(),
            Self::Unsigned { id: w, .. } => LogicalType::integer(w).expect("unsigned integer"),
            Self::Float32 { format: t, .. } | Self::Float64 { format: t, .. } => {
                t.declaration(self.value_kind())
            }
            Self::Temporal {
                value,
                precision: p,
            } => match value.value_kind() {
                ValueKind::Year => LogicalType::YEAR,
                ValueKind::Date => LogicalType::DATE,
                ValueKind::DateTime => LogicalType::datetime(p.into()).expect("checked precision"),
                ValueKind::Time => LogicalType::time(p.into()).expect("checked precision"),
                ValueKind::Timestamp => {
                    LogicalType::timestamp(p.into()).expect("checked precision")
                }
                _ => unreachable!(),
            },
            Self::Bit { width: t, .. } => LogicalType::bit(t).expect("BIT width"),
            Self::Text {
                id,
                collation,
                width,
                ..
            } => match id {
                ValueKind::Char => LogicalType::char(width, collation),
                ValueKind::Varchar => LogicalType::varchar(width, collation),
                _ => LogicalType::text(id, collation).expect("TEXT"),
            },
            Self::Binary { id, width, .. } => match id {
                ValueKind::Binary => LogicalType::binary(width),
                ValueKind::Varbinary => LogicalType::varbinary(width),
                _ => LogicalType::blob(id).expect("BLOB"),
            },
            Self::Json(_) => LogicalType::JSON,
            Self::Geometry(_) => LogicalType::GEOMETRY,
        }
    }

    #[inline]
    pub fn value_kind(self) -> ValueKind {
        match self {
            Self::Null(t)
            | Self::Signed { declaration: t, .. }
            | Self::NamedEnum { declaration: t, .. }
            | Self::Record { declaration: t, .. }
            | Self::Enum { declaration: t, .. }
            | Self::Set { declaration: t, .. } => t.value_kind(),
            Self::Bit { .. } => ValueKind::Bit,
            Self::Decimal { .. } => ValueKind::Decimal,
            Self::Float32 { format: t, .. } => {
                if t.unsigned {
                    ValueKind::UnsignedF32
                } else {
                    ValueKind::F32
                }
            }
            Self::Float64 { format: t, .. } => {
                if t.unsigned {
                    ValueKind::UnsignedF64
                } else {
                    ValueKind::F64
                }
            }
            Self::Temporal { value, .. } => value.value_kind(),
            Self::Binary { id, .. } | Self::Text { id, .. } | Self::Unsigned { id, .. } => id,
            Self::Json(_) => ValueKind::Json,
            Self::Geometry(_) => ValueKind::Geometry,
        }
    }

    #[inline]
    pub fn physical_type(self) -> PhysicalType {
        match self {
            // A typed NULL can also refer to a precision-dependent DECIMAL.
            Self::Null(t)
            | Self::Decimal { declaration: t, .. }
            | Self::Record { declaration: t, .. } => {
                t.physical_type().unwrap_or(PhysicalType::Null)
            }
            _ => self
                .value_kind()
                .physical_type()
                .unwrap_or(PhysicalType::Null),
        }
    }

    pub fn as_i64(self) -> Result<Option<i64>, Error> {
        match self {
            Self::Signed { value: n, .. } => Ok(Some(n)),
            Self::Null(t) if t.value_kind().is_signed_integer() => Ok(None),
            _ => Err(Error::TypeMismatch),
        }
    }
    pub fn as_bytes(self) -> Result<Option<&'a [u8]>, Error> {
        match self {
            Self::Binary { bytes, .. } | Self::Text { bytes, .. } => Ok(Some(bytes)),
            Self::Null(t) if t.text_collation().is_some() || t.is_binary_string() => Ok(None),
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
            Self::Text {
                bytes: a,
                collation: left_rule,
                id: left_kind,
                ..
            },
            ScalarValueView::Text {
                bytes: b,
                collation: right_rule,
                id: right_kind,
                ..
            },
        ) = (self, right)
        else {
            return Err(Error::TypeMismatch);
        };
        if left_rule.charset() != rule.charset() || right_rule.charset() != rule.charset() {
            return Err(Error::TypeMismatch);
        }
        let padding = match (left_kind, right_kind) {
            (ValueKind::Char, ValueKind::Char) => Padding::TrimTrailingSpaces,
            _ => Padding::Preserve,
        };
        Ok(rule.compare_with_padding(a, b, padding))
    }

    /// Compare resolved non-NULL values. Arithmetic coercion and NULL placement
    /// belong to the consuming operator.
    pub fn compare(self, right: ScalarValueView<'_>) -> Result<Ordering, Error> {
        Ok(match (self, right) {
            (
                Self::NamedEnum {
                    member: left,
                    declaration: t,
                },
                ScalarValueView::NamedEnum {
                    member: right,
                    declaration: other,
                },
            ) if t == other => {
                let members = t.enum_members().ok_or(Error::TypeMismatch)?;
                let left = members.rank(left).ok_or(Error::TypeMismatch)?;
                let right = members.rank(right).ok_or(Error::TypeMismatch)?;
                left.cmp(&right)
            }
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
            (Self::Float32 { value: left, .. }, ScalarValueView::Float64 { value: right, .. }) => {
                compare_float(left.into(), right)
            }
            (Self::Float64 { value: left, .. }, ScalarValueView::Float32 { value: right, .. }) => {
                compare_float(left, right.into())
            }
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
            (
                Self::Text {
                    collation: left_rule,
                    ..
                },
                ScalarValueView::Text {
                    collation: right_rule,
                    ..
                },
            ) if left_rule == right_rule => self.compare_text(right, left_rule)?,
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

pub(crate) static INT2: LogicalType = LogicalType::I16;
pub(crate) static INT4: LogicalType = LogicalType::I32;
pub(crate) static INT8: LogicalType = LogicalType::I64;

/// Native signed scalars can borrow their declaration without storing a
/// second copy of it alongside the integer.
pub(crate) fn signed_declaration(id: ValueKind) -> Result<&'static LogicalType, Error> {
    static TINYINT: LogicalType = LogicalType::I8;
    static MEDIUMINT: LogicalType = LogicalType::I24;
    Ok(match id {
        ValueKind::I8 => &TINYINT,
        ValueKind::I16 => &INT2,
        ValueKind::I24 => &MEDIUMINT,
        ValueKind::I32 => &INT4,
        ValueKind::I64 => &INT8,
        _ => return Err(Error::TypeMismatch),
    })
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
