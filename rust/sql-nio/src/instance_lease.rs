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

use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
use std::os::fd::AsRawFd;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::Path;

/// Establish the normal process directory before starting any worker threads.
pub fn prepare_process_directory(base: &Path) -> io::Result<()> {
    std::env::set_current_dir(base)?;
    if let Ok(configuration) = fs::metadata("etc") {
        // SAFETY: getuid takes no arguments and returns this process's real UID.
        let uid = unsafe { libc::getuid() };
        if configuration.uid() != uid {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                format!(
                    "configuration directory belongs to UID {}, process UID is {uid}",
                    configuration.uid()
                ),
            ));
        }
    }
    for directory in ["run", "log", "etc"] {
        fs::create_dir_all(directory)?;
    }
    Ok(())
}

/// Holds the process-wide instance lock until the process no longer owns storage.
pub struct InstanceLease {
    pid_file: File,
}

impl InstanceLease {
    pub fn acquire(path: &Path) -> io::Result<Self> {
        let mut lease = Self::lock(path)?;
        lease.write_pid()?;
        Ok(lease)
    }

    /// Detach the process with continuous ownership of its instance lock.
    ///
    /// # Safety
    ///
    /// Call only from the startup thread, before starting any worker or
    /// acquiring any other lock that could be held by a different thread.
    pub unsafe fn acquire_detached(path: &Path) -> io::Result<Self> {
        let mut lease = Self::lock(path)?;
        // SAFETY: the caller guarantees pre-thread startup. The instance lock
        // belongs to the shared open file description and survives the fork.
        if unsafe { libc::daemon(1, 0) } != 0 {
            return Err(io::Error::last_os_error());
        }
        lease.write_pid()?;
        Ok(lease)
    }

    fn lock(path: &Path) -> io::Result<Self> {
        let pid_file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
            .open(path)?;
        if !pid_file.metadata()?.is_file() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "pid file is not a regular file",
            ));
        }
        let lock = libc::flock {
            l_type: libc::F_WRLCK as _,
            l_whence: libc::SEEK_SET as _,
            l_start: 0,
            l_len: 0,
            l_pid: 0,
        };
        // SAFETY: the descriptor is a live regular file and lock is valid for
        // this fcntl call. The open-file-description lock also excludes POSIX
        // process-scoped write locks.
        if unsafe { libc::fcntl(pid_file.as_raw_fd(), libc::F_OFD_SETLK, &lock) } != 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(Self { pid_file })
    }

    fn write_pid(&mut self) -> io::Result<()> {
        self.pid_file.set_len(0)?;
        writeln!(self.pid_file, "{}", std::process::id())
    }
}
