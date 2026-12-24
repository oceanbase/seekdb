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
use anyhow::{Context, Result, ensure};
use wasmtime::Store;
use wasmtime::component::{Component, Func, InstancePre, Linker, Type, Val};

pub(super) struct Scalar(InstancePre<Limits>);

pub enum Output {
    Double(f64),
    Boolean(bool),
}

pub struct Execution {
    store: Store<Limits>,
    function: Func,
    inputs: Vec<Val>,
    check: Box<dyn Fn() -> error::Result<()> + Send + Sync>,
}

pub fn failure(reason: impl std::fmt::Display) -> error::Error {
    sql_error::Diagnostic::error(
        sql_error::SqlState::EXTERNAL_ROUTINE_EXCEPTION,
        format!("WASM: {reason}"),
    )
    .into()
}

// Scalar components have no async imports. Only an epoch tick can suspend
// execution, so the caller can check its borrowed SQL context on this thread.
fn run<T>(
    task: impl Future<Output = Result<T>>,
    check: impl Fn() -> error::Result<()>,
) -> error::Result<T> {
    use std::task::{Context, Poll, Waker};
    let mut task = std::pin::pin!(task);
    loop {
        match task.as_mut().poll(&mut Context::from_waker(Waker::noop())) {
            Poll::Ready(result) => return result.map_err(failure),
            Poll::Pending => check()?,
        }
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
        let (store, function) = run(
            async {
                let engine = self.engines.scalar()?;
                let component = self.scalars.load(name, Self::digest(bytes), None, || {
                    let component = Component::from_binary(engine, bytes)?;
                    let mut linker = Linker::new(engine);
                    linker.define_unknown_imports_as_traps(&component)?;
                    Ok(Scalar(linker.instantiate_pre(&component)?))
                })?;
                let mut store = Store::new(engine, budget.limits(16 << 20));
                store.limiter(|limits| limits);
                store.set_epoch_deadline(1);
                store.epoch_deadline_async_yield_and_update(1);
                let instance = component.0.instantiate_async(&mut store).await?;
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
                Ok((store, function))
            },
            &check,
        )?;
        Ok(Execution {
            store,
            function,
            inputs: vec![Val::Float64(0.0); arity],
            check: Box::new(check),
        })
    }
}

impl Execution {
    pub fn invoke(
        &mut self,
        args: impl ExactSizeIterator<Item = Option<f64>>,
    ) -> error::Result<Output> {
        run(
            async {
                ensure!(args.len() == self.inputs.len(), "incorrect argument count");
                for (slot, value) in self.inputs.iter_mut().zip(args) {
                    *slot = Val::Float64(value.context("expected float8 argument")?);
                }
                let mut result = [Val::Bool(false)];
                self.function
                    .call_async(&mut self.store, &self.inputs, &mut result)
                    .await?;
                match result[0] {
                    Val::Float64(value) => Ok(Output::Double(value)),
                    Val::Bool(value) => Ok(Output::Boolean(value)),
                    _ => anyhow::bail!("unexpected component result"),
                }
            },
            &self.check,
        )
    }
}
