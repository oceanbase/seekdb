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

use std::{ops::Deref, path::Path, sync::Arc};

use storage_engine::{DirectoryDurability, Error, SegmentSize, StorageDirectory, StorageEngine, StorageOptions};

/// Process-owned handles. Storage metadata shares the local KV instance.
pub(crate) struct Instance {
    pub(crate) main: Database,
    pub(crate) kv: kv::Store,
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
        let path = directory.metadata_path();
        let kv = if directory.can_create_metadata() {
            kv::Store::open(path)
        } else {
            kv::Store::open_existing(path)
        }.map_err(storage_metadata::Error::from)?;
        let main = Database::open(directory, kv.as_metadata())?;
        Ok(Self { main, kv })
    }
}

/// Shared handle for user tables and their indexes.
#[derive(Clone)]
pub(crate) struct Database(Arc<StorageEngine>);

impl Database {
    fn open(directory: StorageDirectory, metadata: storage_metadata::Store) -> Result<Self, Error> {
        let options = StorageOptions {
            wal_segment_size: SegmentSize::Standard,
            table_layout: tablet_storage::TableLayout::default(),
            directory_durability: DirectoryDurability::Required,
        };
        let engine = StorageEngine::open_directory(directory, options, metadata, &mut Default::default())?;
        Ok(Self(Arc::new(engine)))
    }
}

impl Deref for Database {
    type Target = StorageEngine;

    fn deref(&self) -> &StorageEngine {
        &self.0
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
            let metadata = kv::Store::open(directory.path().join("tablet")).unwrap();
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
                .transaction_engine()
                .begin(transaction::Isolation::ReadCommitted, false)
                .unwrap();
            let tablet = instance.main.stage_create_tablet(&tx).unwrap();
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
        instance.main.tablets().pin(tablet).unwrap();
    }
}
