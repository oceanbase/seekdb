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

mod architecture;

use std::env;
use std::path::Path;

fn main() {
    let root = Path::new("../..");
    let workspace = refpact::Workspace::options(root)
        .reading_dependencies()
        .load()
        .unwrap_or_else(|error| panic!("Cannot check workspace boundaries: {error}"));

    println!("cargo::rerun-if-changed=../../Cargo.toml");
    println!("cargo::rerun-if-changed=../../Cargo.lock");
    for member in workspace.members() {
        println!("cargo::rerun-if-changed=../../{}/Cargo.toml", member.dir);
        println!("cargo::rerun-if-changed=../../{}/src", member.dir);
    }
    architecture::check(&workspace);

    let flags = match (
        env::var("OPT_LEVEL").as_deref(),
        env::var("DEBUG").as_deref(),
    ) {
        (Ok("0"), _) => "Debug",
        (_, Ok("true")) => "RelWithDebInfo",
        _ => "Release",
    };
    println!("cargo::rustc-env=BUILD_FLAGS={flags}");
    println!(
        "cargo::rustc-env=BUILD_INFO={}",
        env::var("TARGET").unwrap()
    );
}
