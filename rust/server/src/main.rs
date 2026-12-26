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

mod command_line;
mod instance;
mod postgres;
mod recovery;
mod shutdown;
mod socket_wait;
mod unlogged;

use std::env;
use std::io;
use std::net::{Shutdown, SocketAddr, TcpListener, TcpStream};
use std::path::Path;
use std::sync::Arc;
use std::thread::{self, JoinHandle};

use variables::{instance::Config, Key};
use instance::InstanceLock;
use sql::RowStore;

#[cfg(all(unix, feature = "jemalloc"))]
#[global_allocator]
static ALLOCATOR: tikv_jemallocator::Jemalloc = tikv_jemallocator::Jemalloc;

const MAX_CONNECTIONS: usize = 128;

fn main() -> io::Result<()> {
    let Some(options) = command_line::startup_options()? else {
        return Ok(());
    };
    if let Some(base_dir) = options.base_dir {
        std::fs::create_dir_all(&base_dir)
            .and_then(|()| env::set_current_dir(&base_dir))
            .map_err(|error| {
                io::Error::new(error.kind(), format!("--base-dir {}: {error}", base_dir.display()))
            })?;
    }
    let mut instance_lock = InstanceLock::acquire()
        .map_err(|error| io::Error::other(format!("lock run/instance.lock: {error}")))?;
    let configuration = Path::new(variables::instance::PATH);
    let mut config = Config::open(configuration, options.values)
        .map_err(|error| io::Error::other(format!("{}: {error}", configuration.display())))?;
    configure_logging(&mut config);
    let config = Arc::new(config);
    tracing::info!("server starting");
    let result = run(Arc::clone(&config), &mut instance_lock, options.recovery.as_deref());
    match &result {
        Ok(()) => tracing::info!("server stopped"),
        Err(error) => tracing::error!(%error, "server failed"),
    }
    result
}

fn configure_logging(config: &mut Config) {
    let settings = config.snapshot();
    let filter = |settings: &variables::Settings| {
        settings.text(Key::SyslogLevel).parse().expect("validated log filter")
    };
    // Logging is best effort even when the output is unavailable at startup.
    let Ok(logger) = logger::Logger::start(
        Path::new("log"),
        filter(&settings.effective),
        settings.effective.integer(Key::MaxSyslogFileSize),
        settings.effective.integer(Key::MaxSyslogFileCount),
    ) else {
        return;
    };
    // The main thread retains the config through the final shutdown event.
    config.on_change(move |old, new| {
        if old.get(Key::SyslogLevel) != new.get(Key::SyslogLevel) {
            logger.set_filter(filter(new));
        }
    });
}

fn run(config: Arc<Config>, instance_lock: &mut InstanceLock, job: Option<&Path>) -> io::Result<()> {
    let settings = config.snapshot();
    let address = settings.effective.socket_address();
    let password = match env::var("SEEKDB_ROOT_PASSWORD") {
        Ok(value) => Some(value).filter(|value| !value.is_empty()),
        Err(env::VarError::NotPresent) => None,
        Err(error) => return Err(io::Error::new(io::ErrorKind::InvalidInput, error)),
    };
    shutdown::install()?;
    let data_directory = Path::new(settings.effective.text(Key::DataDirectory));
    let packages = extension_host::Packages::load(env::var_os("SEEKDB_PACKAGES").as_deref().map(Path::new))?;
    let Some(mut service) = recovery::open(data_directory, job, &packages)? else { return Ok(()); };
    let database = &service.instance.main.clone();
    let running = if service.passive {
        None
    } else {
        database.initialize_with_password(password.as_deref())
            .map_err(|error| io::Error::other(format!("open SQL catalog: {error:?}")))?;
        database.discard_orphan_namespaces()
            .map_err(|error| io::Error::other(format!("discard temporary schemas: {error:?}")))?;
        Some(unlogged::Running::start(&service.data, database)?)
    };
    let authentication = postgres::authentication(database.clone())?;
    drop(password);
    let listener = listen(address)?;
    let transfer = service.start(packages)?;
    let settings = Arc::clone(&config);
    let maintenance = (!service.passive).then(|| database.start_maintenance(move || {
        let config = settings.snapshot();
        let interval = std::time::Duration::from_millis(config.effective.integer(Key::MaintenanceIntervalMs));
        (interval, config.effective.integer(Key::MaintenanceWorkers) as usize)
    })).transpose()?;
    let address = listener.local_addr()?;
    config.save_data_directory()?;
    instance_lock.publish(address.port())?;
    tracing::info!(%address, "server ready");
    // Process supervisors consume this readiness notification.
    eprintln!("listening on {address}");
    let mut connections = Connections(Vec::new());
    let result = connections.accept(&listener, database, &config, &authentication);
    tracing::info!("stopping listener");
    drop(listener);
    drop(transfer);
    let admission = database.close_admission();
    drop(connections);
    drop(maintenance);
    result?;
    admission
        .map_err(|error| io::Error::other(format!("close transaction admission: {error:?}")))?;
    let drained = database.transactions_drained()
        .map_err(|error| io::Error::other(format!("drain transactions: {error:?}")))?;
    if !drained {
        return Err(io::Error::other("transaction engine did not drain"));
    }
    if let Some(marker) = running { marker.clean_shutdown()?; }
    Ok(())
}

fn listen(address: SocketAddr) -> io::Result<TcpListener> {
    use socket2::{Domain, Socket, Type};

    let socket = Socket::new(Domain::for_address(address), Type::STREAM, None)?;
    // Windows SO_REUSEADDR would allow another listener to bind the same port.
    #[cfg(unix)]
    socket.set_reuse_address(true)?;
    if address.is_ipv6() {
        socket.set_only_v6(true)?;
    }
    socket.bind(&address.into())?;
    #[cfg(unix)]
    socket.listen(libc::SOMAXCONN)?;
    // Winsock 2 defines SOMAXCONN as the largest signed 32-bit integer.
    #[cfg(windows)]
    socket.listen(i32::MAX)?;
    socket.set_nonblocking(true)?;
    Ok(socket.into())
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
            socket_wait::readable(listener, 100)?;
            if shutdown::requested() {
                break;
            }
            let (stream, peer) = match listener.accept() {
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
            if !authentication.allows_peer(peer.ip()) {
                continue;
            }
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
            let _session = tracing::error_span!("session", session_id = id).entered();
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
