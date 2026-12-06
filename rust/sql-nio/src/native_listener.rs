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

use crate::reactor::{build_tls_server_config, NativeListenerOptions, NioReactor, LOCAL_RUN_DIR};
use crate::transport::TcpKeepaliveConfig;

// The current launcher has separate start, configuration and shutdown callbacks.
// Serialize start and stop without holding the listener lock while joining workers.
static LIFECYCLE: Mutex<()> = Mutex::new(());
static LISTENER: Mutex<Option<NioReactor>> = Mutex::new(None);

pub(crate) fn start_native_listener(
    port: i32,
    port_mode: &str,
    ipv6: bool,
    io_threads: usize,
    tls_enabled: bool,
    tls_minimum: &str,
    invited_common_names: &[u8],
) -> String {
    let _lifecycle = LIFECYCLE.lock().unwrap();
    if LISTENER.lock().unwrap().is_some() {
        return "SQL listener already started".into();
    }
    let port = if port_mode.eq_ignore_ascii_case("random") {
        0
    } else if port_mode.eq_ignore_ascii_case("disabled") {
        -1
    } else if port_mode.eq_ignore_ascii_case("specified") {
        port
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
    let tls13_only = tls_minimum.eq_ignore_ascii_case("TLSV1.3");
    if !tls13_only
        && !tls_minimum.eq_ignore_ascii_case("NONE")
        && !tls_minimum.eq_ignore_ascii_case("TLSV1.2")
    {
        return "Invalid sql_protocol_min_tls_version".into();
    }
    let tls_config = if tls_enabled {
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
    match NioReactor::bind_native(NativeListenerOptions {
        listen_addr,
        run_directory: Path::new(LOCAL_RUN_DIR),
        io_threads,
        tls_config,
        invited_common_names,
    }) {
        Ok(reactor) => {
            *LISTENER.lock().unwrap() = Some(reactor);
            String::new()
        }
        Err(error) => error.to_string(),
    }
}

pub(crate) fn stop_native_listener() {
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

pub(crate) fn configure_native_keepalive(enabled: bool, idle: u32, interval: u32, count: u32) {
    if let Some(reactor) = LISTENER.lock().unwrap().as_ref() {
        reactor.set_keepalive(TcpKeepaliveConfig {
            enabled,
            idle,
            interval,
            count,
        });
    }
}
