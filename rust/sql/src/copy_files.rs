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

//! Server-side exports require an explicitly configured, trusted directory.
//! Keep the read-back function inside the same boundary as the writer.

use sql_error::{Diagnostic, SqlState};
use std::io::Read;
use std::path::{Path, PathBuf};

pub fn export_path(path: &str) -> Option<PathBuf> {
    let root = PathBuf::from(std::env::var_os("SEEKDB_COPY_OUTPUT_ROOT")?);
    let path = Path::new(path);
    if !root.is_absolute() || path.parent()? != root { return None; }
    let name = path.file_name()?;
    // A Windows stream name would address another stream of the same file.
    #[cfg(windows)]
    if name.as_encoded_bytes().contains(&b':') { return None; }
    Some(root.join(name))
}

#[cfg(unix)]
fn open_export(path: &Path) -> std::io::Result<std::fs::File> {
    use rustix::fs::{open, Mode, OFlags};
    let flags = OFlags::RDONLY | OFlags::CLOEXEC | OFlags::NOFOLLOW | OFlags::NONBLOCK;
    Ok(open(path, flags, Mode::empty())?.into())
}

#[cfg(windows)]
fn open_export(path: &Path) -> std::io::Result<std::fs::File> {
    use std::os::windows::fs::{MetadataExt, OpenOptionsExt};
    use windows_sys::Win32::Storage::FileSystem::{FILE_ATTRIBUTE_REPARSE_POINT, FILE_FLAG_OPEN_REPARSE_POINT};
    let file = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
        .open(path)?;
    if file.metadata()?.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
        return Err(std::io::ErrorKind::PermissionDenied.into());
    }
    Ok(file)
}

pub(crate) fn read_binary(path: &str) -> error::Result<Vec<u8>> {
    let denied = || Diagnostic::error(SqlState::INSUFFICIENT_PRIVILEGE,
        "permission denied for function pg_read_binary_file");
    let file = export_path(path).ok_or_else(denied)?;
    let file = open_export(&file).map_err(|_| denied())?;
    if !file.metadata()?.is_file() { return Err(denied().into()); }
    let mut data = Vec::new();
    const LIMIT: u64 = 64 * 1024 * 1024;
    file.take(LIMIT + 1).read_to_end(&mut data)?;
    if data.len() as u64 > LIMIT {
        return Err(Diagnostic::error(SqlState::PROGRAM_LIMIT_EXCEEDED, "requested length too large").into());
    }
    Ok(data)
}
