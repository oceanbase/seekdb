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

pub(super) struct MaintenanceBudget<'a> {
    control: executor::ExecContext<'a>,
    limit: usize,
}

impl MaintenanceBudget<'_> {
    fn workers(&self) -> Option<&dyn ::ddl::MaintenanceWorkers> {
        (self.limit > 0).then_some(self)
    }
}

impl ::ddl::MaintenanceWorkers for MaintenanceBudget<'_> {
    fn with_workers(&self, requested: usize, operation: &mut dyn FnMut(usize)) {
        let slots = self.control.reserve_workers(requested.min(self.limit));
        operation(slots.count());
    }
}

pub(super) use ::ddl::notices::Notices;

mod access;
mod runtime;
mod schema;
mod create_as;
mod routine;
mod sql_body;
mod restricted;
mod extension;
mod language;
mod sql_source;
#[cfg(test)]
mod tests;

impl Session {
    pub(super) fn ddl<'s>(
        &mut self,
        command: DdlStatement<'s>,
        parsed: &'s crate::ParsedStatement<'_>,
    ) -> error::Result<super::Reply> {
        command.check_transaction_block(self.active.is_some())?;
        if let Some(detach) = command.concurrent_detach() {
            return self.concurrent_detach(detach).map_err(|error| parsed.locate(error));
        }
        let directory = self.instance.directory.clone();
        use ::ddl::command::DatabaseAccess;
        let mut rename = None;
        let mut _dropping = None;
        if let Some(access) = command.database_access()? {
            let reserve = |name: &str| directory.start_drop(name).ok_or_else(|| access.busy());
            match access {
                DatabaseAccess::Rename(name) => {
                    if !self.database_renames.guards.iter().any(|guard| guard.name() == name) {
                        rename = Some(reserve(name)?);
                    }
                }
                DatabaseAccess::Drop { name, .. } => _dropping = Some(reserve(name)?),
            }
        }
        let implicit = self.active.is_none();
        if self.active.is_none() {
            self.active = Some(self.begin_transaction(false)?);
        }
        let mut notices = Notices::default();
        let mut settings = None;
        if let Some((language, source, span)) = command.inline_block().filter(|_| implicit) {
            let result =
                self.run_top_level_block(language, source, &mut notices, &mut settings);
            self.notices.get_mut().extend(notices.0);
            self.transaction(if result.is_ok() {
                TransactionCommand::Commit
            } else {
                TransactionCommand::Rollback
            })?;
            if result.is_ok() {
                self.publish_settings(settings)?;
            }
            result
                .map_err(|error| parsed.locate(super::spi::locate_body(error, source, span)))?;
            return Ok(super::Reply::Command("DO", None));
        }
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
        if let Some(build) = build {
            // The registered expression index is now visible but unready.
            // A failed scan leaves that definition available for REINDEX.
            self.active = Some(self.begin_transaction(false)?);
            let built = self.active.as_ref().ok_or_else(sql_error::invalid_row)
                .and_then(|tx| self.with_ddl_context(tx, |ddl| build.finish(ddl)));
            self.transaction(if built.is_ok() { TransactionCommand::Commit } else { TransactionCommand::Rollback })?;
            built.map_err(|error| parsed.locate(error))?;
        }
        Ok(reply)
    }

    fn concurrent_detach(&mut self, detach: ::ddl::command::ConcurrentDetach<'_>) -> error::Result<super::Reply> {
        // An interruption after this commit leaves a durable pending link.
        // FINALIZE re-enters exactly the same second transaction.
        let pending = self.with_statement(true, |session, access, writer, _, _| {
            let resolver = access.resolver()?;
            session.with_ddl_context(writer.tx, |ddl| detach.begin(ddl, resolver))
        })?;
        self.with_statement(true, |session, _, writer, _, _| {
            session.with_ddl_context(writer.tx, |ddl| pending.finish(ddl))
        })?;
        Ok(super::Reply::Command("ALTER TABLE", None))
    }

    pub(super) fn maintenance_budget(&self, settings: &variables::SessionSettings) -> MaintenanceBudget<'_> {
        let control = self.statement_limits(
            executor::ExecContext::default(), settings, &self.instance.active_workers,
        );
        let limit = if self.in_parallel() { 0 } else {
            settings.max_parallel_workers().min(settings.max_parallel_maintenance_workers())
        };
        MaintenanceBudget { control, limit }
    }

    pub(super) fn with_ddl_context<T>(
        &self,
        tx: &engine::Transaction,
        run: impl FnOnce(&Ddl<'_>) -> error::Result<T>,
    ) -> error::Result<T> {
        let settings = self.execution_settings();
        let budget = self.maintenance_budget(settings);
        let ddl = self.ddl_for(tx, settings)?.with_maintenance_workers(budget.workers());
        run(&ddl)
    }

    fn ddl_for<'a>(&'a self, tx: &'a engine::Transaction, settings: &'a variables::SessionSettings) -> error::Result<Ddl<'a>> {
        Ok(Ddl::in_transaction(
            self.instance.catalog()?,
            self.instance.engine().catalog_transaction(tx),
            catalog::Oid(settings.current_role()),
            self.path_for(settings),
        ).with_relation_use(&self.activity))
    }

    /// Keep the next registration set private until commit succeeds. A
    /// failed transaction may roll back a DROP or a new registration.
    pub(super) fn apply_on_commit(
        &self,
        tx: &engine::Transaction,
        actions: &[::ddl::host::OnCommit],
    ) -> error::Result<Vec<::ddl::host::OnCommit>> {
        self.apply_on_commit_to(tx, actions, &self.on_commit)
    }

    fn apply_on_commit_to(
        &self,
        tx: &engine::Transaction,
        actions: &[::ddl::host::OnCommit],
        registered: &[::ddl::host::OnCommit],
    ) -> error::Result<Vec<::ddl::host::OnCommit>> {
        if actions.is_empty() && registered.is_empty() { return Ok(Vec::new()); }
        let namespace = self.temporary.get().ok_or_else(sql_error::invalid_row)?;
        let snapshot = self.instance.engine().catalog_snapshot(tx)?;
        if actions.is_empty() && !snapshot.has_transaction_writes() { return Ok(registered.to_vec()); }
        self.with_ddl_context(tx, |ddl| {
            ddl.apply_on_commit(namespace, &snapshot, registered.iter().chain(actions).copied())
        })
    }

    fn stage_ddl(
        &mut self,
        command: DdlStatement<'_>,
        notices: &mut Notices,
        settings: &mut Option<Box<variables::SessionSettings>>,
    ) -> error::Result<(super::Reply, Option<::ddl::host::IndexBuild>)> {
        let saved = command.schema_scope().map(|(name, owner)| self.enter_schema(name, owner)).transpose()?;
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
    ) -> error::Result<(super::Reply, Option<::ddl::host::IndexBuild>)> {
        let tx = self.active.as_ref().ok_or_else(sql_error::invalid_row)?;
        let mut pending = crate::rows::DeferredChecks::default();
        // One statement may stage several DDL operations, e.g. create a
        // sequence before acquiring the OWNED BY relation lock. A stale
        // schema retry must not observe the previous attempt's objects.
        let changes = super::AttemptSettings::default();
        let reply = self.activity.constraints.attempt(|| {
            self.instance.engine().with_savepoint(tx, || {
                self.stage_utility(tx, command, notices, &changes, &mut pending, &[])
            })
        })?;
        *settings = changes.into_inner();
        self.deferred.finish_command(pending, &self.activity.constraints);
        Ok(reply)
    }

    pub(super) fn stage_utility(
        &self,
        tx: &engine::Transaction,
        command: DdlStatement<'_>,
        notices: &mut Notices,
        settings: &super::AttemptSettings,
        pending: &mut crate::rows::DeferredChecks,
        relations: &[crate::rows::CommonRows],
    ) -> error::Result<(super::Reply, Option<::ddl::host::IndexBuild>)> {
        use ::ddl::host::{StatementOptions, Outcome};
        if self.procedural_argument.get() {
            return Err(sql_error::unsupported());
        }
        if command.creates_temporary_type() {
            self.check_restricted("create a type in a temporary schema")?;
        }
        if tx.is_read_only() {
            command.check_read_only()?;
        }
        // A PL call can change identity, search_path or create its first temp
        // namespace between statements. Freeze settings here, never at call entry.
        let namespace = command.needs_temporary_namespace().then(|| self.temporary.get_or_init(Default::default));
        let mut statement = self.environment(tx, settings);
        if command.uses_transition_tables() {
            statement.transitions = relations;
        }
        let current = statement.settings();
        let notice = |message| self.function_notice(message);
        let budget = self.maintenance_budget(current);
        let ddl = self.ddl_for(tx, current)?
            .with_maintenance_workers(budget.workers())
            .with_notice(&notice);
        if let Some(namespace) = namespace {
            ddl.ensure_temporary_namespace(namespace)?;
            namespace.record_access();
        }
        let env = StatementOptions {
            superuser: current.superuser(),
            current_user: current.current_user(),
            session_user: current.session_user(),
            session_role: catalog::Oid(current.session_role()),
            self_grant: match current.get(variables::Key::CreateroleSelfGrant) {
                Some(variables::Value::Text(value)) => Some(value),
                _ => None,
            },
            statistics_target: match current.get(variables::Key::DefaultStatisticsTarget) {
                Some(variables::Value::Integer(value)) => Some(*value as i64),
                _ => None,
            },
        };
        let mut runtime = runtime::Runtime { env: &statement, pending };
        Ok(match command.execute(&ddl, env, &mut runtime, notices)? {
            Outcome::Command(tag) => (super::Reply::Command(tag, None), None),
            Outcome::Index(build) => (super::Reply::Command("CREATE INDEX", None), build),
            Outcome::Query(reply) => (reply, None),
            Outcome::Skipped { explain, planned } => (create_as::skipped(explain, planned)?, None),
        })
    }
}
