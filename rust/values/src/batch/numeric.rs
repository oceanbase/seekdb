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

use super::decimal_view::{coefficient_256, DecimalRef};
use crate::{ScalarValueView, Temporal};
use arrow_array::types::{
    Decimal128Type, Decimal256Type, Decimal32Type, Decimal64Type, DecimalType as _,
};
use arrow_array::{
    Array, Float32Array, Float64Array, Int32Array, Int64Array, PrimitiveArray, UInt16Array,
    UInt64Array,
};
use arrow_buffer::{i256, NullBuffer};
use crate::decimal::{Decimal, DecimalDisplay};

use types::{LogicalType, LogicalTypeId as Id, PhysicalType};

fn buffer<T: Default + Clone>(nulls: usize, capacity: usize) -> Vec<T> {
    let mut values = Vec::with_capacity(capacity);
    values.resize(nulls, T::default());
    values
}

impl Numbers {
    // Select the native buffer once per column. Retain the SQL payload tag
    // when several operations share a width (e.g. TIME and signed arithmetic).
    pub(super) fn for_type(declaration: &LogicalType) -> Option<Self> {
        let id = declaration.id();
        let physical = declaration.physical_type();
        if let Some(decimal) = declaration.decimal_parts() {
            return Some(match physical {
                PhysicalType::I32 => Self::I32(Vec::new(), decimal),
                PhysicalType::I64 => Self::I64(Vec::new(), decimal),
                PhysicalType::I128 => Self::I128(Vec::new(), decimal),
                PhysicalType::I256 => Self::I256(Vec::new(), decimal),
                _ => unreachable!("DECIMAL requires a signed coefficient"),
            });
        }
        Some(match physical {
            PhysicalType::I32 => Self::Date(Vec::new()),
            PhysicalType::I64 => {
                let values = Vec::new();
                match id {
                    Id::Time => Self::Time(values),
                    Id::DateTime => Self::DateTime(values),
                    Id::Timestamp => Self::Timestamp(values),
                    _ => Self::Signed(values),
                }
            }
            PhysicalType::U16 => {
                let values = Vec::new();
                match id {
                    Id::Year => Self::Year(values),
                    _ => Self::Enum(values),
                }
            }
            PhysicalType::U64 => {
                let values = Vec::new();
                match id {
                    Id::Bit => Self::Bit(values),
                    Id::Set => Self::Set(values),
                    _ => Self::Unsigned(values),
                }
            }
            PhysicalType::F32 => Self::Float32(Vec::new()),
            PhysicalType::F64 => Self::Float64(Vec::new()),
            PhysicalType::Null | PhysicalType::Bytes | PhysicalType::I128 | PhysicalType::I256 => {
                return None
            }
        })
    }
}

macro_rules! numeric_columns {
    ($( $kind:ident($native:ty, $array:ty) {
        $pattern:pat $(if $guard:expr)? => $encode:expr, |$v:ident,$t:ident| $decode:expr
    } )+
    ; $( $width:ident($integer:ty, $arrow_type:ty, $coefficient:expr) )+) => {
        pub(super) enum Numbers {
            $( $kind(Vec<$native>), )+
            $( $width(Vec<$integer>, (u8, u8)), )+
        }
        #[derive(Debug)]
        pub(super) enum NumberArray {
            $( $kind($array), )+
            $( $width(PrimitiveArray<$arrow_type>), )+
        }

        impl Numbers {
            pub(super) fn start(declaration: &LogicalType, nulls: usize, capacity: usize) -> Option<Self> {
                let mut data = Self::for_type(declaration)?;
                match &mut data {
                    $(Self::$kind(values) => *values = buffer(nulls, capacity),)+
                    $(Self::$width(values, _) => *values = buffer(nulls, capacity),)+
                }
                Some(data)
            }
            pub(super) fn len(&self) -> usize {
                match self {
                    $( Self::$kind(values) => values.len(), )+
                    $( Self::$width(values, _) => values.len(), )+
                }
            }
            pub(super) fn push(&mut self, value: ScalarValueView<'_>) -> bool {
                match (self, value) {
                    $( (Self::$kind(data), $pattern) $(if $guard)? => data.push($encode),
                       (Self::$kind(data), ScalarValueView::Null(_)) => data.push(<$native>::default()), )+
                    $( (Self::$width(data, declaration), ScalarValueView::Decimal { value: DecimalRef::$width(n, scale), .. })
                        if scale == declaration.1
                            && <$arrow_type>::is_valid_decimal_precision(*n, declaration.0) => data.push(*n),
                       (Self::$width(data, declaration), ScalarValueView::Decimal { value, .. }) => {
                            let value = value.as_decimal();
                            if value.scale() != declaration.1 || value.display() != DecimalDisplay::Inferred {
                                return false;
                            }
                            let Some(n) = ($coefficient)(&value) else { return false };
                            if !<$arrow_type>::is_valid_decimal_precision(n, declaration.0) {
                                return false;
                            }
                            data.push(n);
                       }
                       (Self::$width(data, _), ScalarValueView::Null(_)) => data.push(<$integer>::default()), )+
                    _ => return false,
                }
                true
            }

            pub(super) fn finish(self, validity: Option<NullBuffer>) -> NumberArray {
                match self {
                    $( Self::$kind(data) => NumberArray::$kind(<$array>::new(data.into(), validity)), )+
                    $( Self::$width(data, declaration) => NumberArray::$width(
                        PrimitiveArray::<$arrow_type>::new(data.into(), validity)
                            .with_precision_and_scale(declaration.0, declaration.1 as i8)
                            .expect("the declared precision fits the selected coefficient"),
                    ), )+
                }
            }
        }

        impl NumberArray {
            pub(super) fn get<'a>(&'a self, i: usize, declaration: &'a LogicalType) -> ScalarValueView<'a> {
                match self {
                    $( Self::$kind(a) if a.is_valid(i) => {
                        let $v = a.value(i);
                        let $t = declaration;
                        $decode
                    }, )+
                    $( Self::$width(a) if a.is_valid(i) => {
                        ScalarValueView::Decimal { value: DecimalRef::$width(&a.values()[i], a.scale() as u8), declaration }
                    } )+
                    _ => ScalarValueView::Null(declaration),
                }
            }
        }
    }
}

// MIN lies outside the SQL epoch range and denotes a non-null zero date.
// A raw MIN supplied by a caller, or a calendar value with zero components,
// stays lossless in the calendar column. SQL NULL uses only the bitmap.
fn integer_width(t: &LogicalType) -> types::LogicalTypeId {
    t.id()
}

numeric_columns! {
    Signed(i64, Int64Array) {
        ScalarValueView::Signed { value: x, .. } => x,
        |x, t| ScalarValueView::Signed { value: x, id: integer_width(t) }
    }
    Unsigned(u64, UInt64Array) {
        ScalarValueView::Unsigned { value: x, .. } => x,
        |x, t| ScalarValueView::Unsigned { value: x, id: integer_width(t) }
    }
    Float32(f32, Float32Array) {
        ScalarValueView::Float32 { value: x, .. } => x,
        |x, t| ScalarValueView::Float32 { value: x, format: crate::scalar_value_view::FloatFormat::from_type(t) }
    }
    Float64(f64, Float64Array) {
        ScalarValueView::Float64 { value: x, .. } => x,
        |x, t| ScalarValueView::Float64 { value: x, format: crate::scalar_value_view::FloatFormat::from_type(t) }
    }
    Bit(u64, UInt64Array) {
        ScalarValueView::Bit { value: x, .. } => x,
        |x, t| ScalarValueView::Bit { value: x, width: t.bit_width().unwrap() }
    }
    Enum(u16, UInt16Array) {
        ScalarValueView::Enum { index: x, .. } => x,
        |x, t| ScalarValueView::Enum { index: x, declaration: t }
    }
    Set(u64, UInt64Array) {
        ScalarValueView::Set { mask: x, .. } => x,
        |x, t| ScalarValueView::Set { mask: x, declaration: t }
    }
    Year(u16, UInt16Array) {
        ScalarValueView::Temporal { value: Temporal::Year(x), .. } => x,
        |x, t| ScalarValueView::Temporal { value: Temporal::Year(x), precision: t.fractional_seconds_precision().unwrap_or(0) }
    }
    Time(i64, Int64Array) {
        ScalarValueView::Temporal { value: Temporal::Time(x), .. } => x,
        |x, t| ScalarValueView::Temporal { value: Temporal::Time(x), precision: t.fractional_seconds_precision().unwrap_or(0) }
    }
    Date(i32, Int32Array) {
        ScalarValueView::Temporal { value: Temporal::Date(x), .. } if x != Some(i32::MIN) => x.unwrap_or(i32::MIN),
        |x, t| ScalarValueView::Temporal { value: Temporal::Date((x != i32::MIN).then_some(x)), precision: t.fractional_seconds_precision().unwrap_or(0) }
    }
    DateTime(i64, Int64Array) {
        ScalarValueView::Temporal { value: Temporal::DateTime(x), .. } if x != Some(i64::MIN) => x.unwrap_or(i64::MIN),
        |x, t| ScalarValueView::Temporal { value: Temporal::DateTime((x != i64::MIN).then_some(x)), precision: t.fractional_seconds_precision().unwrap_or(0) }
    }
    Timestamp(i64, Int64Array) {
        ScalarValueView::Temporal { value: Temporal::Timestamp(x), .. } if x != Some(i64::MIN) => x.unwrap_or(i64::MIN),
        |x, t| ScalarValueView::Temporal { value: Temporal::Timestamp((x != i64::MIN).then_some(x)), precision: t.fractional_seconds_precision().unwrap_or(0) }
    }
    ;
    I32(i32, Decimal32Type, |value: &Decimal| i32::try_from(value.coefficient()).ok())
    I64(i64, Decimal64Type, |value: &Decimal| i64::try_from(value.coefficient()).ok())
    I128(i128, Decimal128Type, |value: &Decimal| i128::try_from(value.coefficient()).ok())
    I256(i256, Decimal256Type, coefficient_256)
}
