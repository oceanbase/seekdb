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
#[cfg(target_os = "linux")]
mod module;
use plugin_abi as abi;
use sha2::{Digest, Sha256};

pub const ABI_MAJOR: u32 = abi::MAJOR;
pub const MAX_ARGS: usize = abi::MAX_ARGS;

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
        // SAFETY: the caller guarantees the image implements the trusted plugin ABI.
        let f = unsafe { self.lookup(export)? };
        if f.arity != arity || f.boolean != boolean {
            return Err("native signature mismatch".into());
        }
        Ok(f)
    }

    #[cfg(not(target_os = "linux"))]
    unsafe fn lookup(&self, _: &str) -> Result<Function, String> {
        Err("native plugins require Linux".into())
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
