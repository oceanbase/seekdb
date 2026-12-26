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

    pub fn follow(self, metadata: kv_api::Store, languages: crate::LanguageRegistry) -> error::Result<RowStore> {
        let engine = engine::DatabaseStore::open_follower(self.0, metadata)?;
        Ok(RowStore::attach(engine, languages))
    }

    pub fn install_image(&self, metadata: kv_api::Store, input: &mut dyn io::Read) -> error::Result<[u64; 5]> {
        Ok(self.0.install_image(metadata, input)?)
    }

    pub fn install_wal(&self, input: &mut dyn io::Read, through: Option<u64>) -> error::Result<[u64; 5]> {
        Ok(self.0.install_wal(input, through)?)
    }

    pub fn can_create_metadata(&self) -> bool {
        self.0.can_create_metadata()
    }

    pub fn start(self, metadata: kv_api::Store, languages: crate::LanguageRegistry) -> error::Result<RowStore> {
        Ok(RowStore::from_directory(self.0, metadata, languages)?)
    }
}

impl RowStore {
    pub(super) fn from_directory(
        directory: engine::StorageDirectory,
        metadata: kv_api::Store,
        languages: crate::LanguageRegistry,
    ) -> Result<Self, engine::Error> {
        Ok(Self::attach(engine::DatabaseStore::open_rows(directory, metadata)?, languages))
    }

    fn attach(storage: engine::DatabaseStore, languages: crate::LanguageRegistry) -> Self {
        Self {
            wasm: Default::default(),
            languages,
            cache: Default::default(),
            engine: std::sync::Arc::new(storage),
            directory: Default::default(),
            backends: Default::default(),
            connection: None,
        }
    }

    /// SQL and system components share compilation, never execution stores.
    pub fn set_wasm_runtime(&mut self, runtime: std::sync::Arc<wasm_runtime::Runtime>) {
        self.wasm = runtime;
    }

    pub fn validate_recovery(&self, following: bool) -> error::Result<()> {
        ClusterCatalog.validate_storage(self.engine().as_ref(), Some(super::compile_row_expression))?;
        if following && !ClusterCatalog.unlogged_relations(self.engine().as_ref())?.is_empty() {
            return Err(sql_error::unsupported());
        }
        Ok(())
    }

    pub fn physical_position(&self) -> error::Result<[u64; 5]> {
        Ok(self.engine().durable_position()?)
    }

    pub fn applied_position(&self) -> error::Result<(u64, u64)> {
        Ok(self.engine().recovery_progress()?)
    }

    pub fn export_physical(&self, from: Option<[u64; 5]>, output: &mut dyn io::Write) -> error::Result<[u64; 5]> {
        Ok(match from {
            None => self.engine().export_image(output)?,
            Some(start) => self.engine().export_wal(start, output)?,
        })
    }

    pub fn follow_wal(&self, input: &mut dyn io::Read) -> error::Result<[u64; 5]> {
        Ok(self.engine().follow_wal(input)?)
    }

    pub fn initialize(&self) -> error::Result<()> {
        self.initialize_with_password(None)
    }

    pub fn initialize_with_password(&self, password: Option<&str>) -> error::Result<()> {
        let catalog = ClusterCatalog;
        let verifier = password.map(|text| crate::session::scram_verifier(
            text, std::num::NonZeroU32::new(4096).unwrap(),
        )).transpose()?;
        catalog.initialize_with_password(self.engine().as_ref(), verifier)?;
        catalog.validate_storage(self.engine().as_ref(), Some(super::compile_row_expression))?;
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

impl RowStore {
    fn maintenance_transaction(
        &self,
        run: impl FnOnce(&engine::Transaction) -> error::Result<()>,
    ) -> error::Result<()> {
        let engine = self.engine();
        let tx = engine.begin(engine::Isolation::ReadCommitted, false)?;
        if let Err(error) = run(&tx) {
            engine.abort(&tx)?;
            return Err(error);
        }
        engine.commit(&tx)?;
        Ok(())
    }

    pub(super) fn discard_temporary(
        &self,
        database: catalog::DatabaseCatalog<'_>,
        namespace: &catalog::TemporaryNamespace,
    ) -> error::Result<()> {
        self.maintenance_transaction(|tx| {
            ddl::discard_temporary(database, self.engine().catalog_transaction(tx), namespace)
        })
    }

    pub fn discard_orphan_namespaces(&self) -> error::Result<()> {
        let snapshot = self.engine().snapshot(None)?;
        for (name, namespace) in ClusterCatalog.temporary_namespaces(&snapshot)? {
            let db = ClusterCatalog.database(&snapshot, &name)?
                .with_expression_compiler(super::compile_row_expression);
            self.discard_temporary(db, &namespace)?;
        }
        Ok(())
    }

    /// Restore all unlogged objects atomically before admitting sessions.
    pub fn reset_unlogged(&self) -> error::Result<()> {
        let engine = self.engine();
        let relations = ClusterCatalog.unlogged_relations(engine.as_ref())?;
        if relations.is_empty() {
            return Ok(());
        }
        self.maintenance_transaction(|tx| {
            for (database, schema, relation) in relations {
                let snapshot = engine.catalog_snapshot(tx)?;
                let db = ClusterCatalog.database(&snapshot, &database)?
                    .with_expression_compiler(super::compile_row_expression);
                ddl::reset_unlogged(db, engine.catalog_transaction(tx), &schema, relation)?;
            }
            Ok(())
        })
    }
}
