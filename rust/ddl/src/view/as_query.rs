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

//! Query-backed relations. SQL provides the query tree, output types and row execution.
use binding::declaration::table_name;
use crate::command::QuerySource;
use crate::host::{Outcome, QueryPlan, StatementAccess};
use crate::notices::Notices;
use crate::Ddl;
use catalog_types::{
    change::FIRST_USER_COLUMN_ID,
    column_history::{ColumnDefinition, ColumnKind},
    native_table::{row_id, VersionedColumns},
};
use parser::TableReference;
use std::collections::BTreeSet;

pub(crate) fn view(
    access: &impl StatementAccess,
    ddl: &Ddl<'_, impl catalog_storage::SchemaChange>,
    target: TableReference<'_>,
    columns: &[parser::Node],
    query: crate::command::QuerySource<'_>,
    replace: bool,
    options: &[catalog::RelationOption<'_>],
    notices: &mut Notices,
) -> error::Result<()> {
    let resolver = access.resolver()?;
    let mut name = resolver.creation_target(table_name(target)?)?;
    let mut tree = access.analyze_view(query)?;
    if let Some((schema, kind, relation)) = resolver.temporary_view_dependency(name.schema, &tree)? {
        notices.detail(
            format!(r#"view "{}" will be a temporary view"#, name.table),
            format!("It depends on temporary {kind} {relation}."),
        );
        if target.schema.is_some() {
            return Err(sql_error::Diagnostic::error(
                sql_error::SqlState::INVALID_TABLE_DEFINITION,
                "cannot create temporary relation in non-temporary schema",
            )
            .into());
        }
        name.schema = schema;
    }
    if columns.len() > tree.projection.len() {
        return Err(sql_error::Diagnostic::error(
            sql_error::SqlState::SYNTAX_ERROR,
            "CREATE VIEW specifies more column names than columns",
        )
        .into());
    }
    // Explicit column names replace a prefix of the SELECT target list.
    for (target, alias) in tree.projection.iter_mut().zip(columns) {
        target.display_name = alias.as_text().to_vec().into();
        target.explicit_alias = true;
    }
    let mut names = BTreeSet::new();
    for target in &tree.projection {
        if !names.insert(target.display_name.as_ref()) {
            return Err(sql_error::Diagnostic::error(
                sql_error::SqlState::DUPLICATE_COLUMN,
                format!("column \"{}\" specified more than once", String::from_utf8_lossy(&target.display_name)),
            )
            .into());
        }
    }
    ddl.create_view(name, tree, replace, options)
}

fn layout<'a>(
    resolver: catalog::Resolver<'_, '_>,
    aliases: &[parser::Node],
    outputs: impl ExactSizeIterator<Item = (&'a [u8], &'a sql_types::SqlType)>,
) -> error::Result<VersionedColumns> {
    if aliases.len() > outputs.len() {
        return Err(sql_error::Diagnostic::error(
            sql_error::SqlState::SYNTAX_ERROR,
            "too many column names were specified",
        )
        .into());
    }
    let mut columns = vec![row_id()];
    let mut seen = BTreeSet::new();
    for (slot, (name, ty)) in outputs.enumerate() {
        let name = aliases.get(slot).map_or(name, parser::Node::as_text);
        crate::types::check_column_name(name)?;
        if !seen.insert(name) {
            return Err(sql_error::Diagnostic::error(
                sql_error::SqlState::DUPLICATE_COLUMN,
                "column already exists",
            )
            .into());
        }
        let ty = ty.clone();
        let (kind, size) = if ty.builtin().is_some() || ty.is_named_enum() || ty.is_domain() {
            crate::types::storage_type(ty.clone())?
        } else {
            resolver.composite_fields(ty.oid())?;
            (ColumnKind::Composite, u16::MAX.into())
        };
        let mut definition =
            ColumnDefinition::for_create(FIRST_USER_COLUMN_ID + slot as i64, name.to_vec(), kind, size, 0, true);
        if kind == ColumnKind::Composite || ty.is_named_enum() || ty.is_domain() {
            definition.sql_type = Some(ty);
        }
        columns.push(definition);
    }
    row_store::RowCodec::validate_layout(&columns)?;
    Ok(VersionedColumns::initial(columns))
}

/// The target is private to DDL. SQL needs the source and EXPLAIN options
/// when describing a prepared statement or checking a routine body.
pub struct CreateAs<'sql> {
    pub(crate) target: TableReference<'sql>,
    pub(crate) explain: Option<parser::query::PgExplainOptions>,
    if_not_exists: bool,
    query: QuerySource<'sql>,
    aliases: &'sql [parser::Node],
    data: bool,
    pub(crate) on_commit: parser::OnCommit,
    unlogged: bool,
    storage: Vec<catalog::RelationOption<'sql>>,
}

impl<'sql> CreateAs<'sql> {
    pub(crate) fn table(syntax: parser::CreateTableSyntax<'sql>, source: &'sql [u8]) -> error::Result<Self> {
        let query = syntax.query.ok_or_else(sql_error::syntax)?;
        if syntax.partition.is_some() || !syntax.elements.is_empty() || !syntax.inherits.is_empty() {
            return Err(sql_error::unsupported());
        }
        let storage = crate::table::options::bind(syntax.storage, false, false)?;
        let target = crate::table::create::table_target(syntax.name, syntax.temporary, syntax.unlogged)?;
        Ok(Self {
            target,
            query: QuerySource { node: query.statement, source },
            explain: None,
            if_not_exists: syntax.if_not_exists,
            aliases: query.aliases,
            data: query.data,
            on_commit: syntax.on_commit,
            unlogged: syntax.unlogged,
            storage,
        })
    }

    pub fn query(&self) -> QuerySource<'sql> {
        self.query
    }

    pub fn explain(&self) -> Option<parser::query::PgExplainOptions> {
        self.explain
    }

    pub(crate) fn plan_only(&self) -> bool {
        self.explain.is_some_and(|options| !options.analyze)
    }

    pub(crate) fn execute<A: StatementAccess>(
        self,
        access: &A,
        ddl: &Ddl<'_, impl catalog_storage::SchemaChange>,
        notices: &mut Notices,
    ) -> error::Result<(Outcome<A::Output>, Option<catalog::Oid>)> {
        let resolver = access.resolver()?;
        let target = table_name(self.target)?;
        // A plain EXPLAIN can be the session's first reference to pg_temp.
        // Looking for an existing target must not allocate a namespace.
        let name = if self.plan_only() && target.schema == "pg_temp" {
            target
        } else {
            resolver.creation_target(target)?
        };
        let skipped = |notices: &mut Notices, planned| {
            crate::notices::relation_exists(name.table, self.if_not_exists, notices)?;
            Ok((Outcome::Skipped { explain: self.explain, planned }, None))
        };
        // A normal SELECT must still be analyzed when the target exists.
        // EXECUTE and EXPLAIN skip before resolving the prepared statement or source.
        let skip_early = self.explain.is_some() || self.query.node.execution_arguments().is_some();
        if self.if_not_exists && skip_early && resolver.relation(name)?.is_some() {
            return skipped(notices, false);
        }
        let mut plan = access.plan(self.query, self.explain)?;
        if self.if_not_exists && !skip_early && resolver.relation(name)?.is_some() {
            return skipped(notices, true);
        }
        let schema = layout(resolver, self.aliases, plan.columns())?;
        // Freeze the source's EXPLAIN labels before publishing any target.
        let execute = plan.execution()?;
        if self.plan_only() {
            return execute(None).map(|output| (Outcome::Query(output), None));
        }
        let result = ddl.storage.with_savepoint(|| {
            let oid = ddl.create_table(name, catalog::TableDefinition {
                unlogged: self.unlogged,
                options: &self.storage,
                ..(&schema).into()
            })?;
            Ok((Outcome::Query(execute(self.data.then_some(name))?), Some(oid)))
        });
        match result {
            Err(error) if matches!(error.downcast_ref(), Some(catalog::Error::TableExists)) => {
                skipped(notices, true)
            }
            other => other,
        }
    }
}
