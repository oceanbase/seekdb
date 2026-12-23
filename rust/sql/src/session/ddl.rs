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

use super::Session;
use crate::rows::table_name;
use crate::{DdlStatement, TransactionCommand};
type Ddl<'a> = ::ddl::Ddl<'a, engine::CatalogTransaction<'a>>;
use error::transaction::Failure as TxFailure;

#[cfg(test)]
use catalog_types::native_table::VersionedColumns;

#[derive(Default)]
struct Notices(Vec<super::Notice>);

impl Notices {
    fn push(&mut self, (state, message): (sql_error::SqlState, String)) {
        self.0.push(super::Notice::new(sql_error::Severity::Notice, state, message));
    }

    fn detail(&mut self, message: String, detail: String) {
        let mut notice = super::Notice::new(
            sql_error::Severity::Notice, sql_error::SqlState::SUCCESSFUL_COMPLETION, message,
        );
        notice.detail = Some(detail);
        self.0.push(notice);
    }

    fn privilege_warnings(&mut self, grant: bool, objects: Vec<String>) {
        use sql_error::SqlState;
        let (state, message) = if grant {
            (SqlState::PRIVILEGE_NOT_GRANTED, "no privileges were granted")
        } else {
            (SqlState::PRIVILEGE_NOT_REVOKED, "no privileges could be revoked")
        };
        for name in objects {
            self.warning(state, format!(r#"{message} for "{name}""#));
        }
    }

    fn warning(&mut self, state: sql_error::SqlState, message: String) {
        self.0.push(super::Notice::new(sql_error::Severity::Warning, state, message));
    }
}

fn report_drop(
    result: error::Result<()>,
    behavior: ::ddl::DropBehavior,
    label: String,
    dependents: Vec<impl Into<::catalog::Dependent>>,
    notices: &mut Notices,
) -> error::Result<()> {
    let dependents: Vec<::catalog::Dependent> = dependents.into_iter().map(Into::into).collect();
    if let Err(err) = result {
        if behavior == ::ddl::DropBehavior::Restrict
            && matches!(err.downcast_ref(), Some(catalog::Error::DependentObjects))
        {
            return Err(catalog::Error::ObjectInUse(label, dependents).into());
        }
        return Err(err);
    }
    report_cascade(&dependents, notices);
    Ok(())
}

fn acl_kind(name: &str) -> error::Result<catalog::AclKind> {
    use catalog::AclKind;
    Ok(match name {
        "schema" => AclKind::Schema,
        "large object" => AclKind::LargeObject,
        "language" => AclKind::Language,
        "database" => AclKind::Database,
        "sequence" => AclKind::Sequence,
        "function" => AclKind::Function,
        "type" => AclKind::Type,
        "table" => AclKind::Table,
        _ => return Err(sql_error::syntax()),
    })
}

fn report_dropped(objects: Vec<String>, notices: &mut Notices) {
    let dependents: Vec<_> = objects.into_iter().map(catalog::Dependent::from).collect();
    report_cascade(&dependents, notices);
}

fn report_cascade(dependents: &[catalog::Dependent], notices: &mut Notices) {
    let message = match dependents {
        [] => return,
        [object] => format!("drop cascades to {}", object.object),
        many => format!("drop cascades to {} other objects", many.len()),
    };
    if dependents.len() > 1 {
        let detail = dependents.iter().map(|d| format!("drop cascades to {}", d.object)).collect::<Vec<_>>().join("\n");
        notices.detail(message, detail);
    } else {
        notices.push((sql_error::SqlState::SUCCESSFUL_COMPLETION, message));
    }
}

fn merged_constraints(notices: &mut Notices, merged: Vec<String>) {
    for name in merged {
        notices.push((
            sql_error::SqlState::SUCCESSFUL_COMPLETION,
            format!(r#"merging constraint "{name}" with inherited definition"#),
        ));
    }
}

fn missing_object(
    kind: &str, label: &str, state: sql_error::SqlState, if_exists: bool, notices: &mut Notices,
) -> error::Result<()> {
    let message = format!(r#"{kind} "{label}" does not exist"#);
    if !if_exists {
        return Err(sql_error::Diagnostic::error(state, message).into());
    }
    notices.push((sql_error::SqlState::SUCCESSFUL_COMPLETION, format!("{message}, skipping")));
    Ok(())
}

fn missing_relation(notices: &mut Notices, name: &[u8]) {
    notices.push((sql_error::SqlState::SUCCESSFUL_COMPLETION,
        format!("relation \"{}\" does not exist, skipping", String::from_utf8_lossy(name))));
}

mod alter_table;
mod column_changes;
mod composite;
mod create;
mod statistics;
mod schema;
mod partition;
mod create_as;
mod checks;
mod foreign_key;
mod extension;
mod routine;
mod sql_body;
mod restricted;
mod support;
mod trigger;
mod after_trigger;
mod block;
pub(super) use block::Portals;
mod cast;
mod opclass;
mod range;
mod domain;
mod type_drop;
#[cfg(test)]
mod tests;
mod view;

/// Report a namespace collision consistently for relation-creating commands.
/// The catalog still owns arbitration between concurrent creators.
fn relation_exists(
    name: &str,
    if_not_exists: bool,
    notices: &mut Notices,
) -> error::Result<()> {
    let message = format!(r#"relation "{name}" already exists"#);
    let state = sql_error::SqlState::DUPLICATE_TABLE;
    if !if_not_exists {
        return Err(sql_error::Diagnostic::error(state, message).into());
    }
    notices.push((state, format!("{message}, skipping")));
    Ok(())
}

/// `IF [NOT] EXISTS` suppresses only the expected object error, never
/// storage, permission or constraint failures from the same operation.
fn conditional<T>(
    result: error::Result<T>,
    enabled: bool,
    expected: impl FnOnce(&catalog::Error) -> bool,
) -> error::Result<()> {
    match result {
        Ok(_) => Ok(()),
        Err(error) if enabled && error.downcast_ref().is_some_and(expected) => Ok(()),
        Err(error) => Err(error),
    }
}

impl Session {
    pub(super) fn ddl<'s>(
        &mut self,
        command: DdlStatement<'s>,
        parsed: &'s crate::ParsedStatement<'_>,
    ) -> error::Result<super::Reply> {
        if let DdlStatement::AlterTable { table, actions } = &command {
            if let [crate::ddl::alter::AlterTableCmd::Partition {
                child, action: parser::PartitionAction::Concurrent,
            }] = actions.commands.as_slice() {
                return self.concurrent_detach(*table, *child).map_err(|error| parsed.locate(error));
            }
        }
        let database_command = matches!(
            command,
            DdlStatement::CreateDatabase { .. } | DdlStatement::DropDatabase { .. }
        );
        if self.active.is_some() && matches!(&command, DdlStatement::CreateIndex(index) if index.concurrently) {
            return Err(sql_error::Diagnostic::error(
                sql_error::SqlState::ACTIVE_SQL_TRANSACTION, "CREATE INDEX CONCURRENTLY cannot run inside a transaction block",
            ).into());
        }
        if self.active.is_some() && matches!(command, DdlStatement::Maintenance { vacuum: true, .. }) {
            return Err(sql_error::Diagnostic::error(
                sql_error::SqlState::ACTIVE_SQL_TRANSACTION, "VACUUM cannot run inside a transaction block",
            ).into());
        }
        if self.active.is_some() && matches!(command, DdlStatement::ReindexRelation { concurrently: true, .. }) {
            return Err(sql_error::Diagnostic::error(
                sql_error::SqlState::ACTIVE_SQL_TRANSACTION, "REINDEX CONCURRENTLY cannot run inside a transaction block",
            ).into());
        }
        if self.active.is_some() && matches!(command, DdlStatement::ReindexSchema(_)) {
            return Err(sql_error::Diagnostic::error(
                sql_error::SqlState::ACTIVE_SQL_TRANSACTION, "REINDEX SCHEMA cannot run inside a transaction block",
            ).into());
        }
        if database_command && self.active.is_some() {
            return Err(error::Error::from(sql_error::Diagnostic::error(
                sql_error::SqlState::ACTIVE_SQL_TRANSACTION,
                "transaction is in progress",
            )));
        }
        let directory = self.instance.directory.clone();
        let _dropping = if let DdlStatement::DropDatabase { name, .. } = &command {
            Some(directory.start_drop(name).ok_or_else(|| {
                error::Error::from(sql_error::Diagnostic::error(
                    sql_error::SqlState::OBJECT_IN_USE,
                    "database is being accessed by other users",
                ))
            })?)
        } else {
            None
        };
        let implicit = self.active.is_none() && (self.autocommit() || database_command);
        if self.active.is_none() {
            self.active = Some(self.begin_transaction(false)?);
        }
        let mut notices = Notices::default();
        let mut settings = None;
        let mut result = self.stage_ddl(command, &mut notices, &mut settings);
        // A concurrent rename or rewrite can win while binding waits.
        // stage_command unwinds the whole attempt, including earlier DDL steps.
        // Rebind from the original syntax, never the displaced descriptor.
        for _ in 0..8 {
            if result.as_ref().err().and_then(engine::transaction_failure)
                != Some(TxFailure::StaleSchema)
            {
                break;
            }
            notices.0.clear();
            self.notices.get_mut().clear();
            result = match parsed.classify() {
                Ok(crate::Statement::Ddl(retry)) => self.stage_ddl(retry, &mut notices, &mut settings),
                Ok(_) => Err(sql_error::invalid_row()),
                Err(error) => Err(error),
            };
        }
        self.notices.get_mut().extend(notices.0);
        if implicit {
            self.transaction(if result.is_ok() {
                TransactionCommand::Commit
            } else {
                TransactionCommand::Rollback
            })?;
        }
        if result.is_ok() {
            self.publish_settings(settings);
        }
        result.map_err(|error| parsed.locate(error))
    }

    fn ddl_context<'a>(&'a self, tx: &'a engine::Transaction) -> error::Result<Ddl<'a>> {
        Ok(Ddl::in_transaction(self.instance.catalog()?, self.instance.engine().catalog_transaction(tx))
            .with_pending_triggers(&self.deferred)
            .with_search_path(self.search_path())
            .as_role(catalog::Oid(self.settings.current_role())))
    }

    fn stage_ddl(
        &mut self,
        command: DdlStatement<'_>,
        notices: &mut Notices,
        settings: &mut Option<Box<variables::SessionSettings>>,
    ) -> error::Result<super::Reply> {
        if matches!(command, DdlStatement::ConstraintsImmediate) {
            let tx = self.active.as_ref().ok_or_else(sql_error::invalid_row)?;
            self.instance.engine().with_savepoint(tx, || self.validate_pending(tx, &self.deferred))?;
            self.deferred.mark_immediate();
            return Ok(super::Reply::Command("SET CONSTRAINTS", None));
        }
        let saved = if let DdlStatement::CreateSchema { name, owner, .. } = &command {
            Some(self.enter_schema(name, *owner)?)
        } else {
            None
        };
        let result = self.stage_command(command, notices, settings);
        if let Some(saved) = saved {
            self.settings = saved;
        }
        result
    }

    fn stage_command(
        &mut self,
        command: DdlStatement<'_>,
        notices: &mut Notices,
        settings: &mut Option<Box<variables::SessionSettings>>,
    ) -> error::Result<super::Reply> {
        let tx = self.active.as_ref().ok_or_else(sql_error::invalid_row)?;
        let notice = |message| self.function_notice(message);
        let ddl = self.ddl_context(tx)?.with_notice(&notice);
        let mut pending = crate::rows::DeferredChecks::default();
        // One statement may stage several DDL operations, e.g. create a
        // sequence before acquiring the OWNED BY relation lock. A stale
        // schema retry must not observe the previous attempt's objects.
        let attempt = super::functions::AttemptSettings::default();
        let reply = self.instance.engine().with_savepoint(tx, || {
            self.stage_utility(ddl, command, notices, &attempt, &mut pending)
        })?;
        *settings = attempt.changes();
        self.deferred.append(pending);
        Ok(reply)
    }

    fn role_name<'a>(&'a self, role: parser::RoleSpec<'a>) -> &'a str {
        match role {
            parser::RoleSpec::Named(name) => name,
            parser::RoleSpec::Current => self.settings.current_user(),
            parser::RoleSpec::Session => self.settings.session_user(),
        }
    }

    fn stage_utility(
        &self,
        ddl: Ddl<'_>,
        command: DdlStatement<'_>,
        notices: &mut Notices,
        settings: &super::functions::AttemptSettings,
        pending: &mut crate::rows::DeferredChecks,
    ) -> error::Result<super::Reply> {
        let tx = ddl.storage().transaction();
        if tx.is_read_only() {
            return Err(TxFailure::ReadOnly.into());
        }
        use DdlStatement::*;
        self.check_type_namespace(&command)?;
        let target = match &command {
            CreateTable(table) => Some(table.target),
            CreateAs(stmt) => Some(stmt.target),
            CreatePartition { target, .. } | CreateView { target, .. }
            | CreateSequence { target, .. } => Some(*target),
            _ => None,
        };
        if target.is_some_and(|target| target.schema == Some(b"pg_temp")) {
            let namespace = self.temporary.get_or_init(Default::default);
            ddl.ensure_temporary_namespace(namespace)?;
        }
        let tag = match command {
            ConstraintsImmediate => return Err(sql_error::unsupported()),
            CreatePolicy { name, table, predicate } => {
                let access = self.read_access()?;
                let table = access.table(table)?;
                let target = catalog::TableName { schema: &table.schema_name, table: &table.name };
                let condition = self.bind_row_expression(
                    target, access.resolver()?, table.metadata(), predicate, ::ddl::ExpressionUse::Policy,
                )?;
                ddl.create_policy(target, table.version(), name, condition)?;
                "CREATE POLICY"
            }
            Statistics(command) => self.statistics(&ddl, command, notices)?,
            CreatePublication { name, tables, schemas, options } => {
                let mut members = Vec::with_capacity(tables.len());
                for (table, columns) in tables {
                    let name = self.lookup_name(tx, table)?;
                    members.push(catalog::PublicationTable { name, columns });
                }
                ddl.create_publication(name, &members, &schemas, options)?;
                "CREATE PUBLICATION"
            }
            DropPublication { names, if_exists } => {
                for name in ddl.drop_publications(&names, if_exists)? {
                    notices.push((sql_error::SqlState::SUCCESSFUL_COMPLETION,
                        format!(r#"publication "{name}" does not exist, skipping"#)));
                }
                "DROP PUBLICATION"
            }
            Privileges(syntax) => {
                use sql_types::postgres::acl::Privileges as Modes;
                let mut columns = Vec::new();
                if !syntax.column_privileges.is_empty() {
                    if !matches!(syntax.target, parser::GrantTarget::Relations { sequence: false, .. }) {
                        return Err(sql_error::unsupported());
                    }
                    for (mode, names) in syntax.column_privileges {
                        let right = if mode == "all" { Modes::COLUMN }
                            else { Modes::from_name(mode).ok_or_else(sql_error::unsupported)? };
                        columns.extend(names.into_iter().map(|name| (name, right)));
                    }
                }
                let rights = if syntax.privileges.as_slice() == ["all"] {
                    // Resolve ALL per target. A grant can list tables and sequences.
                    None
                } else {
                    let mut rights = Modes::default();
                    for mode in syntax.privileges {
                        rights = rights.union(Modes::from_name(mode).ok_or_else(sql_error::unsupported)?);
                    }
                    Some(rights)
                };
                let grantor = match syntax.grantor {
                    Some(role) => Some(self.read_access()?.resolver()?.role_id(self.role_name(role))?),
                    None => None,
                };
                let change = if syntax.grant {
                    catalog::PrivilegeChange::Grant { with_option: syntax.grant_option, grantor }
                } else {
                    catalog::PrivilegeChange::Revoke { option_only: syntax.grant_option, cascade: syntax.cascade, grantor }
                };
                let tag = if syntax.grant { "GRANT" } else { "REVOKE" };
                let grantees = &syntax.grantees;
                match syntax.target {
                    parser::GrantTarget::Relations { sequence, schemas, names: targets } => {
                        let mut names = Vec::new();
                        for target in targets {
                            let table = crate::TableReference {
                                schema: target.schema.map(parser::Node::as_text), name: target.table.as_text(),
                            };
                            names.push(self.lookup_name(tx, table)?);
                        }
                        let expanded = if schemas.is_empty() { Vec::new() } else {
                            self.read_access()?.resolver()?.relations_in_schemas(&schemas, sequence)?
                        };
                        for (schema, table) in &expanded {
                            names.push(catalog::TableName { schema, table });
                        }
                        let warnings = ddl.change_relation_privileges(names, grantees, rights, &columns, change, sequence)?;
                        for warning in warnings {
                            use sql_error::SqlState;
                            match warning {
                                catalog::GrantWarning::Sequence(name) => notices.warning(SqlState::INVALID_GRANT_OPERATION,
                                    format!(r#"sequence "{name}" only supports USAGE, SELECT, and UPDATE privileges"#)),
                                catalog::GrantWarning::Restricted { relation, column, empty } => {
                                    let (code, action) = if syntax.grant {
                                        (SqlState::PRIVILEGE_NOT_GRANTED, "were granted")
                                    } else {
                                        (SqlState::PRIVILEGE_NOT_REVOKED, "could be revoked")
                                    };
                                    let amount = if empty { "no" } else { "not all" };
                                    let object = match column {
                                        None => format!(r#""{relation}""#),
                                        Some(col) => format!(r#"column "{col}" of relation "{relation}""#),
                                    };
                                    notices.warning(code, format!("{amount} privileges {action} for {object}"));
                                }
                            }
                        }
                        tag
                    }
                    parser::GrantTarget::Functions(kind, target) => {
                        let warnings = ddl.change_function_privileges(kind.label(), grantees, rights, change, |resolver| {
                            match target {
                                parser::FunctionTargets::Named(names) => names.into_iter()
                                    .map(|name| routine::grant_function(resolver, name, kind, notices))
                                    .collect(),
                                parser::FunctionTargets::InSchemas(schemas) => Ok(resolver.functions_in_schemas(&schemas, kind)?),
                            }
                        })?;
                        notices.privilege_warnings(syntax.grant, warnings);
                        tag
                    }
                    parser::GrantTarget::Types { domain, names } => {
                        let warnings = ddl.change_type_privileges(domain, grantees, rights, change, |resolver| {
                            names.into_iter().map(|name| {
                                let schema = name.schema.map(|s| std::str::from_utf8(s.as_text())).transpose()?;
                                let label = std::str::from_utf8(name.table.as_text())?;
                                Ok(resolver.type_oid(schema, label)?
                                    .ok_or_else(|| catalog::Error::TypeNotFound(label.into()))?)
                            }).collect()
                        })?;
                        notices.privilege_warnings(syntax.grant, warnings);
                        tag
                    }
                    parser::GrantTarget::Scope { kind, names } => {
                        let warnings = ddl.change_scope_privileges(acl_kind(kind)?, &names, grantees, rights, change)?;
                        notices.privilege_warnings(syntax.grant, warnings);
                        tag
                    }
                    parser::GrantTarget::Defaults { kind, owners, schemas } => {
                        let owners = owners.into_iter().map(|r| self.role_name(r)).collect::<Vec<_>>();
                        ddl.alter_default_privileges(&owners, &schemas, acl_kind(kind)?, grantees, rights, change)?;
                        "ALTER DEFAULT PRIVILEGES"
                    }
                }
            }
            RoleMembership(syntax) => {
                let options = catalog::MemberOptions {
                    admin: syntax.admin, inherit: syntax.inherit, set: syntax.set,
                };
                let change = if syntax.grant {
                    catalog::MembershipChange::Grant(options)
                } else {
                    catalog::MembershipChange::Revoke { options, cascade: syntax.cascade }
                };
                let grantor = syntax.grantor.map(|role| self.role_name(role));
                let request = catalog::MembershipRequest {
                    roles: &syntax.roles, members: &syntax.members, change, grantor, group: syntax.group,
                };
                for notice in ddl.change_memberships(request)? {
                    match notice {
                        catalog::MembershipNotice::AlreadyGranted(message) =>
                            notices.push((sql_error::SqlState::SUCCESSFUL_COMPLETION, message)),
                        catalog::MembershipNotice::NotGranted(message) =>
                            notices.warning(sql_error::SqlState::WARNING, message),
                    }
                }
                if syntax.group { "ALTER ROLE" } else if syntax.grant { "GRANT ROLE" } else { "REVOKE ROLE" }
            }
            CreateRole(definition) => {
                ddl.create_role(definition)?;
                "CREATE ROLE"
            }
            AlterRole { name, options } => {
                ddl.alter_role(name, options)?;
                "ALTER ROLE"
            }
            DropOwned(roles, behavior) => {
                let roles = roles.into_iter().map(|r| self.role_name(r)).collect::<Vec<_>>();
                report_dropped(ddl.drop_owned(&roles, behavior, self.search_path())?, notices);
                "DROP OWNED"
            }
            ReassignOwned(roles, target) => {
                let roles = roles.into_iter().map(|r| self.role_name(r)).collect::<Vec<_>>();
                ddl.reassign_owned(&roles, self.role_name(target))?;
                "REASSIGN OWNED"
            }
            DropRole { names, if_exists } => {
                let session = catalog::Oid(self.settings.session_role());
                for name in ddl.drop_roles(session, &names, if_exists, self.search_path())? {
                    notices.push((sql_error::SqlState::SUCCESSFUL_COMPLETION,
                        format!(r#"role "{name}" does not exist, skipping"#)));
                }
                "DROP ROLE"
            }
            DatabaseOwner(name, owner) => {
                ddl.change_database_owner(name, self.role_name(owner))?;
                "ALTER DATABASE"
            }
            CreateDatabase {
                name,
                if_not_exists,
            } => {
                conditional(ddl.create_database(name), if_not_exists, |e| {
                    matches!(e, catalog::Error::DatabaseExists)
                })?;
                "CREATE DATABASE"
            }
            DropDatabase { name, if_exists } => {
                if name == catalog::DEFAULT_DATABASE {
                    return Err(sql_error::unsupported());
                }
                conditional(ddl.drop_database(name), if_exists, |e| {
                    matches!(e, catalog::Error::DatabaseNotFound)
                })?;
                "DROP DATABASE"
            }
            CreateSequence { target, ty, changes, if_not_exists, unlogged, owner } => {
                let access = self.read_access()?;
                let resolver = access.resolver()?;
                let name = resolver.creation_target(table_name(target)?)?;
                let width = ty.map(|node| crate::ddl::sequence_width(resolver, node))
                    .transpose()?.unwrap_or(sql_types::IntegerWidth::I64);
                let ty = sql_types::SqlType::integer(width).ok_or_else(sql_error::syntax)?.oid();
                if resolver.builtin_type(ty.name())? != Some(ty) {
                    return Err(catalog::Error::InvalidCatalog.into());
                }
                let options = changes.apply(catalog_types::column_history::ColumnKind::Signed(width), None)
                    .map_err(|e| crate::ddl::column_error(binding::ddl::ColumnError::IdentityOptions(e)))?;
                match ddl.create_sequence(name, ty, options, unlogged) {
                    Err(e) if matches!(e.downcast_ref(), Some(catalog::Error::TableExists)) => {
                        relation_exists(name.table, if_not_exists, notices)?;
                    }
                    other => {
                        other?;
                        if let Some((table, column)) = owner {
                            ddl.alter_sequence_owner(name, Some((self.existing_name(table)?, column)))?;
                        }
                    }
                }
                "CREATE SEQUENCE"
            }
            CreateSchema { name, if_absent, elements, source, .. } => {
                let name = if name.is_empty() { self.settings.current_user() } else { name };
                self.create_schema(&ddl, name, if_absent, elements, source, notices, pending)?;
                "CREATE SCHEMA"
            }
            SchemaOwner { name, owner } => {
                ddl.change_schema_owner(name, owner)?;
                "ALTER SCHEMA"
            }
            RenameRole { name, dest } => {
                ddl.rename_role(catalog::Oid(self.settings.session_role()), name, dest)?;
                "ALTER ROLE"
            }
            RenameSchema { name, dest } => {
                ddl.rename_schema(name, dest)?;
                "ALTER SCHEMA"
            }
            DropSchema {
                names,
                behavior,
                if_exists,
            } => {
                let (missing, dropped) = ddl.drop_schemas(names, behavior, if_exists, self.search_path())?;
                for name in missing {
                    missing_object("schema", name, sql_error::SqlState::INVALID_SCHEMA_NAME, if_exists, notices)?;
                }
                report_dropped(dropped, notices);
                "DROP SCHEMA"
            }
            AlterViewOptions(target, changes) => {
                ddl.alter_view_options(self.existing_name(target)?, &changes)?;
                "ALTER VIEW"
            }
            AlterView { target, change } => {
                ddl.alter_view(self.existing_name(target)?, change)?;
                "ALTER VIEW"
            }
            CreateView {
                options, replace,
                target,
                columns,
                query,
            } => {
                self.create_view(ddl, target, columns, query, replace, &options)?;
                "CREATE VIEW"
            }
            AlterSequence { target, ty, changes, if_exists, owner } => {
                let result = self.existing_name(target).and_then(|name| {
                    if let Some(mut changes) = changes {
                        if let Some(ty) = ty {
                            changes.width = Some(crate::ddl::sequence_width(self.read_access()?.resolver()?, ty)?);
                        }
                        ddl.alter_sequence(name, &changes)?;
                    }
                    Ok(name)
                });
                match result {
                    Err(e) if if_exists && matches!(e.find::<catalog::Error>(), Some(catalog::Error::TableNotFound)) => {
                        missing_relation(notices, target.name);
                    }
                    result => {
                        let name = result?;
                        if let Some(owner) = owner {
                            let owner = match owner {
                                Some((table, column)) => Some((self.existing_name(table)?, column)),
                                None => None,
                            };
                            ddl.alter_sequence_owner(name, owner)?;
                        }
                    }
                }
                "ALTER SEQUENCE"
            }
            AlterSequencePersistence { target, unlogged } => {
                ddl.set_sequence_persistence(self.existing_name(target)?, unlogged)?;
                "ALTER SEQUENCE"
            }
            RefreshView { target, data, concurrently } => {
                self.refresh_view(&ddl, target, data, concurrently)?;
                "REFRESH MATERIALIZED VIEW"
            }
            CreateAs(stmt) => {
                let rows = self.create_as(ddl, stmt, notices, settings)?;
                return Ok(super::Reply::Command("SELECT", Some(rows)));
            }
            CreatePartition {
                storage,
                partition,
                options,
                unlogged,
                target,
                parent,
                bound,
            } => {
                self.partition_command(
                    &ddl, self.lookup_name(tx, parent)?, table_name(target)?,
                    partition::Action::Create { bound, unlogged, options, partition, storage: &storage }, settings, notices,
                )?;
                "CREATE TABLE"
            }
            Support(syntax) => {
                let snapshot = self.instance.engine().catalog_snapshot(tx)?;
                let resolver = self.instance.catalog()?.resolver(&snapshot).with_search_path(self.search_path());
                support::execute(&ddl, resolver, syntax, self.search_path(), notices)?
            }
            Rule { update, view, name, target } => {
                let owner = self.lookup_name(tx, view)?;
                let target = target.map(|table| self.lookup_name(tx, table)).transpose()?;
                ddl.change_insert_rule(owner, name, target, update)?;
                if target.is_some() { "CREATE RULE" } else { "DROP RULE" }
            }
            Maintenance { table, vacuum, analyze, columns } => {
                let name = self.lookup_name(tx, table)?;
                let Some(variables::Value::Integer(target)) = self.settings.get(variables::Key::DefaultStatisticsTarget) else {
                    return Err(catalog::Error::InvalidCatalog.into());
                };
                if !ddl.maintain_table(name, &columns, analyze.then_some(*target as i64))? {
                    let operation = if vacuum { "vacuum" } else { "analyze" };
                    notices.warning(sql_error::SqlState::WARNING,
                        format!(r#"permission denied to {operation} "{}", skipping it"#, name.table));
                }
                if vacuum { "VACUUM" } else { "ANALYZE" }
            }
            Comment(target, object, text) => {
                let snapshot = self.instance.engine().catalog_snapshot(tx)?;
                let resolver = self.instance.catalog()?.resolver(&snapshot).with_search_path(self.search_path());
                let name = table_name(target)?;
                let relation = resolver.relation(name)?
                    .ok_or_else(|| crate::diagnostic::missing_relation(name.table))?;
                ddl.comment(relation.name(), object, text)?;
                "COMMENT"
            }
            CommentFunction(reference, text) => {
                let snapshot = self.instance.engine().catalog_snapshot(tx)?;
                let resolver = self.instance.catalog()?.resolver(&snapshot).with_search_path(self.search_path());
                ddl.comment_function(routine::function_reference(resolver, reference, notices)?, text)?;
                "COMMENT"
            }
            CommentDomainConstraint(target, constraint, text) => {
                let snapshot = self.instance.engine().catalog_snapshot(tx)?;
                let resolver = self.instance.catalog()?.resolver(&snapshot).with_search_path(self.search_path());
                let (_, ty) = resolver.resolve_domain(table_name(target)?)?;
                ddl.comment_domain_constraint(ty.oid(), constraint, text)?;
                "COMMENT"
            }
            Cast(syntax, behavior) => {
                let snapshot = self.instance.engine().catalog_snapshot(tx)?;
                let resolver = self.instance.catalog()?.resolver(&snapshot).with_search_path(self.search_path());
                cast::execute(&ddl, resolver, syntax, behavior, notices)?
            }
            BinaryOperator(syntax, behavior) => {
                let snapshot = self.instance.engine().catalog_snapshot(tx)?;
                let resolver = self.instance.catalog()?.resolver(&snapshot).with_search_path(self.search_path());
                opclass::binary_operator(&ddl, resolver, syntax, behavior, notices)?
            }
            OperatorClass(syntax, behavior) => {
                let snapshot = self.instance.engine().catalog_snapshot(tx)?;
                let resolver = self.instance.catalog()?.resolver(&snapshot).with_search_path(self.search_path());
                opclass::execute(&ddl, resolver, syntax, behavior, notices)?
            }
            Block(source, span) => {
                self.run_block(&ddl, source, notices, settings, pending)
                    .map_err(|error| block::locate_body(error, source, span))?;
                "DO"
            }
            Trigger(syntax) => {
                let snapshot = self.instance.engine().catalog_snapshot(tx)?;
                let resolver = self.instance.catalog()?.resolver(&snapshot).with_search_path(self.search_path());
                trigger::execute(&ddl, resolver, syntax, notices)?
            }
            CreateExtension { name, if_not_exists } => {
                self.install_extension(&ddl, name, if_not_exists, notices)?;
                "CREATE EXTENSION"
            }
            DropExtension { name, if_exists, behavior } => {
                use sql_error::SqlState;
                let snapshot = self.instance.engine().catalog_snapshot(tx)?;
                let resolver = self.instance.catalog()?.resolver(&snapshot);
                if let Some(oid) = resolver.extension_oid(name)? {
                    ddl.drop_extension(oid, behavior)?;
                } else if if_exists {
                    notices.push((SqlState::UNDEFINED_OBJECT, format!("extension \"{name}\" does not exist, skipping")));
                } else {
                    return Err(sql_error::Diagnostic::error(SqlState::UNDEFINED_OBJECT,
                        format!("extension \"{name}\" does not exist")).into());
                }
                "DROP EXTENSION"
            }
            Aggregate(name, input, transition, state) => {
                let snapshot = self.instance.engine().catalog_snapshot(tx)?;
                let resolver = self.instance.catalog()?.resolver(&snapshot).with_search_path(self.search_path());
                let name = resolver.creation_target(opclass::object_name(&name)?)?;
                let input = routine::signature_type(resolver, input)?;
                let state = routine::signature_type(resolver, state)?;
                let transition = routine::resolve_function(
                    resolver, opclass::object_name(&transition)?, &[state.clone(), input.base_type().clone()],
                    sql_types::postgres::routines::RoutineTarget::Function, false, false, notices,
                )?.ok_or_else(sql_error::unsupported)?;
                ddl.create_aggregate(name, input.oid(), state.oid(), transition)?;
                "CREATE AGGREGATE"
            }
            Call(name, args) => {
                self.call_procedure(name, args, notices)?;
                "CALL"
            }
            Function(functions, behavior) => {
                let mut tag = None;
                for syntax in functions {
                    let snapshot = self.instance.engine().catalog_snapshot(tx)?;
                    let resolver = self.instance.catalog()?.resolver(&snapshot).with_search_path(self.search_path());
                    tag = Some(self.function_ddl(&ddl, resolver, syntax, behavior, notices, None)?);
                }
                tag.ok_or_else(sql_error::syntax)?
            }
            CreateRange(target, options) => {
                let snapshot = self.instance.engine().catalog_snapshot(tx)?;
                let resolver = self.instance.catalog()?.resolver(&snapshot).with_search_path(self.search_path());
                let name = resolver.creation_target(table_name(target)?)?;
                ddl.create_range(name, range::bind(resolver, options)?)?;
                "CREATE TYPE"
            }
            CreateEnum(target, labels) => {
                let snapshot = self.instance.engine().catalog_snapshot(tx)?;
                let resolver = self.instance.catalog()?.resolver(&snapshot).with_search_path(self.search_path());
                let labels = labels.iter().map(|label| std::str::from_utf8(label.as_text()))
                    .collect::<Result<Vec<_>, _>>()?;
                ddl.create_enum(resolver.creation_target(table_name(target)?)?, &labels)?;
                "CREATE TYPE"
            }
            CreateDomain(target, base, default, checks) => {
                let snapshot = self.instance.engine().catalog_snapshot(tx)?;
                let resolver = self.instance.catalog()?.resolver(&snapshot).with_search_path(self.search_path());
                self.create_domain(&ddl, resolver, target, base, default, checks)?;
                "CREATE DOMAIN"
            }
            AlterDomain(target, action, behavior) => {
                let snapshot = self.instance.engine().catalog_snapshot(tx)?;
                let resolver = self.instance.catalog()?.resolver(&snapshot).with_search_path(self.search_path());
                self.alter_domain(&ddl, resolver, table_name(target)?, action, behavior, notices)?;
                "ALTER DOMAIN"
            }
            DropType { targets, behavior, if_exists, domain } => {
                let snapshot = self.instance.engine().catalog_snapshot(tx)?;
                let resolver = self.instance.catalog()?.resolver(&snapshot).with_search_path(self.search_path());
                let mut oids = Vec::with_capacity(targets.len());
                for target in targets {
                    if let Some(oid) = type_drop::resolve(resolver, table_name(target)?, domain, if_exists, notices)? {
                        oids.push(oid);
                    }
                }
                let dropped = ddl.drop_types(oids, behavior, domain, self.search_path())?;
                report_dropped(dropped, notices);
                if domain { "DROP DOMAIN" } else { "DROP TYPE" }
            }
            CreateComposite(table) => {
                let snapshot = self.instance.engine().catalog_snapshot(tx)?;
                let resolver = self
                    .instance
                    .catalog()?
                    .resolver(&snapshot)
                    .with_search_path(self.search_path());
                let name = resolver.creation_target(table_name(table.target)?)?;
                let mut bound = table.bind_elements()?;
                table.resolve_types(resolver, &mut bound.columns, self.compile_settings().binding(name.schema.as_bytes(), false))?;
                if !bound.indexes.is_empty()
                    || !bound.checks.is_empty()
                    || bound.columns.iter().any(|c| {
                        c.key_position != 0 || !c.nullable || c.storage.has_current_default
                    })
                {
                    return Err(sql_error::unsupported());
                }
                ddl.create_composite(
                    name,
                    &catalog_types::native_table::VersionedColumns::initial(bound.columns),
                )?;
                "CREATE TYPE"
            }
            AlterTypeName { target, change, domain } => {
                use crate::ddl::TypeNameChange;
                let snapshot = self.instance.engine().catalog_snapshot(tx)?;
                let resolver = self.instance.catalog()?.resolver(&snapshot).with_search_path(self.search_path());
                let name = table_name(target)?;
                let source = (!name.schema.is_empty()).then_some(name.schema);
                let oid = resolver.type_oid(source, name.table)?
                    .ok_or_else(|| catalog::Error::TypeNotFound(name.table.into()))?;
                let row = resolver.type_definition(oid)?.ok_or(catalog::Error::InvalidCatalog)?;
                if domain && row.typtype != "d" {
                    return Err(catalog::Error::NotDomain(name.table.into()).into());
                }
                match change {
                    TypeNameChange::Rename(dest) => {
                        if row.typelem != catalog::Oid::INVALID || (row.typtype == "c"
                            && !resolver.relation(name)?.is_some_and(|r| r.is_composite() && r.oid() == row.typrelid))
                        {
                            let label = resolver.format_type(oid, None)?;
                            let (message, hint) = if row.typelem != catalog::Oid::INVALID {
                                let element = resolver.format_type(row.typelem, None)?;
                                (format!("cannot alter array type {label}"),
                                 format!("You can alter type {element}, which will alter the array type as well."))
                            } else {
                                (format!("{label} is a table's row type"), "Use ALTER TABLE instead.".into())
                            };
                            let mut error = sql_error::Diagnostic::error(sql_error::SqlState::WRONG_OBJECT_TYPE, message);
                            error.hint = Some(hint);
                            return Err(error.into());
                        }
                        ddl.rename_type(oid, domain, dest)?;
                    }
                    TypeNameChange::SetSchema(schema) => {
                        let object = if row.typtype == "c" {
                            catalog::SchemaObject::Composite(composite::type_source(resolver, target)?)
                        } else {
                            catalog::SchemaObject::ScalarType { oid, domain }
                        };
                        ddl.transfer(object, schema)?;
                    }
                }
                if domain { "ALTER DOMAIN" } else { "ALTER TYPE" }
            }
            CreateTyped(target, ty) => {
                let snapshot = self.instance.engine().catalog_snapshot(tx)?;
                let resolver = self.instance.catalog()?.resolver(&snapshot).with_search_path(self.search_path());
                let table = resolver.creation_target(table_name(target)?)?;
                ddl.create_typed_table(table, composite::type_source(resolver, ty)?)?;
                "CREATE TABLE"
            }
            AlterComposite(target, actions) => {
                self.alter_composite(ddl, target, actions, notices)?;
                "ALTER TYPE"
            }
            CreateTable(table) => {
                self.create_table(ddl, tx, table, notices, None)?;
                "CREATE TABLE"
            }
            ClusterTable(table, index) => {
                ddl.cluster_table(self.existing_name(table)?, index)?;
                "CLUSTER"
            }
            ReindexSchema(schema) => {
                ddl.reindex_schema(schema)?;
                "REINDEX"
            }
            ReindexRelation { name: relation, table, concurrently } => {
                let name = self.existing_name(relation).map_err(|error| {
                    if matches!(error.downcast_ref(), Some(catalog::Error::TableNotFound)) {
                        crate::diagnostic::missing_relation(&String::from_utf8_lossy(relation.name))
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
                let names = tables.into_iter()
                    .map(|(table, only)| self.existing_name(table).map(|name| (name, only)))
                    .collect::<error::Result<Vec<_>>>()?;
                for name in ddl.truncate_tables(&names, restart, cascade, |oid, before| {
                    self.fire_truncate(tx, oid, before, settings, pending)
                })? {
                    notices.push((sql_error::SqlState::SUCCESSFUL_COMPLETION,
                        format!(r#"truncate cascades to table "{name}""#)));
                }
                "TRUNCATE TABLE"
            }
            AlterTable { table, actions } => {
                use crate::ddl::alter::AlterTableCmd;
                let index = matches!(actions.commands.first(),
                    Some(AlterTableCmd::Attribute(catalog::AttributeChange { index: true, .. })
                        | AlterTableCmd::Rename { index: true, .. }));
                let view = actions.origin == crate::ddl::alter::AlterOrigin::View;
                self.alter_table(&ddl, table, actions, notices, settings)?;
                if index { "ALTER INDEX" } else if view { "ALTER VIEW" } else { "ALTER TABLE" }
            }
            CreateIndex(index) => {
                let kind = if index.nulls_not_distinct {
                    ::ddl::IndexKind::UniqueNullsNotDistinct
                } else if index.unique {
                    ::ddl::IndexKind::Unique
                } else {
                    ::ddl::IndexKind::Ordinary
                };
                self.create_index(&ddl, index, kind, notices)?;
                "CREATE INDEX"
            }
            DropIndex { table, name } => {
                ddl.drop_index(self.existing_name(table)?, name)?;
                "DROP INDEX"
            }
            DropRelations {
                relations,
                kind,
                if_exists,
                behavior,
            } => {
                use crate::ddl::DropKind;
                let snapshot = self.instance.engine().catalog_snapshot(tx)?;
                let resolver = self.instance.catalog()?.resolver(&snapshot).with_search_path(self.search_path());
                let mut names = Vec::with_capacity(relations.len());
                for relation in relations {
                    let name = table_name(relation)?;
                    if let Some(resolved) = resolver.relation(name)? {
                        names.push(resolved.name());
                        continue;
                    }
                    use sql_error::SqlState;
                    let (object, label, state) = if !name.schema.is_empty() && resolver.namespace_oid(name.schema)?.is_none() {
                        ("schema", name.schema, SqlState::INVALID_SCHEMA_NAME)
                    } else {
                        match kind {
                            DropKind::Table => ("table", name.table, SqlState::UNDEFINED_TABLE),
                            DropKind::MaterializedView => ("materialized view", name.table, SqlState::UNDEFINED_TABLE),
                            DropKind::View => ("view", name.table, SqlState::UNDEFINED_TABLE),
                            DropKind::Index => ("index", name.table, SqlState::UNDEFINED_OBJECT),
                            DropKind::Sequence => ("sequence", name.table, SqlState::UNDEFINED_TABLE),
                        }
                    };
                    missing_object(object, label, state, if_exists, notices)?;
                }
                match kind {
                    DropKind::Sequence => {
                        report_dropped(ddl.drop_sequences(names, if_exists, behavior, self.search_path())?, notices);
                        "DROP SEQUENCE"
                    }
                    DropKind::MaterializedView => {
                        report_dropped(ddl.drop_materialized_views(names, if_exists, behavior, self.search_path())?, notices);
                        "DROP MATERIALIZED VIEW"
                    }
                    DropKind::View => {
                        report_dropped(ddl.drop_views(names, if_exists, behavior, self.search_path())?, notices);
                        "DROP VIEW"
                    }
                    DropKind::Table => {
                        report_dropped(ddl.drop_tables(names, if_exists, behavior, self.search_path())?, notices);
                        "DROP TABLE"
                    }
                    DropKind::Index => {
                        ddl.drop_indexes(names, if_exists, behavior)?;
                        "DROP INDEX"
                    }
                }
            }
        };
        Ok(super::Reply::Command(tag, None))
    }
}
