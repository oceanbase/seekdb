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
    Some(root.join(path.file_name()?))
}

pub(crate) fn read_binary(path: &str) -> error::Result<Vec<u8>> {
    use rustix::fs::{open, Mode, OFlags};
    let denied = || Diagnostic::error(SqlState::INSUFFICIENT_PRIVILEGE,
        "permission denied for function pg_read_binary_file");
    let file = export_path(path).ok_or_else(denied)?;
    let flags = OFlags::RDONLY | OFlags::CLOEXEC | OFlags::NOFOLLOW | OFlags::NONBLOCK;
    let file = std::fs::File::from(open(file, flags, Mode::empty()).map_err(|_| denied())?);
    if !file.metadata()?.is_file() { return Err(denied().into()); }
    let mut data = Vec::new();
    const LIMIT: u64 = 64 * 1024 * 1024;
    file.take(LIMIT + 1).read_to_end(&mut data)?;
    if data.len() as u64 > LIMIT {
        return Err(Diagnostic::error(SqlState::PROGRAM_LIMIT_EXCEEDED, "requested length too large").into());
    }
    Ok(data)
}
