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

use std::cmp::Ordering;
use std::sync::Arc;

use sql_decimal::Decimal;
use sql_types::{collation, EnumSetKind, SqlCollation, TextType};

use crate::{Error, Temporal};

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct EnumSetInner {
    pub kind: EnumSetKind,
    pub numeric: u64,
    pub label: Arc<[u8]>,
}

/// An owned scalar payload for evaluation or as input to a typed write.
/// The slot's logical type carries width and nullability, even for NULL.
#[derive(Clone, Debug, PartialEq)]
pub enum Value {
    Null,
    Signed(i64),
    Unsigned(u64),
    Bit(u64),
    Float32(f32),
    Float64(f64),
    Temporal(Temporal),
    Decimal(Arc<Decimal>),
    Enum(u16),
    Set(u64),
    EnumSetInner(Arc<EnumSetInner>),
    Binary(Arc<[u8]>),
    Text(Arc<[u8]>, TextType),
    /// A document in SeekDB's binary JSON format.
    Json(Arc<[u8]>),
    /// Spatial well-known binary, including its spatial reference header.
    Geometry(Arc<[u8]>),
}

impl Value {
    pub fn as_ref(&self) -> ValueRef<'_> {
        match self {
            Self::Null => ValueRef::Null,
            Self::Signed(value) => ValueRef::Signed(*value),
            Self::Unsigned(value) => ValueRef::Unsigned(*value),
            Self::Bit(value) => ValueRef::Bit(*value),
            Self::Float32(value) => ValueRef::Float32(*value),
            Self::Float64(value) => ValueRef::Float64(*value),
            Self::Temporal(value) => ValueRef::Temporal(*value),
            Self::Decimal(value) => ValueRef::Decimal(value),
            Self::Enum(value) => ValueRef::Enum(*value),
            Self::Set(value) => ValueRef::Set(*value),
            Self::EnumSetInner(value) => ValueRef::EnumSetInner(value),
            Self::Binary(value) => ValueRef::Binary(value),
            Self::Text(value, collation) => ValueRef::Text(value, *collation),
            Self::Json(value) => ValueRef::Json(value),
            Self::Geometry(value) => ValueRef::Geometry(value),
        }
    }

    pub fn truth(&self) -> Result<Truth, Error> {
        self.as_ref().truth()
    }

    pub fn is_null(&self) -> bool {
        matches!(self, Self::Null)
    }
}

/// An inline scalar or variable-width payload borrowed from its row or value.
/// Use [`Self::into_owned`] to retain the payload beyond that borrow.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum ValueRef<'a> {
    Null,
    Signed(i64),
    Unsigned(u64),
    Bit(u64),
    Float32(f32),
    Float64(f64),
    Temporal(Temporal),
    Decimal(&'a Decimal),
    Enum(u16),
    Set(u64),
    EnumSetInner(&'a EnumSetInner),
    Binary(&'a [u8]),
    Text(&'a [u8], TextType),
    Json(&'a [u8]),
    Geometry(&'a [u8]),
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum NullOrder {
    First,
    Last,
}

impl ValueRef<'_> {
    pub fn is_null(self) -> bool {
        matches!(self, Self::Null)
    }

    pub fn into_owned(self) -> Value {
        match self {
            Self::Null => Value::Null,
            Self::Signed(value) => Value::Signed(value),
            Self::Unsigned(value) => Value::Unsigned(value),
            Self::Bit(value) => Value::Bit(value),
            Self::Float32(value) => Value::Float32(value),
            Self::Float64(value) => Value::Float64(value),
            Self::Temporal(value) => Value::Temporal(value),
            Self::Decimal(value) => Value::Decimal(Arc::new(value.clone())),
            Self::Enum(value) => Value::Enum(value),
            Self::Set(value) => Value::Set(value),
            Self::EnumSetInner(value) => Value::EnumSetInner(Arc::new(value.clone())),
            Self::Binary(value) => Value::Binary(Arc::from(value)),
            Self::Text(value, collation) => Value::Text(Arc::from(value), collation),
            Self::Json(value) => Value::Json(Arc::from(value)),
            Self::Geometry(value) => Value::Geometry(Arc::from(value)),
        }
    }

    pub fn truth(self) -> Result<Truth, Error> {
        match self {
            Self::Null => Ok(Truth::Unknown),
            Self::Signed(value) => Ok(Truth::from(value != 0)),
            Self::Unsigned(value) | Self::Bit(value) => Ok(Truth::from(value != 0)),
            Self::Float32(value) => Ok(Truth::from(value != 0.0)),
            Self::Float64(value) => Ok(Truth::from(value != 0.0)),
            Self::Decimal(value) => Ok(Truth::from(!value.is_zero())),
            _ => Err(Error::TypeMismatch),
        }
    }

    /// Compare resolved non-NULL values. Arithmetic coercion and NULL placement
    /// belong to the consuming operator.
    pub fn compare(self, right: ValueRef<'_>) -> Result<Ordering, Error> {
        Ok(match (self, right) {
            (Self::EnumSetInner(left), ValueRef::EnumSetInner(right))
                if left.kind == EnumSetKind::Enum && right.kind == EnumSetKind::Enum =>
                left.numeric.cmp(&right.numeric),
            (Self::Signed(left), ValueRef::Signed(right)) => left.cmp(&right),
            (Self::Unsigned(left) | Self::Bit(left), ValueRef::Unsigned(right) | ValueRef::Bit(right)) => {
                left.cmp(&right)
            }
            (Self::Signed(left), ValueRef::Unsigned(right) | ValueRef::Bit(right)) => {
                compare_signed_unsigned(left, right)
            }
            (Self::Unsigned(left) | Self::Bit(left), ValueRef::Signed(right)) => {
                compare_signed_unsigned(right, left).reverse()
            }
            (Self::Float32(left), ValueRef::Float32(right)) => {
                compare_float(f64::from(left), f64::from(right))
            }
            (Self::Float32(left), ValueRef::Float64(right)) => compare_float(left.into(), right),
            (Self::Float64(left), ValueRef::Float32(right)) => compare_float(left, right.into()),
            (Self::Float64(left), ValueRef::Float64(right)) => compare_float(left, right),
            (Self::Temporal(left), ValueRef::Temporal(right)) => left.compare(right).ok_or(Error::TypeMismatch)?,
            (Self::Decimal(left), ValueRef::Decimal(right)) => left.compare(right),
            (Self::Binary(left), ValueRef::Binary(right)) => left.cmp(right),
            (Self::Text(left, ty), ValueRef::Text(right, right_ty)) if ty.collation == right_ty.collation => {
                match ty.collation {
                    SqlCollation::Supported(collation) => collation::compare(collation, left, right),
                    SqlCollation::Other(_) => return Err(Error::TypeMismatch),
                }
            }
            _ => return Err(Error::TypeMismatch),
        })
    }

    /// Compare SQL sort keys with explicit NULL placement. Text collation can
    /// order two different byte sequences as equal.
    pub fn compare_for_ordering(
        self,
        right: ValueRef<'_>,
        nulls: NullOrder,
    ) -> Result<Ordering, Error> {
        let null_order = match nulls {
            NullOrder::First => Ordering::Less,
            NullOrder::Last => Ordering::Greater,
        };
        match (self, right) {
            (Self::Null, ValueRef::Null) => Ok(Ordering::Equal),
            (Self::Null, _) => Ok(null_order),
            (_, ValueRef::Null) => Ok(null_order.reverse()),
            _ => self.compare(right),
        }
    }

    pub fn to_double(self) -> Result<f64, Error> {
        match self {
            Self::Signed(value) => Ok(value as f64),
            Self::Unsigned(value) | Self::Bit(value) | Self::Set(value) => Ok(value as f64),
            Self::Enum(value) => Ok(f64::from(value)),
            Self::Float32(value) => Ok(f64::from(value)),
            Self::Float64(value) => Ok(value),
            Self::Decimal(value) => value.to_sql_text().parse().map_err(|_| Error::FloatOutOfRange),
            _ => Err(Error::TypeMismatch),
        }
    }

    pub fn integer_bits(self) -> Result<u64, Error> {
        match self {
            Self::Signed(value) => Ok(value as u64),
            Self::Unsigned(value) | Self::Bit(value) => Ok(value),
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

impl From<Truth> for Value {
    fn from(truth: Truth) -> Self {
        match truth {
            Truth::False => Self::Signed(0),
            Truth::True => Self::Signed(1),
            Truth::Unknown => Self::Null,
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
