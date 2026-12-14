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
use sql_types::TypeHandle;
use std::sync::Arc;

/// An independently typed scalar in a compiled expression. The owner retains
/// the type table for parameterized declarations, including typed NULLs.
#[derive(Clone, Debug)]
pub struct TypedValue(Repr);

#[derive(Clone, Debug)]
#[repr(u8)]
enum Repr {
    Null(TypeHandle),
    Signed(TypeHandle, i64),
    Unsigned(TypeHandle, u64),
    Float32(TypeHandle, f32),
    Float64(TypeHandle, f64),
    Short {
        len: u8,
        data: [u8; 10],
        type_handle: TypeHandle,
    },
    Shared(TypeHandle, Arc<Value>),
}

impl TypedValue {
    pub fn new(type_handle: TypeHandle, value: Value) -> Self {
        Self(match value {
            Value::Null => Repr::Null(type_handle),
            Value::Signed(x) => Repr::Signed(type_handle, x),
            Value::Unsigned(x) => Repr::Unsigned(type_handle, x),
            Value::Float32(x) => Repr::Float32(type_handle, x),
            Value::Float64(x) => Repr::Float64(type_handle, x),
            Value::Binary(bytes) if bytes.len() <= 10 => {
                let mut data = [0; 10];
                data[..bytes.len()].copy_from_slice(&bytes);
                Repr::Short {
                    len: bytes.len() as u8,
                    data,
                    type_handle,
                }
            }
            other => Repr::Shared(type_handle, Arc::new(other)),
        })
    }

    pub fn type_handle(&self) -> TypeHandle {
        match self.0 {
            Repr::Null(type_handle)
            | Repr::Signed(type_handle, _)
            | Repr::Unsigned(type_handle, _)
            | Repr::Float32(type_handle, _)
            | Repr::Float64(type_handle, _)
            | Repr::Short { type_handle, .. }
            | Repr::Shared(type_handle, _) => type_handle,
        }
    }

    pub fn as_ref(&self) -> ValueRef<'_> {
        match &self.0 {
            Repr::Null(_) => ValueRef::Null,
            Repr::Signed(_, x) => ValueRef::Signed(*x),
            Repr::Unsigned(_, x) => ValueRef::Unsigned(*x),
            Repr::Float32(_, x) => ValueRef::Float32(*x),
            Repr::Float64(_, x) => ValueRef::Float64(*x),
            Repr::Short { len, data, .. } => ValueRef::Binary(&data[..*len as usize]),
            Repr::Shared(_, value) => value.as_ref().as_ref(),
        }
    }

    pub fn to_value(&self) -> Value {
        match &self.0 {
            Repr::Shared(_, v) => (**v).clone(),
            _ => self.as_ref().into_owned(),
        }
    }
}
