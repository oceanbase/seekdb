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

//! The internal arrays contain PG-relative dates and timestamps. Only the
//! exchange boundary interprets Arrow date/time types as Unix-relative.

use super::{DecimalRef, Vector, VectorRepr};
use crate::scalar_value_view::FloatFormat;
use crate::{Error, ScalarValueView as View, Temporal};
use arrow_array::{
    Array, ArrayRef, BinaryArray, Decimal128Array, Decimal256Array, Decimal32Array, Decimal64Array,
    Float32Array, Float64Array, Int32Array, Int64Array, UInt16Array, UInt64Array,
};
use types::{LogicalType, LogicalTypeId as Id, PhysicalType};

impl Vector {
    /// Check structure once before publication. The writer checks each append
    /// and the exchange boundary validates any untrusted array contents.
    pub(super) fn flat(
        logical_type: LogicalType,
        array: ArrayRef,
        row_count: usize,
    ) -> Result<Self, Error> {
        if array.len() != row_count {
            return Err(Error::InvalidRow);
        }
        let data = array.as_any();
        let compatible = if let Some((precision, scale)) = logical_type.decimal_parts() {
            macro_rules! decimal {
                ($array:ty) => {
                    data.downcast_ref::<$array>()
                        .is_some_and(|a| (a.precision(), a.scale()) == (precision, scale as i8))
                };
            }
            match logical_type.physical_type() {
                PhysicalType::I32 => decimal!(Decimal32Array),
                PhysicalType::I64 => decimal!(Decimal64Array),
                PhysicalType::I128 => decimal!(Decimal128Array),
                PhysicalType::I256 => decimal!(Decimal256Array),
                _ => false,
            }
        } else {
            match logical_type.physical_type() {
                PhysicalType::I32 => data.is::<Int32Array>(),
                PhysicalType::I64 => data.is::<Int64Array>(),
                PhysicalType::U16 => data.is::<UInt16Array>(),
                PhysicalType::U64 => data.is::<UInt64Array>(),
                PhysicalType::F32 => data.is::<Float32Array>(),
                PhysicalType::F64 => data.is::<Float64Array>(),
                PhysicalType::Bytes => data.is::<BinaryArray>(),
                _ => false,
            }
        };
        if !compatible {
            return Err(Error::TypeMismatch);
        }
        Ok(Self {
            logical_type,
            row_count,
            repr: VectorRepr::Flat(array),
        })
    }
}

/// Scalar access only. Numeric kernels downcast once when borrowing a view.
pub(super) fn read<'a>(
    array: &'a ArrayRef,
    declaration: &'a LogicalType,
    index: usize,
) -> Result<View<'a>, Error> {
    macro_rules! data {
        ($array:ty) => {{
            let column = array
                .as_any()
                .downcast_ref::<$array>()
                .ok_or(Error::TypeMismatch)?;
            if column.is_null(index) {
                return Ok(View::Null(declaration));
            }
            column
        }};
    }
    let id = declaration.id();
    Ok(match id {
        Id::I8 | Id::I16 | Id::I24 | Id::I32 | Id::I64 => View::Signed {
            value: data!(Int64Array).value(index),
            id,
        },
        Id::U8 | Id::U16 | Id::U24 | Id::U32 | Id::U64 => View::Unsigned {
            value: data!(UInt64Array).value(index),
            id,
        },
        Id::Bit => View::Bit {
            value: data!(UInt64Array).value(index),
            width: declaration.bit_width().unwrap(),
        },
        Id::Enum => View::Enum {
            index: data!(UInt16Array).value(index),
            declaration,
        },
        Id::Set => View::Set {
            mask: data!(UInt64Array).value(index),
            declaration,
        },
        Id::F32 | Id::UnsignedF32 => View::Float32 {
            value: data!(Float32Array).value(index),
            format: FloatFormat::from_type(declaration),
        },
        Id::F64 | Id::UnsignedF64 => View::Float64 {
            value: data!(Float64Array).value(index),
            format: FloatFormat::from_type(declaration),
        },
        Id::Year | Id::Date | Id::Time | Id::DateTime | Id::Timestamp => {
            let encoded = match id {
                Id::Year => i64::from(data!(UInt16Array).value(index)),
                Id::Date => i64::from(data!(Int32Array).value(index)),
                _ => data!(Int64Array).value(index),
            };
            View::Temporal {
                value: Temporal::validated(id, encoded),
                precision: declaration.fractional_seconds_precision().unwrap_or(0),
            }
        }
        Id::Decimal => {
            let scale = declaration.decimal_scale().unwrap();
            let value = match declaration.physical_type() {
                PhysicalType::I32 => DecimalRef::I32(&data!(Decimal32Array).values()[index], scale),
                PhysicalType::I64 => DecimalRef::I64(&data!(Decimal64Array).values()[index], scale),
                PhysicalType::I128 => {
                    DecimalRef::I128(&data!(Decimal128Array).values()[index], scale)
                }
                PhysicalType::I256 => {
                    DecimalRef::I256(&data!(Decimal256Array).values()[index], scale)
                }
                _ => return Err(Error::TypeMismatch),
            };
            View::Decimal { value, declaration }
        }
        _ if declaration.physical_type() == PhysicalType::Bytes => {
            View::from_bytes(declaration, data!(BinaryArray).value(index))
        }
        _ => return Err(Error::TypeMismatch),
    })
}
