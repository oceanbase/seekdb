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

use super::RowStore;
use catalog::ClusterCatalog;
use std::io;
use std::path::Path;
use std::time::Duration;

/// Validate the row directory before allowing creation of the metadata backend.
pub struct RowDirectory(engine::StorageDirectory);

impl RowDirectory {
    pub fn open(path: &Path, create: bool) -> error::Result<Self> {
        let directory = engine::StorageDirectory::open(path, create)?;
        ClusterCatalog::check_format(path, directory.can_create_metadata())?;
        Ok(Self(directory))
    }

    pub fn can_create_metadata(&self) -> bool {
        self.0.can_create_metadata()
    }

    pub fn start(self, metadata: kv_api::Store) -> error::Result<RowStore> {
        Ok(RowStore::from_directory(self.0, metadata)?)
    }
}

impl RowStore {
    pub(super) fn from_directory(
        directory: engine::StorageDirectory,
        metadata: kv_api::Store,
    ) -> Result<Self, engine::Error> {
        Ok(Self {
            cache: Default::default(),
            engine: std::sync::Arc::new(engine::StorageEngine::open_rows(directory, metadata.into())?),
            directory: Default::default(),
            connection: None,
            environment: Default::default(),
        })
    }

    pub fn initialize(&self) -> error::Result<()> {
        let catalog = ClusterCatalog;
        catalog.initialize(self.engine().as_ref())?;
        catalog.validate_storage_references(self.engine().as_ref())?;
        Ok(())
    }

    pub fn start_maintenance(
        &self,
        settings: impl Fn() -> (Duration, usize) + Send + 'static,
    ) -> io::Result<impl Drop> {
        self.engine()
            .start_maintenance("storage-maintenance", settings)
    }

    pub fn close_admission(&self) -> error::Result<()> {
        Ok(self.engine().close_admission()?)
    }

    pub fn transactions_drained(&self) -> error::Result<bool> {
        Ok(self.engine().transactions_drained()?)
    }

    pub fn checkpoint(&self) -> error::Result<u64> {
        Ok(self.engine().checkpoint()?)
    }
}
