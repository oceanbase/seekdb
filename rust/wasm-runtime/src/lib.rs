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

type DigestKey = [u8; 32];

#[derive(Default)]
pub struct Runtime {
    engine: OnceLock<Engine>,
    cache: Mutex<VecDeque<(DigestKey, Component)>>,
}

#[derive(Clone, Copy)]
pub enum ScalarType {
    Bool,
    S32,
    S64,
    F32,
    F64,
}

impl ScalarType {
    fn component_type(self) -> Type {
        match self {
            Self::Bool => Type::Bool,
            Self::S32 => Type::S32,
            Self::S64 => Type::S64,
            Self::F32 => Type::Float32,
            Self::F64 => Type::Float64,
        }
    }
}

pub enum Scalar {
    Bool(bool),
    S32(i32),
    S64(i64),
    F32(f32),
    F64(f64),
}

pub struct Execution {
    store: Store<StoreLimits>,
    function: Func,
    params: Box<[ScalarType]>,
    inputs: Vec<Val>,
}

impl Runtime {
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
        if self.engine.get().is_none() {
            let mut config = Config::new();
            config.wasm_component_model(true).consume_fuel(true);
            self.engine.set(Engine::new(&config)?).ok();
        }
        let engine = self.engine.get().context("engine unavailable")?;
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
        params: Box<[ScalarType]>,
        result: ScalarType,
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
        ensure!(
            signature
                .params()
                .map(|(_, ty)| ty)
                .eq(params.iter().map(|ty| ty.component_type()))
                && signature.results().eq([result.component_type()]),
            "component signature mismatch for {export}"
        );
        Ok(Execution {
            store,
            function,
            inputs: vec![Val::Bool(false); params.len()],
            params,
        })
    }
}

impl Execution {
    pub fn invoke<T>(
        &mut self,
        args: &[T],
        convert: impl Fn(ScalarType, &T) -> Option<Scalar>,
    ) -> Result<Scalar> {
        ensure!(args.len() == self.inputs.len(), "incorrect argument count");
        for ((slot, &ty), arg) in self.inputs.iter_mut().zip(&self.params).zip(args) {
            *slot = match convert(ty, arg).context("invalid component argument")? {
                Scalar::Bool(v) => Val::Bool(v),
                Scalar::S32(v) => Val::S32(v),
                Scalar::S64(v) => Val::S64(v),
                Scalar::F32(v) => Val::Float32(v),
                Scalar::F64(v) => Val::Float64(v),
            };
        }
        self.store.set_fuel(1_000_000)?;
        let mut result = [Val::Bool(false)];
        self.function
            .call(&mut self.store, &self.inputs, &mut result)?;
        match result[0] {
            Val::Bool(v) => Ok(Scalar::Bool(v)),
            Val::S32(v) => Ok(Scalar::S32(v)),
            Val::S64(v) => Ok(Scalar::S64(v)),
            Val::Float32(v) => Ok(Scalar::F32(v)),
            Val::Float64(v) => Ok(Scalar::F64(v)),
            _ => anyhow::bail!("unexpected component result"),
        }
    }
}
