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

//! Cargo resolves inherited and explicit requirements to the same metadata.
//! Read the declaration only to check where the requirement was written.
use cargo_metadata::Metadata;
use std::collections::{BTreeMap, BTreeSet};
use std::error::Error;
use toml::{Table, Value};

pub(super) fn check(metadata: &Metadata) -> Result<(), Box<dyn Error>> {
    let packages = metadata.workspace_packages();
    let mut consumers = BTreeMap::<_, BTreeSet<_>>::new();
    for package in &packages {
        for dependency in &package.dependencies {
            consumers
                .entry(dependency.name.as_str())
                .or_default()
                .insert(&package.id);
        }
    }
    let mut shared: BTreeSet<_> = packages.iter().map(|p| p.name.as_str()).collect();
    shared.extend(
        consumers
            .into_iter()
            .filter_map(|(name, users)| (users.len() > 1).then_some(name)),
    );

    let mut violations = BTreeSet::new();
    for package in packages {
        let path = &package.manifest_path;
        let manifest = std::fs::read_to_string(path)?.parse::<Table>()?;
        let targets = manifest
            .get("target")
            .and_then(Value::as_table)
            .into_iter()
            .flat_map(Table::values)
            .filter_map(Value::as_table);
        for table in std::iter::once(&manifest).chain(targets) {
            for section in [
                "dependencies",
                "dev-dependencies",
                "build-dependencies",
                // Cargo accepts the underscore spellings on pre-2024 editions.
                "dev_dependencies",
                "build_dependencies",
            ] {
                let Some(deps) = table.get(section).and_then(Value::as_table) else {
                    continue;
                };
                for (alias, spec) in deps {
                    let name = spec.get("package").and_then(Value::as_str).unwrap_or(alias);
                    if shared.contains(name)
                        && spec.get("workspace").and_then(Value::as_bool) != Some(true)
                    {
                        violations.insert(format!("{path}: {section}.{alias}"));
                    }
                }
            }
        }
    }
    if violations.is_empty() {
        return Ok(());
    }
    Err(format!(
        "Define internal and shared dependencies in [workspace.dependencies] and inherit with workspace = true:\n{}",
        violations.into_iter().collect::<Vec<_>>().join("\n")
    ).into())
}
