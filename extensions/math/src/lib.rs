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

#![cfg_attr(target_arch = "wasm32", no_std)]

#[cfg(target_arch = "wasm32")]
mod guest {
    use core::{mem::size_of, panic::PanicInfo, slice};

    const MANIFEST: &[u8] = br#"{"version":1,"base_bytes":65536,"max_pages":256,"functions":{
      "add":{"arguments":["float8","float8"],"result":"float8","max_rows":1024,"output_limit":0,"independent":true},
      "sub":{"arguments":["float8","float8"],"result":"float8","max_rows":1024,"output_limit":0,"independent":true},
      "in-range":{"arguments":["float8","float8","float8"],"result":"bool","max_rows":1024,"output_limit":0,"independent":true}
    }}"#;

    #[used]
    #[unsafe(link_section = "sql-column-abi")]
    static METADATA: [u8; MANIFEST.len()] = *MANIFEST.as_array().unwrap();

    #[panic_handler]
    fn panic(_: &PanicInfo<'_>) -> ! {
        core::arch::wasm32::unreachable()
    }

    #[derive(Clone, Copy)]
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

    enum Operation {
        Add,
        Subtract,
        InRange,
    }

    impl Operation {
        fn arity(&self) -> usize {
            match self {
                Self::Add | Self::Subtract => 2,
                Self::InRange => 3,
            }
        }
    }

    // The host built and initialized the frame in this instance and keeps it
    // alive until return. It aligns all buffers and gives the guest exclusive
    // access to the complete linear memory for this call.
    unsafe fn execute(rows: u32, frame: u32, operation: Operation) -> u32 {
        let rows = rows as usize;
        let argc = operation.arity();
        let frame = frame as usize;
        if !(1..=1024).contains(&rows) {
            return u32::MAX;
        }
        let header = unsafe { slice::from_raw_parts(frame as *const u32, 8) };
        if header[0] != 1 || header[1] as usize != argc || header[2] as usize != rows {
            return u32::MAX;
        }
        let columns = unsafe { slice::from_raw_parts((frame + 32) as *const Column, argc + 1) };
        let read = |column: usize, row: usize| unsafe {
            ((columns[column].data as usize) as *const f64)
                .add(row)
                .read()
        };
        let output = columns[argc];
        let bool_result = matches!(operation, Operation::InRange);
        let (kind, length) = if bool_result {
            (2, rows.div_ceil(8))
        } else {
            (1, rows * 8)
        };
        if columns[..argc]
            .iter()
            .any(|input| input.kind != 1 || input.len as usize != rows * 8)
            || output.kind != kind
            || output.len as usize != length
            || output.validity_len as usize != rows.div_ceil(8)
        {
            return u32::MAX;
        }
        let validity = output.validity as *mut u8;
        for row in 0..rows {
            let left = read(0, row);
            let right = read(1, row);
            let write_double = |value| unsafe { (output.data as *mut f64).add(row).write(value) };
            match operation {
                Operation::Add => write_double(left + right),
                Operation::Subtract => write_double(left - right),
                Operation::InRange => {
                    if right <= left && left <= read(2, row) {
                        unsafe {
                            *(output.data as *mut u8).add(row / 8) |= 1 << (row % 8);
                        }
                    }
                }
            }
            unsafe {
                *validity.add(row / 8) |= 1 << (row % 8);
            }
        }
        0
    }

    #[unsafe(export_name = "add")]
    unsafe extern "C" fn add(rows: u32, frame: u32) -> u32 {
        unsafe { execute(rows, frame, Operation::Add) }
    }

    #[unsafe(export_name = "sub")]
    unsafe extern "C" fn sub(rows: u32, frame: u32) -> u32 {
        unsafe { execute(rows, frame, Operation::Subtract) }
    }

    #[unsafe(export_name = "in-range")]
    unsafe extern "C" fn in_range(rows: u32, frame: u32) -> u32 {
        unsafe { execute(rows, frame, Operation::InRange) }
    }
}
