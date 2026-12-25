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

//! Drive a suspended component on the caller's thread. Only owned bytes are
//! shared with the Store. Plans and callback borrows stay on the Session stack.
use super::*;
use crate::budget::Limits;
use serde::{Serialize, de::DeserializeOwned};
use std::{
    collections::HashMap,
    future::{Future, poll_fn},
    pin::Pin,
    sync::{Arc, Mutex},
    task::{Context, Poll, Waker},
};

#[derive(Default)]
pub(super) enum Slot {
    #[default]
    Idle,
    Waiting(Vec<u8>),
    Ready(Vec<u8>),
}
type Exchange = Arc<Mutex<Slot>>;
pub(super) struct State {
    pub slot: Exchange,
    pub limits: Limits,
}
impl State {
    pub fn new(limits: Limits) -> Self {
        Self {
            slot: Exchange::default(),
            limits,
        }
    }
}
impl abi::LanguageImports for State {
    async fn spi_v3(&mut self, request: Vec<u8>) -> wasmtime::Result<Vec<u8>> {
        *self.slot.lock().unwrap() = Slot::Waiting(request);
        poll_fn(|_| {
            let mut guard = self.slot.lock().unwrap();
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
}

#[derive(Default)]
pub(super) struct Access<'a> {
    pub budget: Option<crate::CallBudget>,
    pub host: Option<&'a dyn Host>,
    pub catalog: Option<&'a dyn TypeCatalog>,
    pub types: Option<&'a dyn Types>,
    pub notice: Option<&'a mut dyn FnMut(Diagnostic)>,
    pub setting: Option<&'a dyn Fn(&str) -> Option<Setting>>,
    pub receiver: Option<&'a mut dyn RowReceiver>,
}
impl<'a> Access<'a> {
    pub fn session(budget: crate::CallBudget, host: &'a dyn Host, types: &'a dyn Types) -> Self {
        Self {
            budget: Some(budget),
            host: Some(host),
            catalog: Some(types),
            types: Some(types),
            ..Default::default()
        }
    }
    pub fn host(&self) -> Result<&'a dyn Host> {
        self.host.ok_or_else(sql_error::unsupported)
    }
}

pub(super) struct Driver<'a, 't> {
    pub access: Access<'a>,
    pub plans: HashMap<u32, Box<dyn Plan + 'a>>,
    pub next: u32,
    slot: Exchange,
    task: Pin<&'t mut (dyn Future<Output = wasmtime::Result<Vec<u8>>> + 't)>,
    binding_error: Option<error::Error>,
}

#[derive(Debug)]
struct Rollback;
impl std::fmt::Display for Rollback {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("guest rollback")
    }
}
impl std::error::Error for Rollback {}

enum Stop {
    Return(Vec<u8>),
    Leave(u32, bool),
    Nested,
    Answer(Vec<u8>),
}

pub(super) fn done<T: Serialize>(value: T) -> Result<Vec<u8>> {
    encode(&Packet::Done(Ok(value)))
}

impl<'a, 't> Driver<'a, 't> {
    pub fn execute(
        access: Access<'a>,
        slot: Exchange,
        task: Pin<&'t mut (dyn Future<Output = wasmtime::Result<Vec<u8>>> + 't)>,
    ) -> Result<Vec<u8>> {
        let mut driver = Self {
            access,
            slot,
            task,
            plans: HashMap::new(),
            next: 0,
            binding_error: None,
        };
        match driver.run()? {
            Stop::Return(bytes) if driver.plans.is_empty() => Ok(bytes),
            _ => Err(failure("incomplete invocation")),
        }
    }
    pub fn token(&mut self) -> Result<u32> {
        self.next = self
            .next
            .checked_add(1)
            .ok_or_else(|| failure("resource limit"))?;
        Ok(self.next)
    }
    fn send(&self, bytes: Vec<u8>) {
        *self.slot.lock().unwrap() = Slot::Ready(bytes)
    }
    pub fn callback<T: DeserializeOwned>(&mut self, call: Callback) -> Result<T> {
        if self.binding_error.is_some() {
            return Err(failure("binding callback already failed"));
        }
        self.send(encode(&Packet::<()>::Ask(call))?);
        let Stop::Answer(bytes) = self.run()? else {
            return Err(failure("expected callback response"));
        };
        decode::<Outcome<T>>(&bytes)?.map_err(|e| e.error())
    }
    // Parameter lookups return Option. Preserve a callback failure until
    // dispatch returns so a timeout cannot become an unresolved SQL name.
    pub fn binding_failed(&mut self, error: error::Error) {
        self.binding_error.get_or_insert(error);
    }
    fn scope(&mut self) -> Result<()> {
        let token = self.token()?;
        let host = self.access.host()?;
        host.nested(&mut || {
            let result = host.subtransaction(&mut || {
                self.send(done(token)?);
                match self.run()? {
                    Stop::Leave(id, true) if id == token => Ok(()),
                    Stop::Leave(id, false) if id == token => Err(Rollback.into()),
                    _ => Err(failure("invalid savepoint exit")),
                }
            });
            match result {
                Err(e) if e.is::<Rollback>() => Ok(()),
                other => other,
            }
        })
    }
    fn run(&mut self) -> Result<Stop> {
        let mut failed = false;
        loop {
            if let Some(host) = self.access.host {
                host.check()?
            }
            if let Poll::Ready(result) = self
                .task
                .as_mut()
                .poll(&mut Context::from_waker(Waker::noop()))
            {
                let bytes = result.map_err(|e| failure(format!("{e:#}")))?;
                if failed
                    && decode::<std::result::Result<serde::de::IgnoredAny, serde::de::IgnoredAny>>(
                        &bytes,
                    )?
                    .is_ok()
                {
                    return Err(failure("ignored statement error"));
                }
                return Ok(Stop::Return(bytes));
            }
            // The only Pending states are an import and an epoch yield.
            let request = match std::mem::take(&mut *self.slot.lock().unwrap()) {
                Slot::Waiting(bytes) => decode::<Request>(&bytes)?,
                Slot::Idle => continue,
                Slot::Ready(_) => return Err(failure("unconsumed response")),
            };
            if failed
                && !matches!(
                    request,
                    Request::Leave(_, false)
                        | Request::Release(_)
                        | Request::Context
                        | Request::Location(..)
                        | Request::Answer(_)
                        | Request::FinishNested
                        | Request::Close(..)
                )
            {
                return Err(failure("expected rollback"));
            }
            let statement = matches!(
                request,
                Request::Execute(..)
                    | Request::Read(..)
                    | Request::Evaluate(..)
                    | Request::Stream(..)
                    | Request::Forward(..)
            );
            let result = match request {
                Request::Answer(bytes) => return Ok(Stop::Answer(bytes)),
                Request::FinishNested => return Ok(Stop::Nested),
                Request::Leave(id, ok) => return Ok(Stop::Leave(id, ok)),
                Request::Enter => {
                    self.scope()?;
                    done(())
                }
                Request::Nested => {
                    self.access.host()?.nested(&mut || {
                        self.send(done(())?);
                        if !matches!(self.run()?, Stop::Nested) {
                            return Err(failure("invalid nested exit"));
                        }
                        Ok(())
                    })?;
                    done(())
                }
                request => self.dispatch(request),
            };
            if let Some(error) = self.binding_error.take() {
                return Err(error);
            }
            match result {
                Ok(bytes) => self.send(bytes),
                Err(e) => {
                    let d = if let Some(host) = self.access.host {
                        host.diagnostic(e)?
                    } else if let Some(d) = Diagnostic::from_error(&e) {
                        d.clone()
                    } else {
                        return Err(e);
                    };
                    if matches!(
                        d.state,
                        SqlState::QUERY_CANCELED
                            | SqlState::EXTERNAL_ROUTINE_EXCEPTION
                            | SqlState::INTERNAL_ERROR
                            | SqlState::OUT_OF_MEMORY
                            | SqlState::PROGRAM_LIMIT_EXCEEDED
                            | SqlState::STATEMENT_TOO_COMPLEX
                    ) {
                        return Err(d.into());
                    }
                    failed |= statement;
                    self.send(encode(&Packet::<()>::Done(Err(Box::new(Failure(
                        d, None,
                    )))))?);
                }
            }
        }
    }
}
