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

//! One runtime per server. Scalar and procedural entry points use distinct
//! Wasmtime calling conventions, but share disk cache policy and lifetime.
mod budget;
pub use budget::{CallBudget, StatementBudget};
mod component;
mod engine;
pub mod language;
pub mod scalar;
use component::Components;
use engine::Engines;
use language::LanguageComponent;
pub use scalar::{Execution, Output};
use sha2::{Digest, Sha256};
use std::sync::Arc;

pub type DigestKey = [u8; 32];
pub type FileIdentity = (u64, u64, u64, i64, i64);

#[derive(Default)]
pub struct Runtime {
    engines: Engines,
    scalars: Components<scalar::Scalar>,
    languages: Components<LanguageComponent>,
}

impl Runtime {
    pub fn with_cache(directory: std::path::PathBuf) -> Self {
        Self {
            engines: Engines::new(directory),
            ..Self::default()
        }
    }

    pub fn digest(bytes: &[u8]) -> DigestKey {
        Sha256::digest(bytes).into()
    }

    pub fn loaded_language(
        &self,
        name: &str,
        digest: DigestKey,
        file: FileIdentity,
    ) -> Option<Arc<LanguageComponent>> {
        self.languages.get(name, digest, file)
    }

    pub fn language(
        &self,
        name: &str,
        file: Option<FileIdentity>,
        bytes: &[u8],
    ) -> anyhow::Result<Arc<LanguageComponent>> {
        self.languages.load(name, Self::digest(bytes), file, || {
            LanguageComponent::compile(self.engines.language()?, bytes)
        })
    }

    pub fn unload(&self, name: &str) {
        self.scalars.remove(name);
        self.languages.remove(name);
    }
}
