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

//! Immutable handlers supplied by the embedding application. A registry
//! belongs to the SQL instance and never retains invocation state.
use sql_spi::Language;
use sql_types::postgres::routines::RoutineLanguage;
use std::io;

#[derive(Clone, Copy, Default)]
pub struct LanguageRegistry {
    default: Option<&'static dyn Language>,
    others: &'static [&'static dyn Language],
}

impl LanguageRegistry {
    /// A missing default disables unqualified DO without affecting named calls.
    pub fn new(
        default: Option<&'static dyn Language>,
        others: &'static [&'static dyn Language],
    ) -> io::Result<Self> {
        let registry = Self { default, others };
        for (index, handler) in registry.handlers().enumerate() {
            let id = handler.language();
            if !id.is_procedural()
                || registry
                    .handlers()
                    .take(index)
                    .any(|other| other.language() == id)
            {
                return Err(io::Error::other(format!(
                    "invalid or duplicate procedural language {id:?}"
                )));
            }
        }
        Ok(registry)
    }

    fn handlers(self) -> impl Iterator<Item = &'static dyn Language> {
        self.default.into_iter().chain(self.others.iter().copied())
    }

    pub(super) fn default_handler(self) -> error::Result<&'static dyn Language> {
        self.default.ok_or_else(sql_error::unsupported)
    }

    pub(super) fn handler(self, language: RoutineLanguage) -> error::Result<&'static dyn Language> {
        self.handlers()
            .find(|h| h.language() == language)
            .ok_or_else(sql_error::unsupported)
    }

    pub(super) fn resolve(
        self,
        resolver: catalog::Resolver<'_, '_>,
        name: &[u8],
    ) -> error::Result<&'static dyn Language> {
        let name = std::str::from_utf8(name)?;
        let oid = resolver.procedural_language(name)?.ok_or_else(|| {
            sql_error::Diagnostic::error(
                sql_error::SqlState::UNDEFINED_OBJECT,
                format!(r#"language "{name}" does not exist"#),
            )
        })?;
        self.handler(RoutineLanguage::Procedural(oid))
    }
}
