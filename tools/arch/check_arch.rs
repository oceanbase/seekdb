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

type Name = &'static str;

// Each caller occurs once. used_and_exposed_by grants both dependency and public API use.
// Downstream audience checks still apply to all public API uses.
#[rustfmt::skip]
const CRATES: &[Crate] = &[
    member("server"),
    member("sql").used_by(&["server"])
        .layers(&[
            &["codegen", "executor", "pl_runtime", "scalar"],
            &["optimizer"],
            &["rewrite", "binding", "parser"],
        ]),
    member("ddl").used_by(&["sql"]),
    member("catalog").used_by(&["sql", "ddl"]),
    member("row_store").used_by(&["sql", "ddl", "catalog"]),

    member("engine").used_by(&["sql", "catalog", "row_store", "kv"])
        .layers(&[
            &["storage", "transaction"],
            &["wal"],
        ]),
    member("kv").used_by(&["server"]),
    member("local"),

    member("storage_row")
        .used_by(&["sql", "ddl", "storage", "transaction", "kv"])
        .used_and_exposed_by(&["catalog", "catalog_storage", "engine", "row_format", "row_store"]),
    member("tablet_metadata")
        .used_by(&["server", "sql", "kv", "local", "catalog", "row_store"])
        .used_and_exposed_by(&["engine", "kv_api"]),
    member("kv_api")
        .used_by(&["server", "engine"])
        .used_and_exposed_by(&["sql", "kv", "local"]),
    member("sql_error")
        .used_by(&["server", "binding", "codegen", "executor", "optimizer", "scalar"])
        .used_and_exposed_by(&["sql"]),
    member("catalog_storage")
        .used_by(&["kv", "row_store", "sql"])
        .used_and_exposed_by(&["catalog", "ddl", "engine"]),
    member("catalog_types")
        .used_by(&["binding", "codegen", "executor", "optimizer", "rewrite", "row_store", "sql"])
        .used_and_exposed_by(&["catalog", "ddl", "query", "row_format"]),
    member("row_format")
        .used_by(&["sql"])
        .used_and_exposed_by(&["catalog", "ddl", "row_store"]),
    member("row_data")
        .used_by(&["catalog", "codegen", "ddl", "executor", "pl_runtime", "scalar", "server"])
        .used_and_exposed_by(&["row_format", "row_store", "sql"]),
    member("query")
        .used_by(&["binding", "codegen", "optimizer", "rewrite", "sql"])
        .used_and_exposed_by(&["catalog", "ddl"]),
    member("sql_types")
        .used_by(&[
            "binding", "codegen", "executor", "optimizer", "parser", "pl_runtime", "rewrite",
            "row_store", "scalar", "server",
        ])
        .used_and_exposed_by(&[
            "catalog", "catalog_types", "ddl", "query", "row_data", "row_format", "sql",
        ]),
    member("sql_decimal")
        .used_by(&[
            "binding", "catalog", "catalog_types", "codegen", "ddl", "executor", "optimizer",
            "parser", "pl_runtime", "rewrite", "row_format", "row_store", "scalar", "server",
            "sql",
        ])
        .used_and_exposed_by(&["query", "row_data", "sql_types"]),
    member("variable_types")
        .used_by(&["server"])
        .used_and_exposed_by(&["sql", "variables"]),

    member("variables").used_by(&["server", "sql"]),
    member("fulltext").used_by(&["executor", "sql"]),
    member("fulltext_analysis"),
    member("spatial_covering"),

    member("error").used_by_all().allow_in_public_apis(),
    member("io_types").used_by_all().allow_in_public_apis(),
    member("checksum").used_by_all(),
    member("compression").used_by_all(),
    member("file_io").used_by_all(),
    member("json").used_by_all(),
    member("logger").used_by_all(),
    member("math").used_by_all(),
    member("number_parser").used_by_all(),
    member("path_utils").used_by_all(),
    member("uuid_generator").used_by_all(),
    member("vector_kernels").used_by_all(),
    member("xml_parser").used_by_all(),
];

#[derive(Clone, Copy)]
enum Scope {
    Unset,
    All,
    Only(&'static [Name]),
}

impl Scope {
    #[track_caller]
    const fn set(&mut self, scope: Self) {
        assert!(
            matches!(self, Self::Unset),
            "duplicate permission declaration"
        );
        *self = scope;
    }

    fn names(self) -> &'static [Name] {
        match self {
            Self::Only(names) => names,
            Self::Unset | Self::All => &[],
        }
    }

    fn contains(self, name: &str) -> bool {
        match self {
            Self::All => true,
            Self::Unset => false,
            Self::Only(names) => names.contains(&name),
        }
    }
}

struct Crate {
    name: Name,
    callers: Scope,
    exporters: Scope,
    layers: &'static [&'static [Name]],
}

const fn member(name: Name) -> Crate {
    Crate {
        name,
        callers: Scope::Unset,
        exporters: Scope::Unset,
        layers: &[],
    }
}

impl Crate {
    const fn used_by(mut self, names: &'static [Name]) -> Self {
        self.callers.set(Scope::Only(names));
        self
    }

    const fn used_by_all(mut self) -> Self {
        self.callers.set(Scope::All);
        self
    }

    const fn used_and_exposed_by(mut self, names: &'static [Name]) -> Self {
        self.exporters.set(Scope::Only(names));
        self
    }

    const fn allow_in_public_apis(mut self) -> Self {
        self.exporters.set(Scope::All);
        self
    }

    const fn layers(mut self, layers: &'static [&'static [Name]]) -> Self {
        assert!(self.layers.is_empty(), "duplicate layers declaration");
        assert!(!layers.is_empty(), "empty layers declaration");
        self.layers = layers;
        self
    }

    fn internals(&self) -> impl Iterator<Item = Name> + '_ {
        self.layers.iter().flat_map(|layer| layer.iter().copied())
    }

    fn can_be_used_by(&self, name: &str) -> bool {
        self.callers.contains(name) || self.exporters.names().contains(&name)
    }

    fn allows_export_by(&self, api: &Crate) -> bool {
        // Check the declared audience rather than just the current Cargo edges.
        self.name != api.name
            && self.exporters.contains(api.name)
            && self.can_be_used_by(api.name)
            && members()
                .filter(|name| api.can_be_used_by(name))
                .all(|name| name == self.name || self.can_be_used_by(name))
    }
}

fn members() -> impl Iterator<Item = Name> {
    CRATES
        .iter()
        .flat_map(|c| std::iter::once(c.name).chain(c.internals()))
}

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
    let internal: BTreeSet<_> = CRATES.iter().flat_map(Crate::internals).collect();
    let libraries: Vec<_> = metadata
        .workspace_packages()
        .into_iter()
        .filter_map(|package| Some((package, library_target(package)?)))
        .filter(|(_, target)| !internal.contains(target.name.as_str()))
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
    for name in members() {
        if !remaining.remove(name) {
            return Err(
                format!("unknown or duplicate crate {name} in tools/arch/check_arch.rs").into(),
            );
        }
    }
    if !remaining.is_empty() {
        return Err(format!("register {remaining:?} in tools/arch/check_arch.rs").into());
    }

    for c in CRATES {
        let name = c.name;
        let mut callers = BTreeSet::from([name]);
        for &caller in c.callers.names() {
            if !members().any(|n| n == caller) || !callers.insert(caller) {
                return Err(format!("invalid or duplicate caller {caller} for {name}").into());
            }
        }
        for &api in c.exporters.names() {
            if !CRATES.iter().any(|a| a.name == api) || !callers.insert(api) {
                return Err(format!("invalid or duplicate exporter {api} for {name}").into());
            }
        }
        if !matches!(c.callers, Scope::All) {
            rule(format!("only declared callers may use {name}"))
                .modules(any_of([name]))
                .must_only_be_used_by(any_of(callers))
                .only_kinds(PRODUCTION)
                .except_in_test_code()
                .verify(workspace)?;
        }

        let mut users = vec![name];
        for &layer in c.layers {
            users.extend_from_slice(layer);
            rule(format!("private layers of {name}"))
                .modules(any_of(layer))
                .must_only_be_used_by(any_of(&users))
                .only_kinds(PRODUCTION)
                .except_in_test_code()
                .verify(workspace)?;
        }
    }
    let common: BTreeSet<_> = CRATES
        .iter()
        .filter(|c| matches!(c.callers, Scope::All))
        .map(|c| c.name)
        .collect();
    let shared_types: BTreeSet<_> = CRATES
        .iter()
        .filter(|c| !matches!(c.exporters, Scope::Unset | Scope::Only([])))
        .map(|c| c.name)
        .collect();
    rule("universally available crates may only depend on other universally available crates")
        .modules(any_of(&common))
        .must_not_use(any_of(members().filter(|n| !common.contains(n))))
        .only_kinds(PRODUCTION)
        .except_in_test_code()
        .verify(workspace)?;
    rule("libraries exposing types may depend on libraries exposing types or universally available libraries")
        .modules(any_of(&shared_types))
        .must_not_use(any_of(members().filter(|n| !common.contains(n) && !shared_types.contains(n))))
        .only_kinds(PRODUCTION)
        .except_in_test_code()
        .verify(workspace)?;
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

fn library_target(package: &Package) -> Option<&Target> {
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
    let target = library_target(&metadata[&node.id]).expect("API checks apply only to libraries");
    let api = CRATES
        .iter()
        .find(|c| c.name == target.name)
        .expect("API owner has a declaration");
    let mut allowed: BTreeSet<_> = CRATES
        .iter()
        .filter(|c| c.allows_export_by(api))
        .map(|c| c.name)
        .collect();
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
            if let Some(lib) = library_target(&metadata[&dep.pkg]) {
                // The external checker matches names, not Cargo package IDs.
                if !members().any(|name| name == lib.name) {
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
            // The generated allowlist includes types that this library may never use.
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
