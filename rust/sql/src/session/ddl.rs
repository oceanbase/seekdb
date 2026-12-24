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

pub(crate) mod password;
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

pub(super) use ::ddl::command::notices::Notices;
use ::ddl::command::notices::*;

mod alter_table;
mod column_changes;
mod composite;
mod runtime;
mod create;
use ::ddl::command::foreign_key;
mod schema;
mod partition;
mod create_as;
mod checks;
mod routine;
mod sql_body;
mod restricted;
mod extension;
mod rule;
mod language;
mod sql_source;
use ::ddl::command::opclass;
mod domain;
use ::ddl::command::type_drop;
#[cfg(test)]
mod tests;
mod view;

impl Session {
    pub(super) fn ddl<'s>(
        &mut self,
        command: DdlStatement<'s>,
        parsed: &'s crate::ParsedStatement<'_>,
    ) -> error::Result<super::Reply> {
        if let Some((table, child)) = command.concurrent_detach() {
            return self.concurrent_detach(table, child).map_err(|error| parsed.locate(error));
        }
        command.check_transaction_block(self.active.is_some())?;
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
            self.ddl_context(tx)?.drop_tables(names, catalog::DropBehavior::Cascade)?;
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
        use ::ddl::command::execute::{Environment, Outcome};
        if command.creates_temporary_type() {
            self.check_restricted("create a type in a temporary schema")?;
        }
        if tx.is_read_only() {
            command.check_read_only()?;
        }
        if command.needs_temporary_namespace() {
            let namespace = self.temporary.get_or_init(Default::default);
            ddl.ensure_temporary_namespace(namespace)?;
            namespace.record_access();
        }

        let env = Environment {
            superuser: self.execution_settings().superuser(),
            current_user: self.execution_settings().current_user(),
            session_user: self.settings.session_user(),
            session_role: catalog::Oid(self.settings.session_role()),
            current_role: catalog::Oid(self.settings.current_role()),
            self_grant: match self.execution_settings().get(variables::Key::CreateroleSelfGrant) {
                Some(variables::Value::Text(value)) => Some(value),
                _ => None,
            },
            statistics_target: match self.settings.get(variables::Key::DefaultStatisticsTarget) {
                Some(variables::Value::Integer(value)) => Some(*value as i64),
                _ => None,
            },
        };
        let mut runtime = runtime::Runtime { session: self, ddl, settings, pending, relations };
        Ok(match command.execute(ddl, env, &mut runtime, notices)? {
            Outcome::Command(tag) => (super::Reply::Command(tag, None), None),
            Outcome::Index(build) => (super::Reply::Command("CREATE INDEX", None), build),
            Outcome::Query(reply) => (reply, None),
        })
    }
}
