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

//! Component code stays in this library. Handles are scoped to a server
//! runtime. Release registry locks before compiling or calling guest code.
use extension_api::{Remote, WASM, package};
use std::{
    collections::BTreeMap,
    io,
    sync::{
        Arc, Mutex,
        atomic::{AtomicU64, Ordering},
    },
};
use wasm_runtime::{Execution, Output, Runtime};

#[derive(Default)]
struct Owner {
    runtime: Runtime,
    calls: Mutex<BTreeMap<u64, Arc<Mutex<Execution>>>>,
}
static OWNERS: Mutex<BTreeMap<u64, Arc<Owner>>> = Mutex::new(BTreeMap::new());
static NEXT: AtomicU64 = AtomicU64::new(1);
fn id() -> io::Result<u64> {
    NEXT.try_update(Ordering::Relaxed, Ordering::Relaxed, |v| v.checked_add(1))
        .map_err(|_| invalid())
}
fn invalid() -> io::Error {
    io::Error::other("invalid or expired Wasm handle or request")
}
fn word(data: &mut &[u8]) -> io::Result<u64> {
    let (bytes, rest) = data.split_first_chunk::<8>().ok_or_else(invalid)?;
    *data = rest;
    Ok(u64::from_be_bytes(*bytes))
}

fn invoke_component(op: u32, mut data: &[u8], _: &mut [u8], _: &mut Remote<'_>) -> io::Result<u64> {
    if op == 1 {
        let n = id()?;
        OWNERS.lock().unwrap().insert(n, Default::default());
        return Ok(n);
    }
    let key = word(&mut data)?;
    if op == 2 {
        OWNERS.lock().unwrap().remove(&key).ok_or_else(invalid)?;
        return Ok(0);
    }
    let owner = OWNERS
        .lock()
        .unwrap()
        .get(&key)
        .cloned()
        .ok_or_else(invalid)?;
    match op {
        3 => {
            let arity = word(&mut data)? as usize;
            let boolean = word(&mut data)? == 1;
            let len = word(&mut data)? as usize;
            let (name, bytes) = data.split_at_checked(len).ok_or_else(invalid)?;
            if arity > 4096 || bytes.len() > 8 << 20 {
                return Err(invalid());
            }
            let execution = owner
                .runtime
                .bind(
                    bytes,
                    std::str::from_utf8(name).map_err(io::Error::other)?,
                    arity,
                    boolean,
                )
                .map_err(|e| io::Error::other(e.to_string()))?;
            let n = id()?;
            let mut calls = owner.calls.lock().unwrap();
            if calls.len() >= 256 {
                return Err(io::Error::other("too many Wasm executions"));
            }
            calls.insert(n, Arc::new(Mutex::new(execution)));
            Ok(n)
        }
        4 => {
            let handle = word(&mut data)?;
            if !data.len().is_multiple_of(8) {
                return Err(invalid());
            }
            let execution = owner
                .calls
                .lock()
                .unwrap()
                .get(&handle)
                .cloned()
                .ok_or_else(invalid)?;
            let args = data
                .chunks_exact(8)
                .map(|b| Some(f64::from_be_bytes(b.try_into().unwrap())));
            match execution
                .lock()
                .unwrap()
                .invoke(args)
                .map_err(|e| io::Error::other(e.to_string()))?
            {
                Output::Double(x) => Ok(x.to_bits()),
                Output::Boolean(b) => Ok(b.into()),
            }
        }
        5 => {
            owner
                .calls
                .lock()
                .unwrap()
                .remove(&word(&mut data)?)
                .ok_or_else(invalid)?;
            Ok(0)
        }
        _ => Err(invalid()),
    }
}
package!(WASM, invoke_component);
