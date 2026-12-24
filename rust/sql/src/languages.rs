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

//! Catalog snapshots decide which component may run. Cached code never owns a
//! Session or its transaction, and never supplies a language absent from it.
use crate::extensions::{Control, FileIdentity, identity, read_package_file};
use catalog::{LanguagePackage, Resolver};
use sql_error::{Diagnostic, SqlState};
use sql_types::{Oid, postgres::routines::RoutineLanguage};
use std::sync::Arc;
use wasm_runtime::{Runtime, language::LanguageComponent};

// PostgreSQL defaults DO to plpgsql. Explicit languages always use the catalog.
pub(crate) const DEFAULT_LANGUAGE: &str = "plpgsql";

#[derive(Clone)]
#[cfg_attr(not(test), derive(Default))]
pub(crate) struct LanguageRegistry {
    pub runtime: Arc<Runtime>,
}

#[cfg(test)]
impl Default for LanguageRegistry {
    fn default() -> Self {
        static RUNTIME: std::sync::OnceLock<Arc<Runtime>> = std::sync::OnceLock::new();
        Self {
            runtime: RUNTIME
                .get_or_init(|| {
                    Arc::new(Runtime::with_cache(
                        std::env::current_exe()
                            .unwrap()
                            .with_file_name("wasmtime-cache"),
                    ))
                })
                .clone(),
        }
    }
}

pub(crate) struct Handler {
    pub oid: Oid,
    pub component: Arc<LanguageComponent>,
}
impl std::ops::Deref for Handler {
    type Target = LanguageComponent;
    fn deref(&self) -> &Self::Target {
        &self.component
    }
}

impl LanguageRegistry {
    fn compile(
        &self,
        name: &str,
        file: Option<FileIdentity>,
        bytes: &[u8],
    ) -> error::Result<Arc<LanguageComponent>> {
        self.runtime.language(name, file, bytes).map_err(|e| {
            Diagnostic::error(
                SqlState::EXTERNAL_ROUTINE_EXCEPTION,
                format!("invalid language component: {e:#}"),
            )
            .into()
        })
    }

    pub fn package(&self, name: &str, control: &Control) -> error::Result<LanguagePackage> {
        control.check_language(name)?;
        let path = format!("{name}.wasm");
        let file = identity(name, &path)?;
        let bytes = read_package_file(name, &path, 8 << 20)?;
        let digest = wasm_runtime::Runtime::digest(&bytes);
        self.compile(name, file, &bytes)?;
        Ok(LanguagePackage {
            name: name.into(),
            version: control.version.clone(),
            digest,
        })
    }
    pub fn preload(&self) -> error::Result<Option<LanguagePackage>> {
        if !crate::extensions::has_package(DEFAULT_LANGUAGE) {
            return Ok(None);
        }
        self.package(DEFAULT_LANGUAGE, &Control::load(DEFAULT_LANGUAGE)?)
            .map(Some)
    }
    pub fn handler(
        &self,
        resolver: Resolver<'_, '_>,
        language: RoutineLanguage,
    ) -> error::Result<Handler> {
        let RoutineLanguage::Procedural(oid) = language else {
            return Err(sql_error::unsupported());
        };
        let package = resolver.language_package(oid)?;
        let name = &package.name;
        let path = format!("{name}.wasm");
        let file = identity(name, &path)?;
        if let Some(component) =
            file.and_then(|f| self.runtime.loaded_language(name, package.digest, f))
        {
            return Ok(Handler { oid, component });
        }
        let bytes = read_package_file(name, &path, 8 << 20)?;
        if wasm_runtime::Runtime::digest(&bytes) != package.digest {
            return Err(Diagnostic::error(
                SqlState::EXTERNAL_ROUTINE_EXCEPTION,
                format!(
                    "component for {name} {} changed since installation",
                    package.version
                ),
            )
            .into());
        }
        Ok(Handler {
            oid,
            component: self.compile(name, file, &bytes)?,
        })
    }
    pub fn resolve(&self, resolver: Resolver<'_, '_>, name: &[u8]) -> error::Result<Handler> {
        let name = std::str::from_utf8(name)?;
        let oid = resolver.language_oid(name)?.ok_or_else(|| {
            Diagnostic::error(
                SqlState::UNDEFINED_OBJECT,
                format!(r#"language "{name}" does not exist"#),
            )
        })?;
        self.handler(resolver, RoutineLanguage::Procedural(oid))
    }
}
