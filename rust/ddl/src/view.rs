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

//! Views have no storage roots to allocate or retire.
use super::{Ddl, DropBehavior};
use catalog::TableName;

impl<S: catalog_storage::SchemaChange> Ddl<'_, S> {
    pub fn create_view(
        &self,
        name: TableName<'_>,
        query: query::Query<'_>,
        replace: bool,
        options: &[catalog::RelationOption<'_>],
    ) -> error::Result<()> {
        self.execute(|catalog| {
            let change = catalog.stage_create_view(name, query, replace, options)?;
            self.rebuild_record_indexes(self.project_records(&catalog, change)?)
        })
    }

    pub fn alter_view(
        &self,
        name: TableName<'_>,
        change: catalog::ViewChange<'_>,
    ) -> error::Result<()> {
        self.execute(|catalog| Ok(catalog.stage_alter_view(name, change)?))
    }

    pub fn change_insert_rule(
        &self,
        view: TableName<'_>,
        rule: &str,
        target: Option<TableName<'_>>,
        update: bool,
    ) -> error::Result<()> {
        self.execute(|catalog| {
            match target {
                Some(table) => catalog.stage_insert_rule(view, rule, table, update)?,
                None => catalog.drop_rule(view, rule)?,
            }
            Ok(())
        })
    }

    pub fn materialize_view(&self, name: TableName<'_>, query: query::Query<'_>, data: bool) -> error::Result<()> {
        self.execute(|edit| Ok(edit.materialize_view(name, query, data)?))
    }

    pub fn prepare_refresh(&self, name: TableName<'_>, data: bool, concurrently: bool)
        -> error::Result<(catalog::Oid, query::Query<'static>, catalog::Table, bool)>
    {
        self.execute(|catalog| {
            let (mut edit, owner, definition, populated) = catalog.refresh_target(name, concurrently)?;
            let table = edit.table();
            self.check_pending_triggers(table.oid, name.table, "REFRESH MATERIALIZED VIEW")?;
            self.retire(&table.tablets().collect::<Vec<_>>())?;
            let new = self.stage_table_roots(&catalog, table.schema(), table.indexes.len())?;
            edit.replace_tablets(&new)?;
            let target = edit.table().clone();
            catalog.stage_refresh(edit, data)?;
            Ok((owner, definition, target, populated))
        })
    }

    pub fn drop_materialized_views(
        &self, names: Vec<TableName<'_>>, if_exists: bool, behavior: DropBehavior, path: catalog::SearchPath<'_>,
    ) -> error::Result<Vec<String>> {
        self.drop_relations(names, if_exists, behavior, path, |catalog, name| {
            catalog.lock_materialized_view_for_drop(name)
        })
    }

    pub fn drop_views(
        &self,
        names: Vec<TableName<'_>>,
        if_exists: bool,
        behavior: DropBehavior,
        path: catalog::SearchPath<'_>,
    ) -> error::Result<Vec<String>> {
        self.drop_relations(names, if_exists, behavior, path, |catalog, name| {
            catalog.lock_view_for_drop(name)
        })
    }
}
