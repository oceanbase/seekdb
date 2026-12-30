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

//! Load exactly the bytes whose digest was checked, without reopening a package path.
use std::{ffi::CString, fs::File, io::Write, os::fd::FromRawFd};

pub(super) fn load(bytes: &[u8]) -> Result<plugin_abi::Query, String> {
    // SAFETY: constant NUL-terminated name, sole ownership of the new fd.
    let fd = unsafe {
        libc::memfd_create(
            c"native-udf".as_ptr(),
            libc::MFD_CLOEXEC | libc::MFD_ALLOW_SEALING,
        )
    };
    if fd < 0 {
        return Err(std::io::Error::last_os_error().to_string());
    }
    let mut image = unsafe { File::from_raw_fd(fd) };
    image.write_all(bytes).map_err(|e| e.to_string())?;
    let seals = libc::F_SEAL_WRITE | libc::F_SEAL_GROW | libc::F_SEAL_SHRINK | libc::F_SEAL_SEAL;
    if unsafe { libc::fcntl(fd, libc::F_ADD_SEALS, seals) } < 0 {
        return Err(std::io::Error::last_os_error().to_string());
    }
    let path = CString::new(format!("/proc/self/fd/{fd}")).unwrap();
    // SAFETY: only administrator-installed, trusted libraries may reach this
    // point. Constructors run before any ABI checks. Never dlclose: even a
    // rejected module can have registered callbacks. Retain the fd so the
    // loader cannot reuse the same pathname for a different image.
    unsafe {
        let handle = libc::dlopen(path.as_ptr(), libc::RTLD_NOW | libc::RTLD_LOCAL);
        if handle.is_null() {
            return Err("cannot load native library".into());
        }
        std::mem::forget(image);
        let symbol = libc::dlsym(handle, c"plugin_query_v1".as_ptr());
        if symbol.is_null() {
            return Err("missing plugin_query_v1".into());
        }
        Ok(std::mem::transmute::<*mut libc::c_void, plugin_abi::Query>(
            symbol,
        ))
    }
}
