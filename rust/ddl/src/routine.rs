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
    pub fn create_extension(&self, name: &str, schema: &str, version: &str, relocatable: bool) -> error::Result<Oid> {
        self.execute(|catalog| Ok(catalog.create_extension(name, schema, version, relocatable)?))
    }

    pub fn drop_extension(&self, oid: Oid, behavior: DropBehavior) -> error::Result<()> {
        self.execute(|catalog| {
            let target = catalog.extension_for_drop(oid)?;
            self.delete_objects(&catalog, &[target], behavior, &mut [])
        })
    }

    pub fn create_trigger_function(
        &self,
        name: TableName<'_>,
        source: String,
        replace: bool,
    ) -> error::Result<()> {
        self.execute(|catalog| Ok(catalog.stage_trigger_function(name, source, replace)?))
    }

    pub fn create_trigger(
        &self,
        table: TableName<'_>,
        definition: catalog::TriggerDefinition<'_>,
    ) -> error::Result<()> {
        self.execute(|catalog| Ok(catalog.stage_trigger(table, definition)?))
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

    pub fn create_aggregate(&self, name: TableName<'_>, input: Oid, state: Oid, transition: Oid) -> error::Result<()> {
        self.execute(|catalog| Ok(catalog.stage_aggregate(name, input, state, transition)?))
    }

    pub fn create_function(
        &self,
        name: TableName<'_>,
        def: FunctionDefinition,
    ) -> error::Result<()> {
        self.execute(|catalog| self.rebuild_record_indexes(catalog.stage_function(name, def)?))
    }

    pub fn change_function_owner(&self, oid: Oid, to: &str) -> error::Result<()> {
        self.execute(|catalog| Ok(catalog.change_function_owner(oid, to)?))
    }

    pub fn comment_function(&self, oid: Oid, text: Option<&str>) -> error::Result<()> {
        self.execute(|catalog| Ok(catalog.stage_function_comment(oid, text)?))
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
