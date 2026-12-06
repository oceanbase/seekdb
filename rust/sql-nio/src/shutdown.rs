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

use std::fs::{File, OpenOptions};
use std::io;
use std::mem::MaybeUninit;
use std::os::fd::AsRawFd;
use std::os::unix::fs::OpenOptionsExt;
use std::ptr;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Mutex;

static SHUTDOWN_REQUESTED: AtomicBool = AtomicBool::new(false);
static EMBEDDED_CLIENT_LEASE: Mutex<Option<File>> = Mutex::new(None);

pub fn prepare_embedded_client_lease() -> i32 {
    let open = || -> io::Result<File> {
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .mode(0o644)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
            .open("run/seekdb.clients")?;
        if !file.metadata()?.is_file() {
            return Err(io::Error::from_raw_os_error(libc::EINVAL));
        }
        Ok(file)
    };
    let mut state = EMBEDDED_CLIENT_LEASE.lock().unwrap();
    if state.is_some() {
        return libc::EALREADY;
    }
    match open() {
        Ok(file) => {
            *state = Some(file);
            0
        }
        Err(error) => error.raw_os_error().unwrap_or(libc::EIO),
    }
}

pub fn release_embedded_client_lease() {
    drop(EMBEDDED_CLIENT_LEASE.lock().unwrap().take());
}

fn last_embedded_client_gone() -> io::Result<bool> {
    let lease = EMBEDDED_CLIENT_LEASE.lock().unwrap();
    let Some(file) = lease.as_ref() else {
        return Ok(false);
    };
    // SAFETY: the file remains open while attempting the exclusive lock.
    // Keep it until physical shutdown completes so no peer can reconnect.
    if unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } == 0 {
        return Ok(true);
    }
    let error = io::Error::last_os_error();
    match error.kind() {
        io::ErrorKind::WouldBlock | io::ErrorKind::Interrupted => Ok(false),
        _ => Err(error),
    }
}

fn shutdown_signals() -> io::Result<libc::sigset_t> {
    let mut signals = MaybeUninit::<libc::sigset_t>::uninit();
    // SAFETY: sigemptyset initializes the writable object on success.
    if unsafe { libc::sigemptyset(signals.as_mut_ptr()) } != 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: sigemptyset successfully initialized the set.
    let mut signals = unsafe { signals.assume_init() };
    for signal in [libc::SIGTERM, libc::SIGINT, libc::SIGUSR1] {
        // SAFETY: signals points to an initialized set and these are valid signals.
        if unsafe { libc::sigaddset(&mut signals, signal) } != 0 {
            return Err(io::Error::last_os_error());
        }
    }
    Ok(signals)
}

/// Reserve shutdown signals on the startup thread before starting workers.
pub fn block_shutdown_signals() -> io::Result<()> {
    let signals = shutdown_signals()?;
    // SAFETY: signals is initialized. The startup thread's descendants inherit the mask.
    let code = unsafe { libc::pthread_sigmask(libc::SIG_BLOCK, &signals, ptr::null_mut()) };
    if code == 0 {
        SHUTDOWN_REQUESTED.store(false, Ordering::Release);
        Ok(())
    } else {
        Err(io::Error::from_raw_os_error(code))
    }
}

/// Wait for a blocked shutdown signal, allowing the caller to recheck other stop conditions.
fn wait_for_shutdown_signal() -> io::Result<bool> {
    let signals = shutdown_signals()?;
    let timeout = libc::timespec {
        tv_sec: 1,
        tv_nsec: 0,
    };
    // SAFETY: the set and timeout are initialized. No signal-info output is needed.
    if unsafe { libc::sigtimedwait(&signals, ptr::null_mut(), &timeout) } >= 0 {
        return Ok(true);
    }
    let error = io::Error::last_os_error();
    match error.kind() {
        io::ErrorKind::WouldBlock | io::ErrorKind::Interrupted => Ok(false),
        _ => Err(error),
    }
}

pub(crate) fn block_server_shutdown_signals() -> i32 {
    match block_shutdown_signals() {
        Ok(()) => 0,
        Err(error) => error.raw_os_error().unwrap_or(libc::EIO),
    }
}

pub fn configure_standalone_signals() -> io::Result<()> {
    block_shutdown_signals()?;
    // SAFETY: SIGPIPE is a valid signal and SIG_IGN is the platform disposition
    // for writes after a peer has closed its socket.
    if unsafe { libc::signal(libc::SIGPIPE, libc::SIG_IGN) } == libc::SIG_ERR {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

/// Request process shutdown from a local lifecycle event.
pub fn request_server_shutdown() {
    SHUTDOWN_REQUESTED.store(true, Ordering::Release);
}

/// Wait for a supervisor signal or local shutdown request and join the listener.
pub fn wait_for_server_shutdown() -> io::Result<()> {
    while !SHUTDOWN_REQUESTED.load(Ordering::Acquire) {
        if last_embedded_client_gone()? || wait_for_shutdown_signal()? {
            break;
        }
    }
    crate::native_listener::stop_native_listener();
    Ok(())
}

pub(crate) fn await_server_shutdown() -> i32 {
    match wait_for_server_shutdown() {
        Ok(()) => 0,
        Err(error) => error.raw_os_error().unwrap_or(libc::EIO),
    }
}
