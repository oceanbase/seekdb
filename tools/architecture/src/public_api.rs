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

use std::collections::BTreeSet;
use std::error::Error;
use std::io::Write;
use std::process::Command;

use cargo_metadata::{DependencyKind, Metadata, Node, Package, Target};

use crate::architecture::is_internal;

const NIGHTLY: &str = "nightly-2026-03-20";

// The checker consumes a particular version of rustdoc JSON.
pub(crate) fn install() -> Result<(), Box<dyn Error>> {
    let status = Command::new("rustup")
        .args([
            "toolchain",
            "install",
            NIGHTLY,
            "--profile",
            "minimal",
            "--no-self-update",
        ])
        .status()?;
    if !status.success() {
        return Err(format!("installing {NIGHTLY} failed ({status})").into());
    }
    let status = Command::new("cargo")
        .args([
            "install",
            "--locked",
            "--version",
            "=0.5.0",
            "cargo-check-external-types",
        ])
        .status()?;
    if !status.success() {
        return Err(format!("installing cargo-check-external-types failed ({status})").into());
    }
    Ok(())
}

fn library(package: &Package) -> Option<&Target> {
    package
        .targets
        .iter()
        .find(|t| t.is_lib() || t.is_rlib() || t.is_dylib())
}

// Resolve the target's Rust name even when the importer used a dependency alias.
// A library with no direct Internal imports has no such dependency to expose.
fn allowed_crates<'a>(metadata: &'a Metadata, node: &Node) -> Option<BTreeSet<&'a str>> {
    let mut imports_internal = false;
    let mut allowed = BTreeSet::new();
    for dep in &node.deps {
        if !dep
            .dep_kinds
            .iter()
            .any(|kind| kind.kind == DependencyKind::Normal)
        {
            continue;
        }
        let Some(lib) = library(&metadata[&dep.pkg]) else {
            continue;
        };
        if metadata.workspace_members.contains(&dep.pkg) && is_internal(&lib.name) {
            imports_internal = true;
        } else {
            allowed.insert(lib.name.as_str());
        }
    }
    imports_internal.then_some(allowed)
}

pub(crate) fn check(metadata: &Metadata) -> Result<(), Box<dyn Error>> {
    let graph = metadata
        .resolve
        .as_ref()
        .ok_or("missing Cargo dependency graph")?;
    for package in metadata.workspace_packages() {
        let Some(target) = library(package) else {
            continue;
        };
        if is_internal(&target.name) {
            continue;
        }
        let Some(allowed) = allowed_crates(metadata, &graph[&package.id]) else {
            continue;
        };
        eprintln!("Checking public API of {}", target.name);
        let mut config = tempfile::NamedTempFile::new()?;
        writeln!(config, "allowed_external_types = [")?;
        for name in allowed {
            writeln!(config, "    \"{name}::*\",")?;
        }
        writeln!(config, "]")?;

        // Keep rustdoc artifacts separate from the server and preserve Cargo JSON on stdout.
        let result = Command::new("rustup")
            .args([
                "run",
                NIGHTLY,
                "cargo",
                "check-external-types",
                "--all-features",
            ])
            .arg("--manifest-path")
            .arg(&package.manifest_path)
            .arg("--config")
            .arg(config.path())
            .env(
                "CARGO_TARGET_DIR",
                metadata.target_directory.join("architecture/api"),
            )
            .output()?;
        if !result.status.success() {
            std::io::stderr().write_all(&result.stderr)?;
            std::io::stderr().write_all(&result.stdout)?;
            return Err(format!("public API of {} ({})", target.name, result.status).into());
        }
    }
    Ok(())
}
