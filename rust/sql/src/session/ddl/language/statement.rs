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
use crate::session::{environment::Environment, output_batch_size, ReadPlan};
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
            report.internal_query = Some((sql.into_owned(), position));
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
            let limit = output_batch_size(&self.plan, access)?;
            spi.query(&self.plan, &self.args.values, |mut batches| {
                let mut request = if reentrant {
                    limit.min(NonZeroUsize::new(10).unwrap())
                } else {
                    limit
                };
                while let Some(batch) = batches.next_batch(request)? {
                    host.run.control.check()?;
                    if reentrant {
                        spi.publish(host.pending.borrow_mut().as_deref_mut())
                    }
                    for row in batch {
                        if !receive(row)? {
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

    fn open(self: Box<Self>, name: &str, scroll: Option<bool>, pinned: bool) -> error::Result<u64> {
        let Self {
            host,
            env,
            snapshot,
            bindings,
            plan,
            args,
            locator,
            ..
        } = *self;
        let mut access = env.access_at(snapshot);
        access.bindings = bindings;
        host.session.portals.open_query(
            name,
            plan,
            args.values,
            access,
            locator,
            scroll,
            pinned,
            host.run.control,
        )
    }
}

impl Invocation<'_, '_> {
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
                let ids = parsed.bind_external_parameters(policy, |path| locals.resolve(path))?;
                for id in ids {
                    let (ty, value) = locals.value(id)?;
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
        if self.read_only || self.session.in_parallel() {
            let tag = match command {
                crate::Statement::Write(write) => match write.node.kind() {
                    parser::NodeKind::Insert => "INSERT",
                    parser::NodeKind::Update => "UPDATE",
                    parser::NodeKind::Delete => "DELETE",
                    parser::NodeKind::Merge => "MERGE",
                    _ => "a write",
                },
                crate::Statement::Ddl(crate::DdlStatement::AlterTable { .. }) => "ALTER TABLE",
                crate::Statement::Ddl(crate::DdlStatement::CommentFunction(..)) => "COMMENT",
                _ => "a utility command",
            };
            if self.read_only {
                return Err(Diagnostic::error(
                    SqlState::FEATURE_NOT_SUPPORTED,
                    format!("{tag} is not allowed in a non-volatile function"),
                )
                .into());
            }
            if self.ddl.storage().transaction().is_read_only() {
                return Err(Diagnostic::error(
                    SqlState::READ_ONLY_SQL_TRANSACTION,
                    format!("cannot execute {tag} in a read-only transaction"),
                )
                .into());
            }
            return Err(crate::diagnostic::parallel_write(tag));
        }
        if self.ddl.storage().transaction().is_read_only() {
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
        let access = env.access()?;
        let cursor = matches!(purpose, Purpose::Cursor { .. });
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
            .map_err(context)?;
        let mode = mode(&args);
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
        let Some(plan) =
            spi::prepare(&access, &parsed, command_kind, mode, purpose).map_err(context)?
        else {
            let (_, command) = command.ok_or_else(sql_error::unsupported)?;
            let tag = String::from_utf8_lossy(command).to_ascii_uppercase();
            return Err(Diagnostic::error(
                SqlState::INVALID_CURSOR_DEFINITION,
                format!("cannot open {tag} query as cursor"),
            )
            .into());
        };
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
        let access = env.access()?;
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
        if let crate::Statement::Select { .. } = command {
            let plan = match command {
                crate::Statement::Select {
                    query,
                    explain: None,
                } if dynamic && !capture => spi::prepare_select(&access, query, mode)
                    .map_err(|error| parsed.locate(error))?,
                query => spi::prepare(&access, &parsed, query, mode, spi::Purpose::Query)
                    .map_err(|error| sql_context(error, source))?
                    .ok_or_else(sql_error::unsupported)?,
            };
            let rows = spi::read(
                self.session,
                &access,
                &plan,
                &args.values,
                demand,
                self.pending.borrow_mut().as_deref_mut(),
                self.run,
            )
            .map_err(|error| {
                if capture {
                    sql_context(error, source)
                } else {
                    error
                }
            })?;
            return Ok(Executed {
                kind: CommandKind::Query,
                columns: if capture {
                    columns(plan.columns())?
                } else {
                    Vec::new()
                },
                row: rows.first,
                arguments: args,
                processed: rows.processed,
            });
        }
        if capture
            && !matches!(&command, crate::Statement::Write(write) if write.returning.is_some())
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
        let mut checks = self.pending.borrow_mut();
        let pending = checks.as_deref_mut().ok_or_else(sql_error::unsupported)?;
        if let crate::Statement::Write(write) = command {
            if !capture && !dynamic && write.returning.is_some() {
                return Err(Diagnostic::error(
                    SqlState::SYNTAX_ERROR,
                    "query has no destination for result data",
                )
                .into());
            }
            let mut output = Default::default();
            let count = self
                .run
                .write(
                    self.session,
                    &access,
                    pending,
                    (write, cursor.as_deref()),
                    (mode, &args.values),
                    capture.then_some(&mut output),
                )
                .map_err(|error| {
                    if dynamic || capture {
                        spi::locate_body(error, source, parser::Span::default())
                    } else {
                        parsed.locate(error)
                    }
                })?;
            return Ok(Executed {
                kind: CommandKind::Write,
                columns: columns(&output.0)?,
                row: output.1.pop(),
                arguments: args,
                processed: count,
            });
        }
        let mut notices = self.notices.borrow_mut();
        let notices = &mut **notices;
        let processed = match command {
            crate::Statement::Ddl(crate::DdlStatement::Block(language, body, span)) => {
                self.session
                    .with_block_depth(|| {
                        self.session.run_inline(
                            self.ddl,
                            language,
                            body,
                            notices,
                            self.run.settings,
                            pending,
                        )
                    })
                    .map_err(|error| spi::locate_body(error, body, span))?;
                Ok(0)
            }
            crate::Statement::Ddl(crate::DdlStatement::CommentFunction(reference, text)) => {
                let oid = super::super::routine::function_reference(
                    access.resolver()?,
                    reference,
                    notices,
                )?;
                self.ddl.comment_function(oid, text)?;
                Ok(0)
            }
            crate::Statement::Ddl(
                command @ (crate::DdlStatement::CreateTable(_)
                | crate::DdlStatement::CreatePartition { .. }
                | crate::DdlStatement::Comment(..)
                | crate::DdlStatement::CommentDomainConstraint(..)
                | crate::DdlStatement::CreateDomain(..)),
            ) => {
                let active = self
                    .ddl
                    .active_relation()
                    .ok_or_else(sql_error::unsupported)?;
                let ddl = self
                    .session
                    .ddl_context(self.ddl.storage().transaction())?
                    .within_statement(active);
                self.session
                    .stage_utility(ddl, command, notices, self.run.settings, pending)
                    .map_err(|error| sql_context(error, source))?;
                Ok(0)
            }
            crate::Statement::Ddl(crate::DdlStatement::AlterTable { table, actions }) => {
                self.session
                    .alter_table(self.ddl, table, actions, notices, self.run.settings)
                    .map_err(|error| parsed.locate(error))?;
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
