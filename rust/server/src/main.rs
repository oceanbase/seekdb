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
mod shutdown;

use std::env;
use std::io;
use std::net::{Shutdown, TcpListener, TcpStream};
use std::path::Path;
use std::sync::Arc;
use std::thread::{self, JoinHandle};

use variables::{instance::{Config, Values}, Key};
use native_catalog::Catalog;
use instance::Instance;
use sql::RowStore;

const MAX_CONNECTIONS: usize = 128;

fn main() -> io::Result<()> {
    let args: Vec<_> = env::args_os().skip(1).collect();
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
    let mut config = Config::open(configuration, values).map_err(config_error)?;
    let directory = engine::StorageDirectory::open(Path::new("."), true)
        .map_err(|error| io::Error::other(format!("lock instance: {error:?}")))?;
    configure_logging(&mut config);
    let config = Arc::new(config);
    tracing::info!("server starting");
    let result = run(Arc::clone(&config), directory);
    match &result {
        Ok(()) => tracing::info!("server stopped"),
        Err(error) => tracing::error!(%error, "server failed"),
    }
    result
}

fn configure_logging(config: &mut Config) {
    let settings = config.snapshot();
    let filter = |settings: &variables::Settings| {
        settings.text(Key::SYSLOG_LEVEL).parse().expect("validated log filter")
    };
    // Logging is best effort even when the output is unavailable at startup.
    let Ok(logger) = logger::Logger::start(
        Path::new("log"),
        filter(&settings.effective),
        settings.effective.integer(Key::MAX_SYSLOG_FILE_SIZE),
        settings.effective.integer(Key::MAX_SYSLOG_FILE_COUNT),
    ) else {
        return;
    };
    // The main thread retains the config through the final shutdown event.
    config.on_change(move |old, new| {
        if old.get(Key::SYSLOG_LEVEL) != new.get(Key::SYSLOG_LEVEL) {
            logger.set_filter(filter(new));
        }
    });
}

fn run(config: Arc<Config>, directory: engine::StorageDirectory) -> io::Result<()> {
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
    let instance = Instance::open(directory)
        .map_err(|error| io::Error::other(format!("open instance: {error:?}")))?;
    let database = &instance.main;
    Catalog::new(database.engine())
        .validate_storage_references()
        .map_err(|error| io::Error::other(format!("open SQL catalog: {error:?}")))?;
    let authentication = postgres::authentication(password.as_deref(), database.clone());
    drop(password);
    let listener = TcpListener::bind(address)?;
    listener.set_nonblocking(true)?;
    let settings = Arc::clone(&config);
    let maintenance = database.engine().start_maintenance("storage-maintenance", move || {
        let config = settings.snapshot();
        let interval = std::time::Duration::from_millis(config.effective.integer(Key::MAINTENANCE_INTERVAL_MS));
        (interval, config.effective.integer(Key::MAINTENANCE_WORKERS) as usize)
    })?;
    let address = listener.local_addr()?;
    tracing::info!(%address, "server ready");
    // Process supervisors and sqltest consume this readiness notification.
    eprintln!("listening on {address}");
    let mut connections = Connections(Vec::new());
    let result = connections.accept(&listener, database, &config, &authentication);
    tracing::info!("stopping listener");
    drop(listener);
    let admission = database.engine().close_admission();
    drop(connections);
    drop(maintenance);
    result?;
    admission
        .map_err(|error| io::Error::other(format!("close transaction admission: {error:?}")))?;
    let drained = database.engine()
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
        "usage: seekdb [--pg-port PORT] [--listen-address IP]\n       seekdb init [--pg-port PORT] [--listen-address IP]",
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
        instance: &RowStore,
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
                    instance.clone(),
                    Arc::clone(config),
                    Arc::clone(authentication),
                    next_id,
                ) {
                    tracing::error!(session_id = next_id, %error, "failed to start connection");
                }
                next_id = next_id.wrapping_add(1).max(1);
            } else {
                tracing::warn!(limit = MAX_CONNECTIONS, "connection limit reached");
            }
        }
        Ok(())
    }

    fn spawn(
        &mut self,
        stream: TcpStream,
        instance: RowStore,
        config: Arc<Config>,
        authentication: Arc<postgres::Authentication>,
        id: u32,
    ) -> io::Result<()> {
        let socket = stream.try_clone()?;
        let worker = thread::Builder::new().name("seekdb-client".into()).spawn(move || {
            let _session = tracing::warn_span!("session", session_id = id).entered();
            tracing::debug!("connection opened");
            let result = postgres::serve(&stream, instance, config, id, authentication);
            // The cancellation descriptor can still be open until the accept loop reaps it.
            let _ = stream.shutdown(Shutdown::Both);
            if let Err(error) = result {
                if !shutdown::requested() {
                    tracing::warn!(%error, "connection failed");
                }
            }
            tracing::debug!("connection closed");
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
