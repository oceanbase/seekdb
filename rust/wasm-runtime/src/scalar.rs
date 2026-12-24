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
use crate::budget::Limits;
use wasmtime::Store;
use wasmtime::component::{Component, Func, InstancePre, Linker, Type, Val};

pub(super) struct Scalar(InstancePre<State>);

pub enum Output {
    Double(f64),
    Boolean(bool),
}

pub struct Execution {
    store: Store<State>,
    function: Func,
    inputs: Vec<Val>,
}

pub fn failure(reason: impl std::fmt::Display) -> error::Error {
    sql_error::Diagnostic::error(
        sql_error::SqlState::EXTERNAL_ROUTINE_EXCEPTION,
        format!("WASM: {reason}"),
    )
    .into()
}

struct State {
    limits: Limits,
    interruption: Option<error::Error>,
}

impl State {
    // Preserve the original SQLSTATE when Wasmtime interrupts guest code.
    fn error(&mut self, cause: wasmtime::Error) -> error::Error {
        self.interruption.take().unwrap_or_else(|| failure(cause))
    }
}

impl Runtime {
    pub fn bind(
        &self,
        budget: crate::CallBudget,
        name: &str,
        bytes: &[u8],
        export: &str,
        arity: usize,
        boolean: bool,
        check: impl Fn() -> error::Result<()> + Send + Sync + 'static,
    ) -> error::Result<Execution> {
        let engine = self.engines.scalar().map_err(failure)?;
        let component = self
            .scalars
            .load(name, Self::digest(bytes), None, || {
                let component = Component::from_binary(engine, bytes)?;
                let mut linker = Linker::new(engine);
                linker.define_unknown_imports_as_traps(&component)?;
                Ok(Scalar(linker.instantiate_pre(&component)?))
            })
            .map_err(failure)?;
        let mut store = Store::new(
            engine,
            State {
                limits: budget.limits(16 << 20),
                interruption: None,
            },
        );
        store.limiter(|state| &mut state.limits);
        store.set_epoch_deadline(1);
        store.epoch_deadline_callback(move |mut cx| {
            if let Err(error) = check() {
                cx.data_mut().interruption = Some(error);
                return Err(wasmtime::Trap::Interrupt.into());
            }
            Ok(wasmtime::UpdateDeadline::Continue(1))
        });
        let instance = component
            .0
            .instantiate(&mut store)
            .map_err(|e| store.data_mut().error(e))?;
        let function = instance
            .get_func(&mut store, export)
            .ok_or_else(|| failure("missing component export"))?;
        let signature = function.ty(&store);
        let expected = if boolean { Type::Bool } else { Type::Float64 };
        if signature.params().len() != arity
            || !signature.params().all(|(_, t)| t == Type::Float64)
            || !signature.results().eq([expected])
        {
            return Err(failure(format!(
                "component signature mismatch for {export}"
            )));
        }
        Ok(Execution {
            store,
            function,
            inputs: vec![Val::Float64(0.0); arity],
        })
    }
}

impl Execution {
    pub fn invoke(
        &mut self,
        args: impl ExactSizeIterator<Item = Option<f64>>,
    ) -> error::Result<Output> {
        if args.len() != self.inputs.len() {
            return Err(failure("incorrect argument count"));
        }
        for (slot, value) in self.inputs.iter_mut().zip(args) {
            *slot = Val::Float64(value.ok_or_else(|| failure("expected float8 argument"))?);
        }
        let mut result = [Val::Bool(false)];
        self.function
            .call(&mut self.store, &self.inputs, &mut result)
            .map_err(|e| self.store.data_mut().error(e))?;
        match result[0] {
            Val::Float64(value) => Ok(Output::Double(value)),
            Val::Bool(value) => Ok(Output::Boolean(value)),
            _ => Err(failure("unexpected component result")),
        }
    }
}
