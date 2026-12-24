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

//! Isolate the engine cost of a fresh Store and async instantiation.
//! No export is invoked. Imports are traps, so there is no SQL or SPI cost.
use std::{
    future::Future,
    task::{Context, Poll, Waker},
    time::Instant,
};
use wasmtime::{
    Config, Engine, Store,
    component::{Component, Linker},
};

fn main() -> wasmtime::Result<()> {
    let mut config = Config::new();
    config
        .async_support(true)
        .wasm_component_model(true)
        .consume_fuel(true);
    let engine = Engine::new(&config)?;
    let bytes = std::fs::read(std::env::args_os().nth(1).unwrap())?;
    let now = Instant::now();
    let component = Component::from_binary(&engine, &bytes)?;
    println!("compile {:?}", now.elapsed());
    let mut linker = Linker::new(&engine);
    linker.define_unknown_imports_as_traps(&component)?;
    let pre = linker.instantiate_pre(&component)?;
    let mut samples = Vec::new();
    for _ in 0..1001 {
        let start = Instant::now();
        let mut store = Store::new(&engine, ());
        store.set_fuel(500_000_000)?;
        store.fuel_async_yield_interval(Some(100_000))?;
        let created = Instant::now();
        let mut task = std::pin::pin!(pre.instantiate_async(&mut store));
        loop {
            if let Poll::Ready(result) = task.as_mut().poll(&mut Context::from_waker(Waker::noop()))
            {
                result?;
                break;
            }
        }
        samples.push((created - start, created.elapsed()));
    }
    samples.remove(0);
    samples.sort_by_key(|s| s.0);
    println!("Store median {:?}", samples[500].0);
    samples.sort_by_key(|s| s.1);
    println!("Instance median {:?}", samples[500].1);
    Ok(())
}
