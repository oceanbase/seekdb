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

#[path = "guest/graph.rs"]
mod graph;
use graph::{Graph, Workspace};
use std::{
    fs,
    sync::{Arc, Barrier},
    time::Instant,
};
use wasmtime::{
    Config, Engine, Store,
    component::{Component, Linker},
};
mod resident {
    wasmtime::component::bindgen!({path:"guest/search.wit",world:"plugin"});
}
mod shared {
    wasmtime::component::bindgen!({path:"guest/search.wit",world:"shared"});
}

struct State {
    graph: Arc<Graph>,
    workspace: Workspace,
    query: Vec<f32>,
    calls: usize,
}
fn rss() -> usize {
    let status = fs::read_to_string("/proc/self/status").unwrap();
    status
        .lines()
        .find(|s| s.starts_with("VmRSS:"))
        .unwrap()
        .split_whitespace()
        .nth(1)
        .unwrap()
        .parse::<usize>()
        .unwrap()
        / 1024
}

fn main() -> wasmtime::Result<()> {
    let args: Vec<_> = std::env::args().collect();
    assert_eq!(
        args.len(),
        3,
        "usage: parallel native|resident|shared workers"
    );
    let mode = args[1].as_str();
    let workers: usize = args[2].parse()?;
    assert!((1..=64).contains(&workers), "invalid worker count");
    let queries: Vec<f32> = fs::read("query.bin")?
        .chunks_exact(4)
        .map(|x| f32::from_le_bytes(x.try_into().unwrap()))
        .collect();
    let expected: Vec<Vec<u32>> = fs::read_to_string("native.txt")?
        .lines()
        .take(256)
        .map(|s| {
            let mut ids: Vec<u32> = s
                .split_whitespace()
                .skip(1)
                .map(|x| x.parse().unwrap())
                .collect();
            ids.sort_unstable();
            ids
        })
        .collect();
    assert_eq!(expected.len(), 256);
    assert_eq!(queries.len(), 256 * 768);
    let engine = Engine::new(Config::new().wasm_component_model(true).consume_fuel(true))?;
    let bytes = fs::read("hnsw_data.bin")?;
    type Runner = Box<dyn FnMut(&[f32]) -> (Vec<u32>, usize) + Send>;
    let mut runners: Vec<Runner> = Vec::new();
    match mode {
        "resident" => {
            let component = Component::from_file(&engine, "../resident.wasm")?;
            let mut linker = Linker::new(&engine);
            linker.define_unknown_imports_as_traps(&component)?;
            for _ in 0..workers {
                let mut ctx = Store::new(&engine, ());
                ctx.set_fuel(u64::MAX)?;
                let plugin = resident::Plugin::instantiate(&mut ctx, &component, &linker)?;
                plugin.call_load(&mut ctx, &bytes)?;
                runners.push(Box::new(move |q| {
                    (plugin.call_search(&mut ctx, q).unwrap(), 0)
                }));
            }
        }
        "shared" | "native" => {
            let graph = Arc::new(Graph::load(&bytes));
            let component = Component::from_file(&engine, "../shared.wasm")?;
            let mut linker = Linker::<State>::new(&engine);
            linker
                .root()
                .func_wrap("expand", |mut ctx, (node, layer): (u32, u32)| {
                    let state = ctx.data_mut();
                    state.calls += 1;
                    Ok((state
                        .graph
                        .expand(&mut state.workspace, &state.query, node, layer),))
                })?;
            linker.define_unknown_imports_as_traps(&component)?;
            for _ in 0..workers {
                let graph = graph.clone();
                let mut workspace = graph.workspace();
                if mode == "native" {
                    runners.push(Box::new(move |q| (graph.search(&mut workspace, q), 0)));
                    continue;
                }
                let mut ctx = Store::new(
                    &engine,
                    State {
                        graph,
                        workspace,
                        query: vec![0.; 768],
                        calls: 0,
                    },
                );
                ctx.set_fuel(u64::MAX)?;
                let plugin = shared::Shared::instantiate(&mut ctx, &component, &linker)?;
                runners.push(Box::new(move |q| {
                    let state = ctx.data_mut();
                    state.query.copy_from_slice(q);
                    state.calls = 0;
                    let (entry, distance, levels) = state.graph.begin(&mut state.workspace, q);
                    let ids = plugin
                        .call_traverse(&mut ctx, entry, distance, levels)
                        .unwrap();
                    (ids, ctx.data().calls)
                }));
            }
        }
        _ => panic!("unknown mode"),
    }
    drop(bytes);
    // Keep all stores alive across the RSS sample and the two timing boundaries.
    let barrier = Barrier::new(workers + 1);
    let mut samples = Vec::new();
    let mut calls = 0;
    let elapsed = std::thread::scope(|scope| {
        let mut handles = Vec::new();
        for (worker, mut search) in runners.into_iter().enumerate() {
            let (barrier, queries, expected) = (&barrier, &queries, &expected);
            handles.push(scope.spawn(move || {
                let mut times = Vec::with_capacity(1280);
                let mut callbacks = 0;
                let mut mismatches = 0;
                for round in 0..6 {
                    if round == 1 {
                        barrier.wait();
                        barrier.wait();
                    }
                    for j in 0..256 {
                        let i = (j + worker * 37) % 256;
                        let query = &queries[i * 768..][..768];
                        let start = Instant::now();
                        let (mut ids, count) = search(query);
                        if round > 0 {
                            times.push(start.elapsed().as_nanos());
                            callbacks += count;
                        }
                        ids.sort_unstable();
                        mismatches += usize::from(ids != expected[i]);
                    }
                }
                barrier.wait();
                barrier.wait();
                (times, callbacks, mismatches)
            }));
        }
        barrier.wait();
        let memory = rss();
        let start = Instant::now();
        barrier.wait();
        barrier.wait();
        let elapsed = start.elapsed();
        barrier.wait();
        for handle in handles {
            let (times, count, mismatches) = handle.join().unwrap();
            assert_eq!(mismatches, 0);
            samples.extend(times);
            calls += count;
        }
        print!("{mode},{workers},{memory},");
        elapsed
    });
    samples.sort_unstable();
    let n = samples.len();
    println!(
        "{:.1},{:.1},{:.1},{:.1}",
        n as f64 / elapsed.as_secs_f64(),
        samples[n / 2] as f64 / 1000.,
        samples[n * 99 / 100] as f64 / 1000.,
        calls as f64 / n as f64
    );
    Ok(())
}
