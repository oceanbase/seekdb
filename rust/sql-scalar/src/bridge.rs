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

use crate::SignedOperation;

#[cxx::bridge(namespace = "oceanbase::sql::scalar")]
mod ffi {
    extern "Rust" {
        fn add_signed(left: i64, right: i64, output: &mut i64) -> bool;
    }
}

fn add_signed(left: i64, right: i64, output: &mut i64) -> bool {
    if let Some(value) = SignedOperation::Add.checked(left, right) {
        *output = value;
        true
    } else {
        false
    }
}
