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

//! A synchronous SQL caller drives one suspended Wasm fiber on its own thread.
//! Only owned request data crosses the Store boundary. All session borrows
//! (including savepoints) remain on the SQL stack.
mod spi;

use sql_error::{Diagnostic, SqlState};
use sql_spi::{Call, Host};
use sql_types::Oid;
use std::{
    future::{Future, poll_fn},
    pin::Pin,
    sync::{Arc, Mutex},
    task::{Context, Poll, Waker},
};
use values::ScalarValue;
use wasmtime::{
    Config, Engine, Store, StoreLimits, StoreLimitsBuilder,
    component::{Component, Linker},
};

type Failure = (String, String);
type Output = Result<Option<i32>, Failure>;
type Input = (u32, String, Vec<u8>, String, Option<i32>);

enum Request {
    Execute(Vec<u8>, Option<i32>),
    Read(Vec<u8>, Option<i32>, bool),
    Enter,
    Leave(u32, bool),
}
enum Response {
    Executed(Result<(u64, bool), Failure>),
    Read(Result<(u64, Option<i32>), Failure>),
    Entered(u32),
    Left,
}

#[derive(Default)]
enum Slot {
    #[default]
    Idle,
    Waiting(Request),
    Ready(Response),
}
type Exchange = Arc<Mutex<Slot>>;
struct State {
    slot: Exchange,
    limits: StoreLimits,
}

async fn exchange(slot: Exchange, request: Request) -> wasmtime::Result<Response> {
    *slot.lock().unwrap() = Slot::Waiting(request);
    // Only the calling thread can fill this slot. It polls again as soon
    // as the synchronous SPI operation finishes, with no external executor.
    poll_fn(|_| {
        let mut guard = slot.lock().unwrap();
        if matches!(*guard, Slot::Waiting(_)) {
            return Poll::Pending;
        }
        let Slot::Ready(reply) = std::mem::take(&mut *guard) else {
            return Poll::Ready(Err(wasmtime::Error::msg("missing SPI response")));
        };
        Poll::Ready(Ok(reply))
    })
    .await
}

fn imports(engine: &Engine) -> wasmtime::Result<Linker<State>> {
    let mut linker = Linker::<State>::new(engine);
    let mut root = linker.root();
    root.func_wrap_async("execute", |store, (sql, value)| {
        Box::new(async move {
            let Response::Executed(result) =
                exchange(store.data().slot.clone(), Request::Execute(sql, value)).await?
            else {
                return Err(wasmtime::Error::msg("expected execute response"));
            };
            Ok((result,))
        })
    })?;
    root.func_wrap_async("read", |store, (sql, value, many)| {
        Box::new(async move {
            let Response::Read(result) =
                exchange(store.data().slot.clone(), Request::Read(sql, value, many)).await?
            else {
                return Err(wasmtime::Error::msg("expected read response"));
            };
            Ok((result,))
        })
    })?;
    root.func_wrap_async("enter", |store, ()| {
        Box::new(async move {
            let Response::Entered(token) =
                exchange(store.data().slot.clone(), Request::Enter).await?
            else {
                return Err(wasmtime::Error::msg("expected scope token"));
            };
            Ok((token,))
        })
    })?;
    root.func_wrap_async("leave", |store, (token, ok)| {
        Box::new(async move {
            let Response::Left =
                exchange(store.data().slot.clone(), Request::Leave(token, ok)).await?
            else {
                return Err(wasmtime::Error::msg("expected scope completion"));
            };
            Ok(())
        })
    })?;
    Ok(linker)
}

fn failure(reason: impl std::fmt::Display) -> error::Error {
    Diagnostic::error(
        SqlState::EXTERNAL_ROUTINE_EXCEPTION,
        format!("Wasm language: {reason}"),
    )
    .into()
}

/// Compiled integer-only component shared by calls to a trusted test package.
/// Each invocation gets a fresh Store and cannot borrow another call's state.
pub struct LanguageComponent {
    component: Component,
    linker: Linker<State>,
}

impl LanguageComponent {
    pub fn compile(bytes: &[u8]) -> wasmtime::Result<Self> {
        let mut config = Config::new();
        config
            .async_support(true)
            .wasm_component_model(true)
            .consume_fuel(true);
        let engine = Engine::new(&config)?;
        let component = Component::from_binary(&engine, bytes)?;
        let mut linker = imports(&engine)?;
        linker.define_unknown_imports_as_traps(&component)?;
        Ok(Self { component, linker })
    }

    pub fn call(&self, host: &dyn Host, call: Call<'_>) -> error::Result<ScalarValue> {
        let def = call.definition;
        let ([ty], [name], [value]) = (def.args, def.names, call.arguments) else {
            return Err(sql_error::unsupported());
        };
        if name.is_empty()
            || ty.oid() != Oid::INT4
            || def.result.oid() != Oid::INT4
            || def.returns_set
            || !def.outputs.is_empty()
        {
            return Err(sql_error::unsupported());
        }
        let input = (
            call.oid.0,
            def.name.to_owned(),
            def.source.to_vec(),
            name.clone(),
            spi::integer(value)?,
        );
        let slot = Exchange::default();
        let state = State {
            slot: slot.clone(),
            limits: StoreLimitsBuilder::new()
                .memory_size(16 << 20)
                .memories(1)
                .instances(16)
                .tables(4)
                .table_elements(16384)
                .build(),
        };
        let mut store = Store::new(self.component.engine(), state);
        store.limiter(|s| &mut s.limits);
        store.set_fuel(50_000_000).map_err(failure)?;
        // Bound the interval between cancellation checks even in pure PL loops.
        store
            .fuel_async_yield_interval(Some(100_000))
            .map_err(failure)?;
        let task = async {
            let instance = self
                .linker
                .instantiate_async(&mut store, &self.component)
                .await?;
            let function =
                instance.get_typed_func::<Input, (Output,)>(&mut store, "call-handler")?;
            let (result,) = function.call_async(&mut store, input).await?;
            function.post_return_async(&mut store).await?;
            Ok(result)
        };
        let mut task = std::pin::pin!(task);
        let mut driver = Driver {
            host,
            name,
            slot,
            task: task.as_mut(),
            next: 0,
        };
        match driver.run(None)? {
            Exit::Done(Ok(value)) => Ok(value.map_or(ScalarValue::NULL, ScalarValue::integer)),
            Exit::Done(Err((code, message))) => Err(Diagnostic::error(
                SqlState::from_code(&code).unwrap_or(SqlState::INTERNAL_ERROR),
                message,
            )
            .into()),
            _ => Err(failure("unmatched scope exit")),
        }
    }
}

enum Exit {
    Done(Output),
    Leave(bool),
}
#[derive(Debug)]
struct Rollback;
impl std::fmt::Display for Rollback {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("guest rollback")
    }
}
impl std::error::Error for Rollback {}

struct Driver<'a> {
    host: &'a dyn Host,
    name: &'a str,
    slot: Exchange,
    task: Pin<&'a mut (dyn Future<Output = wasmtime::Result<Output>> + 'a)>,
    next: u32,
}

impl Driver<'_> {
    fn run(&mut self, scope: Option<u32>) -> error::Result<Exit> {
        let mut failed = false;
        loop {
            self.host.check()?;
            if let Poll::Ready(result) = self
                .task
                .as_mut()
                .poll(&mut Context::from_waker(Waker::noop()))
            {
                let output = result.map_err(|e| failure(format!("{e:#}")))?;
                if scope.is_some() || (failed && output.is_ok()) {
                    return Err(failure("incomplete SPI scope"));
                }
                return Ok(Exit::Done(output));
            }
            // The only suspension points are the imports above and the engine's
            // fuel interval. Neither waits on I/O or an external executor.
            let request = match std::mem::take(&mut *self.slot.lock().unwrap()) {
                Slot::Waiting(request) => request,
                Slot::Idle => continue,
                Slot::Ready(_) => return Err(failure("unconsumed SPI response")),
            };
            if failed && !matches!(request, Request::Leave(_, false)) {
                return Err(failure("expected rollback"));
            }
            let response = match request {
                Request::Enter => {
                    self.next = self
                        .next
                        .checked_add(1)
                        .ok_or_else(|| failure("scope limit"))?;
                    let token = self.next;
                    // Resume the same fiber *inside* the existing savepoint callback.
                    // Reply to leave only after rollback or release has completed.
                    let host = self.host;
                    host.nested(&mut || {
                        let result = host.subtransaction(&mut || {
                            *self.slot.lock().unwrap() = Slot::Ready(Response::Entered(token));
                            match self.run(Some(token))? {
                                Exit::Leave(true) => Ok(()),
                                Exit::Leave(false) => Err(Rollback.into()),
                                _ => Err(failure("missing leave")),
                            }
                        });
                        match result {
                            Err(e) if e.is::<Rollback>() => Ok(()),
                            other => other,
                        }
                    })?;
                    Response::Left
                }
                Request::Leave(token, ok) => {
                    if scope != Some(token) {
                        return Err(failure("invalid scope token"));
                    }
                    return Ok(Exit::Leave(ok));
                }
                request => {
                    let reply = spi::execute(self.host, self.name, request)?;
                    failed = matches!(reply, Response::Executed(Err(_)) | Response::Read(Err(_)));
                    reply
                }
            };
            *self.slot.lock().unwrap() = Slot::Ready(response);
        }
    }
}
