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

use super::Runtime;
use anyhow::{Context, Result, ensure};
use wasmtime::component::{Component, Func, InstancePre, Linker, Type, Val};
use wasmtime::{Store, StoreLimits};

pub(super) struct Scalar(InstancePre<StoreLimits>);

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
    pub fn bind(
        &self,
        name: &str,
        bytes: &[u8],
        export: &str,
        arity: usize,
        boolean: bool,
    ) -> Result<Execution> {
        let engine = self.engines.scalar()?;
        let component = self.scalars.load(
            name.strip_prefix("$libdir/").unwrap_or(name),
            Self::digest(bytes),
            None,
            || {
                let component = Component::from_binary(engine, bytes)?;
                let mut linker = Linker::new(engine);
                linker.define_unknown_imports_as_traps(&component)?;
                Ok(Scalar(linker.instantiate_pre(&component)?))
            },
        )?;
        let mut store = Store::new(engine, super::engine::limits(16 << 20));
        store.limiter(|limits| limits);
        store.set_fuel(1_000_000)?;
        let instance = component.0.instantiate(&mut store)?;
        let function = instance
            .get_func(&mut store, export)
            .context("missing component export")?;
        let params = function.params(&store);
        let expected = if boolean { Type::Bool } else { Type::Float64 };
        ensure!(
            params.len() == arity
                && params.iter().all(|(_, t)| *t == Type::Float64)
                && *function.results(&store) == [expected],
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
        self.function.post_return(&mut self.store)?;
        match result[0] {
            Val::Float64(value) => Ok(Output::Double(value)),
            Val::Bool(value) => Ok(Output::Boolean(value)),
            _ => anyhow::bail!("unexpected component result"),
        }
    }
}
