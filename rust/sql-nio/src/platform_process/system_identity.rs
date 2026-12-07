// Copyright (c) 2026 OceanBase.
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

use std::ffi::{c_char, CStr};
use std::io;
use std::mem::MaybeUninit;

pub struct SystemIdentity {
    pub name: String,
    pub release: String,
    pub machine: String,
}

pub fn system_identity() -> io::Result<SystemIdentity> {
    let mut identity = MaybeUninit::<libc::utsname>::uninit();
    // SAFETY: uname receives a writable utsname and initializes it on success.
    if unsafe { libc::uname(identity.as_mut_ptr()) } != 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: uname has successfully initialized the whole record.
    let identity = unsafe { identity.assume_init() };
    let text = |field: &[c_char]| {
        // SAFETY: uname writes a NUL terminator in each of these arrays.
        unsafe { CStr::from_ptr(field.as_ptr()) }.to_string_lossy().into_owned()
    };
    Ok(SystemIdentity {
        name: text(&identity.sysname),
        release: text(&identity.release),
        machine: text(&identity.machine),
    })
}
