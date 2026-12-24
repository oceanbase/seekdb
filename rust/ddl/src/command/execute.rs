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

//! Execute one command inside the caller's transaction. A retry must lower a fresh command.
use binding::declaration::table_name;
use super::{Command, Operation};
use crate::host::*;
use crate::notices::*;
use crate::routine::{support, trigger};
use crate::table::alter_table;
use crate::types::{cast, type_drop};
use crate::view::{as_query, rule};
use crate::{extension, index, opclass, partition, privileges, routine, schema, statistics, table, Ddl};
use catalog_storage::SchemaChange;

impl<'sql> Command<'sql> {
    pub fn execute<S, R>(
        self,
        ddl: &Ddl<'_, S>,
        env: StatementOptions<'_>,
        runtime: &mut R,
        notices: &mut Notices,
    ) -> error::Result<Outcome<R::Output>>
    where
        S: SchemaChange,
        R: Effects + Routines + Execution,
    {
        use Operation::*;
        let plan_only = self.plan_only();
        let action = self.on_commit();
        let lookup = |target| -> error::Result<Option<catalog::Oid>> {
            let snapshot = ddl.storage.view()?;
            let resolver = ddl.catalog.resolver(snapshot.as_ref()).with_search_path(ddl.path);
            Ok(resolver.relation(table_name(target)?)?.map(|table| table.oid()))
        };
        let mut register = None;
        if let Some((target, if_not_exists, action @ (parser::OnCommit::Drop | parser::OnCommit::DeleteRows))) =
            action
        {
            if !if_not_exists || lookup(target)?.is_none() {
                register = Some((target, action));
            }
        }
        let register_action = |runtime: &mut R| -> error::Result<()> {
            if let Some((target, action)) = register {
                runtime.on_commit(lookup(target)?.ok_or_else(sql_error::invalid_row)?, action);
            }
            Ok(())
        };
        let tag = match self.0 {
            Statistics(command) => {
                runtime.with_resolver(|resolver| statistics::execute(runtime, ddl, resolver, command, notices))?
            }
            Policy(target, action, source) => privileges::policy(ddl, runtime, target, action, source)?,
            Privileges(syntax) => privileges::privileges(ddl, &env, syntax, notices)?,
            RoleMembership(syntax) => privileges::membership(ddl, &env, syntax, notices)?,
            Role(command) => command.execute(ddl, runtime, &env, notices)?,
            Database(command) => command.execute(ddl, &env, notices)?,
            Sequence(sequence) => sequence.execute(ddl, notices)?,
            CreateSchema { name, if_absent, elements, source, .. } => {
                let name = if name.is_empty() { env.current_user } else { name };
                schema::create(runtime, ddl, name, if_absent, elements, source, notices)?;
                "CREATE SCHEMA"
            }
            SchemaOwner { name, owner } => {
                ddl.change_schema_owner(name, owner)?;
                "ALTER SCHEMA"
            }
            RenameSchema { name, dest } => {
                ddl.rename_schema(name, dest)?;
                "ALTER SCHEMA"
            }
            DropSchema { names, behavior, if_exists } => {
                schema::drop(ddl, names, behavior, if_exists, notices)?;
                "DROP SCHEMA"
            }
            AlterViewOptions(target, changes) => {
                ddl.alter_view_options(ddl.lookup_name(target)?, &changes)?;
                "ALTER VIEW"
            }
            AlterView { target, change } => {
                ddl.alter_view(ddl.lookup_name(target)?, change)?;
                "ALTER VIEW"
            }
            CreateView { options, replace, target, columns, query } => {
                as_query::view(&runtime.access()?, ddl, target, columns, query, replace, &options, notices)?;
                "CREATE VIEW"
            }
            RefreshMaterializedView(target, data, concurrently) => {
                ddl.refresh_materialized_view(runtime, ddl.lookup_name(target)?, data, concurrently)?;
                "REFRESH MATERIALIZED VIEW"
            }
            CreateAs(command) => {
                let result = command.execute(&runtime.access()?, ddl, notices)?;
                if !plan_only && matches!(&result, Outcome::Query(_)) {
                    register_action(runtime)?;
                }
                return Ok(result);
            }
            CreatePartition { on_commit: _, storage, partition, options, unlogged, target, parent, bound } => {
                partition::execute(
                    ddl, runtime, ddl.lookup_name(parent)?, table_name(target)?,
                    partition::Action::Create { bound, unlogged, options, partition, storage: &storage },
                    notices,
                )?;
                register_action(runtime)?;
                "CREATE TABLE"
            }
            Support(syntax) => ddl.resolve(|resolver| {
                support::execute(ddl, resolver, |value, ty| runtime.validate_input(value, ty), syntax, notices)
            })?,
            StatementRule(rule) => {
                runtime.with_resolver(|resolver| rule::create_statement_rule(runtime, ddl, resolver, rule))?;
                "CREATE RULE"
            }
            ViewRule(rule) => {
                runtime.with_resolver(|resolver| rule::create_view_rule(runtime, ddl, resolver, rule))?;
                "CREATE RULE"
            }
            Rule(rule) => rule::row(runtime, ddl, rule, notices)?,
            Maintenance { table, vacuum, analyze, full, columns } => {
                let Some(target) = env.statistics_target else {
                    return Err(catalog::Error::InvalidCatalog.into());
                };
                let mut maintain = |name: catalog::TableName<'_>| -> error::Result<()> {
                    if full {
                        ddl.vacuum_full(name, &columns)?;
                    }
                    if !ddl.maintain_table(name, &columns, analyze.then_some(target))? {
                        let operation = if vacuum { "vacuum" } else { "analyze" };
                        notices.warning(
                            sql_error::SqlState::WARNING,
                            format!(r#"permission denied to {operation} "{}", skipping it"#, name.table),
                        );
                    }
                    Ok(())
                };
                if let Some(table) = table {
                    maintain(ddl.lookup_name(table)?)?;
                } else {
                    let snapshot = ddl.storage.view()?;
                    let resolver = ddl.catalog.resolver(snapshot.as_ref()).with_search_path(ddl.path);
                    for (schema, table) in resolver.maintenance_tables(ddl.actor)? {
                        maintain(catalog::TableName { schema: &schema, table: &table })?;
                    }
                }
                if vacuum {
                    "VACUUM"
                } else {
                    "ANALYZE"
                }
            }
            Comment(target, object, text) => {
                let snapshot = ddl.storage.view()?;
                let resolver = ddl.catalog.resolver(snapshot.as_ref()).with_search_path(ddl.path);
                let name = table_name(target)?;
                let relation = resolver.relation(name)?.ok_or_else(|| sql_error::missing_relation(name.table))?;
                ddl.comment(relation.name(), object, text)?;
                "COMMENT"
            }
            CommentFunction(reference, text) => {
                let snapshot = ddl.storage.view()?;
                let resolver = ddl.catalog.resolver(snapshot.as_ref()).with_search_path(ddl.path);
                let oid = crate::routine::function_reference(resolver, reference, notices)?;
                ddl.alter_function(oid, catalog::FunctionChange::CommentFunction(text))?;
                "COMMENT"
            }
            CommentDomain(target, constraint, text) => {
                let snapshot = ddl.storage.view()?;
                let resolver = ddl.catalog.resolver(snapshot.as_ref()).with_search_path(ddl.path);
                let (_, ty) = resolver.resolve_domain(table_name(target)?)?;
                ddl.comment_domain(ty.oid(), constraint, text)?;
                "COMMENT"
            }
            Cast(syntax, behavior) => {
                let snapshot = ddl.storage.view()?;
                let resolver = ddl.catalog.resolver(snapshot.as_ref()).with_search_path(ddl.path);
                cast::execute(ddl, resolver, syntax, behavior, notices)?
            }
            BinaryOperator(syntax, behavior) => {
                let snapshot = ddl.storage.view()?;
                let resolver = ddl.catalog.resolver(snapshot.as_ref()).with_search_path(ddl.path);
                opclass::binary_operator(ddl, resolver, syntax, behavior, notices)?
            }
            OperatorClass(syntax, behavior) => {
                let snapshot = ddl.storage.view()?;
                let resolver = ddl.catalog.resolver(snapshot.as_ref()).with_search_path(ddl.path);
                opclass::execute(ddl, resolver, syntax, behavior, notices)?
            }
            Block(language, source, span) => {
                runtime.run_inline(language, source, span, notices)?;
                "DO"
            }
            Trigger(syntax) => {
                let snapshot = ddl.storage.view()?;
                let resolver = ddl.catalog.resolver(snapshot.as_ref()).with_search_path(ddl.path);
                trigger::execute(runtime, env.superuser, ddl, resolver, syntax, notices)?
            }
            Call(name, args) => {
                runtime.call_procedure(name, args, notices)?;
                "CALL"
            }
            Function(functions, behavior) => {
                routine::commands(ddl, runtime, functions, behavior, notices, env.superuser)?
            }
            Type(command) => command.execute(ddl, runtime, notices)?,
            DropType { targets, behavior, if_exists, domain } => {
                type_drop::execute(ddl, targets, behavior, domain, if_exists, notices)?
            }
            CreateTyped(target, ty) => {
                ddl.resolve(|resolver| {
                    let name = resolver.creation_target(table_name(target)?)?;
                    ddl.create_typed_table(name, crate::types::type_source(resolver, ty)?)
                })?;
                "CREATE TABLE"
            }
            CreateTable(table) => {
                table::create_table(runtime, ddl, table, notices, None)?;
                register_action(runtime)?;
                "CREATE TABLE"
            }
            ClusterTable(table, index) => {
                ddl.cluster_table(ddl.lookup_name(table)?, index)?;
                "CLUSTER"
            }
            AttachIndex { parent, child, if_exists } => {
                match ddl.lookup_name(parent) {
                    Err(error)
                        if if_exists && matches!(error.downcast_ref(), Some(catalog::Error::TableNotFound)) =>
                    {
                        missing_relation(notices, parent.name);
                    }
                    Err(error) if matches!(error.downcast_ref(), Some(catalog::Error::TableNotFound)) => {
                        return Err(sql_error::missing_relation(&String::from_utf8_lossy(parent.name)));
                    }
                    result => {
                        let parent = result?;
                        let child = ddl.lookup_name(child).map_err(|error| {
                            if matches!(error.downcast_ref(), Some(catalog::Error::TableNotFound)) {
                                sql_error::missing_relation(&String::from_utf8_lossy(child.name))
                            } else {
                                error
                            }
                        })?;
                        ddl.attach_index(parent, child)?;
                    }
                }
                "ALTER INDEX"
            }
            ReindexSchema(schema) => {
                ddl.reindex_schema(schema)?;
                "REINDEX"
            }
            ReindexRelation { name: relation, table, concurrently } => {
                let name = ddl.lookup_name(relation).map_err(|error| {
                    if matches!(error.downcast_ref(), Some(catalog::Error::TableNotFound)) {
                        sql_error::missing_relation(&String::from_utf8_lossy(relation.name))
                    } else {
                        error
                    }
                })?;
                if table {
                    ddl.reindex_table(name, concurrently)?;
                } else {
                    ddl.reindex(name, concurrently)?;
                }
                "REINDEX"
            }
            TruncateTable { tables, restart, cascade } => {
                let names = tables
                    .into_iter()
                    .map(|(table, only)| ddl.lookup_name(table).map(|name| (name, only)))
                    .collect::<error::Result<Vec<_>>>()?;
                for name in ddl
                    .truncate_tables(&names, restart, cascade, |oid, before| runtime.fire_truncate(oid, before))?
                {
                    notices.push((
                        sql_error::SqlState::SUCCESSFUL_COMPLETION,
                        format!(r#"truncate cascades to table "{name}""#),
                    ));
                }
                "TRUNCATE TABLE"
            }
            AlterTable { table, actions } => {
                use crate::table::alter::AlterTableCmd;
                let index = matches!(
                    actions.commands.first(),
                    Some(
                        AlterTableCmd::Attribute(catalog::AttributeChange { index: true, .. })
                            | AlterTableCmd::Rename { index: true, .. }
                    )
                );
                let view = actions.origin == crate::table::alter::AlterOrigin::View;
                alter_table::execute(ddl, runtime, table, actions, notices)?;
                if index {
                    "ALTER INDEX"
                } else if view {
                    "ALTER VIEW"
                } else {
                    "ALTER TABLE"
                }
            }
            CreateExtension { name, schema, if_absent } => {
                extension::create(ddl, runtime, notices, name, schema, if_absent, env.superuser)?;
                "CREATE EXTENSION"
            }
            DropExtension { name, if_exists, behavior } => {
                extension::drop(ddl, name, if_exists, behavior, notices)?;
                "DROP EXTENSION"
            }
            CreateIndex(index) => {
                let kind = if index.nulls_not_distinct {
                    crate::IndexKind::UniqueNullsNotDistinct
                } else if index.unique {
                    crate::IndexKind::Unique
                } else {
                    crate::IndexKind::Ordinary
                };
                let build = index::create(ddl, runtime, index, kind, notices)?;
                return Ok(Outcome::Index(build));
            }
            DropRelations(drop) => {
                let objects = drop.execute(ddl, |message| {
                    notices.push((sql_error::SqlState::SUCCESSFUL_COMPLETION, message));
                })?;
                report_dropped(objects, notices);
                drop.tag()
            }
        };
        Ok(Outcome::Command(tag))
    }
}
