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

use crate::{Value, ValueRef};
use arrow_array::{Array, Float32Array, Float64Array, Int64Array, UInt16Array, UInt64Array};
use arrow_buffer::NullBuffer;

// Keep each SQL payload tag when physical representations coincide (BIT,
// unsigned integers and SET all use u64). All variants share one validity map.
macro_rules! numeric_columns {
    ($( $kind:ident($native:ty, $array:ty) ),+ $(,)?) => {
        pub(super) enum Numbers { $( $kind(Vec<$native>), )+ }
        #[derive(Debug)]
        pub(super) enum NumberArray { $( $kind($array), )+ }

        impl Numbers {
            pub(super) fn start(value: &Value, nulls: usize, capacity: usize) -> Option<Self> {
                match value {
                    $( Value::$kind(x) => {
                        let mut data = Vec::with_capacity(capacity);
                        data.resize(nulls, <$native>::default());
                        data.push(*x);
                        Some(Self::$kind(data))
                    } )+
                    _ => None,
                }
            }

            pub(super) fn push(&mut self, value: &Value) -> bool {
                match (self, value) {
                    $( (Self::$kind(data), Value::$kind(x)) => data.push(*x),
                       (Self::$kind(data), Value::Null) => data.push(<$native>::default()), )+
                    _ => return false,
                }
                true
            }

            pub(super) fn value(&self, i: usize) -> Value {
                match self { $( Self::$kind(data) => Value::$kind(data[i]), )+ }
            }

            pub(super) fn finish(self, validity: Option<NullBuffer>) -> NumberArray {
                match self { $( Self::$kind(data) => NumberArray::$kind(<$array>::new(data.into(), validity)), )+ }
            }
        }

        impl NumberArray {
            pub(super) fn get(&self, i: usize) -> ValueRef<'_> {
                match self {
                    $( Self::$kind(a) if a.is_valid(i) => ValueRef::$kind(a.value(i)), )+
                    _ => ValueRef::Null,
                }
            }
        }
    }
}

numeric_columns! {
    Signed(i64, Int64Array),
    Unsigned(u64, UInt64Array),
    Float32(f32, Float32Array),
    Float64(f64, Float64Array),
    Bit(u64, UInt64Array),
    Enum(u16, UInt16Array),
    Set(u64, UInt64Array),
}
