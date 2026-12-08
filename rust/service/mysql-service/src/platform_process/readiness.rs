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

use std::ffi::OsStr;
use std::io;
use std::os::linux::net::SocketAddrExt;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::net::{SocketAddr, UnixDatagram};
use std::path::Path;

const READY: &[u8] = b"READY=1\nSTATUS=seekdb is ready and running\n";

/// Notify the process supervisor after storage and the SQL listener are ready.
pub fn publish_server_ready() {
    if let Some(endpoint) = std::env::var_os("NOTIFY_SOCKET") {
        if let Err(error) = send_ready(&endpoint) {
            eprintln!("seekdb: failed to notify the process supervisor: {error}");
        }
    }
}

fn send_ready(endpoint: &OsStr) -> io::Result<()> {
    let address = match endpoint.as_bytes() {
        [b'@', name @ ..] if !name.is_empty() => SocketAddr::from_abstract_name(name)?,
        [b'/', ..] => SocketAddr::from_pathname(Path::new(endpoint))?,
        _ => {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "invalid NOTIFY_SOCKET",
            ))
        }
    };
    let socket = UnixDatagram::unbound()?;
    socket.set_nonblocking(true)?;
    socket.send_to_addr(READY, &address)?;
    Ok(())
}
