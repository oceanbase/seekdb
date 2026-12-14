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

use crate::TcpKeepaliveConfig;
use std::ffi::c_int;
#[cfg(not(unix))]
use std::io::Read;
use std::io::Write;
use std::net::SocketAddr;
use std::time::Duration;

pub use mio::net::TcpListener;
use mio::net::TcpStream;
#[cfg(unix)]
pub use mio::net::UnixListener;
#[cfg(unix)]
use mio::net::UnixStream;
#[cfg(windows)]
pub use mio::windows::NamedPipe;
pub use mio::{Events, Interest, Poll, Registry, Token, Waker};
use socket2::{SockRef, TcpKeepalive};

pub enum Stream {
    Tcp(TcpStream),
    #[cfg(unix)]
    Unix(UnixStream),
    #[cfg(windows)]
    Pipe(NamedPipe),
}

impl From<TcpStream> for Stream {
    fn from(s: TcpStream) -> Self {
        Stream::Tcp(s)
    }
}

#[cfg(unix)]
impl From<UnixStream> for Stream {
    fn from(s: UnixStream) -> Self {
        Stream::Unix(s)
    }
}

impl Stream {
    /// Return the TCP peer or None for a transport confined to the local host.
    pub fn peer_addr(&self) -> std::io::Result<Option<SocketAddr>> {
        match self {
            Self::Tcp(stream) => stream.peer_addr().map(Some),
            #[cfg(unix)]
            Self::Unix(_) => Ok(None),
            #[cfg(windows)]
            // Named pipes do not supply a trusted peer identity.
            Self::Pipe(_) => Err(std::io::ErrorKind::Unsupported.into()),
        }
    }

    pub fn apply_tcp_keepalive(&self, config: TcpKeepaliveConfig) -> std::io::Result<()> {
        let Stream::Tcp(stream) = self else {
            return Ok(());
        };
        let socket = SockRef::from(stream);
        if config.enabled {
            let keepalive = TcpKeepalive::new()
                .with_time(Duration::from_secs(config.idle.into()))
                .with_interval(Duration::from_secs(config.interval.into()))
                .with_retries(config.count);
            socket.set_tcp_keepalive(&keepalive)?;
            socket.set_keepalive(true)
        } else {
            socket.set_keepalive(false)
        }
    }

    pub fn shutdown(&self, how: std::net::Shutdown) -> std::io::Result<()> {
        match self {
            Stream::Tcp(s) => s.shutdown(how),
            #[cfg(unix)]
            Stream::Unix(s) => s.shutdown(how),
            #[cfg(windows)]
            Stream::Pipe(p) => {
                let _ = how;
                p.disconnect()
            }
        }
    }
}

impl Write for Stream {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        match self {
            Stream::Tcp(s) => s.write(buf),
            #[cfg(unix)]
            Stream::Unix(s) => s.write(buf),
            #[cfg(windows)]
            Stream::Pipe(p) => p.write(buf),
        }
    }

    fn flush(&mut self) -> std::io::Result<()> {
        match self {
            Stream::Tcp(s) => s.flush(),
            #[cfg(unix)]
            Stream::Unix(s) => s.flush(),
            #[cfg(windows)]
            Stream::Pipe(p) => p.flush(),
        }
    }
}

#[cfg(not(unix))]
impl Read for Stream {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        match self {
            Stream::Tcp(s) => s.read(buf),
            #[cfg(windows)]
            Stream::Pipe(p) => p.read(buf),
        }
    }
}

impl mio::event::Source for Stream {
    fn register(
        &mut self,
        registry: &Registry,
        token: Token,
        interests: Interest,
    ) -> std::io::Result<()> {
        match self {
            Stream::Tcp(s) => s.register(registry, token, interests),
            #[cfg(unix)]
            Stream::Unix(s) => s.register(registry, token, interests),
            #[cfg(windows)]
            Stream::Pipe(p) => p.register(registry, token, interests),
        }
    }

    fn reregister(
        &mut self,
        registry: &Registry,
        token: Token,
        interests: Interest,
    ) -> std::io::Result<()> {
        match self {
            Stream::Tcp(s) => s.reregister(registry, token, interests),
            #[cfg(unix)]
            Stream::Unix(s) => s.reregister(registry, token, interests),
            #[cfg(windows)]
            Stream::Pipe(p) => p.reregister(registry, token, interests),
        }
    }

    fn deregister(&mut self, registry: &Registry) -> std::io::Result<()> {
        match self {
            Stream::Tcp(s) => s.deregister(registry),
            #[cfg(unix)]
            Stream::Unix(s) => s.deregister(registry),
            #[cfg(windows)]
            Stream::Pipe(p) => p.deregister(registry),
        }
    }
}

#[cfg(windows)]
pub fn create_pipe_instance(name_wide: &[u16]) -> std::io::Result<NamedPipe> {
    use std::os::windows::io::{FromRawHandle, RawHandle};
    use windows_sys::Win32::Foundation::INVALID_HANDLE_VALUE;
    use windows_sys::Win32::Storage::FileSystem::{FILE_FLAG_OVERLAPPED, PIPE_ACCESS_DUPLEX};
    use windows_sys::Win32::System::Pipes::{
        CreateNamedPipeW, PIPE_TYPE_BYTE, PIPE_UNLIMITED_INSTANCES,
    };

    let open_mode = PIPE_ACCESS_DUPLEX | FILE_FLAG_OVERLAPPED;
    let handle = unsafe {
        CreateNamedPipeW(
            name_wide.as_ptr(),
            open_mode,
            PIPE_TYPE_BYTE,
            PIPE_UNLIMITED_INSTANCES,
            65536,
            65536,
            0,
            std::ptr::null(),
        )
    };
    if handle == INVALID_HANDLE_VALUE {
        return Err(std::io::Error::last_os_error());
    }
    Ok(unsafe { NamedPipe::from_raw_handle(handle as RawHandle) })
}

pub fn raw_fd(s: &Stream) -> c_int {
    #[cfg(unix)]
    {
        use std::os::fd::AsRawFd;
        match s {
            Stream::Tcp(t) => t.as_raw_fd(),
            Stream::Unix(u) => u.as_raw_fd(),
        }
    }
    #[cfg(windows)]
    {
        use std::os::windows::io::AsRawSocket;
        match s {
            Stream::Tcp(t) => t.as_raw_socket() as c_int,
            Stream::Pipe(_) => -1,
        }
    }
}

#[cfg(unix)]
pub fn bind_tcp_listener(addr: SocketAddr) -> std::io::Result<TcpListener> {
    use socket2::{Domain, Protocol, SockAddr, Socket, Type};

    let socket = Socket::new(Domain::for_address(addr), Type::STREAM, Some(Protocol::TCP))?;
    socket.set_reuse_address(true)?;
    if addr.is_ipv6() {
        socket.set_only_v6(true)?;
    }
    socket.set_nonblocking(true)?;
    socket.bind(&SockAddr::from(addr))?;
    socket.listen(1024)?;
    let listener: std::net::TcpListener = socket.into();
    Ok(TcpListener::from_std(listener))
}

#[cfg(not(unix))]
pub fn bind_tcp_listener(addr: SocketAddr) -> std::io::Result<TcpListener> {
    TcpListener::bind(addr)
}
