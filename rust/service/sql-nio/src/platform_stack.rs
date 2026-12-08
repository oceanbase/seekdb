// Copyright (c) 2025 OceanBase.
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

use std::io;

pub(crate) struct NativeStackBounds {
    pub low: usize,
    pub high: usize,
}

#[cfg(any(target_os = "linux", target_os = "android"))]
use std::mem::MaybeUninit;

#[cfg(any(target_os = "linux", target_os = "android"))]
pub(crate) fn stack_bounds() -> io::Result<NativeStackBounds> {
    // Only the current thread initializes and destroys this platform attribute.
    let mut attr = MaybeUninit::<libc::pthread_attr_t>::uninit();
    let mut base = std::ptr::null_mut();
    let mut size = 0;
    let (code, destroyed) = unsafe {
        let initial = libc::pthread_getattr_np(libc::pthread_self(), attr.as_mut_ptr());
        if initial != 0 {
            return Err(io::Error::from_raw_os_error(initial));
        }
        let code = libc::pthread_attr_getstack(attr.as_ptr(), &mut base, &mut size);
        (code, libc::pthread_attr_destroy(attr.as_mut_ptr()))
    };
    for result in [code, destroyed] {
        if result != 0 {
            return Err(io::Error::from_raw_os_error(result));
        }
    }
    let low = base as usize;
    let high = low
        .checked_add(size)
        .filter(|&high| high > low)
        .ok_or_else(|| io::Error::other("invalid SQL worker stack"))?;
    Ok(NativeStackBounds { low, high })
}

#[cfg(not(any(target_os = "linux", target_os = "android")))]
pub(crate) fn stack_bounds() -> io::Result<NativeStackBounds> {
    Err(io::Error::new(
        io::ErrorKind::Unsupported,
        "SQL worker stack bounds are not available on this platform",
    ))
}
