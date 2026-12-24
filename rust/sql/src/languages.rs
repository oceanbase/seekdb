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
use std::sync::{Arc, Mutex};
use wasm_language::LanguageComponent;

struct Cached {
    digest: [u8; 32],
    file: Option<FileIdentity>,
    module: Arc<LanguageComponent>,
}

#[derive(Clone)]
#[cfg_attr(not(test), derive(Default))]
pub(crate) struct LanguageRegistry {
    cache: Arc<Mutex<Vec<Cached>>>,
}

#[cfg(test)]
impl Default for LanguageRegistry {
    fn default() -> Self {
        static CACHE: std::sync::OnceLock<LanguageRegistry> = std::sync::OnceLock::new();
        CACHE
            .get_or_init(|| Self {
                cache: Default::default(),
            })
            .clone()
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
        file: Option<FileIdentity>,
        digest: [u8; 32],
        bytes: &[u8],
    ) -> error::Result<Arc<LanguageComponent>> {
        let mut cache = self.cache.lock().map_err(|_| sql_error::invalid_row())?;
        if let Some(hit) = cache.iter_mut().find(|entry| entry.digest == digest) {
            hit.file = file;
            return Ok(hit.module.clone());
        }
        let module = Arc::new(LanguageComponent::compile(bytes).map_err(|e| {
            Diagnostic::error(
                SqlState::EXTERNAL_ROUTINE_EXCEPTION,
                format!("invalid language component: {e:#}"),
            )
        })?);
        if cache.len() >= 8 {
            cache.remove(0);
        }
        cache.push(Cached {
            digest,
            file,
            module: module.clone(),
        });
        Ok(module)
    }

    pub fn package(&self, name: &str, control: &Control) -> error::Result<LanguagePackage> {
        control.check_language(name)?;
        let path = format!("{name}.wasm");
        let file = identity(name, &path)?;
        let bytes = read_package_file(name, &path, 8 << 20)?;
        let digest = wasm_runtime::Runtime::digest(&bytes);
        self.compile(file, digest, &bytes)?;
        Ok(LanguagePackage {
            name: name.into(),
            version: control.version.clone(),
            digest,
        })
    }
    pub fn preload(&self) -> error::Result<Option<LanguagePackage>> {
        if !crate::extensions::has_package("plpgsql") {
            return Ok(None);
        }
        self.package("plpgsql", &Control::load("plpgsql")?)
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
        if file.is_some() {
            let cache = self.cache.lock().map_err(|_| sql_error::invalid_row())?;
            if let Some(hit) = cache
                .iter()
                .find(|e| e.digest == package.digest && e.file == file)
            {
                return Ok(Handler {
                    oid,
                    component: hit.module.clone(),
                });
            }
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
            component: self.compile(file, package.digest, &bytes)?,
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
