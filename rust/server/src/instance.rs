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

impl Instance {
    pub(crate) fn lock(data_directory: &Path) -> io::Result<File> {
        // A default instance may have no data_directory line in its configuration.
        let defaults = Settings::default();
        let default_dir = Path::new(defaults.text(Key::DataDirectory));
        if data_directory != default_dir
            && StoreId::DEFAULT_ROW.path(default_dir).try_exists()?
            && (!data_directory.try_exists()? || data_directory.canonicalize()? != default_dir.canonicalize()?)
        {
            return Err(io::Error::other("data_directory conflicts with the existing default store"));
        }
        fs::create_dir_all(data_directory)?;
        #[cfg(unix)]
        let owner = File::open(data_directory)?;
        // LockFileEx operates on byte ranges of files, not directories.
        #[cfg(windows)]
        let owner = open_lock_file(&data_directory.join(".instance.lock"))?;
        owner.try_lock().map_err(io::Error::from)?;
        Ok(owner)
    }

    #[cfg(test)]
    fn open(data_directory: &Path, create: bool) -> error::Result<Self> {
        Self::open_locked(Self::lock(data_directory)?, data_directory, create, false)
    }

    pub(crate) fn open_locked(owner: File, data_directory: &Path, create: bool, passive: bool) -> error::Result<Self> {
        let row_path = StoreId::DEFAULT_ROW.path(data_directory);
        let row = RowDirectory::open(&row_path, create)?;
        let kv_path = StoreId::KV.path(data_directory);
        // Never bootstrap a replacement metadata store for a live row WAL.
        let kv = if row.can_create_metadata() {
            KVStore::open(kv_path)
        } else {
            KVStore::open_existing(kv_path)
        }
        .map_err(kv_api::Error::from)?;
        let languages = sql::LanguageRegistry::new(Some(&plpgsql::Handler), &[])?;
        let store = Store::new(kv.clone());
        let main = if passive { row.follow(store, languages)? } else { row.start(store, languages)? };
        Ok(Self { main, kv, _data_directory: owner })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn instance_metadata_and_tablets_share_one_store_across_restart() {
        let directory = tempfile::tempdir().unwrap();
        let key = b"another-component/state";
        // A component can have local data before the main WAL is bootstrapped.
        {
            let metadata = KVStore::open(directory.path().join("1")).unwrap();
            let mut write = metadata.begin().unwrap();
            write.put(key, b"initial").unwrap();
            write.commit().unwrap();
        }
        let config = std::sync::Arc::new(variables::instance::Config::open(
            &directory.path().join("test.conf"), Default::default(),
        ).unwrap());
        let session = |main: &RowStore| {
            main.initialize().unwrap();
            let mut session = sql::Session::new(main.clone(), config.clone(), || false, 1);
            session.start(None).unwrap();
            session
        };
        {
            let instance = Instance::open(directory.path(), true).unwrap();
            let metadata = instance.kv.clone();
            assert_eq!(
                metadata.get(key).unwrap().as_deref(),
                Some(b"initial".as_slice())
            );
            let mut client = session(&instance.main);
            for statement in ["create table t (id bigint primary key)", "insert into t values (42)"] {
                client.query(statement.as_bytes(), None, false, |_, _, _| Ok(())).unwrap();
            }
            let mut write = metadata.begin().unwrap();
            write.put(key, b"updated").unwrap();
            write.commit().unwrap();
            instance.main.checkpoint().unwrap();
        }
        let instance = Instance::open(directory.path(), false).unwrap();
        assert_eq!(
            instance.kv.get(key).unwrap().as_deref(),
            Some(b"updated".as_slice())
        );
        let mut rows = Vec::new();
        session(&instance.main).query(b"select id from t", None, false, |_, batch, _| {
            rows.extend(batch);
            Ok(())
        }).unwrap();
        assert_eq!(rows, [vec![values::ScalarValue::bigint(42)]]);
    }
}
