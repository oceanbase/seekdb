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

// Entries grant access to other entries. Their private layers run from
// callers to callees. An empty caller list keeps an entry private.
const APPLICATION: Layer = Layer {
    name: "application",
    entries: &[
        entry("server"),
        entry("sql").used_by(&["server"]).layers(&[
            &["codegen", "executor", "pl_runtime", "scalar"],
            &["optimizer"],
            &["rewrite", "binding", "parser"],
        ]),
        entry("ddl").used_by(&["sql"]),
        entry("catalog").used_by(&["sql", "ddl"]),
        entry("row_store").used_by(&["sql", "ddl", "catalog"]),
    ],
    libraries: &[
        library("sql_error").allow_in_public_apis(),
        library("catalog_types").allow_in_public_apis(),
        library("row_format").allow_in_public_apis(),
        library("row_data").allow_in_public_apis(),
        library("query").allow_in_public_apis(),
        library("sql_types").allow_in_public_apis(),
        library("sql_decimal").allow_in_public_apis(),
        library("variable_types").allow_in_public_apis(),
        library("variables"),
        library("fulltext"),
        library("fulltext_analysis"),
        library("spatial_covering"),
    ],
};

const STORAGE: Layer = Layer {
    name: "storage",
    entries: &[
        entry("engine")
            .used_by(&["sql", "catalog", "row_store", "kv"])
            .layers(&[&["storage", "transaction"], &["wal"]]),
        entry("kv").used_by(&["server"]),
        entry("local"),
    ],
    libraries: &[
        library("catalog_storage").allow_in_public_apis(),
        library("storage_row").allow_in_public_apis(),
        library("kv_api").allow_in_public_apis(),
    ],
};

const FOUNDATION: Layer = Layer {
    name: "foundation",
    entries: &[],
    libraries: &[
        library("error").allow_in_public_apis(),
        library("io_types").allow_in_public_apis(),
        library("checksum"),
        library("compression"),
        library("file_io"),
        library("json"),
        library("logger"),
        library("math"),
        library("number_parser"),
        library("path_utils"),
        library("uuid_generator"),
        library("vector_kernels"),
        library("xml_parser"),
    ],
};

const LAYERS: &[Layer] = &[APPLICATION, STORAGE, FOUNDATION];

// Catalog uses storage operations and returns domain errors.
const CATALOG: &[Name] = &["ddl", "catalog", "row_store", "catalog_types", "row_format"];
const FORBIDDEN_IN_CATALOG: &[Name] = &["sql_error", "kv_api"];

struct Entry {
    name: Name,
    used_by: &'static [Name],
    layers: &'static [&'static [Name]],
}

const fn entry(name: Name) -> Entry {
    Entry {
        name,
        used_by: &[],
        layers: &[],
    }
}

impl Entry {
    const fn used_by(mut self, callers: &'static [Name]) -> Self {
        self.used_by = callers;
        self
    }

    const fn layers(mut self, layers: &'static [&'static [Name]]) -> Self {
        self.layers = layers;
        self
    }

    fn internals(&self) -> impl Iterator<Item = Name> + '_ {
        self.layers.iter().flat_map(|layer| layer.iter().copied())
    }
}

struct Library {
    name: Name,
    allowed_in_public_apis: bool,
}

const fn library(name: Name) -> Library {
    Library {
        name,
        allowed_in_public_apis: false,
    }
}

impl Library {
    /// Allow other crates to use this library's public types in their public APIs.
    const fn allow_in_public_apis(mut self) -> Self {
        self.allowed_in_public_apis = true;
        self
    }
}

struct Layer {
    name: Name,
    entries: &'static [Entry],
    libraries: &'static [Library],
}

impl Layer {
    fn members(&self) -> impl Iterator<Item = Name> + '_ {
        self.entries
            .iter()
            .flat_map(|e| std::iter::once(e.name).chain(e.internals()))
            .chain(self.libraries.iter().map(|lib| lib.name))
    }
}

fn members() -> impl Iterator<Item = Name> {
    LAYERS.iter().flat_map(Layer::members)
}

fn entries() -> impl Iterator<Item = &'static Entry> {
    LAYERS.iter().flat_map(|layer| layer.entries)
}

fn libraries_allowed_in_public_apis() -> impl Iterator<Item = Name> {
    LAYERS
        .iter()
        .flat_map(|layer| layer.libraries)
        .filter(|lib| lib.allowed_in_public_apis)
        .map(|lib| lib.name)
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
    let internal: BTreeSet<_> = entries().flat_map(Entry::internals).collect();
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
            return Err(format!(
                "unknown or duplicate crate {name} in tools/arch/{}",
                file!()
            )
            .into());
        }
    }
    if !remaining.is_empty() {
        return Err(format!("register {remaining:?} in tools/arch/{}", file!()).into());
    }

    for entry in entries() {
        // RefPact requires a nonempty set. The entry can always use itself.
        let mut callers = BTreeSet::from([entry.name]);
        for &caller in entry.used_by {
            if !entries().any(|e| e.name == caller) || !callers.insert(caller) {
                return Err(format!(
                    "invalid or duplicate caller {caller} for entry {}",
                    entry.name
                )
                .into());
            }
        }
        let name = entry.name;
        rule(format!("only declared callers may use entry {name}"))
            .modules(any_of([entry.name]))
            .must_only_be_used_by(any_of(callers))
            .only_kinds(PRODUCTION)
            .except_in_test_code()
            .verify(workspace)?;

        // Each internal layer is visible to its owner, its peers and the
        // preceding layers of this entry. External callers never inherit access.
        let mut users = vec![entry.name];
        for &layer in entry.layers {
            users.extend_from_slice(layer);
            rule(format!("private layers of {}", entry.name))
                .modules(any_of(layer))
                .must_only_be_used_by(any_of(&users))
                .only_kinds(PRODUCTION)
                .except_in_test_code()
                .verify(workspace)?;
        }
    }

    let mut hierarchy = refpact::layers("workspace");
    for layer in LAYERS {
        hierarchy = hierarchy.layer(layer.name, any_of(layer.members()));
    }
    hierarchy
        .only_kinds(PRODUCTION)
        .except_in_test_code()
        .verify(workspace)?;

    let allowed: BTreeSet<_> = libraries_allowed_in_public_apis()
        .chain(FOUNDATION.libraries.iter().map(|lib| lib.name))
        .collect();
    rule("libraries marked allow_in_public_apis may depend only on each other and foundation libraries")
        .modules(any_of(libraries_allowed_in_public_apis()))
        .must_not_use(any_of(members().filter(|name| !allowed.contains(name))))
        .only_kinds(PRODUCTION)
        .except_in_test_code()
        .verify(workspace)?;

    rule("catalog operations use the engine and return domain errors")
        .modules(any_of(CATALOG))
        .must_not_use(any_of(FORBIDDEN_IN_CATALOG))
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
    let mut allowed: BTreeSet<_> = libraries_allowed_in_public_apis().collect();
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
