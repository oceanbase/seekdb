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

//! The only SQL module that links a procedural language implementation.
//! Build the registry once at startup. Embedded sessions can use it directly
//! without relying on a particular server initialization order.
use sql_spi::Language;
use sql_types::postgres::routines::RoutineLanguage;
use std::sync::LazyLock;


static BUILTINS: &[&dyn Language] = &[&plpgsql::Handler];

static REGISTRY: LazyLock<Vec<(RoutineLanguage, &'static dyn Language)>> = LazyLock::new(|| {
    BUILTINS
        .iter()
        .map(|&handler| (handler.language(), handler))
        .collect()
});

pub(super) fn initialize() -> error::Result<()> {
    for (index, (id, _)) in REGISTRY.iter().enumerate() {
        if *id == RoutineLanguage::Sql || REGISTRY[..index].iter().any(|(other, _)| other == id) {
            return Err(std::io::Error::other(format!(
                "invalid or duplicate procedural language {id:?}"
            ))
            .into());
        }
    }
    default_handler().map(|_| ())
}

// The current inline and trigger syntax uses the default procedural language.
pub(super) fn default_handler() -> error::Result<&'static dyn Language> {
    BUILTINS.first().copied().ok_or_else(sql_error::unsupported)
}

pub(super) fn handler(language: RoutineLanguage) -> error::Result<&'static dyn Language> {
    REGISTRY
        .iter()
        .find_map(|&(id, handler)| (id == language).then_some(handler))
        .ok_or_else(sql_error::unsupported)
}

pub(super) fn resolve(resolver: catalog::Resolver<'_, '_>, name: &[u8]) -> error::Result<&'static dyn Language> {
    let name = std::str::from_utf8(name)?;
    let oid = resolver.procedural_language(name)?.ok_or_else(|| {
        sql_error::Diagnostic::error(sql_error::SqlState::UNDEFINED_OBJECT,
            format!(r#"language "{name}" does not exist"#))
    })?;
    handler(RoutineLanguage::Procedural(oid))
}
