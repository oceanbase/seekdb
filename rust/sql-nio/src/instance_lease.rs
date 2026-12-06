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
use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
use std::os::fd::AsRawFd;
use std::os::unix::ffi::OsStrExt;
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

pub(crate) fn prepare_server_directory(base: &[u8]) -> i32 {
    let base = Path::new(OsStr::from_bytes(base));
    match prepare_process_directory(base) {
        Ok(()) => {
            eprintln!(
                "Change working directory to base dir. path='{}'",
                base.display()
            );
            eprintln!(
                "The log file is in the directory: '{}/'",
                base.join("log").display()
            );
            0
        }
        Err(error) => {
            eprintln!(
                "seekdb: cannot prepare instance directory {}: {error}",
                base.display()
            );
            if error.kind() == io::ErrorKind::PermissionDenied {
                libc::EACCES
            } else {
                error.raw_os_error().unwrap_or(libc::EIO)
            }
        }
    }
}

/// Holds the process-wide instance lock until the process no longer owns storage.
pub struct InstanceLease {
    _pid_file: File,
}

impl InstanceLease {
    pub fn acquire(path: &Path) -> io::Result<Self> {
        let mut pid_file = OpenOptions::new()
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
        // SAFETY: the descriptor stays open and points to a regular file. F_TLOCK
        // uses the same process-scoped record lock as the standalone launcher.
        if unsafe { libc::lockf(pid_file.as_raw_fd(), libc::F_TLOCK, 0) } != 0 {
            return Err(io::Error::last_os_error());
        }
        pid_file.set_len(0)?;
        writeln!(pid_file, "{}", std::process::id())?;
        Ok(Self {
            _pid_file: pid_file,
        })
    }
}

pub(crate) struct InstanceLeaseResult {
    _lease: Option<InstanceLease>,
    error: String,
}

impl InstanceLeaseResult {
    pub(crate) fn lease_error(&self) -> &str {
        &self.error
    }
}

// The configured instance is the current directory when the process asks for a lock.
pub(crate) fn lock_server_instance() -> Box<InstanceLeaseResult> {
    let result = match InstanceLease::acquire(Path::new("run/seekdb.pid")) {
        Ok(lease) => InstanceLeaseResult {
            _lease: Some(lease),
            error: String::new(),
        },
        Err(error) => InstanceLeaseResult {
            _lease: None,
            error: error.to_string(),
        },
    };
    Box::new(result)
}
