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

use std::net::{Ipv4Addr, Ipv6Addr, SocketAddr};
use std::path::Path;
use std::sync::Mutex;

use config::config;
use sql_binding::native_client::SessionDefaults;

use crate::reactor::{build_tls_server_config, NativeListenerOptions, NioReactor, LOCAL_RUN_DIR};
use crate::transport::TcpKeepaliveConfig;

// The current launcher has separate start, configuration and shutdown callbacks.
// Serialize start and stop without holding the listener lock while joining workers.
static LIFECYCLE: Mutex<()> = Mutex::new(());
static LISTENER: Mutex<Option<NioReactor>> = Mutex::new(None);

#[cfg(unix)]
pub fn native_socket_path() -> std::path::PathBuf {
    Path::new(LOCAL_RUN_DIR).join(crate::reactor::UNIX_SOCKET_NAME)
}

pub fn start_native_listener(ipv6: bool, available_cpus: i64, session_defaults: SessionDefaults) -> String {
    let _lifecycle = LIFECYCLE.lock().unwrap();
    if LISTENER.lock().unwrap().is_some() {
        return "SQL listener already started".into();
    }
    let port_mode = config::mysql_port_mode();
    let port = if port_mode.eq_ignore_ascii_case("random") {
        0
    } else if port_mode.eq_ignore_ascii_case("disabled") {
        -1
    } else if port_mode.eq_ignore_ascii_case("specified") {
        config::mysql_port()
    } else {
        return "Invalid mysql_port_mode".into();
    };
    let listen_addr = match port {
        -1 => None,
        0 => Some(SocketAddr::from((Ipv4Addr::LOCALHOST, 0))),
        1..=65535 if ipv6 => Some(SocketAddr::from((Ipv6Addr::UNSPECIFIED, port as u16))),
        1..=65535 => Some(SocketAddr::from((Ipv4Addr::UNSPECIFIED, port as u16))),
        _ => return "Invalid SQL listen port".into(),
    };
    let configured_threads = config::sql_net_thread_count();
    let listener_threads = if configured_threads != 0 {
        configured_threads
    } else if config::net_thread_count() != 0 {
        config::net_thread_count()
    } else {
        match available_cpus {
            ..=2 => 1,
            3..=4 => 2,
            5..=8 => 3,
            9..=32 => 6 + available_cpus / 8,
            _ => (available_cpus / 6).clamp(10, 128),
        }
    };
    let io_threads = listener_threads.max(1) as usize;
    let tls_minimum = config::sql_protocol_min_tls_version();
    let tls13_only = tls_minimum.eq_ignore_ascii_case("TLSV1.3");
    if !tls13_only
        && !tls_minimum.eq_ignore_ascii_case("NONE")
        && !tls_minimum.eq_ignore_ascii_case("TLSV1.2")
    {
        return "Invalid sql_protocol_min_tls_version".into();
    }
    let tls_config = if config::ssl_client_authentication() {
        match build_tls_server_config(
            Path::new("wallet/server-cert.pem"),
            Path::new("wallet/server-key.pem"),
            Some(Path::new("wallet/ca.pem")),
            tls13_only,
        ) {
            Ok(config) => Some(config),
            Err(error) => return format!("SQL listener TLS configuration: {error}"),
        }
    } else {
        None
    };
    let Some(keepalive) = configured_keepalive() else {
        return "Invalid TCP keepalive parameters".into();
    };
    let invited_common_names = config::ob_ssl_invited_common_names();
    match NioReactor::bind_native(NativeListenerOptions {
        listen_addr,
        run_directory: Path::new(LOCAL_RUN_DIR),
        io_threads,
        tls_config,
        invited_common_names: invited_common_names.as_bytes(),
        session_defaults,
    }) {
        Ok(reactor) => {
            reactor.set_keepalive(keepalive);
            *LISTENER.lock().unwrap() = Some(reactor);
            String::new()
        }
        Err(error) => error.to_string(),
    }
}

pub fn stop_native_listener() {
    let _lifecycle = LIFECYCLE.lock().unwrap();
    let reactor = LISTENER.lock().unwrap().take();
    drop(reactor);
}

pub(crate) fn native_listener_port() -> u16 {
    LISTENER
        .lock()
        .unwrap()
        .as_ref()
        .and_then(NioReactor::bound_tcp_port)
        .unwrap_or(0)
}

fn configured_keepalive() -> Option<TcpKeepaliveConfig> {
    let seconds = |micros: i64| u32::try_from((micros / 1_000_000).max(1)).ok();
    Some(TcpKeepaliveConfig {
        enabled: config::enable_tcp_keepalive(),
        idle: seconds(config::tcp_keepidle())?,
        interval: seconds(config::tcp_keepintvl())?,
        count: std::num::NonZeroU32::new(u32::try_from(config::tcp_keepcnt()).ok()?)?.get(),
    })
}

pub(crate) fn reload_native_listener() -> bool {
    let Some(keepalive) = configured_keepalive() else {
        return false;
    };
    if let Some(reactor) = LISTENER.lock().unwrap().as_ref() {
        reactor.set_keepalive(keepalive);
    }
    true
}
