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

//! Declare immutable, strict scalar functions without exposing Rust layouts.
#[doc(hidden)]
pub use plugin_abi as abi;

pub struct Error {
    pub row: Option<usize>,
    pub message: &'static str,
}

#[doc(hidden)]
type Compute<T, const N: usize> = fn([&[f64]; N], &mut [T]) -> Result<(), Error>;

#[doc(hidden)]
pub struct Kernel<T, const N: usize>(pub Compute<T, N>);

impl<T, const N: usize> Kernel<T, N> {
    /// # Safety
    /// Caller must provide N readable columns, a disjoint writable output
    /// of the declared type and a writable failure slot for this call.
    pub unsafe fn run(
        &self,
        inputs: *const *const f64,
        rows: u32,
        output: *mut std::ffi::c_void,
        failure: *mut abi::Failure,
    ) -> i32 {
        // SAFETY: the generated descriptor fixes T and N, and the host
        // supplies initialized buffers of exactly the requested length.
        let (cols, out) = unsafe {
            (
                std::array::from_fn(|i| std::slice::from_raw_parts(*inputs.add(i), rows as usize)),
                std::slice::from_raw_parts_mut(output.cast::<T>(), rows as usize),
            )
        };
        match (self.0)(cols, out) {
            Ok(()) => 0,
            Err(e) => {
                let slot = unsafe { &mut *failure };
                slot.row = e
                    .row
                    .and_then(|i| u32::try_from(i).ok())
                    .unwrap_or(u32::MAX);
                let len = e.message.floor_char_boundary(slot.message.len());
                slot.message[..len].copy_from_slice(&e.message.as_bytes()[..len]);
                slot.length = len as u32;
                1
            }
        }
    }
}

#[macro_export]
macro_rules! export {
    (@type float8) => { f64 };
    (@type bool) => { u8 };
    (@code float8) => { $crate::abi::FLOAT8 };
    (@code bool) => { $crate::abi::BOOL };
    ($($name:literal ($arity:literal) -> $ty:ident = $func:path),+ $(,)?) => {
        static EXPORTS: &[$crate::abi::Export] = &[$({
            const _: () = assert!($arity > 0 && $arity <= $crate::abi::MAX_ARGS);
            unsafe extern "C" fn invoke(inputs: *const *const f64, rows: u32,
                out: *mut std::ffi::c_void, failure: *mut $crate::abi::Failure) -> i32 {
                let kernel = $crate::Kernel::<$crate::export!(@type $ty), $arity>($func);
                // SAFETY: the descriptor and wrapper use the same signature.
                unsafe { kernel.run(inputs, rows, out, failure) }
            }
            let name: &'static str = $name;
            $crate::abi::Export {
                name: name.as_ptr(), name_len: name.len() as u32,
                arity: $arity, result: $crate::export!(@code $ty), invoke: Some(invoke),
            }
        }),+];
        static MODULE: $crate::abi::Module = $crate::abi::Module {
            header: $crate::abi::Header {
                major: $crate::abi::MAJOR,
                size: size_of::<$crate::abi::Module>() as u32,
            },
            required_features: 0, count: EXPORTS.len() as u32,
            stride: size_of::<$crate::abi::Export>() as u32, exports: EXPORTS.as_ptr(),
        };
        /// # Safety
        /// out must point to a writable header pointer.
        #[unsafe(no_mangle)]
        pub unsafe extern "C" fn plugin_query_v1(major: u32, out: *mut *const $crate::abi::Header) -> i32 {
            if major != MODULE.header.major || out.is_null() { return 1 }
            unsafe { *out = &MODULE.header };
            0
        }
    };
}
