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

//! Linux native scalar ABI. All inputs are non-null float8 columns.
//! V1 records are frozen. Descriptors and their names live for the entire
//! process. Calls may run concurrently and borrow buffers only until return.
use std::ffi::c_void;

pub const MAJOR: u32 = 1;
pub const FLOAT8: u32 = 1;
pub const BOOL: u32 = 2;
pub const MAX_ARGS: usize = 3;

#[repr(C)]
pub struct Header {
    pub major: u32,
    pub size: u32,
}

pub type Query = unsafe extern "C" fn(u32, *mut *const Header) -> i32;

#[repr(C)]
pub struct Module {
    pub header: Header,
    pub required_features: u64,
    pub count: u32,
    pub stride: u32,
    pub exports: *const Export,
}

#[repr(C)]
pub struct Export {
    pub name: *const u8,
    pub name_len: u32,
    pub arity: u32,
    pub result: u32,
    pub invoke: Option<Invoke>,
}

// SAFETY: shared access only exposes raw pointers. Publication through Query
// requires immutable static storage for the entire descriptor tree.
unsafe impl Sync for Module {}
unsafe impl Sync for Export {}

#[repr(C)]
pub struct Failure {
    /// Zero-based index in the compacted batch, or u32::MAX for the whole call.
    pub row: u32,
    pub length: u32,
    pub message: [u8; 256],
}

/// Pointers to arity columns of rows doubles, disjoint writable output
/// (rows doubles or rows bytes with values 0/1), and a writable error slot.
/// Zero means every output was written. On failure only Failure is consumed.
pub type Invoke = unsafe extern "C" fn(
    columns: *const *const f64,
    rows: u32,
    output: *mut c_void,
    error: *mut Failure,
) -> i32;
