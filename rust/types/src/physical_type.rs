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

//! Payloads shared by execution buffers and physical rows. This crate has
//! no dependency on SQL declarations, the storage engine or a wire format.

/// Representation of one non-null value. A column's validity is separate.
/// The discriminant has no on-disk meaning. Each codec supports a subset.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum PhysicalType {
    /// No payload for an untyped NULL.
    Null,
    U16,
    U32,
    I32,
    I64,
    U64,
    I128,
    I256,
    F32,
    F64,
    /// Variable-length bytes. Encoding and collation are column properties.
    Bytes,
    /// One child vector per field and a separate parent validity mask.
    Struct,
}

impl PhysicalType {
    /// Byte stride of a packed payload, excluding validity and offsets.
    pub const fn fixed_width(self) -> Option<usize> {
        match self {
            Self::Null => Some(0),
            Self::U16 => Some(size_of::<u16>()),
            Self::I32 | Self::U32 => Some(size_of::<i32>()),
            Self::I64 => Some(size_of::<i64>()),
            Self::U64 => Some(size_of::<u64>()),
            Self::I128 => Some(size_of::<i128>()),
            Self::I256 => Some(32),
            Self::F32 => Some(size_of::<f32>()),
            Self::F64 => Some(size_of::<f64>()),
            Self::Bytes | Self::Struct => None,
        }
    }
}
