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

use std::{collections::BTreeMap, fs, path::Path};

use refpact::{any_of, rule, Kind, Workspace};

const SQL: &[&str] = &[
    "sql",
    "parser",
    "binding",
    "executor",
    "scalar",
];
const CATALOG: &[&str] = &["native_catalog", "catalog_metadata"];
const STORAGE: &[&str] = &["wal", "transaction", "storage"];
const ENGINE: &[&str] = &["wal", "transaction", "storage", "engine", "kv"];

pub fn check(workspace: &Workspace, root: &Path) {
    check_layers(workspace, root);

    // Forbid a path through any production or build dependency.
    let forbid_dependency = |name: &str, from: &[&str], to: &[&str]| {
        dependencies(workspace, name, from, to, true);
    };
    // A facade may use its implementation internally. Its clients may not bypass it.
    let forbid_direct = |name: &str, from: &[&str], to: &[&str]| {
        dependencies(workspace, name, from, to, false);
    };

    forbid_dependency(
        "shared data types stay independent of database services",
        &["values", "charset", "types", "storage_row"],
        &[SQL, CATALOG, ENGINE].concat(),
    );
    // Feature unification can make SQL declarations visible in a workspace
    // build even when storage-row requested only the physical representation.
    rule("storage-row imports only the physical layout")
        .modules(any_of(["storage_row::**"]))
        .must_only_use(any_of(["std", "core", "alloc", "storage_row", "types::physical_type"]))
        .ignoring_kinds([Kind::Dependency, Kind::BuildDependency, Kind::TransitiveDependency])
        .check(workspace);
    forbid_direct(
        "the engine takes physical layouts through storage-row",
        ENGINE,
        &["types", "charset"],
    );
    forbid_direct(
        "storage rows do not depend directly on SQL values or charsets",
        &["storage_row"],
        &["values", "charset"],
    );
    forbid_dependency(
        "declarations are independent of runtime values",
        &["types", "charset"],
        &["values"],
    );
    forbid_dependency("catalog is independent of SQL processing", CATALOG, SQL);
    forbid_dependency(
        "storage does not interpret SQL or catalog definitions",
        ENGINE,
        &[SQL, CATALOG, &["values"]].concat(),
    );
    forbid_dependency(
        "WAL is independent of its consumers",
        &["wal"],
        &["transaction", "storage"],
    );
    forbid_dependency(
        "transaction is independent of storage",
        &["transaction"],
        &["storage"],
    );
    forbid_dependency(
        "storage is independent of transaction",
        &["storage"],
        &["transaction"],
    );
    forbid_dependency("engine uses the KV contract", &["engine"], &["kv"]);
    forbid_dependency(
        "SQL processing uses caller-provided catalog and row access",
        &["parser", "binding", "executor", "scalar"],
        &[ENGINE, &["native_catalog", "local"]].concat(),
    );
    forbid_dependency(
        "SQL and catalog operate on the main engine",
        &["sql", "native_catalog"],
        &["kv", "local"],
    );
    forbid_dependency(
        "binding and execution are independent",
        &["binding"],
        &["executor"],
    );
    forbid_dependency(
        "execution does not parse or bind SQL",
        &["executor", "scalar"],
        &["parser", "binding"],
    );

    forbid_direct(
        "engine coordinates WAL, transactions and storage",
        &["sql", "server", "native_catalog", "kv"],
        STORAGE,
    );
    forbid_direct(
        "server delegates SQL processing to sql",
        &["server"],
        &[
            "parser",
            "binding",
            "executor",
            "scalar",
            "catalog_metadata",
            "fulltext",
        ],
    );

    let forbid_use = |name: &str, from: &str, to: &[&str]| {
        rule(name)
            .modules(any_of([format!("{from}::**")]))
            .must_not_use(any_of(to.iter().copied()))
            .except_in_test_code()
            .check(workspace);
    };
    forbid_use(
        "protocol adapters use SQL sessions",
        "server",
        &["sql::compiler"],
    );
    forbid_use(
        "rewrite precedes optimization",
        "sql::rewrite",
        &[
            "sql::optimizer",
            "sql::codegen",
            "executor",
            "engine",
            "native_catalog",
        ],
    );
    for module in ["sql::optimizer", "sql::logical_plan"] {
        forbid_use(
            "logical planning is independent of physical execution",
            module,
            &[
                "sql::codegen",
                "executor",
                "engine",
                "native_catalog",
                "sql::session",
            ],
        );
    }
    forbid_use(
        "code generation lowers plans without driving execution",
        "sql::codegen",
        &[
            "sql::session",
            "sql::rows",
            "sql::row_store",
            "engine",
            "native_catalog",
        ],
    );
    forbid_use(
        "row storage is independent of SQL compilation",
        "sql::row_store",
        &[
            "parser",
            "binding",
            "sql::optimizer",
            "sql::rewrite",
            "sql::codegen",
            "sql::session",
        ],
    );
}

fn dependencies(workspace: &Workspace, name: &str, from: &[&str], to: &[&str], transitive: bool) {
    // RefPact also accepts external names. A stale workspace name must fail the build.
    for &target in from.iter().chain(to) {
        assert!(
            workspace.members().iter().any(|m| m.name == target),
            "{name}: unknown workspace crate {target}"
        );
    }
    let kinds = [Kind::Dependency, Kind::BuildDependency]
        .into_iter()
        .chain(transitive.then_some(Kind::TransitiveDependency));
    rule(name)
        .modules(any_of(from.iter().copied()))
        .must_not_use(any_of(to.iter().copied()))
        .only_kinds(kinds)
        .except_in_test_code()
        .check(workspace);
}

fn manifest(dir: &Path) -> toml::Table {
    let path = dir.join("Cargo.toml");
    let source = fs::read_to_string(&path).unwrap_or_else(|e| panic!("{}: {e}", path.display()));
    source
        .parse()
        .unwrap_or_else(|e| panic!("{}: {e}", path.display()))
}

fn check_layers(workspace: &Workspace, root: &Path) {
    let config = manifest(root);
    let layers = config["workspace"]["metadata"]["architecture"]["layers"]
        .as_array()
        .expect("workspace.metadata.architecture.layers must be an array");
    let mut groups = BTreeMap::new();
    for layer in layers {
        let number = layer
            .as_integer()
            .expect("architecture layers must be integers");
        assert!(
            groups.insert(number, Vec::new()).is_none(),
            "duplicate layer {number}"
        );
    }
    for member in workspace.members() {
        let package = manifest(&root.join(&member.dir));
        let layer = package["package"]
            .get("metadata")
            .and_then(|m| m.get("architecture"))
            .and_then(|a| a.get("layer"))
            .and_then(toml::Value::as_integer)
            .unwrap_or_else(|| {
                panic!(
                    "{}/Cargo.toml: set [package.metadata.architecture] layer to an integer",
                    member.dir
                )
            });
        groups
            .get_mut(&layer)
            .unwrap_or_else(|| panic!("{}: unknown architecture layer {layer}", member.name))
            .push(member.name.as_str());
    }
    let mut higher = Vec::new();
    for (layer, members) in groups.into_iter().rev() {
        if !members.is_empty() && !higher.is_empty() {
            dependencies(
                workspace,
                &format!("layer {layer} cannot depend on higher layers"),
                &members,
                &higher,
                false,
            );
        }
        higher.extend(members);
    }
}
