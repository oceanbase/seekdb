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

//! wasm32 guest bindings for independent, STRICT functions with float8 inputs.
#![no_std]

use core::{array, slice};

#[cfg(target_arch = "wasm32")]
#[panic_handler]
fn panic(_: &core::panic::PanicInfo<'_>) -> ! {
    core::arch::wasm32::unreachable()
}

/// Export a module's independent functions in one invocation. The generated
/// batch entry points call each scalar function once per non-NULL row.
/// Inputs are `f64`, results are `f64` or `bool`. Use `#[name = "..."]` to
/// override the WASM export name.
#[macro_export]
macro_rules! export {
    (@name $function:ident) => { stringify!($function) };
    (@name $function:ident $name:literal) => { $name };
    (@type f64) => { r#""float8""# };
    (@type bool) => { r#""bool""# };
    (@list $first:expr $(, $rest:expr)*) => { concat!($first $(, ",", $rest)*) };
    ($(
        $(#[name = $name:literal])?
        fn $function:ident($($arg:ident: $input:ident),+ $(,)?) -> $result:ident $body:block
    )+) => {
        const _: () = {
            const ABI: &[u8] = concat!(
                r#"{"version":1,"base_bytes":65536,"max_pages":256,"functions":{"#,
                $crate::export!(@list $(concat!(
                    '"', $crate::export!(@name $function $($name)?), r#"":{"arguments":["#,
                    $crate::export!(@list $($crate::export!(@type $input)),+),
                    r#"],"result":"#, $crate::export!(@type $result),
                    r#","max_rows":1024,"output_limit":0,"independent":true}"#,
                )),+),
                "}}",
            ).as_bytes();
            #[used]
            #[unsafe(link_section = "sql-column-abi")]
            static METADATA: [u8; ABI.len()] = *ABI.as_array().unwrap();
        };

        $(
            fn $function($($arg: $input),+) -> $result $body

            const _: () = {
                #[unsafe(export_name = $crate::export!(@name $function $($name)?))]
                unsafe extern "C" fn invoke(rows: u32, frame: u32) -> u32 {
                    const ARITY: usize = [$(stringify!($arg)),+].len();
                    let compute = |[$($arg),+]: [f64; ARITY]| self::$function($($arg),+);
                    // The host supplies a live frame for this declared signature.
                    unsafe { $crate::evaluate(rows, frame, compute) }
                }
            };
        )+
    };
}

#[repr(C)]
struct Column {
    kind: u32,
    data: u32,
    len: u32,
    offsets: u32,
    offsets_len: u32,
    validity: u32,
    validity_len: u32,
    reserved: u32,
}
const _: () = assert!(size_of::<Column>() == 32);

#[doc(hidden)]
pub trait Output {
    const KIND: u32;
    fn bytes(rows: usize) -> usize;
    fn write(self, data: &mut [u8], row: usize);
}

impl Output for f64 {
    const KIND: u32 = 1;
    fn bytes(rows: usize) -> usize {
        rows * size_of::<f64>()
    }
    fn write(self, data: &mut [u8], row: usize) {
        let (values, _) = data.as_chunks_mut::<8>();
        values[row] = self.to_le_bytes();
    }
}

impl Output for bool {
    const KIND: u32 = 2;
    fn bytes(rows: usize) -> usize {
        rows.div_ceil(8)
    }
    fn write(self, data: &mut [u8], row: usize) {
        data[row / 8] |= (self as u8) << (row % 8);
    }
}

/// # Safety
/// The host must keep the aligned header, descriptors and buffers live for
/// this call. The header and N + 1 descriptors must be readable and all
/// buffer ranges must be valid for their declared lengths. The two zeroed
/// output buffers are exclusive and disjoint from the frame metadata and
/// the initialized, read-only inputs.
#[doc(hidden)]
pub unsafe fn evaluate<const N: usize, R: Output>(
    rows: u32,
    frame: u32,
    compute: impl Fn([f64; N]) -> R,
) -> u32 {
    if !(1..=1024).contains(&rows) {
        return u32::MAX;
    }
    let header = unsafe { &*(frame as *const [u32; 8]) };
    if header[..3] != [1, N as u32, rows] {
        return u32::MAX;
    }
    let rows = rows as usize;
    let columns = unsafe { slice::from_raw_parts((frame + 32) as *const Column, N + 1) };
    let output = &columns[N];
    if columns[..N]
        .iter()
        .any(|input| input.kind != f64::KIND || input.len as usize != f64::bytes(rows))
        || output.kind != R::KIND
        || output.len as usize != R::bytes(rows)
        || output.validity_len as usize != rows.div_ceil(8)
    {
        return u32::MAX;
    }

    let inputs: [&[f64]; N] =
        array::from_fn(|i| unsafe { slice::from_raw_parts(columns[i].data as *const f64, rows) });
    let data = unsafe { slice::from_raw_parts_mut(output.data as *mut u8, R::bytes(rows)) };
    let validity =
        unsafe { slice::from_raw_parts_mut(output.validity as *mut u8, rows.div_ceil(8)) };
    for row in 0..rows {
        compute(array::from_fn(|i| inputs[i][row])).write(data, row);
        validity[row / 8] |= 1 << (row % 8);
    }
    0
}
