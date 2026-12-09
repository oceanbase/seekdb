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
mod shutdown;

use std::env;
use std::io;
use std::net::{Shutdown, SocketAddr, TcpListener, TcpStream};
use std::path::Path;
use std::sync::Arc;
use std::thread::{self, JoinHandle};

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
    let verifier: Arc<[u8]> = password_verifier(password.as_bytes()).into();
    drop(password);

    shutdown::install()?;
    let instance = Arc::new(
        Instance::open(Path::new(directory))
            .map_err(|error| io::Error::other(format!("open instance: {error:?}")))?,
    );
    let listener = TcpListener::bind(address)?;
    listener.set_nonblocking(true)?;
    let maintenance = maintenance::Worker::start(Arc::clone(&instance))?;
    eprintln!("listening on {}", listener.local_addr()?);
    let mut connections = Connections(Vec::new());
    let result = connections.accept(&listener, &instance, &verifier);
    drop(listener);
    let admission = instance.engine().close_admission();
    drop(connections);
    drop(maintenance);
    result?;
    admission
        .map_err(|error| io::Error::other(format!("close transaction admission: {error:?}")))?;
    let drained = instance
        .engine()
        .transactions_drained()
        .map_err(|error| io::Error::other(format!("drain transactions: {error:?}")))?;
    if !drained {
        return Err(io::Error::other("transaction engine did not drain"));
    }
    Ok(())
}

fn usage() -> io::Error {
    io::Error::other(
        "usage: seekdb DATA_DIRECTORY LISTEN_ADDRESS\n       seekdb replica <seed|catch-up|switchover> STOPPED_PRIMARY_DIR STANDBY_DIR",
    )
}

struct WorkerConnection {
    socket: TcpStream,
    worker: JoinHandle<()>,
}

struct Connections(Vec<WorkerConnection>);

impl Connections {
    fn accept(
        &mut self,
        listener: &TcpListener,
        instance: &Arc<Instance>,
        verifier: &Arc<[u8]>,
    ) -> io::Result<()> {
        let mut next_id = 1_u32;
        while !shutdown::requested() {
            for connection in self.0.extract_if(.., |item| item.worker.is_finished()) {
                let _ = connection.worker.join();
            }
            shutdown::wait_for_listener(listener)?;
            if shutdown::requested() {
                break;
            }
            let (stream, _) = match listener.accept() {
                Ok(connection) => connection,
                Err(error)
                    if matches!(
                        error.kind(),
                        io::ErrorKind::WouldBlock | io::ErrorKind::Interrupted
                    ) =>
                {
                    continue
                }
                Err(error) => return Err(error),
            };
            if self.0.len() < MAX_CONNECTIONS {
                if let Err(error) =
                    self.spawn(stream, Arc::clone(instance), Arc::clone(verifier), next_id)
                {
                    eprintln!("start connection {next_id}: {error}");
                }
                next_id = next_id.wrapping_add(1).max(1);
            }
        }
        Ok(())
    }

    fn spawn(
        &mut self,
        mut stream: TcpStream,
        instance: Arc<Instance>,
        verifier: Arc<[u8]>,
        id: u32,
    ) -> io::Result<()> {
        stream.set_nonblocking(false)?;
        let socket = stream.try_clone()?;
        let worker = thread::Builder::new().spawn(move || {
            let result = connection::serve(&mut stream, &instance, id, &verifier);
            // The cancellation descriptor can still be open until the accept loop reaps it.
            let _ = stream.shutdown(Shutdown::Both);
            if let Err(error) = result {
                if !shutdown::requested() {
                    eprintln!("connection {id}: {error}");
                }
            }
        })?;
        self.0.push(WorkerConnection { socket, worker });
        Ok(())
    }
}

impl Drop for Connections {
    fn drop(&mut self) {
        for connection in &self.0 {
            let _ = connection.socket.shutdown(Shutdown::Both);
        }
        for connection in self.0.drain(..) {
            let _ = connection.worker.join();
        }
    }
}
