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

//! Statement-owned component handles. Signature checks and digest policy
//! belong to SQL even if the optional execution provider is absent.
use extension_api::Provider;
use std::{io, sync::Arc};

impl super::RowStore {
    pub fn enable_wasm(&mut self, provider: Provider) -> io::Result<()> {
        self.wasm = Arc::new(Runtime(Some(Arc::new(Owner {
            provider,
            id: provider.request(1, &[])?,
        }))));
        Ok(())
    }
}

struct Owner {
    provider: Provider,
    id: u64,
}
impl Drop for Owner {
    fn drop(&mut self) {
        let _ = self.provider.request(2, &self.id.to_be_bytes());
    }
}

#[derive(Default)]
pub(super) struct Runtime(Option<Arc<Owner>>);
impl Runtime {
    pub fn digest(bytes: &[u8]) -> [u8; 32] {
        ring::digest::digest(&ring::digest::SHA256, bytes)
            .as_ref()
            .try_into()
            .unwrap()
    }
    pub fn bind(
        &self,
        bytes: &[u8],
        export: &str,
        arity: usize,
        boolean: bool,
    ) -> io::Result<Execution> {
        let owner = self
            .0
            .as_ref()
            .ok_or_else(|| io::Error::other("Wasm provider is disabled"))?;
        let mut request = Vec::with_capacity(32 + export.len() + bytes.len());
        for n in [owner.id, arity as u64, boolean as u64, export.len() as u64] {
            request.extend(n.to_be_bytes());
        }
        request.extend(export.as_bytes());
        request.extend(bytes);
        let handle = owner.provider.request(3, &request)?;
        let mut frame = Vec::with_capacity(16 + 8 * arity);
        frame.extend(owner.id.to_be_bytes());
        frame.extend(handle.to_be_bytes());
        Ok(Execution {
            owner: owner.clone(),
            boolean,
            frame,
        })
    }
}
pub(super) enum Output {
    Double(f64),
    Boolean(bool),
}
pub(super) struct Execution {
    owner: Arc<Owner>,
    boolean: bool,
    frame: Vec<u8>,
}
impl Execution {
    pub fn invoke(&mut self, args: impl Iterator<Item = Option<f64>>) -> io::Result<Output> {
        self.frame.truncate(16);
        for x in args {
            self.frame.extend(
                x.ok_or_else(|| io::Error::other("expected float8"))?
                    .to_be_bytes(),
            );
        }
        let value = self.owner.provider.request(4, &self.frame)?;
        Ok(if self.boolean {
            Output::Boolean(value != 0)
        } else {
            Output::Double(f64::from_bits(value))
        })
    }
}
impl Drop for Execution {
    fn drop(&mut self) {
        let _ = self.owner.provider.request(5, &self.frame[..16]);
    }
}
