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

use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};

use kv_api::Store;
use kv::KVStore;
use sql::{RowDirectory, RowStore};
use variables::{Key, Settings};

fn open_lock_file(path: &Path) -> io::Result<File> {
    let mut options = OpenOptions::new();
    options.read(true).write(true).create(true).truncate(false);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600).custom_flags(libc::O_NOFOLLOW);
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        use windows_sys::Win32::Storage::FileSystem::{FILE_FLAG_OPEN_REPARSE_POINT, FILE_SHARE_READ};
        // Prevent replacement while locked and open a link itself, never its target.
        options.share_mode(FILE_SHARE_READ).custom_flags(FILE_FLAG_OPEN_REPARSE_POINT);
    }
    let file = options.open(path)?;
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        use windows_sys::Win32::Storage::FileSystem::FILE_ATTRIBUTE_REPARSE_POINT;
        if file.metadata()?.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
            return Err(io::Error::other("lock file is a reparse point"));
        }
    }
    Ok(file)
}

/// Keep the same inode across restarts. Only the lock owner may publish the endpoint.
pub(crate) struct InstanceLock(File);

impl InstanceLock {
    pub(crate) fn acquire() -> io::Result<Self> {
        fs::create_dir_all("run")?;
        let file = open_lock_file(Path::new("run/instance.lock"))?;
        // Windows FILE_SHARE_READ already excludes other writers. A byte-range
        // lock would also prevent supervisors from reading the published endpoint.
        #[cfg(not(windows))]
        file.try_lock()?;
        file.set_len(0)?;
        Ok(Self(file))
    }

    pub(crate) fn publish(&mut self, port: u16) -> io::Result<()> {
        let record = format!("{}\n{port}\n", std::process::id());
        self.0.write_all(record.as_bytes())
    }
}

impl Drop for InstanceLock {
    fn drop(&mut self) {
        let _ = self.0.set_len(0);
    }
}

// Built-in IDs are stable on disk. Zero is reserved.
struct StoreId(u64);

impl StoreId {
    const KV: Self = Self(1);
    const DEFAULT_ROW: Self = Self(2);

    fn path(self, data_directory: &Path) -> PathBuf {
        data_directory.join(self.0.to_string())
    }
}

/// Process-owned handles. Storage metadata shares the local KV instance.
pub(crate) struct Instance {
    pub(crate) main: RowStore,
    pub(crate) kv: KVStore,
    // Different working directories can resolve to the same data directory.
    _data_directory: File,
}

/// PostgreSQL's RemovePgTempFiles: a crash or kill -9 can leave the
/// temporary files of sorts and hash operators behind. Holding the data
/// directory lock means no other instance is running, so every
/// `pgsql_tmp*` file under `base/pgsql_tmp` is stale.
fn remove_temp_files(dir: &Path) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        if name.to_string_lossy().starts_with("pgsql_tmp") {
            if let Err(error) = fs::remove_file(entry.path()) {
                tracing::warn!(path = %entry.path().display(), %error, "could not remove stale temporary file");
            }
        }
    }
}

impl Instance {
    pub(crate) fn start(data_directory: &Path) -> io::Result<Self> {
        // A default instance may have no data_directory line in its configuration.
        let defaults = Settings::default();
        let default_dir = Path::new(defaults.text(Key::DataDirectory));
        if data_directory != default_dir
            && StoreId::DEFAULT_ROW.path(default_dir).try_exists()?
            && (!data_directory.try_exists()? || data_directory.canonicalize()? != default_dir.canonicalize()?)
        {
            return Err(io::Error::other("data_directory conflicts with the existing default store"));
        }
        Self::open(data_directory, true)
            .map_err(|error| io::Error::other(format!("open data_directory {}: {error}", data_directory.display())))
    }

    fn open(data_directory: &Path, create: bool) -> error::Result<Self> {
        if create {
            fs::create_dir_all(data_directory)?;
        }
        #[cfg(unix)]
        let owner = File::open(data_directory)?;
        // LockFileEx operates on byte ranges of files, not directories.
        #[cfg(windows)]
        let owner = open_lock_file(&data_directory.join(".instance.lock"))?;
        owner.try_lock().map_err(io::Error::from)?;
        let row_path = StoreId::DEFAULT_ROW.path(data_directory);
        let row = RowDirectory::open(&row_path, create, data_directory)?;
        let kv_path = StoreId::KV.path(data_directory);
        // Never bootstrap a replacement metadata store for a live row WAL.
        let kv = if row.can_create_metadata() {
            KVStore::open(kv_path)
        } else {
            KVStore::open_existing(kv_path)
        }
        .map_err(kv_api::Error::from)?;
        let languages = sql::LanguageRegistry::new(Some(&plpgsql::Handler), &[])?;
        let main = row.start(Store::new(kv.clone()), languages)?;
        remove_temp_files(&main.temp_directory());
        Ok(Self { main, kv, _data_directory: owner })
    }
}
