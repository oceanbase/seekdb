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
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};

use kv_api::Store;
use kv::KVStore;
use sql::{RowDirectory, RowStore};
use variables::{Key, Settings};

/// Keep the same inode across restarts. Only the lock owner may change the PID.
pub(crate) struct InstanceLock(File);

impl InstanceLock {
    pub(crate) fn acquire() -> io::Result<Self> {
        fs::create_dir_all("run")?;
        let mut file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW)
            .open("run/instance.lock")?;
        file.try_lock()?;
        file.set_len(0)?;
        writeln!(file, "{}", std::process::id())?;
        Ok(Self(file))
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
        let owner = File::open(data_directory)?;
        owner.try_lock().map_err(io::Error::from)?;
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
        let main = row.start(Store::new(kv.clone()), languages)?;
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
