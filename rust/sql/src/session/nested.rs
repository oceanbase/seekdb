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

//! Reentrant SQL borrows the caller's transaction. Only the current inner
//! statement may be retried. Its changes to constraint modes and queued
//! events are visible to callees and roll back with the failed attempt.
use super::{compile_read, functions, Access, Parameters, QueryRows, Session, Transaction};
use crate::rows::DeferredChecks;
use crate::{QuerySource, WriteSource};
use executor::ExecContext;
use std::cell::RefCell;
use std::num::NonZeroUsize;
use std::time::Instant;
use values::ScalarValue;

/// DDL checks active commands, cursor bindings and deferred events
/// without borrowing the rest of the owning session.
#[derive(Default)]
pub(crate) struct RelationActivity {
    pub(super) cursors: RefCell<super::cursor::Portals>,
    active: RefCell<Vec<catalog::Oid>>,
    pub(crate) constraints: crate::rows::ConstraintEvents,
}

/// A user function may re-enter arbitrarily many commands. Keep the
/// relation stack, never a borrow of the stack, across those calls.
pub(crate) struct ActiveRelation<'a>(&'a RefCell<Vec<catalog::Oid>>);

impl Drop for ActiveRelation<'_> {
    fn drop(&mut self) {
        self.0.borrow_mut().pop();
    }
}

impl Session {
    pub(crate) fn use_relation(&self, oid: catalog::Oid) -> ActiveRelation<'_> {
        self.activity.active.borrow_mut().push(oid);
        ActiveRelation(&self.activity.active)
    }
}

impl ddl::RelationUse for RelationActivity {
    fn is_active(&self, oid: catalog::Oid) -> bool {
        self.active.borrow().contains(&oid) || self.cursors.borrow().uses(oid)
    }

    fn has_pending(&self, oid: catalog::Oid) -> bool {
        self.constraints.contains(oid)
    }
}

pub(super) struct NestedSql<'a> {
    session: &'a Session,
    tx: &'a Transaction,
    control: ExecContext<'a>,
    relations: &'a [crate::rows::CommonRows],
    caller_snapshot: Option<&'a engine::Snapshot>,
    settings: Option<&'a functions::AttemptSettings>,
}

impl<'a> NestedSql<'a> {
    pub(super) fn new(session: &'a Session, tx: &'a Transaction, control: ExecContext<'a>) -> Self {
        Self {
            session,
            tx,
            control,
            relations: &[],
            caller_snapshot: None,
            settings: None,
        }
    }

    pub(super) fn with_relations(mut self, relations: &'a [crate::rows::CommonRows]) -> Self {
        self.relations = relations;
        self
    }

    pub(super) fn with_settings(mut self, settings: &'a functions::AttemptSettings) -> Self {
        self.settings = Some(settings);
        self
    }

    pub(super) fn with_snapshot(mut self, snapshot: Option<&'a engine::Snapshot>) -> Self {
        self.caller_snapshot = snapshot;
        self
    }

    pub(super) fn can_rebind(&self) -> bool {
        self.caller_snapshot.is_none() && super::can_rebind_statement(self.tx.isolation(), false)
    }

    fn advance_command(&self) {
        self.session
            .nested_command
            .set(self.session.nested_command.get().wrapping_add(1));
    }

    pub(super) fn statement<T>(
        &self,
        mut execute: impl FnMut(&Access<'_>, &mut DeferredChecks) -> error::Result<T>,
    ) -> error::Result<(T, DeferredChecks)> {
        let engine = self.session.instance.engine();
        self.advance_command();
        let mut waiting = None;
        loop {
            self.control.check()?;
            let statement = engine.begin_statement(self.tx)?;
            let mut read_version = None;
            // Retried statements must see the caller's settings, without
            // publishing changes from an abandoned attempt.
            let initial = self.settings.and_then(|s| s.borrow().clone());
            let changes = RefCell::new(initial.clone());
            let attempt: error::Result<_> = self.session.activity.constraints.attempt(|| {
                let mut access = self.session.access_for(Some(self.tx), Some(&statement))?;
                if self.settings.is_some() {
                    if let Some(settings) = initial.as_deref() {
                        access.path = self.session.path_for(settings);
                        access.settings = Some((self.session.config.as_ref(), settings));
                    }
                    access.statement_settings = Some(&changes);
                }
                if let Some(snapshot) = self.caller_snapshot {
                    access.snapshot = snapshot.clone();
                }
                read_version = Some(access.snapshot.version());
                access.transition_tables = self.relations;
                let mut checks = DeferredChecks::default();
                let value = execute(&access, &mut checks)?;
                Ok((value, checks))
            });
            if let Err(cleanup) = engine.end_statement(self.tx, &statement, attempt.is_err()) {
                // A deadlock victim or timed out transaction can already be
                // gone. Preserve the cause through every enclosing command.
                use error::transaction::Failure::{Deadlock, TimedOut};
                return match &attempt {
                    Err(e)
                        if matches!(engine::transaction_failure(e), Some(Deadlock | TimedOut)) =>
                    {
                        attempt
                    }
                    _ => Err(cleanup.into()),
                };
            }
            drop(statement);
            match attempt {
                Err(ref err) if err.is::<engine::RowConflict>() => {
                    if let Some(engine::RowConflict(Some(watch))) = err.downcast_ref() {
                        let started = *waiting.get_or_insert_with(Instant::now);
                        let (limit, expired) = self.tx.wait_limit(started);
                        let remaining = limit.saturating_sub(started.elapsed());
                        if !self
                            .tx
                            .wait_interruptible(remaining, |timeout| watch.wait(timeout))?
                        {
                            return Err(expired.into());
                        }
                    }
                }
                Err(ref err)
                    if self.can_rebind()
                        && engine::transaction_failure(err)
                            == Some(error::transaction::Failure::StaleWrite)
                        && self.session.can_refresh_snapshot(read_version)? => {}
                Ok(result) => {
                    if let Some(settings) = self.settings {
                        settings.replace(changes.into_inner());
                    }
                    return Ok(result);
                }
                Err(error) => return Err(error),
            }
        }
    }

    /// Utility commands retain the caller's active relation and permissions.
    /// Some commands stage several catalog operations under one savepoint.
    pub(super) fn utility(
        &self,
        command: crate::DdlStatement<'_>,
        notices: &mut super::ddl::Notices,
        pending: &mut DeferredChecks,
    ) -> error::Result<super::Reply> {
        self.control.check()?;
        if command.explain_options().is_some() {
            self.check_explain()?;
        }
        if self.session.in_parallel() {
            return Err(crate::diagnostic::parallel_write("a utility command"));
        }
        command.check_nested()?;
        self.advance_command();
        let mut checks = DeferredChecks::default();
        let (reply, _) = self.session
            .instance
            .engine()
            .with_savepoint(self.tx, || {
                self.session.stage_utility(
                    self.tx,
                    command,
                    notices,
                    self.settings.ok_or_else(sql_error::invalid_row)?,
                    &mut checks,
                    self.relations,
                )
            })?;
        pending.append(checks);
        Ok(reply)
    }

    pub(super) fn set_constraints(
        &self,
        pending: &mut DeferredChecks,
        names: &[crate::TableReference<'_>],
        deferred: bool,
    ) -> error::Result<()> {
        let (generated, _) =
            self.statement(|access, _| self.session.change_constraints(access, names, deferred))?;
        pending.append(generated);
        Ok(())
    }

    // Earlier statements in the same function can change resource limits.
    // Use the settings snapshot for this attempt.
    fn statement_control(&self, access: &Access<'_>) -> ExecContext<'a> {
        match access.settings {
            Some((_, settings)) => self.session.statement_limits(
                self.control.with_sort_target(settings.work_mem_bytes()),
                settings,
                &self.session.instance.active_workers,
            ),
            None => self.control,
        }
    }

    pub(super) fn write(
        &self,
        pending: &mut DeferredChecks,
        write: WriteSource<'_>,
        params: (Parameters<'_>, &[ScalarValue]),
    ) -> error::Result<(u64, Option<QueryRows>)> {
        // A PARALLEL SAFE function can still invoke a SQL script containing DML.
        self.session.check_parallel_write(write.command_tag())?;
        let (result, checks) = self.statement(|access, checks| {
            let notice = |message| self.session.function_notice(message);
            let mut writer = self
                .session
                .statement_writer(access, &notice, self.can_rebind())?;
            self.session
                .nested_write(access, &mut writer, self.statement_control(access), checks, write, params, None)
        })?;
        pending.append(checks);
        Ok(result)
    }

    fn check_parallel_query(
        &self, access: &Access<'_>, query: QuerySource<'_>, types: Parameters<'_>, analyze: bool,
    ) -> error::Result<()> {
        if !self.session.in_parallel() {
            return Ok(());
        }
        let read = query.node.as_query().is_some();
        let modifies = !read || query.node.materialized_with_clause().definitions()
            .any(|definition| definition.query.as_query().is_none());
        if !modifies && !query.node.contains_query_lock() {
            return Ok(());
        }
        // As for a direct mutation, check permanent targets before rejecting
        // the operation in parallel mode. Plain EXPLAIN does not write.
        if analyze && read && self.tx.is_read_only() {
            super::write::commands::check_read_only_select(access, query, types, self.control)?;
        }
        // Even EXPLAIN without ANALYZE initializes an output command ID
        // for DML, modifying CTEs and row locks. SPI cannot advance it in
        // parallel mode. ANALYZE instead checks actual writes at startup.
        if !analyze || !modifies {
            return Err(sql_error::Diagnostic::error(
                sql_error::SqlState::INVALID_TRANSACTION_STATE,
                "cannot start commands during a parallel operation",
            ).into());
        }
        if read {
            return Err(crate::diagnostic::parallel_write("SELECT"));
        }
        // For an executing mutation, bind_mutation checks the resolved
        // target's read-only and parallel restrictions in that order.
        Ok(())
    }

    fn check_explain(&self) -> error::Result<()> {
        if self.caller_snapshot.is_some() {
            return Err(sql_error::Diagnostic::error(
                sql_error::SqlState::FEATURE_NOT_SUPPORTED,
                "EXPLAIN is not allowed in a non-volatile function",
            )
            .into());
        }
        Ok(())
    }

    // A shared NOT MATERIALIZED read needs the same volatility and locking
    // checks as a top-level SELECT. Bind the definition against this attempt's
    // snapshot and search path, keeping its scan bindings private.
    fn inline_requested_cte(
        access: &Access<'_>, query: QuerySource<'_>, types: Parameters<'_>,
    ) -> error::Result<Option<parser::Node>> {
        if !query.node.with_clause().definitions().next().is_some_and(|d| d.inline_requested)
            || !query.node.requires_cte_materialization()
        {
            return Ok(None);
        }
        Session::resolve_read_ctes(query, types, || Ok(access.with_common(access.common)))
    }

    pub(super) fn explain(
        &self,
        access: &Access<'_>,
        parsed: &crate::ParsedStatement<'_>,
        command: &crate::Statement<'_>,
        params: (Parameters<'_>, &[ScalarValue]),
        pending: Option<&mut DeferredChecks>,
    ) -> error::Result<QueryRows> {
        use super::{explain, prepared::ExplainedRead, write::NamedWrite, SessionCommand, Statement};
        self.check_explain()?;
        let statement;
        let body;
        let values;
        let (query, options, params, metadata) = match *command {
            Statement::Select { query, explain: Some(format) } => {
                (query, explain::options(format)?, params, None)
            }
            Statement::Session(SessionCommand::Execute { name, args, explain: Some(options) }) => {
                // EXECUTE arguments are utility expressions. They have no SPI
                // USING parameters and must be evaluated once, outside retries.
                statement = self.session.require_statement(name, args.len())?;
                parsed.check_parameters(0)?;
                let metadata = &statement.metadata;
                let arguments = self.session.bind_execute_arguments(access, metadata, args)?;
                values = arguments.evaluate(self.session, access, None)?;
                let settings = access.settings.ok_or_else(sql_error::invalid_row)?.1;
                body = statement.parse(Session::compile_settings_for(settings))?;
                let query = match body.classify()? {
                    Statement::Select { query, explain: None } => query,
                    Statement::Write(write) => write.into(),
                    _ => return Err(sql_error::unsupported()),
                };
                let params = (metadata.binding_parameters(), values.as_slice());
                (query, options, params, Some(metadata))
            }
            _ => return Err(sql_error::invalid_row()),
        };
        if options.analyze && (pending.is_none() || self.session.procedural_argument.get()) {
            return Err(sql_error::unsupported());
        }
        let read = query.node.as_query().is_some();
        let named = metadata.filter(|_| !read).map(|metadata| {
            // Argument evaluation can call set_config. Choose the plan using
            // the same settings as the nested statement, once across retries.
            let pending = self.settings.map(|settings| settings.borrow());
            let settings = pending.as_ref().and_then(|s| s.as_deref())
                .or_else(|| access.settings.map(|(_, settings)| settings))
                .ok_or_else(sql_error::invalid_row)?;
            NamedWrite::new(query.analyzed_write(options), metadata, params.1,
                Session::force_generic_plan_for(settings), options)
        }).transpose()?;
        let (result, checks) = self.statement(|access, checks| {
            self.check_parallel_query(access, query, params.0, options.analyze)?;
            let output = explain::PlanOutput::new(access, query.node, options);
            let rewritten = if read && metadata.is_none() {
                Self::inline_requested_cte(access, query, params.0)?
            } else {
                None
            };
            let query = QuerySource { node: rewritten.as_ref().unwrap_or(query.node), ..query };
            if let Some(metadata) = metadata.filter(|meta| read && meta.write_targets.is_empty()) {
                let plan = ExplainedRead::compile(access, query, metadata, params.1, output);
                if self.can_rebind() && access.needs_rebind(&plan)? {
                    return Err(error::transaction::Failure::StaleWrite.into());
                }
                return if options.analyze {
                    plan?.analyze(self.session, access, self.statement_control(access), checks)
                } else {
                    plan?.describe(access)
                };
            }
            if !options.analyze {
                if let Some(named) = &named {
                    let result = explain::mutation::describe(
                        access, query.analyzed_write(options), params.0, output, Some(named),
                    )?;
                    named.record();
                    return Ok(result);
                }
                return explain::describe(access, query, params, output);
            }
            let notice = |message| self.session.function_notice(message);
            let mut writer = self
                .session
                .statement_writer(access, &notice, self.can_rebind())?;
            if read {
                self.session.analyze_query(
                    access,
                    &mut writer,
                    self.statement_control(access),
                    checks,
                    query,
                    params,
                    output,
                    metadata.map_or(&[], |meta| meta.write_targets.as_slice()),
                )
            } else {
                let write = query.analyzed_write(options);
                let (_, rows) = self.session.nested_write(
                    access,
                    &mut writer,
                    self.statement_control(access),
                    checks,
                    write,
                    params,
                    Some((output, named.as_ref())),
                )?;
                rows.ok_or_else(sql_error::invalid_row)
            }
        })?;
        if let Some(pending) = pending {
            pending.append(checks);
        }
        Ok(result)
    }

    pub(super) fn query(
        &self,
        query: QuerySource<'_>,
        params: (Parameters<'_>, &[ScalarValue]),
        row_limit: Option<usize>,
        pending: Option<&RefCell<DeferredChecks>>,
    ) -> error::Result<QueryRows> {
        self.collect_query(query, params, row_limit, pending, None)
    }

    // A scalar record result retains one row but still executes the entire
    // statement. A real row_limit, in contrast, stops the source itself.
    pub(super) fn collect_query(
        &self,
        query: QuerySource<'_>,
        params: (Parameters<'_>, &[ScalarValue]),
        row_limit: Option<usize>,
        pending: Option<&RefCell<DeferredChecks>>,
        mut check_tail: Option<&mut RecordTail<'_>>,
    ) -> error::Result<QueryRows> {
        let (result, checks) = self.statement(|access, checks| {
            self.check_parallel_query(access, query, params.0, true)?;
            let rewritten = Self::inline_requested_cte(access, query, params.0)?;
            let query = QuerySource { node: rewritten.as_ref().unwrap_or(query.node), ..query };
            if query.node.requires_cte_materialization() {
                if pending.is_none() {
                    return Err(sql_error::unsupported());
                }
                let notice = |message| self.session.function_notice(message);
                let mut writer =
                    self.session
                        .statement_writer(access, &notice, self.can_rebind())?;
                let (output, mut rows) = self.session.execute_writable_query(
                    access,
                    &mut writer,
                    self.statement_control(access),
                    checks,
                    query,
                    params,
                    &[],
                    check_tail.as_deref_mut(),
                )?;
                if let Some(limit) = row_limit {
                    rows.truncate(limit);
                }
                return Ok((output, rows));
            }
            let plan = compile_read(access, query, params.0);
            // Acquiring a relation lock can outlive a catalog change. Retry
            // only this inner statement, before evaluating any expression.
            if self.can_rebind() && access.needs_rebind(&plan)? {
                return Err(error::transaction::Failure::StaleWrite.into());
            }
            let plan = plan?;
            let control = self.statement_control(access);
            let calls = RefCell::default();
            let functions = functions::Calls::new(self.session, access);
            let functions = if pending.is_some() {
                functions.with_checks(&calls)
            } else {
                functions
            };
            let result = functions.evaluate(|eval| {
                collect_read(access, &plan, params.1, control, eval, row_limit, check_tail.as_deref_mut(), None)
            })?;
            checks.append(calls.into_inner());
            Ok(result)
        })?;
        if let Some(pending) = pending {
            pending.borrow_mut().append(checks);
        }
        Ok(result)
    }
}

pub(super) type RecordTail<'a> = dyn FnMut(
    &[crate::SelectColumn], &column_batch::DataChunk, &sql_types::RowLayout, usize,
) + 'a;

/// Query rows escape the plan. Stop a bounded read at its demand, but
/// execute a scalar record body to completion even after its first row.
pub(super) fn collect_read(
    access: &Access<'_>,
    plan: &super::ReadPlan,
    parameters: &[ScalarValue],
    control: ExecContext<'_>,
    eval: physical_expr::EvalContext<'_>,
    row_limit: Option<usize>,
    mut check_tail: Option<&mut RecordTail<'_>>,
    mut reservation: Option<&mut executor::Reservation>,
) -> error::Result<QueryRows> {
    let mut rows = Vec::new();
    let mut remaining = row_limit.unwrap_or(usize::MAX);
    let mut retained = 0;
    plan.execute(parameters, access, control, eval, |mut batches| {
        let mut chunk = column_batch::DataChunk::default();
        while let Some(size) = NonZeroUsize::new(remaining.min(64)) {
            if !batches.next(size, &mut chunk)? {
                break;
            }
            let count = chunk.logical_len();
            remaining -= count;
            let keep = if check_tail.is_some() { usize::from(rows.is_empty()) } else { count };
            if keep != 0 {
                let reader = chunk.materializer(batches.layout()).map_err(physical_expr::Error::from)?;
                for position in chunk.rows().iter(chunk.physical_len()).take(keep) {
                    let row = reader.retain(position).map_err(physical_expr::Error::from)?;
                    if let Some(held) = &mut reservation {
                        held.reserve_slot(&mut rows)?;
                        held.retain_row(&row)?;
                    } else {
                        control.account_rows(&mut retained, std::slice::from_ref(&row))?;
                    }
                    rows.push(row);
                }
            }
            if let Some(check) = &mut check_tail {
                if keep < count {
                    check(plan.columns(), &chunk, batches.layout(), keep);
                }
            }
        }
        Ok(())
    })?;
    Ok((plan.columns().to_vec(), rows))
}
