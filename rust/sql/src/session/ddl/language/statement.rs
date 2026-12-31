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

//! Adapt caller parameters and consumption limits to a native read or write.
//! Prepared reads own their snapshot and bindings, including across re-entrant
//! loop bodies. Only OPEN transfers ownership to the session's portal table.
use super::*;
use crate::session::{environment::Environment, OUTPUT_BATCH_ROWS, ReadPlan, Reply};
use sql_spi::{
    Arguments, Bind, Column, CommandKind, Demand, Executed, Output, Plan, Purpose, Row, Statements,
};
use std::num::NonZeroUsize;

pub(super) fn columns(columns: &[crate::SelectColumn]) -> error::Result<Vec<Column>> {
    columns
        .iter()
        .map(|c| {
            Ok((
                std::str::from_utf8(&c.name)?.to_owned(),
                c.descriptor.sql_type.clone(),
            ))
        })
        .collect()
}

fn mode(args: &Arguments) -> Parameters<'_> {
    if args.types.is_empty() {
        Parameters::Simple
    } else {
        Parameters::Prepared(&args.types)
    }
}

fn sql_context(error: error::Error, source: &[u8]) -> error::Error {
    spi::annotate(error, |report| {
        let sql = String::from_utf8_lossy(source);
        if let Some(position) = report.position.take() {
            report.internal_query = Some(Box::new(sql_error::InternalQuery {
                sql: sql.into_owned(),
                position,
            }));
        } else {
            spi::add_context(report, format!(r#"SQL statement "{}""#, sql.trim_end()));
        }
    })
}

// Cursor commands may follow empty SQL statements. Report positions in the
// complete original source, including errors deferred until the first pull.
fn shift_position(error: error::Error, prefix: usize) -> error::Error {
    if prefix == 0 {
        return error;
    }
    spi::annotate(error, |report| {
        if let Some(pos) = &mut report.position {
            *pos += prefix;
        }
    })
}

struct Prepared<'a, 'call, 'tx> {
    host: &'a Invocation<'call, 'tx>,
    env: Environment<'a>,
    snapshot: engine::Snapshot,
    bindings: RefCell<Vec<crate::rows::Binding>>,
    locator: Option<catalog::RelationVersion>,
    casts: crate::session::record::RecordCasts,
    plan: ReadPlan,
    columns: Vec<Column>,
    args: Arguments,
    constant: bool,
    prefix: usize,
}

impl Prepared<'_, '_, '_> {
    // Bindings belong to the prepared plan between executions. Lend them to
    // Access for a pull, including while its receiver runs nested statements.
    fn with_access<T>(
        &self,
        execute: impl FnOnce(&Access<'_>) -> error::Result<T>,
    ) -> error::Result<T> {
        let mut bindings = self
            .bindings
            .try_borrow_mut()
            .map_err(|_| sql_error::invalid_row())?;
        let mut access = self.env.access_at(self.snapshot.clone());
        access.bindings = RefCell::new(std::mem::take(&mut *bindings));
        let result = execute(&access);
        *bindings = access.bindings.into_inner();
        result
    }
}

impl Plan for Prepared<'_, '_, '_> {
    fn columns(&self) -> &[Column] {
        &self.columns
    }
    fn parameterized(&self) -> bool {
        !self.args.values.is_empty()
    }
    fn constant(&self) -> bool {
        self.constant
    }

    fn read(&self, demand: Demand) -> error::Result<Output> {
        self.with_access(|access| {
            spi::read(
                self.host.session,
                access,
                &self.plan,
                &self.args.values,
                demand,
                self.host.pending.borrow_mut().as_deref_mut(),
                self.host.run,
            )
        })
    }

    fn stream(
        &self,
        mode: sql_spi::StreamMode,
        receive: &mut dyn FnMut(Row) -> error::Result<bool>,
    ) -> error::Result<()> {
        self.with_access(|access| {
            let reentrant = matches!(mode, sql_spi::StreamMode::Reentrant);
            let host = self.host;
            let spi = spi::Spi::new(
                host.session,
                access,
                host.run,
                host.pending.borrow().is_some(),
            );
            spi.query(&self.plan, &self.args.values, |mut batches| {
                // A callback can stop a loop, and RETURN QUERY can keep
                // earlier results when an exception handler catches a
                // later error. Both consumers observe ordered effects.
                let limit = if batches.requires_ordered_callback() {
                    NonZeroUsize::MIN
                } else {
                    OUTPUT_BATCH_ROWS
                };
                let mut request = if reentrant {
                    limit.min(NonZeroUsize::new(10).unwrap())
                } else {
                    limit
                };
                let mut chunk = column_batch::DataChunk::default();
                while batches.next(request, &mut chunk)? {
                    host.run.control.check()?;
                    if reentrant {
                        spi.publish(host.pending.borrow_mut().as_deref_mut())
                    }
                    for row in crate::session::owned_rows(&chunk, batches.layout()) {
                        if !receive(row?)? {
                            return Ok(());
                        }
                    }
                    if reentrant {
                        request = limit.min(NonZeroUsize::new(50).unwrap())
                    }
                }
                Ok(())
            })?;
            spi.publish(host.pending.borrow_mut().as_deref_mut());
            Ok(())
        })
        .map_err(|error| shift_position(error, self.prefix))
    }

    fn open(self: Box<Self>, name: &str, source: &[u8], scroll: Option<bool>, pinned: bool) -> error::Result<u64> {
        let Self {
            host,
            env,
            snapshot,
            bindings,
            plan,
            args,
            locator,
            casts,
            ..
        } = *self;
        let mut access = env.access_at(snapshot);
        access.bindings = bindings;
        host.session.portals.open_query(
            name,
            source,
            crate::session::portal::QueryPlan {
                plan,
                parameters: args.values,
                access,
                casts,
                locator,
            },
            scroll,
            pinned,
            host.run.control,
        )
    }
}

impl Invocation<'_, '_> {
    // Catalog lookups may see newer DDL, but query rows obey the caller's
    // isolation level. Stable functions keep the invoking statement's view.
    fn query_access<'a>(&self, env: &'a Environment<'_>) -> error::Result<Access<'a>> {
        let snapshot = match (self.caller_snapshot, &self.session.worker) {
            (Some(snapshot), _) => snapshot.clone(),
            (None, Some(worker)) => worker.snapshot.clone(),
            (None, None) => self
                .session
                .instance
                .engine()
                .snapshot(Some(env.transaction()))?,
        };
        Ok(env.access_at(snapshot))
    }

    fn nested<'a>(&'a self, tx: &'a engine::Transaction) -> crate::session::nested::NestedSql<'a> {
        crate::session::nested::NestedSql::new(self.session, tx, self.run.control)
            .with_settings(self.run.settings)
            .with_relations(&self.transitions)
            .with_snapshot(self.caller_snapshot)
    }

    fn check_locking_read(&self, node: &parser::Node) -> error::Result<()> {
        if self.caller_snapshot.is_some() && node.contains_query_lock() {
            use parser::query::LockClause::*;
            let tag = match node.as_query().and_then(|query| query.lock()) {
                Some(KeyShare | KeyShareNoWait | KeyShareSkipLocked) => "SELECT FOR KEY SHARE",
                Some(Share | ShareNoWait | ShareSkipLocked) => "SELECT FOR SHARE",
                Some(NoKeyUpdate | NoKeyUpdateNoWait | NoKeyUpdateSkipLocked) => "SELECT FOR NO KEY UPDATE",
                Some(Wait | NoWait | SkipLocked | Duration(_)) => "SELECT FOR UPDATE",
                None => "SELECT",
            };
            return Err(Diagnostic::error(SqlState::FEATURE_NOT_SUPPORTED,
                format!("{tag} is not allowed in a non-volatile function")).into());
        }
        Ok(())
    }

    fn utility(
        &self,
        env: &Environment<'_>,
        command: crate::DdlStatement<'_>,
        pending: &mut DeferredChecks,
    ) -> error::Result<Reply> {
        // Publish utility notices before the next PL statement can emit its own.
        let mut emitted = Notices::default();
        let result = self.nested(env.transaction()).utility(command, &mut emitted, pending);
        self.session.notices.borrow_mut().append(&mut emitted.0);
        result
    }

    fn prepare_read(
        &self,
        access: &Access<'_>,
        parsed: &crate::ParsedStatement<'_>,
        command: &crate::Statement<'_>,
        args: &Arguments,
        purpose: spi::Purpose<'_>,
    ) -> error::Result<Option<ReadPlan>> {
        if matches!(command,
            crate::Statement::Select { explain: Some(_), .. }
            | crate::Statement::Session(crate::SessionCommand::Execute { explain: Some(_), .. })
        ) {
            let (columns, rows) = self.nested(access.owner.ok_or_else(sql_error::invalid_row)?)
                .explain(
                    access,
                    parsed,
                    command,
                    (mode(args), &args.values),
                    self.pending.borrow_mut().as_deref_mut(),
                )
                .map_err(|err| parsed.locate(err))?;
            return ReadPlan::materialized(columns, rows).map(Some);
        }
        if let crate::Statement::Select { query, explain: None } = *command {
            self.check_locking_read(query.node)?;
            if query.node.requires_cte_materialization() {
                if query.node.materialized_with_clause().definitions().any(|d| d.query.as_query().is_none()) {
                    self.writable(command)?;
                }
                let checks = RefCell::default();
                let (columns, rows) = self
                    .nested(access.owner.ok_or_else(sql_error::invalid_row)?)
                    .query(query, (mode(args), &args.values), None, Some(&checks))
                    .map_err(|err| parsed.locate(err))?;
                if let Some(pending) = self.pending.borrow_mut().as_deref_mut() {
                    pending.append(checks.into_inner());
                }
                return ReadPlan::materialized(columns, rows).map(Some);
            }
        }
        spi::prepare(access, parsed, command, mode(args), purpose)
    }

    fn bind<'a>(
        &self,
        access: &Access<'_>,
        source: &'a [u8],
        bind: Bind<'_>,
        names: bool,
        positioned: bool,
    ) -> error::Result<(crate::ParsedStatement<'a>, Arguments, Option<String>)> {
        let settings = access
            .settings
            .map(|(_, s)| s)
            .unwrap_or(&self.session.settings);
        let mut parsed = parse(source, Session::compile_settings_for(settings))?;
        let mut args = Arguments::default();
        let mut cursor = None;
        match bind {
            Bind::Named(locals) => {
                let policy = locals.conflict();
                parsed.expand_record_stars(|name| locals.record_fields(name));
                let ids = parsed.bind_external_parameters(policy, |path| locals.resolve(path))?;
                let stores = parsed.insert_parameters();
                for (index, id) in ids.into_iter().enumerate() {
                    let (ty, value) = locals.value(id, stores.contains(&index))?;
                    if names {
                        args.names.push(locals.name(id)?);
                    }
                    args.types.push(Some(ty));
                    args.values.push(value);
                }
                if positioned {
                    if let Some(name) = parsed.take_current_of() {
                        cursor = Some(locals.current_of(&name)?.unwrap_or(name));
                    }
                }
            }
            Bind::Positional(values) => {
                for (ty, value) in values {
                    if names {
                        let pos = args.values.len() + 1;
                        args.names.push((pos, format!("${pos}")));
                    }
                    args.types.push(Some(ty.clone()));
                    args.values.push(value.clone());
                }
                parsed.check_parameters(args.types.len())?;
                if positioned {
                    cursor = parsed.take_current_of();
                }
            }
        }
        Ok((parsed, args, cursor))
    }
    fn writable(&self, command: &crate::Statement<'_>) -> error::Result<()> {
        // SET only changes session state. It is legal in a read-only transaction
        // but still subject to SPI volatility and parallel execution checks.
        let writes_data = !matches!(command, crate::Statement::Session(crate::SessionCommand::SetParameter(_)));
        if self.caller_snapshot.is_some() || self.session.in_parallel() {
            let tag = match command {
                crate::Statement::Session(crate::SessionCommand::SetParameter(_)) => "SET",
                crate::Statement::Write(write) => write.command_tag(),
                crate::Statement::Ddl(command) => command.restricted_write_label(),
                _ => "a utility command",
            };
            if self.caller_snapshot.is_some() {
                return Err(Diagnostic::error(
                    SqlState::FEATURE_NOT_SUPPORTED,
                    format!("{tag} is not allowed in a non-volatile function"),
                )
                .into());
            }
            if writes_data && self.environment().transaction().is_read_only() {
                return Err(Diagnostic::error(
                    SqlState::READ_ONLY_SQL_TRANSACTION,
                    format!("cannot execute {tag} in a read-only transaction"),
                )
                .into());
            }
            return Err(crate::diagnostic::parallel_write(tag));
        }
        if writes_data && self.environment().transaction().is_read_only() {
            return Err(error::transaction::Failure::ReadOnly.into());
        }
        Ok(())
    }
}

impl Statements for Invocation<'_, '_> {
    fn prepare(
        &self,
        source: &[u8],
        bind: Bind<'_>,
        purpose: Purpose,
    ) -> error::Result<Box<dyn Plan + '_>> {
        let env = self.environment();
        let access = self.query_access(&env)?;
        let cursor = matches!(purpose, Purpose::Cursor { .. });
        let dynamic_for = matches!(purpose, Purpose::Cursor { positioned: false })
            && matches!(bind, Bind::Positional(_));
        let static_sql = matches!(bind, Bind::Named(_));
        let command = if cursor && matches!(bind, Bind::Positional(_)) {
            let mode = crate::statement::postgres_mode(self.session.compile_settings());
            match parser::single_command(source, mode, stack_bounds()) {
                Ok(Some(command)) => Some(command),
                Ok(None) => {
                    return Err(Diagnostic::error(
                        SqlState::INVALID_CURSOR_DEFINITION,
                        "cannot open multi-query plan as cursor",
                    )
                    .into())
                }
                Err(parser::ParseErrorKind::StackLimit) => {
                    return Err(Diagnostic::error(
                        SqlState::STATEMENT_TOO_COMPLEX,
                        "stack depth limit exceeded",
                    )
                    .into())
                }
                Err(_) => None,
            }
        } else {
            None
        };
        let (input, prefix) = command.map_or((source, 0), |(span, _)| {
            (
                &source[span.start..span.end],
                String::from_utf8_lossy(&source[..span.start])
                    .chars()
                    .count(),
            )
        });
        let context = |err| {
            if cursor {
                sql_context(shift_position(err, prefix), source)
            } else {
                err
            }
        };
        let (parsed, args, _) = self
            .bind(&access, input, bind, false, false)
            .map_err(|error| {
                if error
                    .downcast_ref::<Diagnostic>()
                    .is_some_and(|report| report.state == SqlState::DATUM_VERSION_MISMATCH)
                {
                    error
                } else {
                    context(error)
                }
            })?;
        let mut constant = false;
        let mut locator = None;
        let purpose = match purpose {
            Purpose::Query => spi::Purpose::Query,
            Purpose::Cursor { positioned } => {
                spi::Purpose::Cursor(positioned.then_some(&mut locator))
            }
            Purpose::Expression => spi::Purpose::Expression(&mut constant),
            Purpose::ReturnQuery => spi::Purpose::ReturnQuery,
        };
        let command_kind = parsed.classify().map_err(context)?;
        let plan = match command_kind {
            // Execute CTAS at most once for a dynamic FOR, then stream only
            // its EXPLAIN rows. Preparing a positioned OPEN must not run it.
            crate::Statement::Ddl(command)
                if dynamic_for && let Some(options) = command.explain_options() => {
                let mut checks = self.pending.borrow_mut();
                if options.analyze && checks.is_none() {
                    return Err(sql_error::unsupported());
                }
                let reply = self
                    .utility(&env, command, checks.as_deref_mut().unwrap_or(&mut DeferredChecks::default()))
                    .map_err(|error| context(parsed.locate(error)))?;
                let Reply::Plan((columns, values)) = reply else {
                    return Err(sql_error::invalid_row());
                };
                Some(ReadPlan::materialized(columns, values)?)
            }
            // A FOR loop can consume RETURNING rows, but OPEN still needs
            // a read plan. Finish the write before the first pull.
            crate::Statement::Write(write) if dynamic_for && write.node.has_returning() => {
                self.writable(&command_kind)?;
                let mut checks = self.pending.borrow_mut();
                let pending = checks.as_deref_mut().ok_or_else(sql_error::unsupported)?;
                let (_, output) = self
                    .nested(env.transaction())
                    .write(pending, write, (mode(&args), &args.values))
                    .map_err(context)?;
                let (columns, values) = output.ok_or_else(sql_error::invalid_row)?;
                Some(ReadPlan::materialized(columns, values)?)
            }
            _ => self.prepare_read(&access, &parsed, &command_kind, &args, purpose).map_err(context)?,
        };
        let Some(plan) = plan else {
            let (_, command) = command.ok_or_else(sql_error::unsupported)?;
            let tag = String::from_utf8_lossy(command).to_ascii_uppercase();
            return Err(Diagnostic::error(
                SqlState::INVALID_CURSOR_DEFINITION,
                format!("cannot open {tag} query as cursor"),
            )
            .into());
        };
        let casts = if cursor {
            crate::session::record::RecordCasts::capture(access.resolver()?, &plan, false)?
        } else {
            Default::default()
        };
        if static_sql {
            self.records.borrow_mut().bind(self.routine, input, &plan, access.resolver()?)?;
        }
        self.session.check_worker_read(&access, &plan)?;
        let columns = columns(plan.columns()).map_err(context)?;
        let Access {
            bindings, snapshot, ..
        } = access;
        Ok(Box::new(Prepared {
            prefix,
            host: self,
            env,
            snapshot,
            bindings,
            locator,
            casts,
            plan,
            columns,
            args,
            constant,
        }))
    }

    fn execute(
        &self,
        source: &[u8],
        bind: Bind<'_>,
        demand: Demand,
        names: bool,
    ) -> error::Result<Executed> {
        let env = self.environment();
        let access = self.query_access(&env)?;
        let dynamic = matches!(bind, Bind::Positional(_));
        let capture = !matches!(demand, Demand::Discard);
        let (parsed, args, cursor) =
            self.bind(&access, source, bind, names, true)
                .map_err(|error| {
                    if capture {
                        sql_context(error, source)
                    } else {
                        error
                    }
                })?;
        let mode = mode(&args);
        let command = parsed.classify()?;
        if matches!(command,
            crate::Statement::Select { .. }
            | crate::Statement::Session(crate::SessionCommand::Execute { explain: Some(_), .. })
        ) {
            let nested = self.nested(env.transaction());
            let writable = self.pending.borrow().is_some();
            // EXPLAIN and materialized WITH already run as nested statements.
            // A worker executes against its assigned snapshot.
            let ordinary = match command {
                crate::Statement::Select { query, explain: None }
                    if !query.node.requires_cte_materialization() => Some(query),
                _ => None,
            };
            let execute = |access: &Access<'_>, checks: &mut DeferredChecks| {
                let plan = if let Some(query) = ordinary.filter(|_| dynamic && !capture) {
                    self.check_locking_read(query.node)?;
                    spi::prepare_select(access, query, mode).map_err(|error| parsed.locate(error))
                } else {
                    self.prepare_read(access, &parsed, &command, &args, spi::Purpose::Query)
                        .and_then(|plan| plan.ok_or_else(sql_error::unsupported))
                        .map_err(|error| if capture { sql_context(error, source) } else { error })
                };
                // A DDL lock wait can invalidate even a negative lookup. Retry
                // before pulling any rows, never after a side effect.
                if ordinary.is_some() && self.session.worker.is_none() && nested.can_rebind() && access.needs_rebind(&plan)? {
                    return Err(error::transaction::Failure::StaleWrite.into());
                }
                let plan = plan?;
                if !dynamic && matches!(command, crate::Statement::Select { explain: None, .. }) {
                    self.records.borrow_mut().bind(self.routine, source, &plan, access.resolver()?)?;
                }
                self.session.check_worker_read(access, &plan)?;
                // Publish set_config changes only when this statement attempt succeeds.
                let run = spi::Run {
                    settings: access.statement_settings.unwrap_or(self.run.settings),
                    ..self.run
                };
                let rows = spi::read(
                    self.session, access, &plan, &args.values, demand,
                    writable.then_some(checks), run,
                )
                .map_err(|error| if capture { sql_context(error, source) } else { error })?;
                Ok((rows, if capture { columns(plan.columns())? } else { Vec::new() }))
            };
            let ((rows, columns), checks) = if ordinary.is_some() && self.session.worker.is_none() {
                nested.statement(execute)?
            } else {
                let mut checks = DeferredChecks::default();
                (execute(&access, &mut checks)?, checks)
            };
            if let Some(pending) = self.pending.borrow_mut().as_deref_mut() {
                pending.append(checks);
            }
            return Ok(Executed {
                kind: CommandKind::Query,
                columns,
                row: rows.first,
                arguments: args,
                processed: rows.processed,
            });
        }
        if capture
            && !matches!(&command, crate::Statement::Write(write) if write.node.has_returning())
        {
            return Err(sql_error::unsupported());
        }
        self.writable(&command).map_err(|error| {
            if capture {
                sql_context(error, source)
            } else {
                error
            }
        })?;
        if let crate::Statement::Session(crate::SessionCommand::SetParameter(action)) = &command {
            if Session::custom_name(action.as_text())?.is_some() {
                return Err(sql_error::unsupported());
            }
            let key = Session::session_key(action.as_text())?;
            use variables::Key;
            if matches!(key, Key::TransactionIsolation
                | Key::TransactionReadOnly)
            {
                return Err(sql_error::unsupported());
            }
            let value = self.session.parameter_input_for(env.settings(), key, action)?;
            // Trigger and foreign key checks still read the session-wide role.
            if key == Key::SessionReplicationRole {
                return Err(sql_error::unsupported());
            }
            let local = action.kind() == parser::NodeKind::SetLocalParameter;
            let mut pending = self.run.settings.borrow_mut();
            let settings = pending.get_or_insert_with(|| Box::new(env.settings().clone()));
            settings.assign(key, value, local, true);
            return Ok(Executed {
                kind: CommandKind::Utility, columns: Vec::new(), row: None,
                arguments: args, processed: 0,
            });
        }
        // Closing a portal needs no write queue. A volatile function may
        // be called from a read plan that has no deferred checks to publish.
        if let crate::Statement::Session(crate::SessionCommand::Cursor(node)) = &command {
            if let Some(parser::CursorCommand::Close(name)) = node.cursor_command() {
                self.session.close_cursor(name.unwrap_or_default())?;
                return Ok(Executed {
                    kind: CommandKind::Utility, columns: Vec::new(), row: None,
                    arguments: args, processed: 0,
                });
            }
        }
        let mut checks = self.pending.borrow_mut();
        let pending = checks.as_deref_mut().ok_or_else(sql_error::unsupported)?;
        if let crate::Statement::Write(write) = command {
            if !capture && !dynamic && write.node.has_returning() {
                return Err(Diagnostic::error(
                    SqlState::SYNTAX_ERROR,
                    "query has no destination for result data",
                )
                .into());
            }
            let positioned;
            let write = if let Some(name) = cursor {
                let returning = write.node.returning_projection();
                let mutation = returning.as_ref().map_or(write.node, |(node, _)| node);
                let target = binding::write_target(mutation)
                    .ok_or_else(sql_error::unsupported)?
                    .source;
                let table = access.table((&target).into())?;
                let value = self.session.portals.positioned_row(&name, &table)?;
                let key = &table.codec().columns()[table.codec().primary_slot()];
                positioned = write
                    .node
                    .positioned_write(
                        std::str::from_utf8(&key.name)?,
                        value
                            .as_i64()
                            .map_err(physical_expr::Error::from)?
                            .ok_or_else(sql_error::invalid_row)?,
                    )
                    .ok_or_else(sql_error::unsupported)?;
                crate::WriteSource {
                    node: &positioned,
                    ..write
                }
            } else {
                write
            };
            let (count, output) = self
                .nested(env.transaction())
                .write(pending, write, (mode, &args.values))
                .map_err(|error| {
                    if dynamic || capture {
                        spi::locate_body(error, source, parser::Span::default())
                    } else {
                        parsed.locate(error)
                    }
                })?;
            let output = output.unwrap_or_default();
            return Ok(Executed {
                kind: CommandKind::Write,
                columns: columns(&output.0)?,
                row: output.1.into_iter().next(),
                arguments: args,
                processed: count,
            });
        }
        let processed = match command {
            crate::Statement::Session(crate::SessionCommand::Cursor(node)) => {
                let queue = RefCell::new(std::mem::take(pending));
                let mut settings = self.run.settings.take();
                let result = self.session.nested_cursor(
                    node, source, &access, self.run.control, Some(&queue), &mut settings,
                );
                *pending = queue.into_inner();
                self.run.settings.replace(settings);
                result.map_err(|error| parsed.locate(error))
            }
            crate::Statement::Session(crate::SessionCommand::SetConstraints {
                names,
                deferred,
            }) => {
                crate::session::nested::NestedSql::new(
                    self.session,
                    env.transaction(),
                    self.run.control,
                )
                .with_settings(self.run.settings)
                .set_constraints(pending, &names, deferred)?;
                Ok(0)
            }
            crate::Statement::Ddl(command) if let Some((language, body, span)) = command.inline_block() => {
                self.session
                    .with_block_depth(|| {
                        self.session.run_inline(
                            env.transaction(),
                            language,
                            body,
                            &mut self.notices.borrow_mut(),
                            self.run.settings,
                            pending,
                        )
                    })
                    .map_err(|error| spi::locate_body(error, body, span))?;
                Ok(0)
            }
            crate::Statement::Ddl(command) => {
                self.utility(&env, command, pending).map_err(|error| parsed.locate(error))?;
                Ok(0)
            }
            _ => Err(sql_error::unsupported()),
        }?;
        Ok(Executed {
            kind: CommandKind::Utility,
            columns: Vec::new(),
            row: None,
            arguments: args,
            processed,
        })
    }
}
