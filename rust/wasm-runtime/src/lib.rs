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

//! Compiled modules are shared per database server. Stores, fuel, memory
//! and function handles are private to one statement execution.
use anyhow::{Context, Result};
use sha2::{Digest, Sha256};
use std::{
    collections::VecDeque,
    sync::{Mutex, OnceLock},
};
use wasmtime::{Config, Engine};

mod core;
pub use core::{
    BatchExecution, BatchInput, BatchOutput, BatchStats, ColumnType, FixedValue, InputValue,
    Interrupt, OutputBuffer,
};
pub type HostResult<T> = anyhow::Result<T>;

type DigestKey = [u8; 32];

#[derive(Default)]
pub struct Runtime {
    engine: OnceLock<Engine>,
    modules: Mutex<VecDeque<(DigestKey, core::Compiled)>>,
}

impl Runtime {
    fn engine(&self) -> Result<&Engine> {
        if self.engine.get().is_none() {
            let mut config = Config::new();
            config.consume_fuel(true);
            self.engine.set(Engine::new(&config)?).ok();
        }
        self.engine.get().context("engine unavailable")
    }

    pub fn digest(bytes: &[u8]) -> DigestKey {
        Sha256::digest(bytes).into()
    }
}
