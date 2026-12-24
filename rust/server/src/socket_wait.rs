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

//! Bounded waits let the accept and output loops recheck shutdown and deadlines.
use std::io;
use std::net::{TcpListener, TcpStream};

#[cfg(unix)]
use libc::{POLLIN as READ, POLLOUT as WRITE};
#[cfg(windows)]
use windows_sys::Win32::Networking::WinSock::{POLLRDNORM as READ, POLLWRNORM as WRITE};

pub(crate) fn readable(listener: &TcpListener, millis: i32) -> io::Result<()> {
    wait(listener, READ, millis)
}

pub(crate) fn writable(stream: &TcpStream, millis: i32) -> io::Result<()> {
    wait(stream, WRITE, millis)
}

fn wait(socket: &impl Socket, events: i16, millis: i32) -> io::Result<()> {
    match poll(socket, events, millis) {
        Ok(_) => Ok(()),
        Err(error) if error.kind() == io::ErrorKind::Interrupted => Ok(()),
        Err(error) => Err(error),
    }
}

#[cfg(target_os = "linux")]
pub(crate) fn peer_hung_up(stream: &TcpStream) -> bool {
    use libc::{POLLERR, POLLHUP, POLLRDHUP};
    poll(stream, POLLRDHUP, 0).is_ok_and(|events| events & (POLLRDHUP | POLLHUP | POLLERR) != 0)
}

#[cfg(unix)]
use std::os::fd::AsRawFd as Socket;
#[cfg(windows)]
use std::os::windows::io::AsRawSocket as Socket;

#[cfg(unix)]
fn poll(socket: &impl Socket, events: i16, millis: i32) -> io::Result<i16> {
    let mut fd = libc::pollfd {
        fd: socket.as_raw_fd(),
        events,
        revents: 0,
    };
    // SAFETY: the socket stays open and the single descriptor is writable.
    if unsafe { libc::poll(&mut fd, 1, millis) } < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(fd.revents)
}

#[cfg(windows)]
fn poll(socket: &impl Socket, events: i16, millis: i32) -> io::Result<i16> {
    use windows_sys::Win32::Networking::WinSock::{WSAGetLastError, WSAPoll, WSAPOLLFD};
    let mut fd = WSAPOLLFD {
        fd: socket.as_raw_socket() as _,
        events,
        revents: 0,
    };
    // SAFETY: the socket stays open and the single descriptor is writable.
    if unsafe { WSAPoll(&mut fd, 1, millis) } < 0 {
        // SAFETY: read the calling thread's Winsock error immediately after failure.
        return Err(io::Error::from_raw_os_error(unsafe { WSAGetLastError() }));
    }
    Ok(fd.revents)
}
