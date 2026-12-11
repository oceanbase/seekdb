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

mod instance;
mod postgres;
mod storage_maintenance;
mod rows;
mod session;
mod system_view;
mod shutdown;

use std::env;
use std::io;
use std::net::{Shutdown, TcpListener, TcpStream};
use std::path::Path;
use std::sync::Arc;
use std::thread::{self, JoinHandle};

use variables::{instance::{Config, Values}, Key};
use native_catalog::Catalog;
use instance::{Instance, open_metadata};
use storage_engine::Standby;

const MAX_CONNECTIONS: usize = 128;

fn main() -> io::Result<()> {
    let args: Vec<_> = env::args_os().skip(1).collect();
    if let [command, action, primary, standby] = args.as_slice() {
        if command == "replica" {
            let primary = Path::new(primary);
            let standby = Path::new(standby);
            return match action.to_str() {
                Some("seed") => Instance::open_existing(primary)
                    .and_then(|instance| instance.capture_baseline()?.seed(standby, tablet_storage::TableLayout::default(), open_metadata)),
                Some("catch-up") => Standby::open(standby, tablet_storage::TableLayout::default(), open_metadata)
                    .and_then(|mut receiver| receiver.catch_up_from(primary))
                    .map(|_| ()),
                Some("switchover") => Standby::open(standby, tablet_storage::TableLayout::default(), open_metadata)
                    .and_then(|receiver| receiver.switchover(primary))
                    .map(|_| ()),
                _ => return Err(usage()),
            }
            .map_err(|error| io::Error::other(format!("replica {action:?}: {error:?}")));
        }
    }
    let (install, options) = match args.split_first() {
        Some((command, options)) if command == "init" => (true, options),
        _ => (false, args.as_slice()),
    };
    let values = parse_options(options)?;
    let configuration = Path::new(variables::instance::PATH);
    let config_error = |error| io::Error::other(format!("{}: {error}", configuration.display()));
    if install {
        return Config::install(configuration, values).map_err(config_error);
    }
    let config = Arc::new(Config::open(configuration, values).map_err(config_error)?);
    let address = config.snapshot().effective.socket_address();
    let password = match env::var("SEEKDB_ROOT_PASSWORD") {
        Ok(value) => Some(value).filter(|value| !value.is_empty()),
        Err(env::VarError::NotPresent) => None,
        Err(error) => return Err(io::Error::new(io::ErrorKind::InvalidInput, error)),
    };
    if password.is_none() && !address.ip().is_loopback() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "set SEEKDB_ROOT_PASSWORD to listen on a non-loopback address",
        ));
    }
    shutdown::install()?;
    let instance = Arc::new(
        Instance::open(Path::new("."))
            .map_err(|error| io::Error::other(format!("open instance: {error:?}")))?,
    );
    Catalog::new(&instance)
        .validate_storage_references()
        .map_err(|error| io::Error::other(format!("open SQL catalog: {error:?}")))?;
    let authentication = postgres::authentication(password.as_deref(), Arc::clone(&instance));
    drop(password);
    let listener = TcpListener::bind(address)?;
    listener.set_nonblocking(true)?;
    let maintenance = storage_maintenance::StorageMaintenanceWorker::start(Arc::clone(&instance), Arc::clone(&config))?;
    eprintln!("listening on {}", listener.local_addr()?);
    let mut connections = Connections(Vec::new());
    let result = connections.accept(&listener, &instance, &config, &authentication);
    drop(listener);
    let admission = instance.transaction_engine().close_admission();
    drop(connections);
    drop(maintenance);
    result?;
    admission
        .map_err(|error| io::Error::other(format!("close transaction admission: {error:?}")))?;
    let drained = instance
        .transaction_engine()
        .transactions_drained()
        .map_err(|error| io::Error::other(format!("drain transactions: {error:?}")))?;
    if !drained {
        return Err(io::Error::other("transaction engine did not drain"));
    }
    Ok(())
}

fn parse_options(args: &[std::ffi::OsString]) -> io::Result<Values> {
    let mut values = Values::new();
    let mut args = args.iter();
    while let Some(argument) = args.next() {
        let option = argument.to_str().and_then(|text| text.strip_prefix("--")).ok_or_else(usage)?;
        let (name, value) = match option.split_once('=') {
            Some(pair) => pair,
            None => (option, args.next().and_then(|value| value.to_str()).ok_or_else(usage)?),
        };
        let key = Key::named(name.replace('-', "_").as_bytes()).ok_or_else(usage)?;
        if values.insert(key, value.to_owned()).is_some() {
            return Err(io::Error::other(format!("duplicate option --{name}")));
        }
    }
    Ok(values)
}

fn usage() -> io::Error {
    io::Error::other(
        "usage: seekdb [--pg-port PORT] [--listen-address IP]\n       seekdb init [--pg-port PORT] [--listen-address IP]\n       seekdb replica <seed|catch-up|switchover> STOPPED_PRIMARY_DIR STANDBY_DIR",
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
        config: &Arc<Config>,
        authentication: &Arc<postgres::Authentication>,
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
                if let Err(error) = self.spawn(
                    stream,
                    Arc::clone(instance),
                    Arc::clone(config),
                    Arc::clone(authentication),
                    next_id,
                ) {
                    eprintln!("start connection {next_id}: {error}");
                }
                next_id = next_id.wrapping_add(1).max(1);
            }
        }
        Ok(())
    }

    fn spawn(
        &mut self,
        stream: TcpStream,
        instance: Arc<Instance>,
        config: Arc<Config>,
        authentication: Arc<postgres::Authentication>,
        id: u32,
    ) -> io::Result<()> {
        let socket = stream.try_clone()?;
        let worker = thread::Builder::new().name("seekdb-client".into()).spawn(move || {
            let result = postgres::serve(&stream, instance, config, id, authentication);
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
