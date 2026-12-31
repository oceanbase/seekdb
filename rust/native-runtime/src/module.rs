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

//! Pin every opened image for the process lifetime, including rejected
//! modules. Library constructors can have run before symbol lookup.
use super::{ABI_MAJOR, Function, MAX_ARGS, linux};
use libloading::{
    Library,
    os::unix::{Library as UnixLibrary, RTLD_LOCAL, RTLD_NOW},
};
use plugin_abi as abi;
use std::{
    collections::BTreeMap,
    fs::File,
    os::fd::AsRawFd,
    sync::{Arc, Mutex, OnceLock},
};

type Exports = BTreeMap<String, Function>;
type Slot = Arc<OnceLock<Result<LoadedModule, String>>>;
static MODULES: Mutex<BTreeMap<[u8; 32], Slot>> = Mutex::new(BTreeMap::new());

struct LoadedModule {
    // Function handles are Copy and outlive SQL bindings. Slots are never
    // evicted. Keep the fd too, so a new image cannot reuse the loader path.
    _library: Library,
    _image: File,
    exports: Result<Exports, String>,
}

impl LoadedModule {
    fn open(bytes: &[u8]) -> Result<Self, String> {
        let image = linux::sealed_image(bytes)?;
        let path = format!("/proc/self/fd/{}", image.as_raw_fd());
        // SAFETY: Image::bind requires trusted code and dependencies.
        let library: Library = unsafe { UnixLibrary::open(Some(path), RTLD_NOW | RTLD_LOCAL) }
            .map_err(|_| "cannot load native library")?
            .into();
        // Keep lookup and validation errors inside the resident module.
        let exports = read_exports(&library);
        Ok(Self {
            _library: library,
            _image: image,
            exports,
        })
    }
}

impl super::Image {
    /// # Safety
    /// The image and its dependencies must satisfy Image::bind's contract.
    pub(super) unsafe fn lookup(&self, export: &str) -> Result<Function, String> {
        let key = self.digest;
        let slot = {
            let mut modules = MODULES.lock().map_err(|_| "native registry poisoned")?;
            if modules.len() >= 64 && !modules.contains_key(&key) {
                return Err("native library limit reached, restart required".into());
            }
            modules.entry(key).or_default().clone()
        };
        // Do not hold the registry lock while calling into a library. Failed
        // images also count against the limit as they may already be resident.
        let module = slot
            .get_or_init(|| LoadedModule::open(&self.bytes))
            .as_ref()
            .map_err(Clone::clone)?;
        let exports = module.exports.as_ref().map_err(Clone::clone)?;
        exports
            .get(export)
            .copied()
            .ok_or_else(|| "missing native export".into())
    }
}

fn read_exports(library: &Library) -> Result<Exports, String> {
    // SAFETY: trusted plugins must implement the frozen Query signature.
    // A successful lookup can still yield a null address on Unix.
    let query = unsafe { library.get::<Option<abi::Query>>(c"plugin_query_v1") }
        .map_err(|_| "missing plugin_query_v1")?
        .lift_option()
        .ok_or("missing plugin_query_v1")?;
    let mut head = std::ptr::null();
    // SAFETY: the trusted entry point guarantees a readable static header
    // on success, then the advertised immutable prefix and descriptor tree.
    // Never form a reference to the full module before checking its size.
    unsafe {
        if query(ABI_MAJOR, &mut head) != 0
            || head.is_null()
            || !head.is_aligned()
            || (*head).major != ABI_MAJOR
            || ((*head).size as usize) < size_of::<abi::Module>()
            || !head.cast::<abi::Module>().is_aligned()
        {
            return Err("incompatible native ABI".into());
        }
        let module = &*head.cast::<abi::Module>();
        let stride = module.stride as usize;
        let count = module.count as usize;
        if module.required_features != 0
            || !(1..=1024).contains(&count)
            || module.exports.is_null()
            || !module.exports.is_aligned()
            || !stride.is_multiple_of(align_of::<abi::Export>())
            || stride < size_of::<abi::Export>()
            || stride
                .checked_mul(count)
                .is_none_or(|n| n > isize::MAX as usize)
        {
            return Err("invalid native module".into());
        }
        let mut exports = Exports::new();
        for i in 0..count {
            let e = &*module.exports.byte_add(i * stride);
            if !(1..=MAX_ARGS).contains(&(e.arity as usize))
                || !matches!(e.result, abi::FLOAT8 | abi::BOOL)
                || e.name.is_null()
                || !(1..=255).contains(&e.name_len)
            {
                return Err("invalid native export".into());
            }
            let name = std::str::from_utf8(std::slice::from_raw_parts(e.name, e.name_len as usize))
                .map_err(|_| "invalid native export name")?;
            let f = Function {
                invoke: e.invoke.ok_or("missing native callback")?,
                arity: e.arity as usize,
                boolean: e.result == abi::BOOL,
            };
            if exports.insert(name.to_owned(), f).is_some() {
                return Err("duplicate native export".into());
            }
        }
        Ok(exports)
    }
}
