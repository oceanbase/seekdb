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

use crate::directory::sync_path;
use std::{fs::File, io, path::Path};

/// Orders this file's writes before later writes on the same device.
/// On macOS the writes may still be in the device cache on return.
pub fn order_file_writes(file: &File) -> io::Result<()> {
    #[cfg(target_os = "macos")]
    return barrier_sync(file);

    #[cfg(not(target_os = "macos"))]
    file.sync_all()
}

/// Like `order_file_writes`, using data-only sync on other platforms.
pub fn order_file_data(file: &File) -> io::Result<()> {
    #[cfg(target_os = "macos")]
    return barrier_sync(file);

    #[cfg(not(target_os = "macos"))]
    file.sync_data()
}

/// Adds the macOS device barrier after a directory sync or synchronous write.
/// The file must be on the device that received those writes.
pub fn order_device_writes(file: &File) -> io::Result<()> {
    #[cfg(target_os = "macos")]
    return barrier_sync(file);

    #[cfg(not(target_os = "macos"))]
    {
        let _ = file;
        Ok(())
    }
}

#[cfg(target_os = "macos")]
fn barrier_sync(file: &File) -> io::Result<()> {
    use std::os::fd::AsRawFd;

    // The kernel falls back to F_FULLFSYNC if the filesystem lacks barrier support.
    loop {
        // SAFETY: The borrowed File keeps its descriptor open for fcntl.
        if unsafe { libc::fcntl(file.as_raw_fd(), libc::F_BARRIERFSYNC, 0) } == 0 {
            return Ok(());
        }
        let error = io::Error::last_os_error();
        if error.kind() != io::ErrorKind::Interrupted {
            return Err(error);
        }
    }
}

pub use io_types::{
    DirectoryDurability, DirectorySyncError, DirectorySyncSummary, UnconfirmedDirectorySync,
};

pub fn sync_directory(path: &Path) -> Result<(), DirectorySyncError> {
    sync_path(path)
}

pub fn sync_directory_with(
    policy: DirectoryDurability,
    path: &Path,
    summary: &mut DirectorySyncSummary,
) -> Result<(), DirectorySyncError> {
    policy.accept(path, summary, sync_directory(path))
}
