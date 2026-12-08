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

use std::mem::MaybeUninit;

pub(crate) fn local_seconds_since_midnight() -> Option<u32> {
    // SAFETY: a null pointer requests only the return value.
    let now = unsafe { libc::time(std::ptr::null_mut()) };
    if now == -1 {
        return None;
    }
    let mut local = MaybeUninit::<libc::tm>::uninit();
    // SAFETY: both pointers are valid and success initializes local.
    if unsafe { libc::localtime_r(&now, local.as_mut_ptr()) }.is_null() {
        return None;
    }
    // SAFETY: localtime_r succeeded.
    let local = unsafe { local.assume_init() };
    Some((local.tm_hour * 3600 + local.tm_min * 60 + local.tm_sec) as u32)
}
