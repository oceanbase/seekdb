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

//! Trusted, process-resident native scalar libraries.
#[cfg(target_os = "linux")]
mod linux;
use plugin_abi as abi;
use sha2::{Digest, Sha256};
use std::{
    collections::BTreeMap,
    sync::{Arc, Mutex, OnceLock},
};

pub const ABI_MAJOR: u32 = abi::MAJOR;
pub const MAX_ARGS: usize = abi::MAX_ARGS;

type Exports = BTreeMap<String, Function>;
type Slot = Arc<OnceLock<Result<Exports, String>>>;
static MODULES: Mutex<BTreeMap<[u8; 32], Slot>> = Mutex::new(BTreeMap::new());

#[derive(Clone, Copy)]
pub struct Function {
    invoke: abi::Invoke,
    arity: usize,
    boolean: bool,
}

/// Keep the cache key tied to the exact image checked against the catalog.
pub struct Image {
    bytes: Vec<u8>,
    digest: [u8; 32],
}

impl Image {
    pub fn new(bytes: Vec<u8>) -> Self {
        Self {
            digest: Sha256::digest(&bytes).into(),
            bytes,
        }
    }

    pub fn digest(&self) -> [u8; 32] {
        self.digest
    }

    /// # Safety
    /// The package and its dependencies must be trusted native code conforming
    /// to plugin-abi. Loading a library can execute arbitrary code.
    pub unsafe fn bind(
        &self,
        export: &str,
        arity: usize,
        boolean: bool,
    ) -> Result<Function, String> {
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
        let exports = slot
            .get_or_init(|| load(&self.bytes))
            .as_ref()
            .map_err(Clone::clone)?;
        let f = exports.get(export).ok_or("missing native export")?;
        if f.arity != arity || f.boolean != boolean {
            return Err("native signature mismatch".into());
        }
        Ok(*f)
    }
}

#[cfg(not(target_os = "linux"))]
fn load(_: &[u8]) -> Result<Exports, String> {
    Err("native plugins require Linux".into())
}

#[cfg(target_os = "linux")]
fn load(bytes: &[u8]) -> Result<Exports, String> {
    let query = linux::load(bytes)?;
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

pub enum Output<'a> {
    Double(&'a mut [f64]),
    Boolean(&'a mut [u8]),
}

pub struct Failure {
    pub row: Option<usize>,
    pub message: String,
}

impl From<&str> for Failure {
    fn from(message: &str) -> Self {
        Self {
            row: None,
            message: message.into(),
        }
    }
}

impl Function {
    pub fn boolean(self) -> bool {
        self.boolean
    }

    pub fn invoke(self, columns: &[&[f64]], mut output: Output<'_>) -> Result<(), Failure> {
        let (ptr, n) = match &mut output {
            Output::Double(v) if !self.boolean => (v.as_mut_ptr().cast(), v.len()),
            Output::Boolean(v) if self.boolean => (v.as_mut_ptr().cast(), v.len()),
            _ => return Err("unexpected output type".into()),
        };
        if columns.len() != self.arity
            || n > u32::MAX as usize
            || columns.iter().any(|col| col.len() != n)
        {
            return Err("invalid batch shape".into());
        }
        if n == 0 {
            return Ok(());
        }
        let mut inputs = [std::ptr::null(); MAX_ARGS];
        for (p, col) in inputs.iter_mut().zip(columns) {
            *p = col.as_ptr();
        }
        let mut error = abi::Failure {
            row: u32::MAX,
            length: 0,
            message: [0; 256],
        };
        // SAFETY: bind checked the signature and pinned the code. The slices
        // above guarantee aligned, live inputs and an exclusive output.
        if unsafe { (self.invoke)(inputs.as_ptr(), n as u32, ptr, &mut error) } != 0 {
            let row = (error.row != u32::MAX).then_some(error.row as usize);
            let Some(message) = error
                .message
                .get(..error.length as usize)
                .and_then(|s| std::str::from_utf8(s).ok())
            else {
                return Err("invalid native diagnostic".into());
            };
            if row.is_some_and(|i| i >= n) {
                return Err("invalid native error row".into());
            }
            return Err(Failure {
                row,
                message: message.into(),
            });
        }
        if let Output::Boolean(v) = output
            && v.iter().any(|&b| b > 1)
        {
            return Err("invalid native boolean".into());
        }
        Ok(())
    }
}
