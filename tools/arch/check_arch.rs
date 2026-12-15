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

use std::collections::{BTreeMap, BTreeSet};
use std::error::Error;
use std::io::Write;
use std::process::{Command, ExitCode};
use std::sync::Mutex;
use std::thread;

use cargo_metadata::{
    CargoOpt, DependencyKind, Metadata, MetadataCommand, Node, Package, Resolve, Target,
};
use refpact::{any_of, rule, ItemKind, Kind, Visibility, Workspace};

const NIGHTLY: &str = "nightly-2026-03-20";
const MAX_API_WORKERS: usize = 8;

#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
enum Domain {
    Server,
    Sql,
    Catalog,
    Storage,
    Local,
    Data,
    Settings,
    Retrieval,
    Foundation,
}

#[derive(Clone, Copy)]
enum Role {
    /// A service that can call other services.
    Entry,
    /// An implementation used only within its domain.
    Internal,
    /// A reusable library whose types stay out of downstream public interfaces.
    Library,
    /// A library whose types may also be used in downstream public interfaces.
    Contract,
}

use Domain::*;
use Role::*;

// Register each Rust crate name once. A dependency may stay at the same
// level or go down. Domain membership does not imply a level.
const CRATES: &[(&str, u8, Domain, Role)] = &[
    ("server", 40, Server, Entry),
    ("sql", 40, Sql, Entry),
    ("codegen", 35, Sql, Internal),
    ("executor", 35, Sql, Internal),
    ("pl_runtime", 35, Sql, Internal),
    ("scalar", 35, Sql, Internal),
    ("optimizer", 30, Sql, Internal),
    ("rewrite", 25, Sql, Internal),
    ("binding", 25, Sql, Internal),
    ("parser", 25, Sql, Internal),
    ("sql_error", 20, Sql, Contract),
    ("ddl", 40, Catalog, Entry),
    ("catalog", 30, Catalog, Entry),
    ("row_format", 20, Catalog, Contract),
    ("row_store", 20, Catalog, Entry),
    ("catalog_types", 20, Catalog, Contract),
    ("engine", 10, Storage, Entry),
    ("storage", 10, Storage, Internal),
    ("transaction", 10, Storage, Internal),
    ("wal", 5, Storage, Internal),
    ("catalog_storage", 5, Storage, Contract),
    ("storage_row", 5, Storage, Contract),
    ("local", 10, Local, Entry),
    ("kv_api", 5, Local, Contract),
    ("kv", 10, Local, Entry),
    ("row_data", 20, Data, Contract),
    ("query", 20, Data, Contract),
    ("sql_types", 20, Data, Contract),
    ("sql_decimal", 20, Data, Contract),
    ("variable_types", 20, Settings, Contract),
    ("variables", 20, Settings, Library),
    ("fulltext", 20, Retrieval, Library),
    ("fulltext_analysis", 20, Retrieval, Library),
    ("spatial_covering", 20, Retrieval, Library),
    ("vector_kernels", 0, Retrieval, Library),
    ("checksum", 0, Foundation, Library),
    ("compression", 0, Foundation, Library),
    ("error", 0, Foundation, Contract),
    ("io_types", 0, Foundation, Contract),
    ("file_io", 0, Foundation, Library),
    ("json", 0, Foundation, Library),
    ("logger", 0, Foundation, Library),
    ("math", 0, Foundation, Library),
    ("number_parser", 0, Foundation, Library),
    ("path_utils", 0, Foundation, Library),
    ("uuid_generator", 0, Foundation, Library),
    ("xml_parser", 0, Foundation, Library),
];

const PRODUCTION: [Kind; 2] = [Kind::Dependency, Kind::BuildDependency];

fn main() -> ExitCode {
    match run() {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("Architecture check failed: {error}");
            ExitCode::FAILURE
        }
    }
}

fn run() -> Result<(), Box<dyn Error>> {
    let quiet = match std::env::args().nth(1).as_deref() {
        Some("--init") => return install(),
        Some("--quiet") => true,
        _ => false,
    };
    // RefPact runs its own unlocked metadata query. Check the product lockfile first.
    let metadata = MetadataCommand::new()
        .features(CargoOpt::AllFeatures)
        .other_options(["--locked".into()])
        .exec()?;
    if !quiet {
        eprintln!("Checking workspace dependencies");
    }
    let workspace = Workspace::options(&metadata.workspace_root)
        .reading_dependencies()
        .load()?;
    check_dependencies(&workspace)?;
    let libraries: Vec<_> = metadata
        .workspace_packages()
        .into_iter()
        .filter_map(|package| Some((package, library(package)?)))
        .filter(|(_, target)| !is_internal(&target.name))
        .collect();
    check_exports(
        &workspace,
        libraries.iter().map(|(_, target)| target.name.as_str()),
    )?;

    check_public_api(&metadata, &libraries, quiet)
}

fn check_dependencies(workspace: &Workspace) -> Result<(), Box<dyn Error>> {
    let mut remaining: BTreeSet<_> = workspace
        .members()
        .iter()
        .map(|m| m.name.as_str())
        .collect();
    let mut layers = BTreeMap::<u8, Vec<_>>::new();
    let mut internal = BTreeMap::<Domain, Vec<_>>::new();
    let mut entries = Vec::new();
    let mut non_entries = Vec::new();

    for &(name, layer, domain, role) in CRATES {
        if !remaining.remove(name) {
            return Err(format!(
                "unknown or duplicate crate {name} in tools/arch/{}",
                file!()
            )
            .into());
        }
        layers.entry(layer).or_default().push(name);
        if let Internal = role {
            internal.entry(domain).or_default().push(name);
        }
        match role {
            Entry => entries.push(name),
            Contract | Library | Internal => non_entries.push(name),
        }
    }
    if !remaining.is_empty() {
        return Err(format!("register {remaining:?} in tools/arch/{}", file!()).into());
    }

    let mut hierarchy = refpact::layers("workspace");
    for (layer, names) in layers.into_iter().rev() {
        hierarchy = hierarchy.layer(layer.to_string(), any_of(names));
    }
    hierarchy
        .only_kinds(PRODUCTION)
        .except_in_test_code()
        .verify(workspace)?;

    rule("only entry points may depend on other services")
        .modules(any_of(non_entries))
        .must_not_use(any_of(entries))
        .only_kinds(PRODUCTION)
        .except_in_test_code()
        .verify(workspace)?;

    // Layering alone would allow Catalog entries to depend on SQL diagnostics
    // or write KV directly. Keep both policies at their owning boundaries.
    let catalog = CRATES.iter().filter(|c| c.2 == Catalog).map(|c| c.0);
    let sql_and_local = CRATES
        .iter()
        .filter(|c| matches!(c.2, Sql | Local))
        .map(|c| c.0);
    rule("catalog operations use the engine and return domain errors")
        .modules(any_of(catalog))
        .must_not_use(any_of(sql_and_local))
        .only_kinds(PRODUCTION)
        .except_in_test_code()
        .verify(workspace)?;

    rule("only the SQL session service invokes DDL")
        .modules(any_of(["ddl"]))
        .must_only_be_used_by(any_of(["sql"]))
        .only_kinds(PRODUCTION)
        .except_in_test_code()
        .verify(workspace)?;

    for (domain, implementation) in internal {
        let members = CRATES.iter().filter(|c| c.2 == domain).map(|c| c.0);
        rule(format!(
            "{domain:?} implementation is private to its domain"
        ))
        .modules(any_of(implementation))
        .must_only_be_used_by(any_of(members))
        .only_kinds(PRODUCTION)
        .except_in_test_code()
        .verify(workspace)?;
    }
    Ok(())
}

fn check_exports<'a>(
    workspace: &Workspace,
    libraries: impl Iterator<Item = &'a str>,
) -> Result<(), Box<dyn Error>> {
    use ItemKind::{Enum, Struct, Trait, Type, Union};

    let modules = any_of(libraries.map(|name| format!("{name}::**")));
    // A caller can use a type returned from a private module by type inference.
    // Require a public path so the external type checker visits its API.
    rule("export public types or restrict their visibility to pub(crate)")
        .items(modules.clone())
        .of_kind([Struct, Enum, Union, Trait, Type])
        .with_visibility([Visibility::Pub])
        .must_be_exported()
        .except_in_test_code()
        .verify(workspace)?;

    // The external type checker inspects pub use but skips extern crate.
    rule("use ordinary imports instead of extern crate")
        .modules(modules)
        .must_not_use(any_of(["*"]))
        .only_kinds([Kind::ExternCrate])
        .except_in_test_code()
        .verify(workspace)?;
    Ok(())
}

fn contracts() -> impl Iterator<Item = &'static str> {
    CRATES
        .iter()
        .filter_map(|&(name, _, _, role)| matches!(role, Contract).then_some(name))
}

fn is_internal(name: &str) -> bool {
    CRATES
        .iter()
        .any(|&(member, _, _, role)| member == name && matches!(role, Internal))
}

fn library(package: &Package) -> Option<&Target> {
    package
        .targets
        .iter()
        .find(|t| t.is_lib() || t.is_rlib() || t.is_dylib())
}

fn allowed_crates<'a>(
    metadata: &'a Metadata,
    graph: &'a Resolve,
    node: &'a Node,
) -> BTreeSet<&'a str> {
    // Only contract crates can contribute workspace types to another public interface.
    let mut allowed: BTreeSet<_> = contracts().collect();
    let mut pending = vec![node];
    let mut visited = BTreeSet::new();
    while let Some(current) = pending.pop() {
        for dep in &current.deps {
            if !dep
                .dep_kinds
                .iter()
                .any(|kind| kind.kind == DependencyKind::Normal)
                || !visited.insert(&dep.pkg)
            {
                continue;
            }
            // Rustdoc resolves external re-exports to their defining crate, e.g. serde_core.
            if metadata.workspace_members.contains(&dep.pkg) {
                continue;
            }
            pending.push(&graph[&dep.pkg]);
            if let Some(lib) = library(&metadata[&dep.pkg]) {
                // The external checker matches names, not Cargo package IDs.
                if !CRATES.iter().any(|entry| entry.0 == lib.name.as_str()) {
                    allowed.insert(lib.name.as_str());
                }
            }
        }
    }
    allowed
}

fn check_public_api(
    metadata: &Metadata,
    libraries: &[(&Package, &Target)],
    quiet: bool,
) -> Result<(), Box<dyn Error>> {
    let graph = metadata
        .resolve
        .as_ref()
        .ok_or("missing Cargo dependency graph")?;
    let jobs = std::env::var("CARGO_BUILD_JOBS")
        .ok()
        .and_then(|s| s.parse::<usize>().ok())
        .filter(|&n| n > 0)
        .unwrap_or_else(|| thread::available_parallelism().map_or(1, usize::from));
    let workers = jobs.min(MAX_API_WORKERS).min(libraries.len());
    let failures = Mutex::new(BTreeMap::new());
    thread::scope(|scope| {
        for worker in 0..workers {
            // Keep a stable group of libraries per cache. Cargo can skip file locks on NFS.
            let dir = metadata.target_directory.join(format!("arch/api/{worker}"));
            let failures = &failures;
            scope.spawn(move || {
                for &(package, target) in libraries.iter().skip(worker).step_by(workers) {
                    if quiet && !failures.lock().unwrap().is_empty() {
                        break;
                    }
                    if !quiet {
                        eprintln!("Checking public API of {}", target.name);
                    }
                    let allowed = allowed_crates(metadata, graph, &graph[&package.id]);
                    if let Err(error) =
                        check_library(package, allowed, dir.as_str(), jobs / workers, quiet)
                    {
                        failures
                            .lock()
                            .unwrap()
                            .insert(&target.name, error.to_string());
                    }
                }
            });
        }
    });
    let failures = failures.into_inner().unwrap();
    if !failures.is_empty() {
        let failed = failures
            .into_iter()
            .map(|(name, reason)| format!("{name} ({reason})"))
            .collect::<Vec<_>>()
            .join(", ");
        return Err(format!("public API of {failed}").into());
    }
    Ok(())
}

fn check_library(
    package: &Package,
    allowed: BTreeSet<&str>,
    dir: &str,
    jobs: usize,
    quiet: bool,
) -> Result<(), Box<dyn Error>> {
    let mut config = tempfile::NamedTempFile::new()?;
    writeln!(config, "allowed_external_types = [")?;
    for name in allowed {
        writeln!(config, "    \"{name}::*\",")?;
    }
    writeln!(config, "]")?;

    // Keep diagnostics together on stderr so the server build can emit Cargo JSON.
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
        .env("CARGO_TARGET_DIR", dir)
        .env("CARGO_BUILD_BUILD_DIR", dir)
        .env("CARGO_BUILD_JOBS", jobs.to_string())
        .output()?;
    if !result.status.success() {
        let mut stderr = std::io::stderr().lock();
        stderr.write_all(&result.stderr)?;
        for line in result.stdout.split_inclusive(|&byte| byte == b'\n') {
            // The generated allowlist includes contract types that this library may never use.
            if quiet
                && line.starts_with(b"warning: Approved external type `")
                && line
                    .trim_ascii_end()
                    .ends_with(b"` wasn't referenced in public API")
            {
                continue;
            }
            stderr.write_all(line)?;
        }
        return Err(result.status.to_string().into());
    }
    Ok(())
}

// The checker consumes a particular version of rustdoc JSON.
fn install() -> Result<(), Box<dyn Error>> {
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
