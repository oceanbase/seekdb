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

use refpact::{any_of, rule, Kind, Workspace};

const SQL: &[&str] = &[
    "sql",
    "parser",
    "binding",
    "executor",
    "scalar",
    "pl_runtime",
];
const CATALOG: &[&str] = &["native_catalog", "catalog_metadata"];
const SQL_DATA: &[&str] = &["sql_types", "sql_decimal", "row_data"];
const PRIMITIVES: &[&str] = &["checksum", "storage_row", "file_io", "compression"];
const ENGINE: &[&str] = &["wal", "transaction", "storage", "engine", "kv"];

pub fn check(workspace: &Workspace) {
    let forbid = |name: &str, from: &[&str], to: &[&str]| {
        // RefPact also accepts external names. A stale workspace name must fail the build.
        for &target in from.iter().chain(to) {
            assert!(
                workspace.members().iter().any(|m| m.name == target),
                "{name}: unknown workspace crate {target}"
            );
        }
        rule(name)
            .modules(any_of(from.iter().copied()))
            .must_not_use(any_of(to.iter().copied()))
            .only_kinds([
                Kind::Dependency,
                Kind::BuildDependency,
                Kind::TransitiveDependency,
            ])
            .except_in_test_code()
            .check(workspace);
    };

    forbid(
        "shared primitives stay independent of database services",
        &[PRIMITIVES, SQL_DATA].concat(),
        &[SQL, CATALOG, ENGINE].concat(),
    );
    forbid("catalog is independent of SQL processing", CATALOG, SQL);
    forbid(
        "storage does not interpret SQL or catalog definitions",
        ENGINE,
        &[SQL, CATALOG, SQL_DATA].concat(),
    );
    forbid(
        "WAL is independent of its consumers",
        &["wal"],
        &["transaction", "storage"],
    );
    forbid(
        "transaction is independent of storage",
        &["transaction"],
        &["storage"],
    );
    forbid(
        "storage is independent of transaction",
        &["storage"],
        &["transaction"],
    );
    forbid(
        "the engine coordinates WAL, transactions and storage",
        &["wal", "transaction", "storage"],
        &["engine", "kv"],
    );
    forbid("engine uses the KV contract", &["engine"], &["kv"]);

    rule("optimizer produces a logical plan without code generation")
        .modules(any_of(["sql::optimizer::**"]))
        .must_not_use(any_of(["sql::codegen"]))
        .except_in_test_code()
        .check(workspace);
}
