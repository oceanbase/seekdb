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
        source: String,
        commands: &catalog::TriggerProgram,
        replace: bool,
    ) -> error::Result<()> {
        self.execute(|catalog| Ok(catalog.stage_trigger_function(name, source, commands, replace)?))
    }

    pub fn create_trigger(
        &self,
        table: TableName<'_>,
        name: &str,
        function: Oid,
        event: i64,
        arguments: &[&str],
        old_table: Option<&str>,
        columns: &[&str],
        condition: Option<&str>,
        replace: bool,
        timing: Option<catalog::ConstraintTiming>,
    ) -> error::Result<()> {
        self.execute(|catalog| Ok(catalog.stage_trigger(table, name, function, event, arguments, old_table, columns, condition, replace, timing)?))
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

    pub fn create_function(
        &self,
        name: TableName<'_>,
        def: FunctionDefinition,
    ) -> error::Result<()> {
        self.execute(|catalog| self.rebuild_record_indexes(catalog.stage_function(name, def)?))
    }

    pub fn set_function_strict(&self, oid: Oid, strict: bool) -> error::Result<()> {
        self.execute(|catalog| Ok(catalog.set_function_strict(oid, strict)?))
    }

    pub fn drop_function(&self, oid: Oid, behavior: DropBehavior) -> error::Result<()> {
        self.execute(|catalog| {
            let target = catalog.function_for_drop(oid)?;
            self.delete_objects(&catalog, &[target], behavior, &mut [])
        })
    }
}
