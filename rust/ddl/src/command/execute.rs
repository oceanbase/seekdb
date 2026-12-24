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
use super::{table_name, Command, Operation};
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
        R: Effects + Routines + index::Binding,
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
            CommentRole(name, text) => {
                ddl.comment_role(name, text)?;
                "COMMENT"
            }
            CreateRole { mut definition, sysid, password } => {
                definition.options.password = runtime.role_password(password, notices)?;
                if sysid {
                    notices.push((
                        sql_error::SqlState::SUCCESSFUL_COMPLETION,
                        "SYSID can no longer be specified".into(),
                    ));
                }
                if let Some(options) = env.self_grant {
                    for option in options.split(',').map(str::trim) {
                        match option {
                            "set" => definition.self_grant.set = Some(true),
                            "inherit" => definition.self_grant.inherit = Some(true),
                            _ => {}
                        }
                    }
                }
                ddl.create_role(definition)?;
                "CREATE ROLE"
            }
            AlterRole { name, mut options, password } => {
                options.password = runtime.role_password(password, notices)?;
                ddl.alter_role(name, options)?;
                "ALTER ROLE"
            }
            DropOwned(roles, behavior) => {
                let roles = roles.into_iter().map(|r| env.role_name(r)).collect::<Vec<_>>();
                report_dropped(ddl.drop_owned(&roles, behavior, ddl.path)?, notices);
                "DROP OWNED"
            }
            ReassignOwned(roles, target) => {
                let roles = roles.into_iter().map(|r| env.role_name(r)).collect::<Vec<_>>();
                ddl.reassign_owned(&roles, env.role_name(target))?;
                "REASSIGN OWNED"
            }
            DropRole { names, if_exists } => {
                let session = env.session_role;
                for name in ddl.drop_roles(session, &names, if_exists, ddl.path)? {
                    notices.push((
                        sql_error::SqlState::SUCCESSFUL_COMPLETION,
                        format!(r#"role "{name}" does not exist, skipping"#),
                    ));
                }
                "DROP ROLE"
            }
            RenameDatabase(name, dest) => {
                ddl.rename_database(name, dest)?;
                "ALTER DATABASE"
            }
            DatabaseOwner(name, owner) => {
                ddl.change_database_owner(name, env.role_name(owner))?;
                "ALTER DATABASE"
            }
            CreateDatabase { name } => {
                ddl.create_database(name)?;
                "CREATE DATABASE"
            }
            DropDatabase { name, if_exists, .. } => {
                if name == catalog::DEFAULT_DATABASE {
                    return Err(sql_error::unsupported());
                }
                if let Err(error) = ddl.drop_database(name) {
                    if !matches!(error.downcast_ref(), Some(catalog::Error::DatabaseNotFound)) {
                        return Err(error);
                    }
                    missing_object(
                        "database",
                        name,
                        sql_error::SqlState::INVALID_CATALOG_NAME,
                        if_exists,
                        notices,
                    )?;
                }
                "DROP DATABASE"
            }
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
            RenameRole { name, dest } => {
                ddl.rename_role(env.session_role, name, dest)?;
                "ALTER ROLE"
            }
            RenameSchema { name, dest } => {
                ddl.rename_schema(name, dest)?;
                "ALTER SCHEMA"
            }
            DropSchema { names, behavior, if_exists } => {
                let (missing, dropped) = ddl.drop_schemas(names, behavior, if_exists, ddl.path)?;
                for name in missing {
                    missing_object("schema", name, sql_error::SqlState::INVALID_SCHEMA_NAME, if_exists, notices)?;
                }
                report_dropped(dropped, notices);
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
            Support(syntax) => {
                let snapshot = ddl.storage.view()?;
                let resolver = ddl.catalog.resolver(snapshot.as_ref()).with_search_path(ddl.path);
                support::execute(
                    ddl,
                    resolver,
                    |value, ty| runtime.validate_input(value, ty),
                    syntax,
                    ddl.path,
                    notices,
                )?
            }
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
