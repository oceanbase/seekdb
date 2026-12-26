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

//! Explicit system grants. Each job receives a fresh store with only the
//! imports of its WIT world. The compiled component cache is shared with SQL.
use super::{backup, invalid, replication};
use serde::Deserialize;
use sha2::Digest;
use std::{
    collections::BTreeMap,
    fs, io,
    path::{Path, PathBuf},
    sync::Arc,
};
use wasm_runtime::Runtime;
use wasmtime::{
    component::{Component, ResourceTable},
    Store, StoreLimits,
};

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Policy {
    root: PathBuf,
    enabled: BTreeMap<String, String>,
}

#[derive(Default)]
pub(crate) struct Packages {
    pub(super) runtime: Arc<Runtime>,
    backup: Option<backup::Program>,
    replication: Option<replication::Program>,
}

pub(super) fn failure(e: impl std::fmt::Display) -> io::Error {
    io::Error::other(format!("Wasm component: {e:#}"))
}

pub(super) fn read(path: &Path, digest: &str) -> io::Result<Vec<u8>> {
    use std::io::Read;
    if !path.symlink_metadata()?.is_file() {
        return Err(invalid("expected regular component file"));
    }
    let mut bytes = vec![];
    fs::File::open(path)?
        .take((8 << 20) + 1)
        .read_to_end(&mut bytes)?;
    if bytes.len() > 8 << 20 {
        return Err(invalid("component too large"));
    }
    if format!("{:x}", sha2::Sha256::digest(&bytes)) != digest {
        return Err(invalid("component digest mismatch"));
    }
    Ok(bytes)
}

impl Packages {
    pub(crate) fn load(path: Option<&Path>) -> io::Result<Self> {
        let mut result = Self::default();
        let Some(path) = path else { return Ok(result) };
        let config: Policy = serde_json::from_slice(&fs::read(path)?)?;
        if !config.root.is_absolute() {
            return Err(invalid("absolute extension root required"));
        }
        for (id, digest) in config.enabled {
            let interface = match id.as_str() {
                "backup" => "storage",
                "replication" => "network",
                _ => return Err(invalid("unknown recovery component")),
            };
            let bytes = read(&config.root.join(format!("{id}.wasm")), &digest)?;
            let component = result.runtime.component(&bytes).map_err(failure)?;
            check_imports(&component, interface)?;
            match id.as_str() {
                "backup" => result.backup = Some(backup::Program::new(&component)?),
                _ => result.replication = Some(replication::Program::new(&component)?),
            }
        }
        Ok(result)
    }

    pub(super) fn backup(&self) -> io::Result<&backup::Program> {
        self.backup
            .as_ref()
            .ok_or_else(|| invalid("missing backup component"))
    }
    pub(super) fn replication(&self) -> io::Result<&replication::Program> {
        self.replication
            .as_ref()
            .ok_or_else(|| invalid("missing replication component"))
    }
}

fn check_imports(component: &Component, interface: &str) -> io::Result<()> {
    let expected = format!("oceanbase:recovery/{interface}@1.0.0");
    let mut found = false;
    for (name, _) in component.component_type().imports(component.engine()) {
        if name == expected {
            found = true
        } else if !name.starts_with("wasi:") {
            return Err(invalid("unauthorized component import"));
        }
    }
    if !found {
        return Err(invalid("incompatible recovery component"));
    }
    Ok(())
}

pub(super) struct Invocation<T> {
    pub resources: ResourceTable,
    limits: StoreLimits,
    task: Option<T>,
}
impl<T: 'static> Invocation<T> {
    pub fn store(engine: &wasmtime::Engine) -> io::Result<Store<Self>> {
        let mut store = Store::new(
            engine,
            Self {
                resources: ResourceTable::new(),
                limits: Runtime::limits(),
                task: None,
            },
        );
        store.limiter(|state| &mut state.limits);
        store.set_fuel(2_000_000).map_err(failure)?;
        Ok(store)
    }
    pub fn grant(&mut self, task: T) {
        self.task = Some(task)
    }
    pub fn task(&mut self) -> io::Result<&mut T> {
        self.task
            .as_mut()
            .ok_or_else(|| invalid("no active component task"))
    }
}
