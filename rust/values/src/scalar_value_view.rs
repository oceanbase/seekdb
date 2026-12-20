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

//! A borrowed read joins an existing value with a resolved SQL declaration.

use crate::{Decimal, Error, ScalarValue};
use charset::TextCollation;
use sql_types::postgres::{Array, Oid};
use sql_types::{IntegerWidth, SqlType};
use std::cmp::Ordering;

/// A borrowed scalar with its expression or column declaration.
///
/// ```
/// use sql_types::Oid;
/// use values::{ScalarValue, ScalarValueView};
/// let value = ScalarValue::integer(3);
/// let declaration = Oid::INT4.sql_type();
/// assert!(matches!(value.view(&declaration), Ok(ScalarValueView::Signed { value: 3, .. })));
/// ```
///
/// Use a constructor to assemble a view from separate inputs.
/// ```compile_fail,E0639
/// use values::ScalarValueView;
/// let invalid = ScalarValueView::Signed { value: 0, declaration: &sql_types::Oid::INT4.sql_type() };
/// ```
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum ScalarValueView<'a> {
    Null(&'a SqlType),
    #[non_exhaustive]
    Signed {
        value: i64,
        declaration: &'a SqlType,
    },
    #[non_exhaustive]
    Float32 {
        value: f32,
    },
    #[non_exhaustive]
    Float64 {
        value: f64,
    },
    #[non_exhaustive]
    Decimal {
        value: &'a Decimal,
        declaration: &'a SqlType,
    },
    #[non_exhaustive]
    NamedEnum {
        member: Oid,
        declaration: &'a SqlType,
    },
    #[non_exhaustive]
    Binary {
        storage: ByteStorage,
        bytes: &'a [u8],
        declaration: &'a SqlType,
    },
    #[non_exhaustive]
    Text {
        storage: ByteStorage,
        bytes: &'a [u8],
        collation: TextCollation,
        declaration: &'a SqlType,
    },
}

/// Keep the physical width in the spare bytes of a borrowed scalar.
/// A negative width denotes pglz, and zero denotes newly formed bytes.
/// Representation metadata is never part of SQL value equality.
#[derive(Clone, Copy, Debug, Default)]
pub struct ByteStorage(pub(crate) i32);

impl ByteStorage {
    // Reserved for text returned by an extension outside the database
    // encoding. Its bytes must not be treated as a Rust string.
    pub(crate) const NATIVE_TEXT: Self = Self(i32::MIN);
}

impl PartialEq for ByteStorage {
    fn eq(&self, _: &Self) -> bool {
        true
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum NullOrder {
    First,
    Last,
}

impl<'a> ScalarValueView<'a> {
    pub fn try_bytes(declaration: &'a SqlType, bytes: &'a [u8]) -> Result<Self, Error> {
        ScalarValue::validate_bytes(declaration, bytes)?;
        Self::from_bytes(declaration, bytes, ByteStorage::default())
    }

    pub const fn float32(value: f32) -> Self {
        Self::Float32 { value }
    }

    pub const fn float64(value: f64) -> Self {
        Self::Float64 { value }
    }

    pub fn signed_integer(width: IntegerWidth, value: i64) -> Result<Self, Error> {
        static INT2: SqlType = Oid::INT2.sql_type();
        static INT4: SqlType = Oid::INT4.sql_type();
        static INT8: SqlType = Oid::INT8.sql_type();
        let declaration = match width {
            IntegerWidth::I16 => &INT2,
            IntegerWidth::I32 => &INT4,
            IntegerWidth::I64 => &INT8,
            _ => return Err(Error::TypeMismatch),
        };
        Self::signed_with_type(declaration, value)
    }

    /// The signed carrier also holds booleans and catalog object numbers.
    /// Check their domains before publishing a borrowed value.
    pub fn signed_with_type(declaration: &'a SqlType, value: i64) -> Result<Self, Error> {
        let valid = match declaration.oid() {
            Oid::BOOL => matches!(value, 0 | 1),
            Oid::OID | Oid::REGPROC | Oid::REGPROCEDURE | Oid::REGOPERATOR | Oid::REGTYPE | Oid::REGCLASS | Oid::REGROLE | Oid::REGNAMESPACE | Oid::REGCONFIG | Oid::XID | Oid::CID => u32::try_from(value).is_ok(),
            Oid::INT2 => i16::try_from(value).is_ok(),
            Oid::INT4 => i32::try_from(value).is_ok(),
            Oid::INT8 | Oid::XID8 | Oid::OID8 | Oid::PG_LSN | Oid::TID | Oid::DATE | Oid::TIMESTAMP | Oid::TIMESTAMPTZ | Oid::MONEY => true,
            _ => false,
        };
        if !valid {
            return Err(Error::TypeMismatch);
        }
        Ok(Self::Signed { value, declaration })
    }

    pub fn named_enum(declaration: &'a SqlType, member: Oid) -> Result<Self, Error> {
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
    pub(crate) fn from_bytes(
        declaration: &'a SqlType,
        bytes: &'a [u8],
        storage: ByteStorage,
    ) -> Result<Self, Error> {
        if let Some(collation) = declaration.text_collation() {
            Ok(Self::Text {
                storage,
                bytes,
                collation,
                declaration,
            })
        } else if declaration.is_binary_string() {
            Ok(Self::Binary { storage, bytes, declaration })
        } else {
            Err(Error::TypeMismatch)
        }
    }

    /// Retain the declaration independently of the borrowed view.
    pub fn to_sql_type(self) -> SqlType {
        match self {
            Self::Null(t)
            | Self::Signed { declaration: t, .. }
            | Self::Text { declaration: t, .. }
            | Self::Binary { declaration: t, .. }
            | Self::Decimal { declaration: t, .. }
            | Self::NamedEnum { declaration: t, .. } => t.clone(),
            Self::Float32 { .. } => Oid::FLOAT4.sql_type(),
            Self::Float64 { .. } => Oid::FLOAT8.sql_type(),
        }
    }

    pub fn as_i64(self) -> Result<Option<i64>, Error> {
        match self {
            Self::Signed { value: n, .. } => Ok(Some(n)),
            Self::Null(t) if t.is_signed_integer() => Ok(None),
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
                declaration: left_type,
                ..
            },
            ScalarValueView::Text {
                bytes: b,
                collation: right_rule,
                declaration: right_type,
                ..
            },
        ) = (self, right)
        else {
            return Err(Error::TypeMismatch);
        };
        if left_rule.charset() != rule.charset() || right_rule.charset() != rule.charset() {
            return Err(Error::TypeMismatch);
        }
        let ty = left_type.oid();
        if ty == Oid::TSVECTOR && ty == right_type.oid() {
            let parse = |bytes: &[u8]| {
                std::str::from_utf8(bytes).ok()
                    .and_then(|s| sql_types::postgres::TsVector::parse(s).ok())
                    .ok_or(Error::TypeMismatch)
            };
            return Ok(parse(a)?.compare(&parse(b)?));
        }
        if ty == Oid::INTERVAL && ty == right_type.oid() {
            let key = |bytes: &[u8]| {
                std::str::from_utf8(bytes).ok()
                    .and_then(sql_types::postgres::interval::Interval::from_storage)
                    .map(|span| span.key())
                    .ok_or(Error::InvalidTemporal)
            };
            return Ok(key(a)?.cmp(&key(b)?));
        }
        if ty == Oid::TIME_WITH_TIME_ZONE && ty == right_type.oid() {
            let key = |bytes: &[u8]| {
                let value = std::str::from_utf8(bytes).map_err(|_| Error::InvalidTemporal)?;
                sql_types::postgres::time::Time::from_storage(value, true)
                    .map(|clock| clock.order_key())
                    .map_err(|_| Error::InvalidTemporal)
            };
            return Ok(key(a)?.cmp(&key(b)?));
        }
        if ty == right_type.oid() && Array::supports_order(ty) {
            // Canonical array text must be decoded to compare numeric elements,
            // NULLs and lower bounds in their SQL order.
            let parse = |bytes: &[u8]| {
                std::str::from_utf8(bytes).ok()
                    .and_then(|s| Array::parse(s, ty))
                    .ok_or(Error::TypeMismatch)
            };
            return parse(a)?.compare(&parse(b)?, ty).ok_or(Error::TypeMismatch);
        }
        let padding = if left_type.is_char() && right_type.is_char() {
            Padding::TrimTrailingSpaces
        } else {
            Padding::Preserve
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
            Self::Float32 { value, .. } => Ok(f64::from(value)),
            Self::Float64 { value, .. } => Ok(value),
            Self::Decimal { value, .. } => value
                .to_sql_text()
                .parse()
                .map_err(|_| Error::FloatOutOfRange),
            _ => Err(Error::TypeMismatch),
        }
    }

    pub fn integer_bits(self) -> Result<u64, Error> {
        match self {
            Self::Signed { value, .. } => Ok(value as u64),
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
            Truth::False => Self::boolean(false),
            Truth::True => Self::boolean(true),
            Truth::Unknown => Self::NULL,
        }
    }
}

fn compare_float(left: f64, right: f64) -> Ordering {
    left.partial_cmp(&right)
        .unwrap_or_else(|| left.is_nan().cmp(&right.is_nan()))
}

#[cfg(test)]
mod tests;
