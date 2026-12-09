// Copyright (c) 2025 OceanBase.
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

mod connection;
mod maintenance;
mod rows;
mod session;

use std::env;
use std::io;
use std::net::{SocketAddr, TcpListener};
use std::path::Path;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;

use engine_runtime::{Instance, Standby};
use mysql_wire::native_password::password_verifier;

const MAX_CONNECTIONS: usize = 128;

fn main() -> io::Result<()> {
    let args: Vec<_> = env::args_os().skip(1).collect();
    if let [command, action, primary, standby] = args.as_slice() {
        if command == "replica" {
            let primary = Path::new(primary);
            let standby = Path::new(standby);
            return match action.to_str() {
                Some("seed") => Instance::open_existing(primary)
                    .and_then(|instance| instance.capture_baseline()?.seed(standby)),
                Some("catch-up") => Standby::open(standby)
                    .and_then(|mut receiver| receiver.catch_up_from(primary))
                    .map(|_| ()),
                Some("switchover") => Standby::open(standby)
                    .and_then(|receiver| receiver.switchover(primary))
                    .map(|_| ()),
                _ => return Err(usage()),
            }
            .map_err(|error| io::Error::other(format!("replica {action:?}: {error:?}")));
        }
    }
    let [directory, address] = args.as_slice() else {
        return Err(usage());
    };
    let address: SocketAddr = address
        .to_str()
        .and_then(|value| value.parse().ok())
        .ok_or_else(|| io::Error::other("invalid listen address"))?;
    let password = env::var("SEEKDB_ROOT_PASSWORD")
        .ok()
        .filter(|value| !value.is_empty())
        .ok_or_else(|| io::Error::other("set SEEKDB_ROOT_PASSWORD to a nonempty password"))?;
    let verifier = Arc::new(password_verifier(password.as_bytes()));
    drop(password);

    let instance = Arc::new(
        Instance::open(Path::new(directory))
            .map_err(|error| io::Error::other(format!("open instance: {error:?}")))?,
    );
    let listener = TcpListener::bind(address)?;
    let _maintenance = maintenance::Worker::start(Arc::clone(&instance))?;
    eprintln!("listening on {}", listener.local_addr()?);
    let connections = Arc::new(AtomicUsize::new(0));
    for (id, incoming) in (1_u32..).zip(listener.incoming()) {
        let stream = incoming?;
        let Some(slot) = Slot::acquire(&connections) else {
            continue;
        };
        let instance = Arc::clone(&instance);
        let verifier = Arc::clone(&verifier);
        if let Err(error) = std::thread::Builder::new().spawn(move || {
            let _slot = slot;
            if let Err(error) = connection::serve(stream, &instance, id, &verifier) {
                eprintln!("connection {id}: {error}");
            }
        }) {
            eprintln!("start connection {id}: {error}");
        }
    }
    Ok(())
}

fn usage() -> io::Error {
    io::Error::other(
        "usage: seekdb DATA_DIRECTORY LISTEN_ADDRESS\n       seekdb replica <seed|catch-up|switchover> STOPPED_PRIMARY_DIR STANDBY_DIR",
    )
}

struct Slot(Arc<AtomicUsize>);

impl Slot {
    fn acquire(connections: &Arc<AtomicUsize>) -> Option<Self> {
        connections
            .try_update(Ordering::Relaxed, Ordering::Relaxed, |count| {
                (count < MAX_CONNECTIONS).then_some(count + 1)
            })
            .ok()?;
        Some(Self(Arc::clone(connections)))
    }
}

impl Drop for Slot {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::Relaxed);
    }
}
