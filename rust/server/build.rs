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

fn main() {
    println!("cargo::rerun-if-changed=build.rs");
    // A fixed load address avoids storing relative relocations for the Linux server.
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("linux") {
        println!("cargo::rustc-link-arg-bin=seekdb=-no-pie");
    }
    // The pinned toolchain uses LLD on this target. Leave custom linkers and
    // unoptimized builds alone so debugging keeps distinct function addresses.
    if std::env::var("TARGET").as_deref() == Ok("x86_64-unknown-linux-gnu")
        && std::env::var_os("RUSTC_LINKER").is_none()
        && std::env::var("OPT_LEVEL").as_deref() != Ok("0")
    {
        println!("cargo::rustc-link-arg-bin=seekdb=-Wl,--icf=all");
    }
}
