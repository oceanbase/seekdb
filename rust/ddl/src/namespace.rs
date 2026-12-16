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

use super::Ddl;

impl<S: catalog_storage::SchemaChange> Ddl<S> {
    pub fn create_schema(&self, name: &str, if_absent: bool) -> error::Result<()> {
        self.execute(|catalog| {
            catalog
                .create_schema(name, if_absent)
                .map_err(error::Error::from)
        })
    }

    pub fn rename_schema(&self, name: &str, dest: &str) -> error::Result<()> {
        self.execute(|catalog| {
            catalog
                .rename_schema(name, dest)
                .map_err(error::Error::from)
        })
    }

    pub fn drop_schemas(
        &self,
        mut names: Vec<&str>,
        behavior: catalog::DropBehavior,
        if_exists: bool,
    ) -> error::Result<()> {
        names.sort_unstable();
        names.dedup();
        self.execute(|catalog| {
            let mut roots = Vec::new();
            for name in names {
                match catalog.lock_schema_for_drop(name) {
                    Err(catalog::Error::SchemaNotFound) if if_exists => continue,
                    value => roots.push(value?),
                }
            }
            self.delete_objects(&catalog, &roots, behavior, &mut [])
        })
    }

    pub fn create_database(&self, name: &str) -> error::Result<()> {
        self.execute_cluster(|catalog| {
            catalog
                .stage_create_database(name)
                .map_err(error::Error::from)
        })
    }

    pub fn drop_database(&self, name: &str) -> error::Result<()> {
        self.execute_cluster(|catalog| {
            let drop = catalog.prepare_drop_database(name)?;
            self.retire(drop.tablets())?;
            catalog
                .stage_drop_database(drop)
                .map_err(error::Error::from)
        })
    }
}
