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

use crate::startup;

#[cxx::bridge(namespace = "oceanbase::config")]
mod ffi {
    extern "Rust" {
        fn configure_startup_storage_paths(data: &[u8], redo: &[u8]) -> String;
    }
}

fn configure_startup_storage_paths(data: &[u8], redo: &[u8]) -> String {
    let (Ok(data), Ok(redo)) = (std::str::from_utf8(data), std::str::from_utf8(redo)) else {
        return "storage directories must be UTF-8".into();
    };
    startup::configure_storage_paths(std::path::Path::new(data), std::path::Path::new(redo))
        .err()
        .map_or_else(String::new, |error| error.to_string())
}
