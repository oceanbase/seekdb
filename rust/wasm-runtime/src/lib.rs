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
use wasmtime::component::{Component, Func, Linker, Type, TypedFunc, Val};
use wasmtime::{Config, Engine, Store, StoreLimits, StoreLimitsBuilder};

// Dynamic list<u8> uses one Val per byte on the host. Bound that expansion
// independently of the component's linear memory and instruction fuel.
const TRANSFER_BUDGET: usize = 16 << 20;

type DigestKey = [u8; 32];

#[derive(Default)]
pub struct Runtime {
    engine: OnceLock<Engine>,
    cache: Mutex<VecDeque<(DigestKey, Component)>>,
}

#[derive(Clone, Copy, PartialEq)]
pub enum ScalarType {
    Bool,
    S32,
    S64,
    F32,
    F64,
    Text,
    Bytes,
}

impl ScalarType {
    fn from_component(ty: Type) -> Option<Self> {
        match ty {
            Type::Bool => Some(Self::Bool),
            Type::S32 => Some(Self::S32),
            Type::S64 => Some(Self::S64),
            Type::Float32 => Some(Self::F32),
            Type::Float64 => Some(Self::F64),
            Type::String => Some(Self::Text),
            Type::List(list) if list.ty() == Type::U8 => Some(Self::Bytes),
            _ => None,
        }
    }
}

/// Inputs borrow SQL payloads. Results own the data lifted from the component.
pub enum Scalar<S = String, B = Vec<u8>> {
    Bool(bool),
    S32(i32),
    S64(i64),
    F32(f32),
    F64(f64),
    Text(S),
    Bytes(B),
}

pub struct Execution {
    store: Store<StoreLimits>,
    function: BoundFunction,
}

// TypedFunc copies the slice into guest memory during call, so each invocation
// can borrow its own row even though the cached signature uses 'static.
type ByteFunction<R> = TypedFunc<(&'static [u8],), (R,)>;

enum BoundFunction {
    BytesToBytes(ByteFunction<Vec<u8>>),
    BytesToS64(ByteFunction<i64>),
    Dynamic {
        function: Func,
        params: Box<[ScalarType]>,
        inputs: Vec<Val>,
    },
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
        store.set_hostcall_fuel(TRANSFER_BUDGET);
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
                .map(|(_, ty)| ScalarType::from_component(ty))
                .eq(params.iter().copied().map(Some))
                && signature
                    .results()
                    .map(ScalarType::from_component)
                    .eq([Some(result)]),
            "component signature mismatch for {export}"
        );
        let function = match (params.as_ref(), result) {
            ([ScalarType::Bytes], ScalarType::Bytes) => {
                BoundFunction::BytesToBytes(function.typed(&store)?)
            }
            ([ScalarType::Bytes], ScalarType::S64) => {
                BoundFunction::BytesToS64(function.typed(&store)?)
            }
            _ => BoundFunction::Dynamic {
                function,
                inputs: vec![Val::Bool(false); params.len()],
                params,
            },
        };
        Ok(Execution { store, function })
    }
}

impl Execution {
    pub fn invoke<'a, T>(
        &mut self,
        args: &'a [T],
        convert: impl Fn(ScalarType, &'a T) -> Option<Scalar<&'a str, &'a [u8]>>,
    ) -> Result<Scalar> {
        self.store.set_fuel(1_000_000)?;
        let bytes = || -> Result<&[u8]> {
            let [arg] = args else {
                anyhow::bail!("incorrect argument count");
            };
            let Some(Scalar::Bytes(data)) = convert(ScalarType::Bytes, arg) else {
                anyhow::bail!("invalid component argument");
            };
            ensure!(
                data.len() <= TRANSFER_BUDGET,
                "component input exceeds transfer budget"
            );
            Ok(data)
        };
        let (function, params, inputs) = match &mut self.function {
            BoundFunction::BytesToBytes(f) => {
                return Ok(Scalar::Bytes(f.call(&mut self.store, (bytes()?,))?.0));
            }
            BoundFunction::BytesToS64(f) => {
                return Ok(Scalar::S64(f.call(&mut self.store, (bytes()?,))?.0));
            }
            BoundFunction::Dynamic {
                function,
                params,
                inputs,
            } => (function, params, inputs),
        };
        ensure!(args.len() == inputs.len(), "incorrect argument count");
        let mut remaining = TRANSFER_BUDGET;
        for ((slot, &ty), arg) in inputs.iter_mut().zip(params.iter()).zip(args) {
            *slot = match convert(ty, arg).context("invalid component argument")? {
                Scalar::Bool(v) => Val::Bool(v),
                Scalar::S32(v) => Val::S32(v),
                Scalar::S64(v) => Val::S64(v),
                Scalar::F32(v) => Val::Float32(v),
                Scalar::F64(v) => Val::Float64(v),
                Scalar::Text(v) => {
                    remaining = remaining
                        .checked_sub(v.len())
                        .context("component input exceeds transfer budget")?;
                    Val::String(v.to_owned())
                }
                Scalar::Bytes(v) => {
                    let cost = v.len().saturating_mul(size_of::<Val>());
                    remaining = remaining
                        .checked_sub(cost)
                        .context("component input exceeds transfer budget")?;
                    Val::List(v.iter().copied().map(Val::U8).collect())
                }
            };
        }
        let mut result = [Val::Bool(false)];
        function.call(&mut self.store, inputs, &mut result)?;
        let [value] = result;
        match value {
            Val::Bool(v) => Ok(Scalar::Bool(v)),
            Val::S32(v) => Ok(Scalar::S32(v)),
            Val::S64(v) => Ok(Scalar::S64(v)),
            Val::Float32(v) => Ok(Scalar::F32(v)),
            Val::Float64(v) => Ok(Scalar::F64(v)),
            Val::String(v) => Ok(Scalar::Text(v)),
            Val::List(values) => {
                let mut bytes = Vec::with_capacity(values.len());
                for value in values {
                    let Val::U8(byte) = value else {
                        anyhow::bail!("unexpected component list element");
                    };
                    bytes.push(byte);
                }
                Ok(Scalar::Bytes(bytes))
            }
            _ => anyhow::bail!("unexpected component result"),
        }
    }
}
