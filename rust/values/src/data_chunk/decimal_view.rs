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

//! Fixed-width decimal coefficients share the column's scale. A borrowed
//! read does not need to allocate a BigInt, even for a 65-digit coefficient.

use super::{NumericView, Vector};
use crate::decimal::Decimal;
use arrow_array::{Decimal128Array, Decimal256Array, Decimal32Array, Decimal64Array};
use arrow_buffer::i256;
use std::{borrow::Cow, cmp::Ordering};
use types::PhysicalType;

/// The integer alone has no SQL meaning without its base-ten scale.
#[derive(Clone, Copy, Debug)]
pub enum DecimalRef<'a> {
    Scalar(&'a Decimal),
    I32(&'a i32, u8),
    I64(&'a i64, u8),
    I128(&'a i128, u8),
    I256(&'a i256, u8),
    /// Unmodified NUMERIC stores a row scale and a signed coefficient.
    /// Bytes can start at any alignment in a binary column.
    Dynamic(&'a [u8; 32], u8),
}

impl<'a> DecimalRef<'a> {
    /// Materialize only at a scalar boundary that requires arbitrary precision.
    pub fn as_decimal(self) -> Cow<'a, Decimal> {
        Cow::Owned(match self {
            Self::Scalar(value) => return Cow::Borrowed(value),
            Self::Dynamic(bytes, scale) => Decimal::from_storage_coefficient(bytes, scale),
            Self::I32(n, scale) => Decimal::from_storage_coefficient(&n.to_le_bytes(), scale),
            Self::I64(n, scale) => Decimal::from_storage_coefficient(&n.to_le_bytes(), scale),
            Self::I128(n, scale) => Decimal::from_storage_coefficient(&n.to_le_bytes(), scale),
            Self::I256(n, scale) => Decimal::from_storage_coefficient(&n.to_le_bytes(), scale),
        })
    }

    /// Internal binary representation of finite NUMERIC. The arithmetic
    /// implementation guarantees that every accepted coefficient fits i256.
    pub(super) fn encode_dynamic(self) -> Option<[u8; 33]> {
        let scale = match self {
            Self::Scalar(d) => d.scale(),
            Self::I32(_, s)
            | Self::I64(_, s)
            | Self::I128(_, s)
            | Self::I256(_, s)
            | Self::Dynamic(_, s) => s,
        };
        let mut row = [0; 33];
        row[0] = scale;
        row[1..].copy_from_slice(&self.coefficient_256(scale)?.to_le_bytes());
        Some(row)
    }

    pub(super) fn decode_dynamic(bytes: &'a [u8]) -> Option<Self> {
        let (&scale, coefficient) = bytes.split_first()?;
        Some(Self::Dynamic(coefficient.try_into().ok()?, scale))
    }

    // A different precision may change the coefficient width. Repacking
    // never changes the scale and never needs a temporary BigInt.
    pub(super) fn coefficient_128(self, scale: u8) -> Option<i128> {
        match self {
            Self::Scalar(d) if d.scale() == scale => i128::try_from(d.coefficient()).ok(),
            Self::I32(n, s) if s == scale => Some((*n).into()),
            Self::I64(n, s) if s == scale => Some((*n).into()),
            Self::I128(n, s) if s == scale => Some(*n),
            Self::I256(n, s) if s == scale => n.to_i128(),
            Self::Dynamic(n, s) if s == scale => i256::from_le_bytes(*n).to_i128(),
            _ => None,
        }
    }

    pub(super) fn coefficient_256(self, scale: u8) -> Option<i256> {
        match self {
            Self::Scalar(d) if d.scale() == scale => coefficient_256(d),
            Self::I256(n, s) if s == scale => Some(*n),
            Self::Dynamic(n, s) if s == scale => Some(i256::from_le_bytes(*n)),
            _ => self.coefficient_128(scale).map(i256::from_i128),
        }
    }

    pub fn is_zero(self) -> bool {
        match self {
            Self::Scalar(value) => value.is_zero(),
            Self::I32(n, _) => *n == 0,
            Self::I64(n, _) => *n == 0,
            Self::I128(n, _) => *n == 0,
            Self::I256(n, _) => *n == i256::ZERO,
            Self::Dynamic(n, _) => *n == [0; 32],
        }
    }

    pub fn compare(self, other: Self) -> Ordering {
        match (self, other) {
            (Self::I32(a, s), Self::I32(b, t)) if s == t => a.cmp(b),
            (Self::I64(a, s), Self::I64(b, t)) if s == t => a.cmp(b),
            (Self::I128(a, s), Self::I128(b, t)) if s == t => a.cmp(b),
            (Self::I256(a, s), Self::I256(b, t)) if s == t => a.cmp(b),
            _ => self.as_decimal().compare(&other.as_decimal()),
        }
    }
}

impl PartialEq for DecimalRef<'_> {
    fn eq(&self, other: &Self) -> bool {
        // Structural equality also compares scale, unlike SQL comparison.
        self.as_decimal() == other.as_decimal()
    }
}

/// Coefficients borrow the same dense or indexed buffers as other numeric views.
pub enum DecimalView<'a> {
    I32(NumericView<'a, i32>, u8),
    I64(NumericView<'a, i64>, u8),
    I128(NumericView<'a, i128>, u8),
    I256(NumericView<'a, i256>, u8),
}

impl Vector {
    pub fn decimal_view(&self) -> Option<DecimalView<'_>> {
        let scale = self.logical_type().decimal_scale()?;
        Some(match self.physical_type()? {
            PhysicalType::I32 => DecimalView::I32(
                self.numeric_view(self.typed_array::<Decimal32Array>()?),
                scale,
            ),
            PhysicalType::I64 => DecimalView::I64(
                self.numeric_view(self.typed_array::<Decimal64Array>()?),
                scale,
            ),
            PhysicalType::I128 => DecimalView::I128(
                self.numeric_view(self.typed_array::<Decimal128Array>()?),
                scale,
            ),
            PhysicalType::I256 => DecimalView::I256(
                self.numeric_view(self.typed_array::<Decimal256Array>()?),
                scale,
            ),
            _ => return None,
        })
    }
}

// Read magnitude limbs without allocating a temporary byte vector. All SQL
// coefficients fit in 255 magnitude bits. Reject wider unchecked intermediates.
fn coefficient_256(value: &Decimal) -> Option<i256> {
    if value.coefficient().bits() > 255 {
        return None;
    }
    let mut limbs = value.coefficient().iter_u64_digits().map(u128::from);
    let mut half = || limbs.next().unwrap_or(0) | (limbs.next().unwrap_or(0) << 64);
    let magnitude = i256::from_parts(half(), half() as i128);
    Some(if value.is_negative() {
        -magnitude
    } else {
        magnitude
    })
}
