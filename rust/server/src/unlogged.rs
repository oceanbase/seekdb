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

//! The instance owns the data directory lock throughout this interval.
//! Leave the marker on every failure, including interrupted startup.
use file_io::{BindingRequirement, Directory};
use std::{
    fs::{self, File},
    io,
    path::{Path, PathBuf},
};

pub(super) struct Running(PathBuf);
impl Running {
    pub(super) fn start(dir: &Path, storage: &sql::RowStore) -> io::Result<Self> {
        let path = dir.join(".server-running");
        match File::create_new(&path) {
            Ok(marker) => {
                marker.sync_all()?;
                Directory::open_with(dir, BindingRequirement::ResolvedPathAllowed)?.sync()?;
            }
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {
                let metadata = path.symlink_metadata()?;
                if !metadata.is_file() || metadata.len() != 0 {
                    return Err(io::Error::other("invalid running marker"));
                }
                storage.reset_unlogged()
                    .map_err(|e| io::Error::other(format!("reset unlogged tables: {e:?}")))?;
            }
            Err(e) => return Err(e),
        }
        Ok(Self(path))
    }

    pub(super) fn clean_shutdown(self) -> io::Result<()> {
        fs::remove_file(&self.0)?;
        Directory::open_with(self.0.parent().unwrap(), BindingRequirement::ResolvedPathAllowed)?.sync()
    }
}
