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

use refpact::{any_of, rule, ItemKind, Kind, Visibility, Workspace};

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
    ("pl_runtime", 35, Sql, Internal),
    ("scalar", 35, Sql, Internal),
    ("optimizer", 30, Sql, Internal),
    ("rewrite", 25, Sql, Internal),
    ("binding", 25, Sql, Internal),
    ("parser", 25, Sql, Internal),
    ("native_catalog", 40, Catalog, Entry),
    ("catalog_metadata", 20, Catalog, Shared),
    ("engine", 10, Storage, Entry),
    ("storage", 10, Storage, Internal),
    ("transaction", 10, Storage, Internal),
    ("wal", 5, Storage, Internal),
    ("storage_row", 5, Storage, Shared),
    ("local", 10, Local, Entry),
    ("kv", 10, Local, Entry),
    ("row_data", 20, Data, Shared),
    ("sql_types", 20, Data, Shared),
    ("sql_decimal", 20, Data, Shared),
    ("variables", 20, Settings, Shared),
    ("fulltext", 20, Retrieval, Shared),
    ("fulltext_analysis", 20, Retrieval, Shared),
    ("spatial_covering", 20, Retrieval, Shared),
    ("vector_kernels", 0, Retrieval, Shared),
    ("checksum", 0, Foundation, Shared),
    ("compression", 0, Foundation, Shared),
    ("file_io", 0, Foundation, Shared),
    ("json", 0, Foundation, Shared),
    ("math", 0, Foundation, Shared),
    ("number_parser", 0, Foundation, Shared),
    ("path_utils", 0, Foundation, Shared),
    ("uuid_generator", 0, Foundation, Shared),
    ("xml_parser", 0, Foundation, Shared),
];

const PRODUCTION: [Kind; 2] = [Kind::Dependency, Kind::BuildDependency];

pub(crate) fn shared_crates() -> impl Iterator<Item = &'static str> {
    CRATES
        .iter()
        .filter_map(|&(name, _, _, role)| matches!(role, Shared).then_some(name))
}

pub(crate) fn is_internal(name: &str) -> bool {
    CRATES
        .iter()
        .any(|&(member, _, _, role)| member == name && matches!(role, Internal))
}

pub(crate) fn check_exports<'a>(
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

pub(crate) fn check(workspace: &Workspace) -> Result<(), Box<dyn Error>> {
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
                "unknown or duplicate crate {name} in tools/architecture/{}",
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
            Shared | Internal => non_entries.push(name),
        }
    }
    if !remaining.is_empty() {
        return Err(format!("register {remaining:?} in tools/architecture/{}", file!()).into());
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
