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

mod password;
use super::Session;
use crate::rows::table_name;
use crate::{DdlStatement, TransactionCommand};
pub(super) type Ddl<'a> = ::ddl::Ddl<'a, engine::CatalogTransaction<'a>>;
use error::transaction::Failure as TxFailure;

#[cfg(test)]
use catalog_types::native_table::VersionedColumns;

/// Reserve each old database name once until commit or rollback of the
/// scope that first acquired it. RELEASE keeps its reservations in the parent.
#[derive(Default)]
pub(super) struct DatabaseRenames {
    guards: Vec<catalog::AdmissionGuard>,
    savepoints: Vec<(Vec<u8>, usize)>,
}

impl DatabaseRenames {
    pub(super) fn savepoint(&mut self, name: &[u8]) {
        self.savepoints.push((name.to_vec(), self.guards.len()));
    }

    pub(super) fn rollback_to(&mut self, name: &[u8]) {
        if let Some(i) = self.savepoints.iter().rposition(|(key, _)| key == name) {
            self.guards.truncate(self.savepoints[i].1);
            self.savepoints.truncate(i + 1);
        }
    }

    pub(super) fn release(&mut self, name: &[u8]) {
        if let Some(i) = self.savepoints.iter().rposition(|(key, _)| key == name) {
            self.savepoints.truncate(i);
        }
    }
}

#[derive(Default)]
pub(super) struct Notices(Vec<super::Notice>);

impl Notices {
    fn push(&mut self, (state, message): (sql_error::SqlState, String)) {
        self.0.push(super::Notice::new("NOTICE", state, message));
    }

    fn detail(&mut self, message: String, detail: String) {
        let mut notice = super::Notice::new("NOTICE", sql_error::SqlState::SUCCESSFUL_COMPLETION, message);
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
        self.0.push(super::Notice::new("WARNING", state, message));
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

fn member_owner<'a>(
    resolver: catalog::Resolver<'_, 'a>, name: catalog::TableName<'a>, if_exists: bool, notices: &mut Notices,
) -> error::Result<Option<catalog::TableName<'a>>> {
    if !name.schema.is_empty() && resolver.namespace_oid(name.schema)?.is_none() {
        missing_object("schema", name.schema, sql_error::SqlState::INVALID_SCHEMA_NAME, if_exists, notices)?;
        return Ok(None);
    }
    let Some(owner) = resolver.relation(name)? else {
        missing_object("relation", name.table, sql_error::SqlState::UNDEFINED_TABLE, if_exists, notices)?;
        return Ok(None);
    };
    Ok(Some(owner.name()))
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
mod routine;
mod sql_body;
mod restricted;
mod extension;
mod support;
mod rule;
mod trigger;
mod language;
mod sql_source;
mod cast;
pub(super) mod opclass;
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
        let tablespace_command = match &command {
            DdlStatement::CreateTablespace { .. } => Some("CREATE TABLESPACE"),
            DdlStatement::DropTablespace { .. } => Some("DROP TABLESPACE"),
            _ => None,
        };
        if let Some(tag) = tablespace_command.filter(|_| self.active.is_some()) {
            return Err(sql_error::Diagnostic::error(
                sql_error::SqlState::ACTIVE_SQL_TRANSACTION,
                format!("{tag} cannot run inside a transaction block"),
            ).into());
        }
        let database_command = matches!(
            command,
            DdlStatement::CreateDatabase { .. } | DdlStatement::DropDatabase { .. }
        );
        if self.active.is_some() && matches!(&command, DdlStatement::DropRelations { concurrently: true, .. }) {
            return Err(sql_error::Diagnostic::error(
                sql_error::SqlState::ACTIVE_SQL_TRANSACTION, "DROP INDEX CONCURRENTLY cannot run inside a transaction block",
            ).into());
        }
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
        let rename = if let DdlStatement::RenameDatabase(name, _) = &command {
            if *name == catalog::DEFAULT_DATABASE {
                return Err(sql_error::unsupported());
            }
            if self.database_renames.guards.iter().any(|guard| guard.name() == *name) {
                None
            } else {
                Some(directory.start_drop(name).ok_or_else(|| sql_error::Diagnostic::error(
                    sql_error::SqlState::OBJECT_IN_USE, "database is being accessed by other users",
                ))?)
            }
        } else {
            None
        };
        let _dropping = if let DdlStatement::DropDatabase { name, force, .. } = &command {
            Some(directory.start_drop(name).ok_or_else(|| {
                if *force {
                    return error::Error::from(sql_error::Diagnostic::error(
                        sql_error::SqlState::FEATURE_NOT_SUPPORTED,
                        "terminating active database connections is not supported",
                    ));
                }
                error::Error::from(sql_error::Diagnostic::error(
                    sql_error::SqlState::OBJECT_IN_USE,
                    "database is being accessed by other users",
                ))
            })?)
        } else {
            None
        };
        let implicit = self.active.is_none();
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
            if !implicit {
                self.database_renames.guards.extend(rename);
            }
            self.publish_settings(settings)?;
        }
        let (reply, build) = result.map_err(|error| parsed.locate(error))?;
        if let Some(id) = build {
            // The registered expression index is now visible but unready.
            // A failed scan leaves that definition available for REINDEX.
            self.active = Some(self.begin_transaction(false)?);
            let built = self.active.as_ref().ok_or_else(sql_error::invalid_row)
                .and_then(|tx| self.ddl_context(tx)?.finish_index_build(id));
            self.transaction(if built.is_ok() { TransactionCommand::Commit } else { TransactionCommand::Rollback })?;
            built.map_err(|error| parsed.locate(error))?;
        }
        Ok(reply)
    }

    pub(super) fn ddl_context<'a>(&'a self, tx: &'a engine::Transaction) -> error::Result<Ddl<'a>> {
        Ok(Ddl::in_transaction(self.instance.catalog()?, self.instance.engine().catalog_transaction(tx))
            .with_relation_use(&self.activity)
            .with_search_path(self.search_path())
            .as_role(catalog::Oid(self.execution_settings().current_role())))
    }

    /// Keep the next registration set private until commit succeeds. A
    /// failed transaction may roll back a DROP or a new registration.
    pub(super) fn apply_on_commit(
        &self, tx: &engine::Transaction, actions: &[(catalog::Oid, parser::OnCommit)],
    ) -> error::Result<Vec<catalog::Oid>> {
        use parser::OnCommit;
        if actions.is_empty() && self.delete_rows.is_empty() { return Ok(Vec::new()); }
        let namespace = self.temporary.get().ok_or_else(sql_error::invalid_row)?;
        let snapshot = self.instance.engine().catalog_snapshot(tx)?;
        if actions.is_empty() && !snapshot.has_transaction_writes() { return Ok(self.delete_rows.clone()); }
        let resolver = self.instance.catalog()?.resolver(&snapshot);
        let mut keep = Vec::new();
        let mut truncate = Vec::new();
        let mut drop = Vec::new();
        for (oid, action) in self.delete_rows.iter().map(|&oid| (oid, OnCommit::DeleteRows)).chain(actions.iter().copied()) {
            let delete = action == OnCommit::DeleteRows;
            if let Some(name) = resolver.temporary_table_name(namespace, oid, delete)? {
                if delete {
                    keep.push(oid);
                    truncate.push(name);
                } else {
                    drop.push(name);
                }
            }
        }
        let table = |name| catalog::TableName { schema: namespace.name(), table: name };
        // Each storage relation acts independently. In particular an
        // inherited child or partition may preserve its own rows.
        if !truncate.is_empty() {
            let names = truncate.iter().map(|s| (table(s.as_str()), true)).collect::<Vec<_>>();
            self.ddl_context(tx)?.truncate_tables(&names, false, false, |_, _| Ok(()))
                .map_err(|err| {
                    if let Some(catalog::Error::TruncateReferenced { referencing, referenced }) = err.find::<catalog::Error>() {
                        let mut report = sql_error::Diagnostic::error(sql_error::SqlState::FEATURE_NOT_SUPPORTED,
                            "unsupported ON COMMIT and foreign key combination");
                        report.detail = Some(format!(r#"Table "{referencing}" references "{referenced}", but they do not have the same ON COMMIT setting."#));
                        return error::Error::from(report);
                    }
                    err
                })?;
        }
        if !drop.is_empty() {
            let names = drop.iter().map(|s| table(s.as_str())).collect();
            self.ddl_context(tx)?.drop_tables(names, false, catalog::DropBehavior::Cascade, self.search_path())?;
        }
        Ok(keep)
    }

    fn stage_ddl(
        &mut self,
        command: DdlStatement<'_>,
        notices: &mut Notices,
        settings: &mut Option<Box<variables::SessionSettings>>,
    ) -> error::Result<(super::Reply, Option<catalog::Oid>)> {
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
    ) -> error::Result<(super::Reply, Option<catalog::Oid>)> {
        let tx = self.active.as_ref().ok_or_else(sql_error::invalid_row)?;
        let notice = |message| self.function_notice(message);
        let ddl = self.ddl_context(tx)?.with_notice(&notice);
        let mut pending = crate::rows::DeferredChecks::default();
        // One statement may stage several DDL operations, e.g. create a
        // sequence before acquiring the OWNED BY relation lock. A stale
        // schema retry must not observe the previous attempt's objects.
        let mut changes = None;
        let reply = self.activity.constraints.attempt(|| {
            self.instance.engine().with_savepoint(tx, || {
                self.stage_utility(&ddl, command, notices, &mut changes, &mut pending, &[])
            })
        })?;
        *settings = changes;
        self.deferred.finish_command(pending, &self.activity.constraints);
        Ok(reply)
    }

    fn role_name<'a>(&'a self, role: parser::RoleSpec<'a>) -> &'a str {
        match role {
            parser::RoleSpec::Named(name) => name,
            parser::RoleSpec::Current => self.execution_settings().current_user(),
            parser::RoleSpec::Session => self.settings.session_user(),
        }
    }

    pub(super) fn stage_utility(
        &self,
        ddl: &Ddl<'_>,
        command: DdlStatement<'_>,
        notices: &mut Notices,
        settings: &mut Option<Box<variables::SessionSettings>>,
        pending: &mut crate::rows::DeferredChecks,
        relations: &[crate::rows::CommonRows],
    ) -> error::Result<(super::Reply, Option<catalog::Oid>)> {
        let tx = ddl.storage().transaction();
        use DdlStatement::*;
        self.check_type_namespace(&command)?;
        // DO, like a function call, can contain only reads. Its nested
        // commands pass through the regular DDL and DML write checks.
        let plan_only = matches!(command, CreateAs { explain: Some(options), .. } if !options.analyze);
        if tx.is_read_only() && !plan_only && !matches!(command, Block(..)) {
            return Err(match command {
                CreateAs { .. } => crate::diagnostic::read_only("CREATE TABLE AS"),
                CreateTable(_) | CreatePartition { .. } => crate::diagnostic::read_only("CREATE TABLE"),
                DropRelations { kind: crate::ddl::DropKind::Table, .. } => crate::diagnostic::read_only("DROP TABLE"),
                _ => TxFailure::ReadOnly.into(),
            });
        }
        let target = match &command {
            CreateTable(table) | CreateComposite(table) => Some(table.target),
            CreateRange(target, _) | CreateBaseType(target, _) | CreateEnum(target, _)
            | CreateDomain(target, ..) | CreateTyped(target, _) => Some(*target),
            Function(functions, _) => functions.first().filter(|f| f.body.is_some()).map(|f| crate::TableReference {
                schema: f.name.schema.map(parser::Node::as_text), name: f.name.table.as_text(),
            }),
            BinaryOperator(op, _) if matches!(op.action, parser::OperatorAction::Create { .. }) =>
                Some(crate::TableReference { schema: op.name.schema.map(parser::Node::as_text), name: op.name.table.as_text() }),
            CreatePartition { target, .. } | CreateAs { target, .. } | CreateView { target, .. }
            | CreateSequence { target, .. } => Some(*target),
            _ => None,
        };
        if !plan_only && target.is_some_and(|target| target.schema == Some(b"pg_temp")) {
            let namespace = self.temporary.get_or_init(Default::default);
            ddl.ensure_temporary_namespace(namespace)?;
            namespace.record_access();
        }
        let action = match &command {
            CreateTable(table) => Some((table.target, table.if_not_exists, table.on_commit)),
            CreateAs { target, on_commit, if_not_exists, .. } => Some((*target, *if_not_exists, *on_commit)),
            CreatePartition { target, on_commit, .. } => Some((*target, false, *on_commit)),
            _ => None,
        };
        let lookup = |target| -> error::Result<Option<catalog::Oid>> {
            let snapshot = self.instance.engine().catalog_snapshot(tx)?;
            let resolver = self.instance.catalog()?.resolver(&snapshot).with_search_path(self.search_path());
            Ok(resolver.relation(table_name(target)?)?.map(|table| table.oid()))
        };
        let mut register = None;
        if let Some((target, if_not_exists, action @ (parser::OnCommit::Drop | parser::OnCommit::DeleteRows))) = action {
            if !if_not_exists || lookup(target)?.is_none() {
                register = Some((target, action));
            }
        }
        let register_action = |pending: &mut crate::rows::DeferredChecks| -> error::Result<()> {
            if let Some((target, action)) = register {
                pending.on_commit.push((lookup(target)?.ok_or_else(sql_error::invalid_row)?, action));
            }
            Ok(())
        };
        let tag = match command {
            Statistics(command) => self.statistics(ddl, command, notices)?,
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
            Policy(target, action, source) => {
                let snapshot = self.instance.engine().catalog_snapshot(tx)?;
                let resolver = self.instance.catalog()?.resolver(&snapshot).with_search_path(self.search_path());
                let relation = resolver.relation(opclass::object_name(&target)?)?.ok_or(catalog::Error::TableNotFound)?;
                let name = relation.name();
                match action {
                    parser::PolicyAction::Enable(enabled) => {
                        ddl.set_row_security(name, enabled)?;
                        "ALTER TABLE"
                    }
                    parser::PolicyAction::Force(forced) => {
                        ddl.force_row_security(name, forced)?;
                        "ALTER TABLE"
                    }
                    parser::PolicyAction::Drop(policy) => {
                        ddl.drop_policy(name, std::str::from_utf8(policy)?)?;
                        "DROP POLICY"
                    }
                    parser::PolicyAction::Create { name: policy, roles, using, check, command, permissive } => {
                        if matches!(command, "r" | "d") && check.is_some() {
                            return Err(sql_error::Diagnostic::error(sql_error::SqlState::SYNTAX_ERROR,
                                "WITH CHECK cannot be applied to SELECT or DELETE").into());
                        }
                        if command == "a" && using.is_some() {
                            return Err(sql_error::Diagnostic::error(sql_error::SqlState::SYNTAX_ERROR,
                                "only WITH CHECK expression allowed for INSERT").into());
                        }
                        let table = relation.open()?;
                        let mut ids = Vec::new();
                        for role in roles {
                            let user = std::str::from_utf8(role.as_text())?;
                            ids.push(if user == "public" { catalog::Oid::INVALID } else { resolver.role_id(user)? });
                        }
                        if ids.is_empty() { ids.push(catalog::Oid::INVALID); }
                        let bind = |node| self.bind_row_expression(name, resolver, table.metadata(), node, ::ddl::ExpressionUse::Policy);
                        let query;
                        let check = if let Some(node) = check.filter(|n| n.contains_subquery()) {
                            query = node.policy_query(target).ok_or_else(sql_error::unsupported)?;
                            let input = crate::QuerySource { node: &query, source, settings: self.compile_settings() };
                            let access = self.access_for(Some(tx), None)?;
                            let tree = crate::select::analyze_select(resolver, b"", input,
                                crate::select::SelectPurpose::View, || Ok(&access))?.query;
                            Some(catalog::PolicyCheck::Query(Box::new(tree)))
                        } else {
                            check.map(bind).transpose()?.map(catalog::PolicyCheck::Expression)
                        };
                        ddl.create_policy(name, std::str::from_utf8(policy)?, &ids, command, permissive,
                            using.map(bind).transpose()?, check)?;
                        "CREATE POLICY"
                    }
                }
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
                let grantees = &syntax.grantees.into_iter().map(|role| self.role_name(role)).collect::<Vec<_>>();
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
            CommentRole(name, text) => {
                ddl.comment_role(name, text)?;
                "COMMENT"
            }
            CreateRole { mut definition, sysid, password } => {
                definition.options.password = self.role_password(definition.name, password, notices)?;
                if sysid {
                    notices.push((sql_error::SqlState::SUCCESSFUL_COMPLETION, "SYSID can no longer be specified".into()));
                }
                if let Some(variables::Value::Text(options)) = self.execution_settings().get(variables::Key::CreateroleSelfGrant) {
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
                options.password = self.role_password(name, password, notices)?;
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
            RenameDatabase(name, dest) => {
                ddl.rename_database(name, dest)?;
                "ALTER DATABASE"
            }
            DatabaseLimit(name, limit) => {
                ddl.set_database_limit(name, limit)?;
                "ALTER DATABASE"
            }
            DatabaseOwner(name, owner) => {
                ddl.change_database_owner(name, self.role_name(owner))?;
                "ALTER DATABASE"
            }
            CreateTablespace { name, location } => {
                use sql_error::{Diagnostic, SqlState};
                if !self.execution_settings().superuser() {
                    let mut error = Diagnostic::error(SqlState::INSUFFICIENT_PRIVILEGE,
                        format!(r#"permission denied to create tablespace "{name}""#));
                    error.hint = Some("Must be superuser to create a tablespace.".into());
                    return Err(error.into());
                }
                if location.contains('\'') {
                    return Err(Diagnostic::error(SqlState::INVALID_NAME,
                        "tablespace location cannot contain single quotes").into());
                }
                if name.contains(['\n','\r']) {
                    return Err(Diagnostic::error(SqlState::INVALID_PARAMETER_VALUE,
                        format!(r#"tablespace name "{name}" contains a newline or carriage return character"#)).into());
                }
                if std::path::Path::new(location).is_absolute() {
                    return Err(sql_error::unsupported());
                }
                if !location.is_empty() || !self.settings.boolean(variables::Key::AllowInPlaceTablespaces) {
                    return Err(Diagnostic::error(SqlState::INVALID_OBJECT_DEFINITION,
                        "tablespace location must be an absolute path").into());
                }
                if name.starts_with("pg_") {
                    let mut error = Diagnostic::error(SqlState::RESERVED_NAME,
                        format!(r#"unacceptable tablespace name "{name}""#));
                    error.detail = Some(r#"The prefix "pg_" is reserved for system tablespaces."#.into());
                    return Err(error.into());
                }
                ddl.create_tablespace(name)?;
                "CREATE TABLESPACE"
            }
            DropTablespace { name, if_exists } => {
                if !ddl.drop_tablespace(name)? {
                    missing_object("tablespace", name, sql_error::SqlState::UNDEFINED_OBJECT, if_exists, notices)?;
                }
                "DROP TABLESPACE"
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
                    missing_object("database", name, sql_error::SqlState::INVALID_CATALOG_NAME, if_exists, notices)?;
                }
                "DROP DATABASE"
            }
            CreateSequence { target, ty, changes, if_not_exists, unlogged, owner } => {
                let access = self.access_for(Some(tx), None)?;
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
                            ddl.alter_sequence_owner(name, Some((self.lookup_name(tx, table)?, column)))?;
                        }
                    }
                }
                "CREATE SEQUENCE"
            }
            CreateSchema { name, if_absent, elements, source, .. } => {
                let name = if name.is_empty() { self.execution_settings().current_user() } else { name };
                self.create_schema(ddl, name, if_absent, elements, source, notices, pending)?;
                "CREATE SCHEMA"
            }
            SchemaOwner { name, owner } => {
                ddl.change_schema_owner(name, owner)?;
                "ALTER SCHEMA"
            }
            RenameRole { name, dest } => {
                if ddl.rename_role(catalog::Oid(self.settings.session_role()), name, dest)? {
                    notices.push((sql_error::SqlState::SUCCESSFUL_COMPLETION, "MD5 password cleared because of role rename".into()));
                }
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
                ddl.alter_view_options(self.lookup_name(tx, target)?, &changes)?;
                "ALTER VIEW"
            }
            AlterView { target, change } => {
                ddl.alter_view(self.lookup_name(tx, target)?, change)?;
                "ALTER VIEW"
            }
            CreateView {
                options, replace,
                target,
                columns,
                query,
            } => {
                self.create_view(ddl, target, columns, query, replace, &options, notices)?;
                "CREATE VIEW"
            }
            AlterSequence { target, ty, changes, if_exists, owner } => {
                let result = self.lookup_name(tx, target).and_then(|name| {
                    if let Some(mut changes) = changes {
                        if let Some(ty) = ty {
                            changes.width = Some(crate::ddl::sequence_width(self.access_for(Some(tx), None)?.resolver()?, ty)?);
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
                                Some((table, column)) => Some((self.lookup_name(tx, table)?, column)),
                                None => None,
                            };
                            ddl.alter_sequence_owner(name, owner)?;
                        }
                    }
                }
                "ALTER SEQUENCE"
            }
            AlterSequencePersistence { target, unlogged } => {
                ddl.set_sequence_persistence(self.lookup_name(tx, target)?, unlogged)?;
                "ALTER SEQUENCE"
            }
            RefreshMaterializedView(target, data, concurrently) => {
                self.refresh_materialized_view(ddl, self.lookup_name(tx, target)?, data, concurrently)?;
                "REFRESH MATERIALIZED VIEW"
            }
            CreateAs {
                explain,
                materialized,
                on_commit: _,
                storage,
                target,
                query,
                aliases,
                data,
                if_not_exists,
                unlogged,
            } => {
                let mut output = explain.map(|options| (super::explain::plan_columns(options), Vec::new()));
                let rows = self.create_as(ddl, target, query, aliases, data, materialized, if_not_exists,
                    unlogged, &storage, notices, settings, relations, explain.zip(output.as_mut()))?;
                if !plan_only { register_action(pending)?; }
                let reply = output.map(super::Reply::Plan).unwrap_or(super::Reply::Command("SELECT", Some(rows)));
                return Ok((reply, None));
            }
            CreatePartition {
                on_commit: _,
                storage,
                partition,
                options,
                unlogged,
                target,
                parent,
                bound,
            } => {
                self.partition_command(
                    ddl, self.lookup_name(tx, parent)?, table_name(target)?,
                    partition::Action::Create { bound, unlogged, options, partition, storage: &storage }, settings, notices,
                )?;
                register_action(pending)?;
                "CREATE TABLE"
            }
            Support(syntax) => {
                let snapshot = self.instance.engine().catalog_snapshot(tx)?;
                let resolver = self.instance.catalog()?.resolver(&snapshot).with_search_path(self.search_path());
                support::execute(ddl, resolver, syntax, self.search_path(), notices)?
            }
            StatementRule(rule) => {
                self.create_statement_rule(ddl, rule)?;
                "CREATE RULE"
            }
            ViewRule(rule) => {
                self.create_view_rule(ddl, rule)?;
                "CREATE RULE"
            }
            Rule { update, view, name, target, if_exists, values, row_rule, delete_column, cascade } => {
                let snapshot = self.instance.engine().catalog_snapshot(tx)?;
                let resolver = self.instance.catalog()?.resolver(&snapshot).with_search_path(self.search_path());
                if let Some(owner) = member_owner(resolver, table_name(view)?, if_exists, notices)? {
                    if row_rule && update && target.is_some() && resolver.relation(owner)?.is_some_and(|r| r.is_view()) {
                        let target = target.map(|table| self.lookup_name(tx, table)).transpose()?;
                        let images = values.iter().map(|node| rule::image_expression(node))
                            .collect::<Option<Vec<_>>>().ok_or_else(sql_error::unsupported)?;
                        ddl.create_insert_rule(owner, name, target.ok_or_else(sql_error::invalid_row)?, true, vec![], images)?;
                    } else if row_rule {
                        let relation = resolver.relation(owner)?.ok_or(catalog::Error::TableNotFound)?;
                        let source = if relation.is_view() {
                            crate::rows::view_metadata(&relation)?
                        } else {
                            self.access_for(Some(tx), None)?.table(view)?.metadata()
                        };
                        let dest = target.map(|t| self.access_for(Some(tx), None)?.table(t)).transpose()?;
                        let columns = dest.as_ref().map(|relation| relation.metadata());
                        let mut fields = Vec::new();
                        for (idx, expr) in values.iter().enumerate() {
                            let old = delete_column.is_some() || update && expr.find_row_reference(b"old", |_| true).is_some();
                            let image = catalog::TableName { schema: owner.schema, table: if old { "old" } else { "new" } };
                            let usage = if let Some(columns) = &columns {
                                let column = if let Some(field) = delete_column {
                                    let col = columns.columns.iter().find(|c| c.name == field.as_bytes())
                                        .ok_or_else(|| sql_error::undefined_column(field.as_bytes()))?;
                                    if !col.column_type.sql_type.is_signed_integer() { return Err(sql_error::unsupported()); }
                                    col
                                } else {
                                    columns.columns.get(idx).ok_or_else(sql_error::unsupported)?
                                };
                                ::ddl::ExpressionUse::Assignment(column.column_type.sql_type.clone())
                            } else {
                                ::ddl::ExpressionUse::Filter
                            };
                            let value = self.bind_row_expression(image, resolver, source.clone(), expr, usage)?;
                            fields.push((old, value));
                        }
                        let dest = dest.as_ref().map(|t| catalog::TableName { schema: &t.schema_name, table: &t.name });
                        if relation.is_view() && !update && delete_column.is_none() {
                            let table = dest.ok_or_else(sql_error::unsupported)?;
                            let columns = columns.ok_or_else(sql_error::unsupported)?;
                            let assignments = columns.columns.iter().zip(fields)
                                .map(|(column, (_, value))| (column.id, value)).collect();
                            ddl.create_view_rule(owner, name, table, false, catalog::ViewRule {
                                exists_alias: None,
                                event: catalog::TriggerEvent::Insert, instead: false,
                                target: resolver.relation(table)?.ok_or(catalog::Error::TableNotFound)?.oid(),
                                key: None, new_keys: Vec::new(), assignments, condition: None, output: catalog::RuleOutput::None,
                            })?;
                        } else {
                            ddl.create_row_rule(owner, name, dest, update, delete_column, fields, None)?;
                        }
                    } else {
                        let target = target.map(|table| self.lookup_name(tx, table)).transpose()?;
                        let mut expressions = Vec::new();
                        if !values.is_empty() {
                            let table = self.access_for(Some(tx), None)?.table(view)?;
                            let metadata = table.metadata();
                            let new = catalog::TableName { schema: owner.schema, table: "new" };
                            for (idx, expr) in values.iter().enumerate() {
                                let column = metadata.columns.get(idx).ok_or_else(sql_error::unsupported)?;
                                expressions.push(self.bind_row_expression(
                                    new, resolver, metadata.clone(), expr,
                                    ::ddl::ExpressionUse::Assignment(column.column_type.sql_type.clone()),
                                )?);
                            }
                        }
                        let result = match target {
                            Some(dest) => ddl.create_insert_rule(owner, name, dest, update, expressions, vec![]),
                            None => ddl.drop_rule(owner, name, if cascade {
                                catalog::DropBehavior::Cascade
                            } else {
                                catalog::DropBehavior::Restrict
                            }),
                        };
                        if let Err(error) = result {
                            if let (Some(e @ catalog::Error::MissingRule(..)), true) = (error.downcast_ref(), if_exists) {
                                notices.push((sql_error::SqlState::SUCCESSFUL_COMPLETION, format!("{e}, skipping")));
                            } else {
                                return Err(error);
                            }
                        }
                    }
                }
                if row_rule || target.is_some() { "CREATE RULE" } else { "DROP RULE" }
            }
            Maintenance { table, vacuum, analyze, full, columns } => {
                let Some(variables::Value::Integer(target)) = self.settings.get(variables::Key::DefaultStatisticsTarget) else {
                    return Err(catalog::Error::InvalidCatalog.into());
                };
                let mut maintain = |name: catalog::TableName<'_>| -> error::Result<()> {
                    if full {
                        ddl.vacuum_full(name, &columns)?;
                    }
                    if !ddl.maintain_table(name, &columns, analyze.then_some(*target as i64))? {
                        let operation = if vacuum { "vacuum" } else { "analyze" };
                        notices.warning(sql_error::SqlState::WARNING,
                            format!(r#"permission denied to {operation} "{}", skipping it"#, name.table));
                    }
                    Ok(())
                };
                if let Some(table) = table {
                    maintain(self.lookup_name(tx, table)?)?;
                } else {
                    let snapshot = self.instance.engine().catalog_snapshot(tx)?;
                    let resolver = self.instance.catalog()?.resolver(&snapshot).with_search_path(self.search_path());
                    for (schema, table) in resolver.maintenance_tables(catalog::Oid(self.settings.current_role()))? {
                        maintain(catalog::TableName { schema: &schema, table: &table })?;
                    }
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
                let oid = routine::function_reference(resolver, reference, notices)?;
                ddl.alter_function(oid, catalog::FunctionChange::CommentFunction(text))?;
                "COMMENT"
            }
            CommentDomain(target, constraint, text) => {
                let snapshot = self.instance.engine().catalog_snapshot(tx)?;
                let resolver = self.instance.catalog()?.resolver(&snapshot).with_search_path(self.search_path());
                let (_, ty) = resolver.resolve_domain(table_name(target)?)?;
                ddl.comment_domain(ty.oid(), constraint, text)?;
                "COMMENT"
            }
            Cast(syntax, behavior) => {
                let snapshot = self.instance.engine().catalog_snapshot(tx)?;
                let resolver = self.instance.catalog()?.resolver(&snapshot).with_search_path(self.search_path());
                cast::execute(ddl, resolver, syntax, behavior, notices)?
            }
            BinaryOperator(syntax, behavior) => {
                let snapshot = self.instance.engine().catalog_snapshot(tx)?;
                let resolver = self.instance.catalog()?.resolver(&snapshot).with_search_path(self.search_path());
                opclass::binary_operator(ddl, resolver, syntax, behavior, notices)?
            }
            OperatorClass(syntax, behavior) => {
                let snapshot = self.instance.engine().catalog_snapshot(tx)?;
                let resolver = self.instance.catalog()?.resolver(&snapshot).with_search_path(self.search_path());
                opclass::execute(ddl, resolver, syntax, behavior, notices)?
            }
            Block(language, source, span) => {
                let attempt = super::AttemptSettings::from(settings.take());
                let result = self.run_inline(ddl, language, source, notices, &attempt, pending);
                *settings = attempt.into_inner();
                result.map_err(|e| super::spi::locate_body(e, source, span))?;
                "DO"
            }
            Trigger(syntax) => {
                let snapshot = self.instance.engine().catalog_snapshot(tx)?;
                let resolver = self.instance.catalog()?.resolver(&snapshot).with_search_path(self.search_path());
                trigger::execute(self, ddl, resolver, syntax, notices)?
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
                    tag = Some(self.function_ddl(ddl, resolver, syntax, behavior, notices)?);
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
            CreateBaseType(target, options) => {
                let snapshot = self.instance.engine().catalog_snapshot(tx)?;
                let resolver = self.instance.catalog()?.resolver(&snapshot).with_search_path(self.search_path());
                let name = resolver.creation_target(table_name(target)?)?;
                if options.is_empty() {
                    ddl.create_shell(name)?;
                } else if options[0].storage_parameter().is_some() {
                    self.complete_fixed_type(ddl, resolver, name, options)?;
                } else {
                    let id = resolver.type_oid(Some(name.schema),name.table)?.ok_or_else(sql_error::unsupported)?;
                    let function = |node: &parser::Node, arg| -> error::Result<_> {
                        let relation = parser::TableNameSyntax::from_relation(node);
                        let function = opclass::object_name(&relation)?;
                        resolver.function_oid((!function.schema.is_empty()).then_some(function.schema),function.table,&[arg])?
                            .ok_or_else(sql_error::unsupported)
                    };
                    let input = function(&options[0], catalog::Oid::CSTRING)?;
                    let output = function(&options[1],id)?;
                    let storage = routine::signature_type(resolver,&options[2])?.oid();
                    ddl.complete_base_type(id,input,output,catalog::BaseLayout::Like { storage, collatable: options.len() == 4 })?;
                }
                "CREATE TYPE"
            }
            AddEnumValue { target, label, neighbor, if_absent } => {
                let snapshot = self.instance.engine().catalog_snapshot(tx)?;
                let resolver = self.instance.catalog()?.resolver(&snapshot).with_search_path(self.search_path());
                let name = table_name(target)?;
                let oid = resolver.type_oid((!name.schema.is_empty()).then_some(name.schema), name.table)?
                    .ok_or_else(|| catalog::Error::TypeNotFound(name.table.into()))?;
                if ddl.add_enum_value(oid, label, neighbor, if_absent)?.is_none() {
                    notices.push((sql_error::SqlState::SUCCESSFUL_COMPLETION,
                        format!(r#"enum label "{label}" already exists, skipping"#)));
                }
                "ALTER TYPE"
            }
            RenameEnumValue(target, old, new) => {
                let snapshot = self.instance.engine().catalog_snapshot(tx)?;
                let resolver = self.instance.catalog()?.resolver(&snapshot).with_search_path(self.search_path());
                let name = table_name(target)?;
                let oid = resolver.type_oid((!name.schema.is_empty()).then_some(name.schema), name.table)?
                    .ok_or_else(|| catalog::Error::TypeNotFound(name.table.into()))?;
                ddl.rename_enum_value(oid, old, new)?;
                "ALTER TYPE"
            }
            CreateEnum(target, labels) => {
                let snapshot = self.instance.engine().catalog_snapshot(tx)?;
                let resolver = self.instance.catalog()?.resolver(&snapshot).with_search_path(self.search_path());
                let labels = labels.iter().map(|label| std::str::from_utf8(label.as_text()))
                    .collect::<Result<Vec<_>, _>>()?;
                ddl.create_enum(resolver.creation_target(table_name(target)?)?, &labels)?;
                "CREATE TYPE"
            }
            CreateDomain(target, base, attributes) => {
                let snapshot = self.instance.engine().catalog_snapshot(tx)?;
                let resolver = self.instance.catalog()?.resolver(&snapshot).with_search_path(self.search_path());
                self.create_domain(ddl, resolver, target, base, attributes)?;
                "CREATE DOMAIN"
            }
            AlterDomain(target, action, behavior) => {
                let snapshot = self.instance.engine().catalog_snapshot(tx)?;
                let resolver = self.instance.catalog()?.resolver(&snapshot).with_search_path(self.search_path());
                self.alter_domain(ddl, resolver, table_name(target)?, action, behavior, notices)?;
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
                table.resolve_types(resolver, &mut bound, self.compile_settings().binding(name.schema.as_bytes(), false))?;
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
                let foreign = table.foreign_server.is_some();
                self.create_table(ddl, tx, table, notices, None)?;
                register_action(pending)?;
                if foreign { "CREATE FOREIGN TABLE" } else { "CREATE TABLE" }
            }
            ClusterTable(table, index) => {
                ddl.cluster_table(self.lookup_name(tx, table)?, index)?;
                "CLUSTER"
            }
            AttachIndex { parent, child, if_exists } => {
                match self.lookup_name(tx, parent) {
                    Err(error) if if_exists && matches!(error.downcast_ref(), Some(catalog::Error::TableNotFound)) => {
                        missing_relation(notices, parent.name);
                    }
                    Err(error) if matches!(error.downcast_ref(), Some(catalog::Error::TableNotFound)) => {
                        return Err(crate::diagnostic::missing_relation(&String::from_utf8_lossy(parent.name)));
                    }
                    result => {
                        let parent = result?;
                        let child = self.lookup_name(tx, child).map_err(|error| {
                            if matches!(error.downcast_ref(), Some(catalog::Error::TableNotFound)) {
                                crate::diagnostic::missing_relation(&String::from_utf8_lossy(child.name))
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
                let name = self.lookup_name(tx, relation).map_err(|error| {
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
                    .map(|(table, only)| self.lookup_name(tx, table).map(|name| (name, only)))
                    .collect::<error::Result<Vec<_>>>()?;
                for name in ddl.truncate_tables(&names, restart, cascade, |oid, before| {
                    self.fire_truncate(tx, oid, before, pending)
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
                self.alter_table(ddl, table, actions, notices, settings)?;
                if index { "ALTER INDEX" } else if view { "ALTER VIEW" } else { "ALTER TABLE" }
            }
            CreateForeignObject { name, wrapper } => {
                ddl.create_foreign_object(name, wrapper)?;
                if wrapper.is_some() { "CREATE SERVER" } else { "CREATE FOREIGN DATA WRAPPER" }
            }
            DropForeignObject { kind, name, if_exists, behavior } => {
                if let Some(objects) = ddl.drop_foreign_object(kind, name, behavior, self.search_path())? {
                    report_dropped(objects, notices);
                } else if if_exists {
                    notices.push((sql_error::SqlState::UNDEFINED_OBJECT,
                        format!(r#"{} "{name}" does not exist, skipping"#, kind.label())));
                } else {
                    return Err(catalog::Error::MissingMember(kind.label(), name.into()).into());
                }
                match kind {
                    catalog::ForeignObject::Server => "DROP SERVER",
                    catalog::ForeignObject::Wrapper => "DROP FOREIGN DATA WRAPPER",
                }
            }
            CreateExtension { name, schema, if_absent } => {
                let access = self.access_for(Some(tx), None)?;
                extension::create(ddl, access.resolver()?, notices, name, schema, if_absent)?;
                "CREATE EXTENSION"
            }
            DropExtension { name, if_exists, behavior } => {
                if let Some(objects) = ddl.drop_extension(name, behavior, self.search_path())? {
                    report_dropped(objects, notices);
                } else {
                    if !if_exists {
                        return Err(sql_error::Diagnostic::error(sql_error::SqlState::UNDEFINED_OBJECT,
                            format!(r#"extension "{name}" does not exist"#)).into());
                    }
                    notices.push((sql_error::SqlState::UNDEFINED_OBJECT,
                        format!(r#"extension "{name}" does not exist, skipping"#)));
                }
                "DROP EXTENSION"
            }
            CreateIndex(index) => {
                let kind = if index.nulls_not_distinct {
                    ::ddl::IndexKind::UniqueNullsNotDistinct
                } else if index.unique {
                    ::ddl::IndexKind::Unique
                } else {
                    ::ddl::IndexKind::Ordinary
                };
                let build = self.create_index(ddl, index, kind, notices)?;
                return Ok((super::Reply::Command("CREATE INDEX", None), build));
            }
            DropRelations {
                concurrently,
                relations,
                kind,
                if_exists,
                behavior,
            } => {
                use crate::ddl::DropKind;
                if concurrently {
                    if relations.len() != 1 {
                        return Err(sql_error::Diagnostic::error(sql_error::SqlState::FEATURE_NOT_SUPPORTED,
                            "DROP INDEX CONCURRENTLY does not support dropping multiple objects").into());
                    }
                    if matches!(behavior, ::ddl::DropBehavior::Cascade) {
                        return Err(sql_error::Diagnostic::error(sql_error::SqlState::FEATURE_NOT_SUPPORTED,
                            "DROP INDEX CONCURRENTLY does not support CASCADE").into());
                    }
                }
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
                            DropKind::ForeignTable => ("foreign table", name.table, SqlState::UNDEFINED_TABLE),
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
                    DropKind::ForeignTable => {
                        report_dropped(ddl.drop_foreign_tables(names, behavior, self.search_path())?, notices);
                        "DROP FOREIGN TABLE"
                    }
                    DropKind::Table => {
                        report_dropped(ddl.drop_tables(names, if_exists, behavior, self.search_path())?, notices);
                        "DROP TABLE"
                    }
                    DropKind::Index => {
                        ddl.drop_indexes(names, concurrently, if_exists, behavior)?;
                        "DROP INDEX"
                    }
                }
            }
        };
        Ok((super::Reply::Command(tag, None), None))
    }
}
