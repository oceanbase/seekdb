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

//! View definitions, rewrite rules and storage replacement for materialized views.
pub(crate) mod as_query;
pub(crate) mod rule;

use super::Ddl;
use catalog::TableName;

impl<S: catalog_storage::SchemaChange> Ddl<'_, S> {
    pub(crate) fn create_view(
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

    pub(crate) fn alter_view(
        &self,
        name: TableName<'_>,
        change: catalog::ViewChange<'_>,
    ) -> error::Result<()> {
        self.execute(|catalog| Ok(catalog.stage_alter_view(name, change)?))
    }

    pub(crate) fn create_statement_rule(
        &self, source: TableName<'_>, name: &str, replace: bool, rule: catalog::StatementRule<TableName<'_>>,
    ) -> error::Result<()> {
        self.execute(|catalog| Ok(catalog.stage_statement_rule(source, name, replace, rule)?))
    }

    pub(crate) fn create_view_rule(
        &self, view: TableName<'_>, name: &str, target: TableName<'_>, replace: bool, action: catalog::ViewRule,
    ) -> error::Result<()> {
        self.execute(|catalog| Ok(catalog.stage_view_rule(view, name, target, replace, action)?))
    }

    pub(crate) fn create_row_rule(
        &self, owner: TableName<'_>, name: &str, target: Option<TableName<'_>>,
        update: bool, delete_column: Option<&str>, fields: Vec<(bool, query::Expr)>,
        insert: Option<catalog::RuleInsert>,
    ) -> error::Result<()> {
        self.execute(|catalog| Ok(catalog.stage_row_rule(owner, name, target, update, delete_column, fields, insert)?))
    }

    pub(crate) fn drop_rule(&self, view: TableName<'_>, rule: &str, behavior: catalog::DropBehavior) -> error::Result<()> {
        self.execute(|catalog| Ok(catalog.drop_rule(view, rule, behavior)?))
    }

    pub(crate) fn create_insert_rule(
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

    fn materialize_view(&self, name: TableName<'_>, query: query::Query<'_>, data: bool) -> error::Result<()> {
        self.execute(|edit| Ok(edit.materialize_view(name, query, data)?))
    }

    pub(crate) fn refresh_materialized_view(
        &self,
        runtime: &impl crate::host::Execution,
        name: TableName<'_>,
        data: bool,
        concurrently: bool,
    ) -> error::Result<()> {
        use sql_error::{Diagnostic, SqlState};
        self.storage.with_savepoint(|| {
            let (owner, query, mut target, populated) = self.with_catalog(|catalog| {
                let (mut edit, owner, definition, populated) = catalog.refresh_target(name, concurrently)?;
                let table = edit.table();
                self.check_relation_use(table.oid, name.table, "REFRESH MATERIALIZED VIEW")?;
                self.retire(&table.tablets().collect::<Vec<_>>())?;
                let new = self.stage_table_roots(&catalog, table.schema(), table.indexes.len())?;
                edit.replace_tablets(&new)?;
                let target = edit.table().clone();
                catalog.stage_refresh(edit, data)?;
                Ok((owner, definition, target, populated))
            })?;
            if concurrently && !populated {
                return Err(Diagnostic::error(
                    SqlState::FEATURE_NOT_SUPPORTED,
                    "CONCURRENTLY cannot be used when the materialized view is not populated",
                )
                .into());
            }
            if concurrently && !data {
                return Err(Diagnostic::error(
                    SqlState::SYNTAX_ERROR,
                    "REFRESH options CONCURRENTLY and WITH NO DATA cannot be used together",
                )
                .into());
            }
            if !data {
                return Ok(());
            }
            runtime.with_maintenance(owner, |maintenance| {
                // Refresh eligibility depends on the simplified predicate, not
                // just the presence of a WHERE clause in the original definition.
                for index in &mut target.indexes {
                    crate::index::simplify_predicate(maintenance, &mut index.predicate)?;
                }
                if concurrently && !target.indexes.iter().any(|index| {
                    index.ready && index.unique && !index.exclusion && index.predicate.is_none()
                        && !index.parts.iter().any(|part| matches!(part, catalog::IndexPart::Expression(..)))
                }) {
                    let mut error = Diagnostic::error(SqlState::OBJECT_NOT_IN_PREREQUISITE_STATE,
                        format!(r#"cannot refresh materialized view "{}.{}" concurrently"#, name.schema, name.table));
                    error.hint = Some("Create a unique index with no WHERE clause on one or more columns of the materialized view.".into());
                    return Err(error.into());
                }
                maintenance.populate(target, query)
            })
        })
    }
}
