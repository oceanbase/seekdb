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

    pub fn create_statement_rule(
        &self, source: TableName<'_>, name: &str, replace: bool, rule: catalog::StatementRule<TableName<'_>>,
    ) -> error::Result<()> {
        self.execute(|catalog| Ok(catalog.stage_statement_rule(source, name, replace, rule)?))
    }

    pub fn create_view_rule(
        &self, view: TableName<'_>, name: &str, target: TableName<'_>, replace: bool, action: catalog::ViewRule,
    ) -> error::Result<()> {
        self.execute(|catalog| Ok(catalog.stage_view_rule(view, name, target, replace, action)?))
    }

    pub fn create_row_rule(
        &self, owner: TableName<'_>, name: &str, target: Option<TableName<'_>>,
        update: bool, delete_column: Option<&str>, fields: Vec<(bool, query::Expr)>,
        insert: Option<catalog::RuleInsert>,
    ) -> error::Result<()> {
        self.execute(|catalog| Ok(catalog.stage_row_rule(owner, name, target, update, delete_column, fields, insert)?))
    }

    pub fn drop_rule(&self, view: TableName<'_>, rule: &str, behavior: catalog::DropBehavior) -> error::Result<()> {
        self.execute(|catalog| Ok(catalog.drop_rule(view, rule, behavior)?))
    }

    pub fn create_insert_rule(
        &self,
        view: TableName<'_>,
        rule: &str,
        target: TableName<'_>,
        update: bool,
        expressions: Vec<query::Expr>,
        images: Vec<catalog::ImageExpression>,
    ) -> error::Result<()> {
        self.execute(|catalog| Ok(catalog.stage_insert_rule(view, rule, target, update, expressions, images)?))
    }

    pub fn materialize(
        &self, name: TableName<'_>, query: query::Query<'_>, populated: bool,
    ) -> error::Result<()> {
        self.execute(|catalog| Ok(catalog.materialize(name, query, populated)?))
    }

    pub fn refresh_materialized_view(
        &self, name: TableName<'_>, populated: bool,
    ) -> error::Result<(catalog::Oid, query::Query<'static>)> {
        self.execute(|catalog| {
            let (mut edit, query) = catalog.lock_refresh(name)?;
            let table = edit.table();
            let oid = table.oid;
            let old = table.tablets().collect::<Vec<_>>();
            let roots = self.stage_table_roots(&catalog, table.schema(), table.indexes.len())?;
            edit.replace_tablets(&roots)?;
            catalog.stage_table(edit, catalog::TableChange::Storage)?;
            self.retire(&old)?;
            self.with_catalog(|edit| Ok(edit.set_populated(oid, populated)?))?;
            Ok((oid, query))
        })
    }

    pub fn drop_materialized_views(
        &self, names: Vec<TableName<'_>>, if_exists: bool, behavior: DropBehavior, path: catalog::SearchPath<'_>,
    ) -> error::Result<Vec<String>> {
        self.drop_relations(names, if_exists, behavior, path, |catalog, name| {
            catalog.lock_materialized_view_for_drop(name)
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
