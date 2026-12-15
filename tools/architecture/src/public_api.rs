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
use refpact::Workspace;

use crate::architecture::{check_exports, is_internal, shared_crates};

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

fn allowed_crates<'a>(metadata: &'a Metadata, node: &Node) -> BTreeSet<&'a str> {
    // A re-export can expose a Shared type without a direct dependency on its crate.
    let mut allowed: BTreeSet<_> = shared_crates().collect();
    for dep in &node.deps {
        if !dep
            .dep_kinds
            .iter()
            .any(|kind| kind.kind == DependencyKind::Normal)
        {
            continue;
        }
        // Use the resolved library name even when the dependency has an alias.
        let Some(lib) = library(&metadata[&dep.pkg]) else {
            continue;
        };
        if !metadata.workspace_members.contains(&dep.pkg) || !is_internal(&lib.name) {
            allowed.insert(lib.name.as_str());
        }
    }
    allowed
}

pub(crate) fn check(metadata: &Metadata, workspace: &Workspace) -> Result<(), Box<dyn Error>> {
    let graph = metadata
        .resolve
        .as_ref()
        .ok_or("missing Cargo dependency graph")?;
    let libraries: Vec<_> = metadata
        .workspace_packages()
        .into_iter()
        .filter_map(|package| Some((package, library(package)?)))
        .filter(|(_, target)| !is_internal(&target.name))
        .collect();
    check_exports(
        workspace,
        libraries.iter().map(|(_, target)| target.name.as_str()),
    )?;

    for (package, target) in libraries {
        let allowed = allowed_crates(metadata, &graph[&package.id]);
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
