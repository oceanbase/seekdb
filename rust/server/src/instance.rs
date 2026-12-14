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

use std::path::Path;
use std::sync::Arc;

use kv::{FileKV, KVStore};
use engine::kv::Store;
use engine::{Error, StorageDirectory, StorageEngine};

/// Process-owned handles. Storage metadata shares the local KV instance.
pub(crate) struct Instance {
    pub(crate) main: Arc<StorageEngine>,
    pub(crate) kv: KVStore,
}

impl Instance {
    pub(crate) fn open(path: &Path) -> Result<Self, Error> {
        Self::open_directory(path, true)
    }

    #[cfg(test)]
    pub(crate) fn open_existing(path: &Path) -> Result<Self, Error> {
        Self::open_directory(path, false)
    }

    fn open_directory(path: &Path, create: bool) -> Result<Self, Error> {
        let directory = StorageDirectory::open(path, create)?;
        // Each WAL determines whether its own metadata can be created.
        let kv_dir = StorageDirectory::open(&directory.metadata_path(), directory.can_create_metadata())?;
        let file = FileKV::open(&kv_dir.metadata_path(), kv_dir.can_create_metadata())?;
        let kv = KVStore::open_with_store(kv_dir, Store::new(file)).map_err(engine::kv::Error::from)?;
        let main = Arc::new(StorageEngine::open_directory(directory, Store::new(kv.clone()))?);
        Ok(Self { main, kv })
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
            let metadata = KVStore::open(directory.path().join("tablet")).unwrap();
            let mut write = metadata.begin().unwrap();
            write.put(key, b"initial").unwrap();
            write.commit().unwrap();
        }
        let tablet = {
            let instance = Instance::open(directory.path()).unwrap();
            let metadata = instance.kv.clone();
            assert_eq!(
                metadata.get(key).unwrap().as_deref(),
                Some(b"initial".as_slice())
            );
            let tx = instance.main
                .begin(engine::Isolation::ReadCommitted, false)
                .unwrap();
            let tablet = instance.main.stage_create_tablet(&tx).unwrap().id();
            instance.main.commit(&tx).unwrap();
            let mut write = metadata.begin().unwrap();
            write.put(key, b"updated").unwrap();
            write.commit().unwrap();
            instance.main.checkpoint().unwrap();
            tablet
        };
        let instance = Instance::open_existing(directory.path()).unwrap();
        assert_eq!(
            instance.kv.get(key).unwrap().as_deref(),
            Some(b"updated".as_slice())
        );
        instance.main.validate_tablet(tablet).unwrap();
    }
}
