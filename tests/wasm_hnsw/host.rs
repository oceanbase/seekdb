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
use std::{fs, time::Instant};
use wasmtime::{
    Config, Engine, Store,
    component::{Component, Linker},
};
wasmtime::component::bindgen!({path:"guest/search.wit",world:"plugin"});
const NQ: usize = 256;
type Sample = (u64, Vec<u32>);
fn run(queries: &[f32], mut search: impl FnMut(&[f32]) -> Vec<u32>) -> Vec<Sample> {
    let mut out = Vec::new();
    for round in 0..6 {
        for q in queries.chunks_exact(768) {
            let start = Instant::now();
            let ids = search(q);
            let ns = start.elapsed().as_nanos() as u64;
            assert_eq!(ids.len(), 10);
            if round > 0 {
                out.push((ns, ids));
            }
        }
    }
    out
}
fn report(name: &str, samples: &[Sample], truth: &[Vec<u32>], reference: &[Sample]) {
    assert_eq!(samples.len(), 5 * NQ);
    let mut times: Vec<_> = samples.iter().map(|s| s.0).collect();
    times.sort_unstable();
    let mean = times.iter().sum::<u64>() as f64 / times.len() as f64;
    let overlap = |a: &[u32], b: &[u32]| a.iter().filter(|v| b.contains(v)).count();
    let correct: usize = truth
        .iter()
        .zip(samples)
        .map(|(t, s)| overlap(t, &s.1))
        .sum();
    let same: usize = samples
        .iter()
        .zip(reference)
        .map(|(s, r)| overlap(&s.1, &r.1))
        .sum();
    println!(
        "{name} mean_us={:.2} p50_us={:.2} p99_us={:.2} qps={:.1} recall10={:.4} vsag_overlap={:.4}",
        mean / 1000.,
        times[times.len() / 2] as f64 / 1000.,
        times[times.len() * 99 / 100] as f64 / 1000.,
        1e9 / mean,
        correct as f64 / (truth.len() * 10) as f64,
        same as f64 / (samples.len() * 10) as f64
    );
    let mut raw = String::new();
    for (ns, ids) in samples {
        raw.push_str(&format!("{ns} {ids:?}\n"));
    }
    fs::write(format!("{name}.log"), raw).unwrap();
}
fn main() -> wasmtime::Result<()> {
    let engine = Engine::new(Config::new().wasm_component_model(true).consume_fuel(true))?;
    let start = Instant::now();
    let component = Component::from_file(&engine, std::env::args().nth(1).unwrap())?;
    let mut linker = Linker::new(&engine);
    linker.define_unknown_imports_as_traps(&component)?;
    let mut ctx = Store::new(&engine, ());
    ctx.set_fuel(u64::MAX)?;
    let plugin = Plugin::instantiate(&mut ctx, &component, &linker)?;
    println!(
        "compile_instance_ms={:.2}",
        start.elapsed().as_secs_f64() * 1000.
    );
    let index = fs::read("hnsw_data.bin")?;
    let queries: Vec<_> = fs::read("query.bin")?
        .chunks_exact(4)
        .map(|v| f32::from_le_bytes(v.try_into().unwrap()))
        .collect();
    assert_eq!(queries.len(), NQ * 768);
    let vsag: Vec<Sample> = fs::read_to_string("native.txt")?
        .lines()
        .map(|line| {
            let mut fields = line.split_whitespace();
            (
                fields.next().unwrap().parse().unwrap(),
                fields.map(|s| s.parse().unwrap()).collect(),
            )
        })
        .collect();
    let graph = graph::Graph::load(&index);
    let start = Instant::now();
    plugin.call_load(&mut ctx, &index)?;
    println!(
        "wasm_import_ms={:.2}",
        start.elapsed().as_secs_f64() * 1000.
    );
    drop(index);
    let mut state = graph.workspace();
    let native = run(&queries, |q| graph.search(&mut state, q));
    let wasm = run(&queries, |q| plugin.call_search(&mut ctx, q).unwrap());
    assert!(native.iter().zip(&wasm).all(|(a, b)| a.1 == b.1));
    let truth: Vec<_> = queries
        .chunks_exact(768)
        .take(64)
        .map(|q| graph.exact(q))
        .collect();
    report("vsag", &vsag, &truth, &vsag);
    report("rust", &native, &truth, &vsag);
    report("wasm", &wasm, &truth, &vsag);
    Ok(())
}
