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

use crate::{Temporal, Value, ValueRef};
use arrow_array::{
    Array, Float32Array, Float64Array, Int32Array, Int64Array, UInt16Array, UInt64Array,
};
use arrow_buffer::NullBuffer;
use sql_types::{LogicalType, LogicalTypeId as Id, PhysicalType};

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
        if id == Id::Decimal {
            return None;
        }
        Some(match declaration.physical_type() {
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
            PhysicalType::Null | PhysicalType::Bytes | PhysicalType::I128 | PhysicalType::I256 => return None,
        })
    }
}

macro_rules! numeric_columns {
    ($( $kind:ident($native:ty, $array:ty) {
        $pattern:pat $(if $guard:expr)? => $encode:expr, $decode:expr
    } )+) => {
        pub(super) enum Numbers { $( $kind(Vec<$native>), )+ }
        #[derive(Debug)]
        pub(super) enum NumberArray { $( $kind($array), )+ }

        impl Numbers {
            pub(super) fn start(declaration: Option<&LogicalType>, value: &Value, nulls: usize, capacity: usize) -> Option<Self> {
                if let Some(declaration) = declaration {
                    let mut data = Self::for_type(declaration)?;
                    match &mut data {
                        $( Self::$kind(values) => *values = buffer(nulls, capacity), )+
                    }
                    return data.push(value).then_some(data);
                }
                // Rows without a declaration infer their representation from the payload.
                match value.as_ref() {
                    $( $pattern $(if $guard)? => {
                        let mut data = buffer(nulls, capacity);
                        data.push($encode);
                        Some(Self::$kind(data))
                    } )+
                    _ => None,
                }
            }

            pub(super) fn push(&mut self, value: &Value) -> bool {
                match (self, value.as_ref()) {
                    $( (Self::$kind(data), $pattern) $(if $guard)? => data.push($encode),
                       (Self::$kind(data), ValueRef::Null) => data.push(<$native>::default()), )+
                    _ => return false,
                }
                true
            }

            pub(super) fn value(&self, i: usize) -> Value {
                match self { $( Self::$kind(data) => ($decode)(data[i]).into_owned(), )+ }
            }

            pub(super) fn finish(self, validity: Option<NullBuffer>) -> NumberArray {
                match self { $( Self::$kind(data) => NumberArray::$kind(<$array>::new(data.into(), validity)), )+ }
            }
        }

        impl NumberArray {
            pub(super) fn get(&self, i: usize) -> ValueRef<'_> {
                match self {
                    $( Self::$kind(a) if a.is_valid(i) => ($decode)(a.value(i)), )+
                    _ => ValueRef::Null,
                }
            }
        }
    }
}

// MIN lies outside the SQL epoch range and denotes a non-null zero date.
// A raw MIN supplied by a caller, or a calendar value with zero components,
// stays lossless in the general value column. SQL NULL uses only the bitmap.
numeric_columns! {
    Signed(i64, Int64Array) { ValueRef::Signed(x) => x, ValueRef::Signed }
    Unsigned(u64, UInt64Array) { ValueRef::Unsigned(x) => x, ValueRef::Unsigned }
    Float32(f32, Float32Array) { ValueRef::Float32(x) => x, ValueRef::Float32 }
    Float64(f64, Float64Array) { ValueRef::Float64(x) => x, ValueRef::Float64 }
    Bit(u64, UInt64Array) { ValueRef::Bit(x) => x, ValueRef::Bit }
    Enum(u16, UInt16Array) { ValueRef::Enum(x) => x, ValueRef::Enum }
    Set(u64, UInt64Array) { ValueRef::Set(x) => x, ValueRef::Set }
    Year(u16, UInt16Array) {
        ValueRef::Temporal(Temporal::Year(x)) => x, |x| ValueRef::Temporal(Temporal::Year(x))
    }
    Time(i64, Int64Array) {
        ValueRef::Temporal(Temporal::Time(x)) => x, |x| ValueRef::Temporal(Temporal::Time(x))
    }
    Date(i32, Int32Array) {
        ValueRef::Temporal(Temporal::Date(x)) if x != Some(i32::MIN) => x.unwrap_or(i32::MIN),
        |x| ValueRef::Temporal(Temporal::Date((x != i32::MIN).then_some(x)))
    }
    DateTime(i64, Int64Array) {
        ValueRef::Temporal(Temporal::DateTime(x)) if x != Some(i64::MIN) => x.unwrap_or(i64::MIN),
        |x| ValueRef::Temporal(Temporal::DateTime((x != i64::MIN).then_some(x)))
    }
    Timestamp(i64, Int64Array) {
        ValueRef::Temporal(Temporal::Timestamp(x)) if x != Some(i64::MIN) => x.unwrap_or(i64::MIN),
        |x| ValueRef::Temporal(Temporal::Timestamp((x != i64::MIN).then_some(x)))
    }
}
