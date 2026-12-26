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

use super::{Ddl, DropBehavior};
use catalog::{FunctionDefinition, Oid, TableName};

impl<S: catalog_storage::SchemaChange> Ddl<'_, S> {
    pub fn create_trigger_function(
        &self,
        name: TableName<'_>,
        program: catalog::TriggerProgram,
        replace: bool,
        definer: bool,
    ) -> error::Result<()> {
        self.execute(|catalog| Ok(catalog.stage_trigger_function(name, program, replace, definer)?))
    }

    pub fn create_trigger(
        &self,
        table: TableName<'_>,
        name: &str,
        definition: &catalog::TriggerDefinition<'_>,
    ) -> error::Result<()> {
        self.execute(|catalog| {
            if let Some(id) = catalog.stage_trigger(table, name, definition)? {
                self.with_catalog(|catalog| Ok(catalog.propagate_trigger(id, definition.replace)?))?;
            }
            Ok(())
        })
    }

    pub fn rename_trigger(&self, table: TableName<'_>, name: &str, dest: &str) -> error::Result<()> {
        self.execute(|catalog| Ok(catalog.rename_trigger(table, name, dest)?))
    }

    pub fn alter_trigger_mode(&self, table: TableName<'_>, change: catalog::TriggerChange<'_>) -> error::Result<()> {
        self.execute(|catalog| Ok(catalog.alter_trigger_mode(table, change)?))
    }

    pub fn drop_trigger(&self, table: TableName<'_>, name: &str) -> error::Result<bool> {
        self.execute(|catalog| {
            let Some(target) = catalog.trigger_for_drop(table, name)? else {
                return Ok(false);
            };
            self.delete_objects(&catalog, &[target], DropBehavior::Restrict, &mut [])?;
            Ok(true)
        })
    }

    pub fn register_extension(
        &self, name: &str, schema: &str, version: &str, relocatable: bool,
    ) -> error::Result<Option<Oid>> {
        self.execute(|catalog| Ok(catalog.register_extension(name, schema, version, relocatable)?
            .map(|(oid, _)| oid)))
    }

    pub fn require_language(&self, oid: Oid) -> error::Result<()> {
        // A read-only invocation can check USAGE but cannot create an
        // object with default grants. Keep the language lock and ACL check
        // without taking the DDL lock that pins grant recipients.
        let snapshot = if self.storage.is_read_only() {
            self.storage.view()?
        } else {
            self.catalog_snapshot()?
        };
        Ok(self.catalog_edit(snapshot.as_ref())?.require_language(oid)?)
    }

    pub fn install_language(&self, package: &catalog::LanguagePackage) -> error::Result<bool> {
        self.execute(|catalog| Ok(catalog.install_language(package)?))
    }

    pub fn install_extension(
        &self,
        module: &catalog::NativeExtension,
        schema: &str,
    ) -> error::Result<bool> {
        self.execute(|catalog| Ok(catalog.install_extension(module, schema)?))
    }

    pub fn drop_extension(
        &self,
        name: &str,
        behavior: DropBehavior,
        path: catalog::SearchPath<'_>,
    ) -> error::Result<Option<Vec<String>>> {
        self.execute(|catalog| {
            let Some(target) = catalog.extension_for_drop(name)? else { return Ok(None) };
            self.delete_with_notices(&catalog, &[target], behavior, &mut [], path).map(Some)
        })
    }

    pub fn create_aggregate(&self, name: TableName<'_>, spec: catalog::AggregateSpec) -> error::Result<()> {
        self.execute(|catalog| Ok(catalog.stage_aggregate(name, spec)?))
    }

    pub fn create_function(
        &self,
        name: TableName<'_>,
        def: FunctionDefinition,
        extension: Option<Oid>,
    ) -> error::Result<()> {
        self.execute(|catalog| self.rebuild_record_indexes(catalog.stage_function(name, def, extension)?))
    }

    pub fn alter_function(&self, oid: Oid, change: catalog::FunctionChange<'_>) -> error::Result<()> {
        self.execute(|catalog| Ok(catalog.alter_function(oid, change)?))
    }

    pub fn drop_function(&self, oid: Oid, behavior: DropBehavior) -> error::Result<()> {
        self.execute(|catalog| {
            let target = catalog.function_for_drop(oid)?;
            self.delete_objects(&catalog, &[target], behavior, &mut [])
        })
    }
}
