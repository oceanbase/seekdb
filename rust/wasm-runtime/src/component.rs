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

//! One current version per installed name. An outstanding call owns its Arc
//! across unload or replacement. The catalog remains authoritative on rollback.
use super::{DigestKey, FileIdentity};
use std::{
    collections::HashMap,
    sync::{Arc, Mutex},
};
struct Loaded<T> {
    digest: DigestKey,
    file: Option<FileIdentity>,
    component: Arc<T>,
}
type Slot<T> = Arc<Mutex<Option<Loaded<T>>>>;
pub(super) struct Components<T>(Mutex<HashMap<String, Slot<T>>>);
impl<T> Default for Components<T> {
    fn default() -> Self {
        Self(Default::default())
    }
}
impl<T> Components<T> {
    pub fn get(&self, name: &str, digest: DigestKey, file: FileIdentity) -> Option<Arc<T>> {
        let slot = self.0.lock().unwrap().get(name)?.clone();
        let entry = slot.lock().unwrap();
        let loaded = entry.as_ref()?;
        (loaded.digest == digest && loaded.file == Some(file)).then(|| loaded.component.clone())
    }
    pub fn load(
        &self,
        name: &str,
        digest: DigestKey,
        file: Option<FileIdentity>,
        compile: impl FnOnce() -> anyhow::Result<T>,
    ) -> anyhow::Result<Arc<T>> {
        let slot = self
            .0
            .lock()
            .unwrap()
            .entry(name.to_owned())
            .or_default()
            .clone();
        // Only callers of this same plugin wait for a compilation.
        let mut entry = slot.lock().unwrap();
        if let Some(hit) = entry.as_mut().filter(|e| e.digest == digest) {
            hit.file = file;
            return Ok(hit.component.clone());
        }
        let component = Arc::new(compile()?);
        *entry = Some(Loaded {
            digest,
            file,
            component: component.clone(),
        });
        Ok(component)
    }
    pub fn remove(&self, name: &str) {
        self.0.lock().unwrap().remove(name);
    }
}
