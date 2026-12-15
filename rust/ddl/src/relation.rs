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
use catalog::{TableChange, TableName};

impl<S: catalog_storage::SchemaChange> Ddl<S> {
    pub fn create_table<'n, 'd>(
        &self,
        name: impl Into<TableName<'n>>,
        definition: impl Into<catalog::TableDefinition<'d>>,
    ) -> error::Result<()> {
        let name = name.into();
        let definition = definition.into();
        self.execute(|catalog| {
            catalog.require_vacant_table(name)?;
            let roots =
                self.stage_table_roots(&catalog, definition.schema, definition.indexes.len())?;
            catalog.stage_create_table(name, definition, &roots)?;
            Ok(())
        })
    }

    pub fn drop_table<'n>(&self, name: impl Into<TableName<'n>>) -> error::Result<()> {
        self.drop_tables(vec![name.into()], false, catalog::DropBehavior::Restrict)
    }

    pub fn drop_tables(
        &self,
        mut names: Vec<TableName<'_>>,
        if_exists: bool,
        behavior: catalog::DropBehavior,
    ) -> error::Result<()> {
        names.sort_unstable_by_key(|name| (name.schema, name.table));
        names.dedup_by_key(|name| (name.schema, name.table));
        self.execute(|catalog| {
            let mut roots = Vec::new();
            let mut locked = Vec::new();
            for name in names {
                match catalog.table(name) {
                    Err(catalog::Error::TableNotFound | catalog::Error::SchemaNotFound)
                        if if_exists =>
                    {
                        continue
                    }
                    result => {
                        let edit = result?;
                        roots.push(catalog::ObjectAddress::relation(edit.table().oid));
                        locked.push(edit);
                    }
                }
            }
            self.delete_objects(&catalog, &roots, behavior, &mut locked)
        })
    }

    pub fn rename_table(&self, from: TableName<'_>, to: TableName<'_>) -> error::Result<()> {
        self.execute(|catalog| {
            catalog
                .stage_rename_table(from, to)
                .map_err(error::Error::from)
        })
    }

    pub fn truncate_table<'n>(&self, name: impl Into<TableName<'n>>) -> error::Result<()> {
        self.execute(|catalog| {
            let name = name.into();
            let mut edit = catalog.table(name)?;
            let table = edit.table();
            let old = table.tablets().collect::<Vec<_>>();
            self.retire(&old)?;
            let new = self.stage_table_roots(&catalog, table.schema(), table.indexes.len())?;
            edit.replace_tablets(&new)?;
            catalog.stage_table(edit, TableChange::Storage)?;
            Ok(())
        })
    }
}
