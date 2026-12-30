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

//! Compiled components are shared per database server. Stores, fuel, memory
//! and function handles are private to one statement execution.
use anyhow::{Context, Result, ensure};
use sha2::{Digest, Sha256};
use std::{
    collections::VecDeque,
    sync::{Mutex, OnceLock},
};
use wasmtime::component::{Component, Func, Linker, Type, Val};
use wasmtime::{Config, Engine, Store, StoreLimits, StoreLimitsBuilder};

mod core;
pub use core::{
    BatchExecution, BatchInput, BatchOutput, BatchStats, ColumnType, FixedValue, InputValue, Interrupt,
    OutputBuffer,
};
pub type HostResult<T> = anyhow::Result<T>;

type DigestKey = [u8; 32];

#[derive(Default)]
pub struct Runtime {
    engine: OnceLock<Engine>,
    cache: Mutex<VecDeque<(DigestKey, Component)>>,
    modules: Mutex<VecDeque<(DigestKey, core::Compiled)>>,
}

pub enum Output {
    Double(f64),
    Boolean(bool),
}

pub struct Execution {
    store: Store<StoreLimits>,
    function: Func,
    inputs: Vec<Val>,
}

impl Runtime {
    fn engine(&self) -> Result<&Engine> {
        if self.engine.get().is_none() {
            let mut config = Config::new();
            config.wasm_component_model(true).consume_fuel(true);
            self.engine.set(Engine::new(&config)?).ok();
        }
        self.engine.get().context("engine unavailable")
    }

    pub fn digest(bytes: &[u8]) -> DigestKey {
        Sha256::digest(bytes).into()
    }

    fn component(&self, bytes: &[u8]) -> Result<Component> {
        let key = Self::digest(bytes);
        let mut cache = self
            .cache
            .lock()
            .map_err(|_| anyhow::anyhow!("component cache poisoned"))?;
        if let Some((_, compiled)) = cache.iter().find(|(digest, _)| *digest == key) {
            return Ok(compiled.clone());
        }
        drop(cache);
        let engine = self.engine()?;
        let component = Component::from_binary(engine, bytes)?;
        cache = self
            .cache
            .lock()
            .map_err(|_| anyhow::anyhow!("component cache poisoned"))?;
        cache.push_back((key, component.clone()));
        if cache.len() > 16 {
            cache.pop_front();
        }
        Ok(component)
    }

    pub fn bind(
        &self,
        bytes: &[u8],
        export: &str,
        arity: usize,
        boolean: bool,
    ) -> Result<Execution> {
        let component = self.component(bytes)?;
        let engine = component.engine();
        let limits = StoreLimitsBuilder::new()
            .memory_size(16 << 20)
            .memories(1)
            .instances(16)
            .tables(4)
            .table_elements(16384)
            .build();
        let mut store = Store::new(engine, limits);
        store.limiter(|limits| limits);
        store.set_fuel(1_000_000)?;
        let mut linker = Linker::new(engine);
        // Rust WASIp2 components can declare ambient imports even for pure
        // computation. Never provide WASI, filesystem or network access.
        linker.define_unknown_imports_as_traps(&component)?;
        let instance = linker.instantiate(&mut store, &component)?;
        let function = instance
            .get_func(&mut store, export)
            .context("missing component export")?;
        let signature = function.ty(&store);
        let expected = if boolean { Type::Bool } else { Type::Float64 };
        ensure!(
            signature.params().len() == arity
                && signature.params().all(|(_, t)| t == Type::Float64)
                && signature.results().eq([expected]),
            "component signature mismatch for {export}"
        );
        Ok(Execution {
            store,
            function,
            inputs: vec![Val::Float64(0.0); arity],
        })
    }
}

impl Execution {
    pub fn invoke(&mut self, args: impl ExactSizeIterator<Item = Option<f64>>) -> Result<Output> {
        ensure!(args.len() == self.inputs.len(), "incorrect argument count");
        for (slot, value) in self.inputs.iter_mut().zip(args) {
            *slot = Val::Float64(value.context("expected float8 argument")?);
        }
        self.store.set_fuel(1_000_000)?;
        let mut result = [Val::Bool(false)];
        self.function
            .call(&mut self.store, &self.inputs, &mut result)?;
        match result[0] {
            Val::Float64(value) => Ok(Output::Double(value)),
            Val::Bool(value) => Ok(Output::Boolean(value)),
            _ => anyhow::bail!("unexpected component result"),
        }
    }
}
