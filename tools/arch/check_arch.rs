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

mod manifests;

use std::collections::{BTreeMap, BTreeSet};
use std::error::Error;
use std::io::Write;
use std::process::{Command, ExitCode};
use std::sync::Mutex;
use std::thread;

use cargo_metadata::{
    CargoOpt, DependencyKind, Metadata, MetadataCommand, Node, Package, Resolve, Target,
};
use refpact::{all, any_of, rule, Detail, ItemKind, Kind, Scope, Visibility, Workspace, TAG_TEST};

const NIGHTLY: &str = "nightly-2026-03-20";
const MAX_API_WORKERS: usize = 8;

type Name = &'static str;

// Grant access on the provider. Only the owner of a private crate gets implicit access.
// Every caller of an exporter must also have permission to use the provider.
#[rustfmt::skip]
const CRATES: &[Crate] = &[
    member("server"),
    member("wasm_runtime").used_by(&["sql"]),
    member("plpgsql").used_by(&["server"]),
    member("sql_spi").used_and_exposed_by(&["plpgsql", "sql"]).used_by(&["server"]),
    member("parser").used_by(&["plpgsql", "sql"]).used_and_exposed_by(&["binding", "ddl"]),
    member("sql").used_by(&["server"])
        .private(&[
            member("sql_session").used_by(&["binding", "executor", "plan_builder", "optimizer", "physical_expr", "physical_plan"]).used_and_exposed_by(&["sql_function"]),
            // Executor re-exports the same interruption reason as ReadInterruption.
            member("sql_function").used_by(&["binding", "plan_builder", "optimizer"]).used_and_exposed_by(&["physical_expr", "physical_plan", "executor"]),
            member("plan_builder"),
            member("physical_expr").used_and_exposed_by(&["physical_plan", "plan_builder", "executor", "optimizer"]),
            member("physical_plan").used_and_exposed_by(&["plan_builder", "executor", "optimizer"]),
            member("executor"),
            member("optimizer").used_and_exposed_by(&["plan_builder"]),
            member("rewrite"),
            // DDL is a SQL implementation detail. Its host supplies BindingContext,
            // but the binder never exposes the function or session runtime.
            member("binding").used_and_exposed_by(&["ddl"]),
            member("ddl"),
        ]),
    member("catalog").used_by(&["sql"]).used_and_exposed_by(&["binding", "ddl"]),
    member("row_store").used_by(&["sql", "ddl", "catalog"]),

    member("engine").used_by(&["sql", "kv"])
        .private(&[
            member("storage"),
            member("transaction"),
            member("memtable").used_by(&["transaction"]),
            member("wal").used_and_exposed_by(&["transaction"]),
        ]),
    member("kv").used_by(&["server"]),
    member("local"),

    member("storage_row")
        .used_by(&["binding", "ddl", "kv", "sql"])
        .used_and_exposed_by(&[
            "catalog", "catalog_storage", "engine", "row_format", "row_store", "storage", "transaction",
        ]),
    member("kv_api")
        .used_by(&["server"])
        .used_and_exposed_by(&["sql", "kv", "local", "engine"]),
    member("sql_error")
        .used_by(&["plpgsql", "binding", "plan_builder", "executor", "optimizer", "physical_plan", "server"])
        .used_and_exposed_by(&["ddl", "sql_spi", "physical_expr", "sql", "sql_function"]),
    member("catalog_storage")
        .used_by(&["binding", "kv", "sql"])
        .used_and_exposed_by(&["catalog", "ddl", "engine"]),
    member("catalog_types")
        .used_by(&["executor", "rewrite", "sql"])
        .used_and_exposed_by(&["physical_plan", "optimizer", "binding", "catalog", "plan_builder", "ddl", "query", "row_format", "row_store"]),
    member("row_format")
        .used_by(&["binding", "sql"])
        .used_and_exposed_by(&["catalog", "ddl", "row_store"]),
    member("values")
        .used_by(&["plpgsql", "binding", "server"])
        .used_and_exposed_by(&["ddl", "physical_expr", "physical_plan", "optimizer", "sql_spi", "catalog", "plan_builder", "executor", "row_format", "row_store", "sql", "sql_function"]),
    member("query")
        .used_by(&["sql"])
        .used_and_exposed_by(&["binding", "catalog", "plan_builder", "ddl", "optimizer", "rewrite"]),
    member("sql_types")
        .used_by(&["plpgsql", "row_store", "server"])
        .used_and_exposed_by(&["physical_expr", "physical_plan", "sql_spi",
            "binding", "catalog", "catalog_types", "plan_builder", "ddl", "executor", "optimizer",
            "parser", "query", "rewrite", "row_format", "sql", "sql_function", "values",
        ]),
    member("charset")
        .used_by(&[
            "catalog", "plan_builder", "ddl", "executor", "optimizer", "parser", "physical_plan", "plpgsql", "sql_spi", "rewrite",
            "row_format", "row_store", "server", "sql", "sql_function",
        ])
        .used_and_exposed_by(&["physical_expr",
            "binding", "catalog_types", "query", "sql_types", "values",
        ]),
    member("variable_types")
        .used_by(&["server"])
        .used_and_exposed_by(&["sql", "variables"]),

    member("variables").used_by(&["server", "sql"]),
    member("fulltext")
        .used_by(&["sql"])
        .used_and_exposed_by(&["executor"]),
    member("fulltext_analysis"),
    member("spatial_covering"),

    member("error")
        .used_by(&["plpgsql", "plan_builder", "executor", "kv", "optimizer", "physical_expr", "physical_plan", "server", "sql_function", "storage"])
        .used_and_exposed_by(&["sql_spi",
            "binding", "catalog", "catalog_storage", "ddl", "engine", "row_format",
            "row_store", "sql", "sql_error", "storage_row", "transaction", "wal",
        ]),
    member("io_types")
        .used_by(&["catalog", "logger", "server", "sql", "variables", "wal"])
        .used_and_exposed_by(&["engine", "file_io", "kv", "storage"]),
    member("checksum").used_by(&["kv", "sql_function", "storage", "transaction", "wal"]),
    member("compression").used_by(&["row_format", "sql_function", "storage"]),
    member("file_io")
        .used_by(&["catalog", "engine", "kv", "logger", "server", "variables", "wal"])
        .used_and_exposed_by(&["storage"]),
    member("json").used_by(&["row_format", "physical_expr", "sql", "sql_function", "values"]),
    member("logger").used_by(&["engine", "server", "variable_types"]),
    member("math").used_by(&["sql_function"]),
    member("number_parser"),
    member("path_utils"),
    member("uuid_generator").used_by(&["sql_function"]),
    member("vector_kernels"),
    member("xml_parser").used_by(&["sql_function"]),
];

struct Crate {
    name: Name,
    callers: &'static [Name],
    exporters: &'static [Name],
    private: &'static [Crate],
}

const fn member(name: Name) -> Crate {
    Crate {
        name,
        callers: &[],
        exporters: &[],
        private: &[],
    }
}

impl Crate {
    const fn used_by(mut self, names: &'static [Name]) -> Self {
        assert!(
            self.callers.is_empty() && !names.is_empty(),
            "duplicate or empty used_by"
        );
        self.callers = names;
        self
    }

    const fn used_and_exposed_by(mut self, names: &'static [Name]) -> Self {
        assert!(
            self.exporters.is_empty() && !names.is_empty(),
            "duplicate or empty used_and_exposed_by"
        );
        self.exporters = names;
        self
    }

    const fn private(mut self, crates: &'static [Crate]) -> Self {
        assert!(
            self.private.is_empty() && !crates.is_empty(),
            "duplicate or empty private"
        );
        self.private = crates;
        self
    }

    fn members(&self) -> impl Iterator<Item = &Crate> {
        std::iter::once(self).chain(self.private)
    }

    fn allowed_callers(&self, module: &Crate) -> Result<BTreeSet<Name>, Box<dyn Error>> {
        let name = self.name;
        let private = name != module.name;
        if private && !self.private.is_empty() {
            return Err(format!("private crate {name} cannot own private crates").into());
        }
        // Include the provider itself so a caller can receive its own types back.
        let mut allowed = BTreeSet::from([name, module.name]);
        for &caller in self.callers.iter().chain(self.exporters) {
            if private && !module.private.iter().any(|c| c.name == caller) {
                return Err(format!(
                    "{name} is private to {}: only siblings can receive explicit grants, got {caller}",
                    module.name
                )
                .into());
            }
            if !members().any(|c| c.name == caller) || !allowed.insert(caller) {
                return Err(format!("unknown or duplicate caller {caller} for {name}").into());
            }
        }
        Ok(allowed)
    }
}

fn members() -> impl Iterator<Item = &'static Crate> {
    CRATES.iter().flat_map(Crate::members)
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
    let mode = std::env::args().nth(1);
    let quiet = match mode.as_deref() {
        Some("--init") => return install(),
        Some("--quiet" | "--graph") => true,
        None => false,
        Some(other) => return Err(format!("unknown option {other}").into()),
    };
    // RefPact runs its own unlocked metadata query. Check the product lockfile first.
    let metadata = MetadataCommand::new()
        .features(CargoOpt::AllFeatures)
        .other_options(["--locked".into()])
        .exec()?;
    if !quiet {
        eprintln!("Checking workspace dependencies");
    }
    manifests::check(&metadata)?;
    let workspace = Workspace::options(&metadata.workspace_root)
        .reading_dependencies()
        .load()?;
    // RefPact reads library and binary targets, excluding Cargo integration tests.
    rule("exercise production code through integration tests")
        .modules(all())
        .must_satisfy(|scope: &Scope<'_>| {
            scope
                .declarations()
                .filter(|item| item.tags.iter().any(|tag| tag == TAG_TEST))
                .map(|item| scope.violation_of_item(item, Detail::custom("test-only item")))
                .collect()
        })
        .verify(&workspace)?;
    check_dependencies(&workspace)?;
    if mode.as_deref() == Some("--graph") {
        return write_graph(&metadata, std::io::stdout().lock());
    }
    let libraries: Vec<_> = metadata
        .workspace_packages()
        .into_iter()
        .filter_map(|package| Some((package, library_target(package)?)))
        .collect();
    check_exports(
        &workspace,
        libraries.iter().map(|(_, target)| target.name.as_str()),
    )?;

    check_public_api(&metadata, &libraries, quiet)
}

/// Draw resolved production edges. A grant alone does not create an edge.
/// The private groups come from the same policy that validated the workspace.
fn write_graph(metadata: &Metadata, mut out: impl Write) -> Result<(), Box<dyn Error>> {
    let graph = metadata
        .resolve
        .as_ref()
        .ok_or("missing Cargo dependency graph")?;
    let names: BTreeMap<_, _> = metadata
        .workspace_packages()
        .into_iter()
        .map(|package| (&package.id, package.name.replace('-', "_")))
        .collect();
    writeln!(out, "digraph rust {{")?;
    writeln!(out, "  rankdir=LR;")?;
    for module in CRATES {
        if module.private.is_empty() {
            writeln!(out, "  \"{}\";", module.name)?;
        } else {
            writeln!(out, "  subgraph cluster_{} {{", module.name)?;
            writeln!(out, "    label=\"{}\";", module.name)?;
            for member in module.members() {
                writeln!(out, "    \"{}\";", member.name)?;
            }
            writeln!(out, "  }}")?;
        }
    }
    let mut edges = BTreeSet::new();
    for (id, caller) in &names {
        for dep in &graph[*id].deps {
            if let Some(provider) = names.get(&dep.pkg) {
                if dep
                    .dep_kinds
                    .iter()
                    .any(|kind| matches!(kind.kind, DependencyKind::Normal | DependencyKind::Build))
                {
                    edges.insert((caller, provider));
                }
            }
        }
    }
    for (caller, provider) in edges {
        writeln!(out, "  \"{caller}\" -> \"{provider}\";")?;
    }
    writeln!(out, "}}")?;
    Ok(())
}

fn check_dependencies(workspace: &Workspace) -> Result<(), Box<dyn Error>> {
    let mut remaining: BTreeSet<_> = workspace
        .members()
        .iter()
        .map(|m| m.name.as_str())
        .collect();
    let mut callers = BTreeMap::new();
    for module in CRATES {
        for provider in module.members() {
            let name = provider.name;
            if !remaining.remove(name) {
                return Err(format!(
                    "unknown or duplicate crate {name} in tools/arch/check_arch.rs"
                )
                .into());
            }
            callers.insert(name, provider.allowed_callers(module)?);
        }
    }
    if !remaining.is_empty() {
        return Err(format!("register {remaining:?} in tools/arch/check_arch.rs").into());
    }

    for provider in members() {
        let name = provider.name;
        let allowed = &callers[name];
        // Check all authorized callers, even before they add a Cargo dependency.
        for &api in provider.exporters {
            if let Some(caller) = callers[api].difference(allowed).next() {
                return Err(format!(
                    "{api} cannot expose {name}: its caller {caller} may not use {name}"
                )
                .into());
            }
        }
        rule(format!("only declared callers may use {name}"))
            .modules(any_of([name]))
            .must_only_be_used_by(any_of(allowed))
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
    let mut allowed: BTreeSet<_> = members()
        .filter(|c| c.exporters.contains(&target.name.as_str()))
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
                if !members().any(|c| c.name == lib.name) {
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
            "--no-update",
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
