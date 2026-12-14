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

use super::{ColumnData, ColumnReader, NumberArray, NumericView};
use arrow_buffer::i256;
use sql_decimal::Decimal;
use std::{borrow::Cow, cmp::Ordering};

/// The integer alone has no SQL meaning without its base-ten scale.
#[derive(Clone, Copy, Debug)]
pub enum DecimalRef<'a> {
    Scalar(&'a Decimal),
    I32(&'a i32, u8),
    I64(&'a i64, u8),
    I128(&'a i128, u8),
    I256(&'a i256, u8),
}

impl<'a> DecimalRef<'a> {
    /// Materialize only at a scalar boundary that requires arbitrary precision.
    pub fn as_decimal(self) -> Cow<'a, Decimal> {
        Cow::Owned(match self {
            Self::Scalar(value) => return Cow::Borrowed(value),
            Self::I32(n, scale) => Decimal::from_storage_coefficient(&n.to_le_bytes(), scale),
            Self::I64(n, scale) => Decimal::from_storage_coefficient(&n.to_le_bytes(), scale),
            Self::I128(n, scale) => Decimal::from_storage_coefficient(&n.to_le_bytes(), scale),
            Self::I256(n, scale) => Decimal::from_storage_coefficient(&n.to_le_bytes(), scale),
        })
    }

    pub fn is_zero(self) -> bool {
        match self {
            Self::Scalar(value) => value.is_zero(),
            Self::I32(n, _) => *n == 0,
            Self::I64(n, _) => *n == 0,
            Self::I128(n, _) => *n == 0,
            Self::I256(n, _) => *n == i256::ZERO,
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
        // Structural equality also compares display and scale, unlike SQL comparison.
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

impl ColumnReader {
    pub fn decimal_view(&self) -> Option<DecimalView<'_>> {
        let ColumnData::Numeric(array) = self.data.as_ref() else {
            return None;
        };
        Some(match array {
            NumberArray::I32(a) => DecimalView::I32(self.numeric_view(a), a.scale() as u8),
            NumberArray::I64(a) => DecimalView::I64(self.numeric_view(a), a.scale() as u8),
            NumberArray::I128(a) => DecimalView::I128(self.numeric_view(a), a.scale() as u8),
            NumberArray::I256(a) => DecimalView::I256(self.numeric_view(a), a.scale() as u8),
            _ => return None,
        })
    }
}

// Read magnitude limbs without allocating a temporary byte vector. All SQL
// coefficients fit in 255 magnitude bits. Reject wider unchecked intermediates.
pub(super) fn coefficient_256(value: &Decimal) -> Option<i256> {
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
