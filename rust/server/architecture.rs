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

use refpact::{any_of, rule, Kind, Workspace};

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
    /// A contract or library that other domains can use.
    Shared,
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
    ("scalar", 35, Sql, Internal),
    ("optimizer", 30, Sql, Internal),
    ("rewrite", 25, Sql, Internal),
    ("binding", 25, Sql, Internal),
    ("parser", 25, Sql, Internal),
    ("sql_error", 20, Sql, Shared),
    ("ddl", 40, Catalog, Entry),
    ("catalog", 30, Catalog, Entry),
    ("row_store", 20, Catalog, Entry),
    ("catalog_types", 20, Catalog, Shared),
    ("engine", 10, Storage, Entry),
    ("storage", 10, Storage, Internal),
    ("transaction", 10, Storage, Internal),
    ("wal", 5, Storage, Internal),
    ("storage_row", 5, Storage, Shared),
    ("local", 10, Local, Entry),
    ("kv", 10, Local, Entry),
    ("charset", 0, Data, Shared),
    ("types", 5, Data, Shared),
    ("values", 20, Data, Shared),
    ("query", 20, Data, Shared),
    ("variables", 20, Settings, Shared),
    ("fulltext", 20, Retrieval, Shared),
    ("fulltext_analysis", 20, Retrieval, Shared),
    ("spatial_covering", 20, Retrieval, Shared),
    ("vector_kernels", 0, Retrieval, Shared),
    ("checksum", 0, Foundation, Shared),
    ("compression", 0, Foundation, Shared),
    ("error", 0, Foundation, Shared),
    ("file_io", 0, Foundation, Shared),
    ("json", 0, Foundation, Shared),
    ("logger", 0, Foundation, Shared),
    ("math", 0, Foundation, Shared),
    ("number_parser", 0, Foundation, Shared),
    ("path_utils", 0, Foundation, Shared),
    ("uuid_generator", 0, Foundation, Shared),
    ("xml_parser", 0, Foundation, Shared),
];

const PRODUCTION: [Kind; 2] = [Kind::Dependency, Kind::BuildDependency];

pub fn check(workspace: &Workspace) {
    // Keep storage-row imports limited to the physical representation.
    rule("storage-row imports only the physical layout")
        .modules(any_of(["storage_row::**"]))
        .must_only_use(any_of(["std", "core", "alloc", "storage_row", "types::physical_type"]))
        .ignoring_kinds([Kind::Dependency, Kind::BuildDependency, Kind::TransitiveDependency])
        .check(workspace);
    rule("storage takes physical layouts only through storage-row")
        .modules(any_of(["engine", "storage", "transaction", "wal"]))
        .must_not_use(any_of(["types", "charset", "values", "catalog_types", "binding", "sql"]))
        .only_kinds(PRODUCTION)
        .except_in_test_code()
        .check(workspace);
    rule("storage rows do not import character processing or runtime values")
        .modules(any_of(["storage_row"]))
        .must_not_use(any_of(["charset", "values"]))
        .only_kinds(PRODUCTION)
        .check(workspace);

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
        assert!(
            remaining.remove(name),
            "unknown or duplicate crate {name} in rust/server/architecture.rs"
        );
        layers.entry(layer).or_default().push(name);
        if let Internal = role {
            internal.entry(domain).or_default().push(name);
        }
        match role {
            Entry => entries.push(name),
            Shared | Internal => non_entries.push(name),
        }
    }
    assert!(
        remaining.is_empty(),
        "register {remaining:?} in rust/server/architecture.rs"
    );

    let mut hierarchy = refpact::layers("workspace");
    for (layer, names) in layers.into_iter().rev() {
        hierarchy = hierarchy.layer(layer.to_string(), any_of(names));
    }
    hierarchy
        .only_kinds(PRODUCTION)
        .except_in_test_code()
        .check(workspace);

    rule("only entry points may depend on other services")
        .modules(any_of(non_entries))
        .must_not_use(any_of(entries))
        .only_kinds(PRODUCTION)
        .except_in_test_code()
        .check(workspace);

    // Layering alone would allow Catalog entries to depend on SQL diagnostics
    // or write KV directly. Keep both policies at their owning boundaries.
    let catalog = CRATES.iter().filter(|c| c.2 == Catalog).map(|c| c.0);
    let sql = CRATES.iter().filter(|c| c.2 == Sql).map(|c| c.0);
    rule("catalog operations use the engine and return domain errors")
        .modules(any_of(catalog))
        .must_not_use(any_of(sql.chain(["kv", "local"])))
        .only_kinds(PRODUCTION)
        .except_in_test_code()
        .check(workspace);

    rule("only the SQL session service invokes DDL")
        .modules(any_of(["ddl"]))
        .must_only_be_used_by(any_of(["sql"]))
        .only_kinds(PRODUCTION)
        .except_in_test_code()
        .check(workspace);

    for (domain, implementation) in internal {
        let members = CRATES.iter().filter(|c| c.2 == domain).map(|c| c.0);
        rule(format!(
            "{domain:?} implementation is private to its domain"
        ))
        .modules(any_of(implementation))
        .must_only_be_used_by(any_of(members))
        .only_kinds(PRODUCTION)
        .except_in_test_code()
        .check(workspace);
    }
}
