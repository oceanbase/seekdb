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

//! Resolve explicitly granted, administrator-pinned first-party libraries.
use extension_api::{BACKUP, Provider, REPLICATION, RPC, WASM};
use serde::Deserialize;
use std::{
    collections::BTreeMap,
    fs, io,
    path::{Path, PathBuf},
};

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Policy {
    root: PathBuf,
    enabled: BTreeMap<String, String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Manifest {
    id: String,
    abi: u32,
    os: String,
    arch: String,
    sha256: String,
    requires: Vec<String>,
}

#[derive(Clone, Default)]
pub struct Packages {
    pub backup: Option<Provider>,
    pub wasm: Option<Provider>,
    pub rpc: Option<Provider>,
    pub replication: Option<Provider>,
}

impl Packages {
    pub fn load(policy: Option<&Path>) -> io::Result<Self> {
        let Some(path) = policy else {
            return Ok(Self::default());
        };
        let config: Policy = serde_json::from_slice(&fs::read(path)?)?;
        if !config.root.is_absolute() {
            return Err(io::Error::other("absolute extension root required"));
        }
        let mut pending = vec![];
        for (id, digest) in &config.enabled {
            let kind = match id.as_str() {
                "backup" => BACKUP,
                "wasm" => WASM,
                "rpc" => RPC,
                "replication" => REPLICATION,
                _ => return Err(io::Error::other("unsupported native package")),
            };
            let manifest: Manifest =
                serde_json::from_slice(&fs::read(config.root.join(format!("{id}.json")))?)?;
            let dependencies = if kind == REPLICATION {
                vec!["backup", "rpc"]
            } else {
                vec![]
            };
            if manifest.id != *id
                || manifest.abi != 1
                || manifest.os != std::env::consts::OS
                || manifest.arch != std::env::consts::ARCH
                || &manifest.sha256 != digest
                || manifest.requires != dependencies
                || dependencies
                    .iter()
                    .any(|k| !config.enabled.contains_key(*k))
            {
                return Err(io::Error::other(format!(
                    "incompatible or ungranted package {id}"
                )));
            }
            let file = fs::File::open(config.root.join(format!("lib{id}_provider.so")))?;
            use sha2::{Digest, Sha256};
            let mut hash = Sha256::new();
            io::copy(&mut &file, &mut hash)?;
            if format!("{:x}", hash.finalize()) != *digest {
                return Err(io::Error::other("package digest mismatch"));
            }
            pending.push((kind, file));
        }
        pending.sort_by_key(|p| p.0);
        let mut result = Self::default();
        for (kind, file) in pending {
            let slot = match kind {
                BACKUP => &mut result.backup,
                RPC => &mut result.rpc,
                WASM => &mut result.wasm,
                _ => &mut result.replication,
            };
            *slot = Some(load(file, kind)?);
        }
        Ok(result)
    }
}

#[cfg(target_os = "linux")]
fn load(file: fs::File, kind: u32) -> io::Result<Provider> {
    use extension_api::Descriptor;
    use std::{ffi::CString, os::fd::AsRawFd};
    let name = CString::new(format!("/proc/self/fd/{}", file.as_raw_fd())).unwrap();
    // The descriptor pins the verified inode. Never recycle a dlopen name or
    // unload a package while a statement can own an execution from it.
    unsafe {
        let lib = libc::dlopen(name.as_ptr(), libc::RTLD_NOW | libc::RTLD_LOCAL);
        if lib.is_null() {
            return Err(io::Error::other("loading native package failed"));
        }
        std::mem::forget(file);
        let table = libc::dlsym(lib, c"PACKAGE_V1".as_ptr()).cast::<Descriptor>();
        if table.is_null()
            || !table.is_aligned()
            || (*table).major != 1
            || (*table).size < std::mem::size_of::<Descriptor>() as u32
            || (*table).kind != kind
            || (*table).required_features != 0
        {
            return Err(io::Error::other("incompatible package entry"));
        }
        Ok(Provider::new((*table).entry.ok_or_else(|| {
            io::Error::other("missing native operation")
        })?))
    }
}

#[cfg(not(target_os = "linux"))]
fn load(_: fs::File, _: u32) -> io::Result<Provider> {
    Err(io::Error::new(
        io::ErrorKind::Unsupported,
        "native packages require Linux",
    ))
}
