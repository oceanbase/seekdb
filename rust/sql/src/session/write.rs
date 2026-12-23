// Copyright (c) 2025 OceanBase.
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

use error::transaction::Failure as TxFailure;
use std::io;

use values::ScalarValue;
use std::time::{Duration, Instant};

use engine::Isolation;
use executor::ExecContext;
use variables::{Key, Value as Setting};

use super::{compile_write, Reply, Session};
use crate::rows::{Access, Writer};

mod conflict;

/// SELECT owns the user's parameters. The INSERT consumes one typed row
/// at a time, using the same defaults, coercions and constraints as VALUES.
pub(super) struct WritePlan {
    target: crate::CompiledWrite<crate::rows::BindingId>,
    input: Input,
    children: Vec<crate::CompiledWrite<crate::rows::BindingId>>,
}

enum Input {
    Direct,
    Insert(super::ReadPlan),
    Exists(super::ReadPlan),
    Matched(super::ReadPlan, Option<Box<WritePlan>>),
    Conflict(Box<conflict::Plan>),
}

impl WritePlan {
    pub(super) fn compile(
        access: &Access<'_>,
        write: crate::WriteSource<'_>,
        types: crate::catalog::Parameters<'_>,
    ) -> error::Result<Self> {
        if let Some((query, action, insert)) = write.node.matched_action() {
            let source = super::compile_read(access, crate::QuerySource {
                node: query, source: write.source, settings: write.settings,
            }, types)?;
            let inputs = source.columns().iter().map(|c| Some(c.descriptor.sql_type.clone())).collect::<Vec<_>>();
            let target = compile_write(access, crate::WriteSource { node: action, ..write },
                crate::catalog::Parameters::Prepared(&inputs))?;
            let table = access.resolve(&target.table)?;
            if table.has_descendants() || table.is_partitioned() || table.has_triggers() {
                return Err(sql_error::unsupported());
            }
            let insert = insert.map(|node| Self::compile(access, crate::WriteSource { node, ..write }, types))
                .transpose()?.map(Box::new);
            if insert.as_ref().is_some_and(|plan| plan.target.table.version != target.table.version) {
                return Err(TxFailure::StaleSchema.into());
            }
            return Ok(Self { target, input: Input::Matched(source, insert), children: Vec::new() });
        }
        if let Some(clause) = write.node.on_conflict() {
            let target = crate::prepare_write(access.resolver()?, crate::WriteSource { node: clause.insert, ..write },
                types, |name, kind| {
                    let table = access.write_target(name, kind, None)?;
                    if table.via_view { return Err(sql_error::unsupported()); }
                    Ok(table)
                })?;
            let conflict = conflict::Plan::bind(access, write, &target, clause)?;
            return Ok(Self { target, input: Input::Conflict(Box::new(conflict)), children: Vec::new() });
        }
        if let Some((target, source)) = write.node.independent_update_from() {
            let target = compile_write(access, crate::WriteSource { node: target, ..write }, types)?;
            let table = access.resolve(&target.table)?;
            if table.has_descendants() || table.is_partitioned() {
                return Err(sql_error::unsupported());
            }
            let source = super::compile_read(access, crate::QuerySource {
                node: source, source: write.source, settings: write.settings,
            }, types)?;
            return Ok(Self { target, input: Input::Exists(source), children: Vec::new() });
        }
        let Some(query) = write.node.insert_select() else {
            let target = binding::write_target(write.node).ok_or_else(sql_error::unsupported)?;
            let mut family = Vec::new();
            let recurse = !target.source.only && !matches!(target.kind, crate::WriteKind::Insert);
            let root = crate::prepare_write(access.resolver()?, write, types, |name, kind| {
                access.write_target(name, kind, recurse.then_some(&mut family))
            })?;
            // Bind against each physical layout before writing anything. Child
            // columns need not share the parent's IDs, order, or primary key.
            let mut children = Vec::with_capacity(family.len());
            if !family.is_empty() {
                let parent = access.resolve(&root.table)?;
                for member in family {
                    let name = crate::TableReference {
                        schema: Some(member.schema_name.as_bytes()),
                        name: member.name.as_bytes(),
                    };
                    let mut table = access.inherited_write(name)?;
                    if table.handle.version != member.version() {
                        return Err(engine::TransactionError::Outcome(TxFailure::StaleSchema).into());
                    }
                    table.catalog.schema = parent.schema_name.as_bytes().to_vec();
                    table.name = target.source.name.as_text().to_vec();
                    let plan = crate::prepare_write(access.resolver()?, write, types, |_, _| Ok(table))?;
                    children.push(plan);
                }
            }
            return Ok(Self { target: root, input: Input::Direct, children });
        };
        let source = super::compile_read(access, crate::QuerySource {
            node: query, source: write.source, settings: write.settings,
        }, types)?;
        let columns = source.columns();
        let mut types = columns.iter().map(|column| Some(column.descriptor.sql_type.clone())).collect::<Vec<_>>();
        // A bare NULL acquires its target type on assignment. The standalone
        // SELECT descriptor would otherwise have already resolved it to text.
        if let Some(select) = query.as_query().filter(|q| q.set_query().is_none() && q.projections().len() == columns.len()) {
            for (ty, projection) in types.iter_mut().zip(select.projections()) {
                if projection.expression().literal().is_some_and(|v| v.kind == parser::LiteralKind::Null) {
                    *ty = None;
                }
            }
        }
        let node = write.node.insert_parameter_row(columns.len()).ok_or_else(sql_error::unsupported)?;
        let target = compile_write(access, crate::WriteSource { node: &node, ..write },
            crate::catalog::Parameters::Prepared(&types))?;
        Ok(Self {target, input: Input::Insert(source), children: Vec::new()})
    }

    pub(super) fn columns(&self) -> Vec<crate::SelectColumn> {
        match &self.input {
            Input::Conflict(plan) => plan.columns.clone(),
            _ => Vec::new(),
        }
    }

    pub(super) fn parameter_types(&self, count: usize) -> Vec<Option<sql_types::SqlType>> {
        match &self.input {
            Input::Insert(source) | Input::Exists(source) | Input::Matched(source, _) => source.parameter_types(count),
            _ => self.target.parameter_types(count),
        }
    }

    fn execute(
        &self,
        access: &Access<'_>,
        writer: &mut Writer<'_>,
        table: &catalog::Relation,
        parameters: &[ScalarValue],
        eval: scalar::EvalContext<'_>,
        control: ExecContext<'_>,
    ) -> error::Result<u64> {
        let source = match &self.input {
            Input::Insert(source) | Input::Matched(source, _) | Input::Exists(source) => source,
            Input::Direct => return self.target.execute(writer, table, parameters, eval, control)
                .map(|counts| self.target.affected(counts)),
            Input::Conflict(_) => return Err(sql_error::invalid_row()),
        };
        if matches!(self.input, Input::Exists(_)) {
            let mut matched = false;
            source.execute(parameters, access, control, eval, |mut batches| {
                matched = batches.next_batch(std::num::NonZeroUsize::MIN)?.is_some();
                Ok(())
            })?;
            if !matched {
                return Ok(0);
            }
            return self.target.execute(writer, table, parameters, eval, control)
                .map(|counts| self.target.affected(counts));
        }
        let mut changed = 0;
        let mut matched_keys = std::collections::HashSet::new();
        source.execute(parameters, access, control, eval, |mut batches| {
            while let Some(batch) = batches.next_batch(std::num::NonZeroUsize::new(64).unwrap())? {
                for row in batch {
                    let counts = self.target.execute(writer, table, &row, eval, control)?;
                    let n = self.target.affected(counts);
                    if matches!(self.input, Input::Matched(..)) && n > 0 {
                        let key = row_store::equality_key(&row[..1])?.ok_or_else(sql_error::invalid_row)?;
                        if !matched_keys.insert(key) {
                            return Err(sql_error::Diagnostic::error(sql_error::SqlState::CARDINALITY_VIOLATION,
                                "MERGE command cannot affect row a second time").into());
                        }
                    }
                    changed += n;
                }
            }
            Ok(())
        })?;
        // Both branches read the same pre-statement snapshot. No source
        // insert can become a match for a later source row.
        if let Input::Matched(_, Some(insert)) = &self.input {
            writer.details = insert.target.details.clone();
            changed += insert.execute(access, writer, table, parameters, eval, control)?;
        }
        Ok(changed)
    }
}

#[derive(Clone, Copy)]
enum WriteTimeout {
    Transaction,
    Statement,
    Lock,
}

impl WriteTimeout {
    fn error(self) -> error::Error {
        match self {
            Self::Transaction => TxFailure::TimedOut.into(),
            Self::Statement => executor::ReadInterruption::TimedOut.into(),
            Self::Lock => TxFailure::Conflict.into(),
        }
    }
}

struct WriteDeadlines {
    transaction: Option<Instant>,
    statement: Option<Instant>,
    lock: Option<Instant>,
}

impl WriteDeadlines {
    fn earliest(&self) -> Option<(Instant, WriteTimeout)> {
        [
            (self.transaction, WriteTimeout::Transaction),
            (self.statement, WriteTimeout::Statement),
            (self.lock, WriteTimeout::Lock),
        ]
        .into_iter()
        .filter_map(|(deadline, reason)| deadline.map(|deadline| (deadline, reason)))
        .min_by_key(|(deadline, _)| *deadline)
    }
}

impl Session {
    pub(super) fn write(
        &mut self,
        write: crate::WriteSource<'_>,
        prepared: Option<(&super::PreparedMetadata, &[ScalarValue])>,
        emit: &mut impl FnMut(&[crate::SelectColumn], Vec<Vec<ScalarValue>>, super::ObjectNames<'_>) -> error::Result<()>,
    ) -> error::Result<Reply> {
        let implicit = self.autocommit() && self.active.is_none();
        let (reply, changes, returning) = self.with_statement(implicit, |session, access, writer, control, pending| {
            session.execute_write(access, writer, control, pending, write, super::execution_parameters(prepared))
        })?;
        self.publish_settings(changes);
        if let Some((columns, rows)) = returning {
            emit(&columns, rows, super::ObjectNames(None))?;
        }
        Ok(reply)
    }

    pub(super) fn block_write(
        &self,
        access: &Access<'_>,
        pending: &mut crate::rows::DeferredChecks,
        write: crate::WriteSource<'_>,
        params: (crate::catalog::Parameters<'_>, &[ScalarValue]),
    ) -> error::Result<()> {
        let txn = access.owner.ok_or_else(sql_error::invalid_row)?;
        let engine = self.instance.engine();
        let statement = engine.begin_statement(txn)?;
        let notice = |message| self.function_notice(message);
        let mut writer = Writer {
            details: Default::default(),
            date_style: sql_types::postgres::DateStyle::parse(self.date_style()),
            sequences: &self.sequences,
            notice: &notice,
            references: Default::default(),
            row_actions: Vec::new(),
            transitions: Vec::new(),
            rows: row_store::RowWriter::new(engine.statement_writes(txn, &statement)).as_role(self.settings.current_user()),
            engine,
            tx: txn,
            snapshot: &access.snapshot,
            resolver: access.resolver()?,
            authorized_functions: Default::default(),
        };
        let result = self.execute_write(access, &mut writer, ExecContext::default(), pending, write, params);
        engine.end_statement(txn, &statement, result.is_err())?;
        if result?.1.is_some() {
            return Err(sql_error::unsupported());
        }
        Ok(())
    }

    fn execute_write(
        &self,
        access: &Access<'_>,
        writer: &mut Writer<'_>,
        control: ExecContext<'_>,
        pending: &mut crate::rows::DeferredChecks,
        write: crate::WriteSource<'_>,
        (types, parameters): (crate::catalog::Parameters<'_>, &[ScalarValue]),
    ) -> error::Result<(Reply, Option<Box<variables::SessionSettings>>, Option<super::QueryRows>)> {
        let checks = std::cell::RefCell::new(crate::rows::DeferredChecks::default());
        let functions = super::functions::Calls::new(self, access).with_checks(&checks);
        let plan = WritePlan::compile(access, write, types);
        // Binding can wait on a DDL lock. Recheck the snapshot before running any functions.
        if ((self.autocommit() && self.active.is_none()) || writer.tx.isolation() == Isolation::ReadCommitted)
            && access.needs_rebind(&plan)?
        {
            return Err(TxFailure::StaleWrite.into());
        }
        let plan = plan?;
        let parameters = crate::relation_names::bind(access, types, parameters)?;
        if writer.tx.is_read_only() {
            return Err(TxFailure::ReadOnly.into());
        }
        let table = access.resolve(&plan.target.table)?;
        writer.details = plan.target.details.clone();
        let (event, tag) = match plan.target.kind {
            crate::WriteKind::Insert if write.node.kind() == parser::NodeKind::Merge => {
                (catalog::TriggerEvent::Insert, "MERGE")
            }
            crate::WriteKind::Insert => (catalog::TriggerEvent::Insert, "INSERT"),
            crate::WriteKind::Delete => (catalog::TriggerEvent::Delete, "DELETE"),
            crate::WriteKind::Update => (catalog::TriggerEvent::Update, "UPDATE"),
        };
        let tag = if matches!(plan.input, Input::Matched(..)) { "MERGE" } else { tag };
        let catalog = self.instance.catalog()?;
        let mut changed = 0;
        let mut returning = None;
        for (index, target) in std::iter::once(&plan.target).chain(&plan.children).enumerate() {
            let child;
            let relation = if index == 0 {
                &table
            } else {
                child = access.resolve(&target.table)?;
                &child
            };
            writer.row_actions.clear();
            writer.bind_transitions(&table, relation, event)?;
            writer.prepare_references(catalog, relation)?;
            self.prepare_row_actions(access, writer, relation, event, Some(&target.table))?;
            if index == 0 {
                self.fire_triggers(writer, &table, event, true)?;
            }
            let previous = changed;
            changed += functions.evaluate(|eval| {
                let result = if let Input::Conflict(conflict) = &plan.input {
                    conflict.execute(&plan.target, writer, relation, &parameters, eval)
                        .map(|(count, rows)| {
                            returning = rows;
                            count
                        })
                } else if index == 0 {
                    plan.execute(access, writer, relation, &parameters, eval, control)
                } else {
                    target.execute(writer, relation, &parameters, eval, control)
                        .map(|counts| target.affected(counts))
                };
                result.map_err(|error| crate::diagnostic::with_assignment_target(error, relation))
            })?;
            self.finish_writes(access, writer, pending)?;
            self.after_rows(access, relation, event, changed - previous, pending)?;
            if self.deferred.immediate {
                pending.validate(&self.instance, writer.tx, access.path)?;
            }
        }
        self.fire_triggers(writer, &table, event, false)?;
        let settings = functions.changes();
        pending.append(checks.into_inner());
        Ok((Reply::Command(tag, Some(changed)), settings, returning))
    }

    /// Drain referential actions breadth first. All effects belong to the
    /// caller's statement, but each target binds its own trigger programs.
    pub(super) fn finish_writes(
        &self,
        access: &Access<'_>,
        writer: &mut Writer<'_>,
        pending: &mut crate::rows::DeferredChecks,
    ) -> error::Result<()> {
        let catalog = self.instance.catalog()?;
        let mut work = writer.take_references();
        while let Some(action) = work.next_action() {
            let snapshot = writer.engine.catalog_snapshot(writer.tx)?;
            let event = action.event();
            let mut nested = writer.nested();
            let child = if let Some(event) = event {
                let child = catalog.resolver(&snapshot).with_search_path(access.path)
                    .cascade_target(action.child())?;
                nested.prepare_references(catalog, &child)?;
                nested.bind_transitions(&child, &child, event)?;
                self.prepare_row_actions(access, &mut nested, &child, event, None)?;
                self.fire_triggers(&nested, &child, event, true)?;
                child
            } else {
                catalog.key_relation(&snapshot, action.child())?
            };
            action.apply(&mut nested, catalog, &snapshot, &child)?;
            work.append(nested.take_references());
            if let Some(event) = event {
                self.fire_triggers(&nested, &child, event, false)?;
            }
        }
        work.validate(catalog, writer, pending)
    }

    pub(super) fn with_statement<T>(
        &mut self,
        implicit: bool,
        mut operation: impl FnMut(&Session, &Access<'_>, &mut Writer<'_>, ExecContext<'_>, &mut crate::rows::DeferredChecks) -> error::Result<T>,
    ) -> error::Result<T> {
        use engine::{transaction_failure, RowConflict};
        use error::transaction::Failure::{Deadlock, StaleSchema, StaleWrite, TimedOut};
        let started = Instant::now();
        let txn = match self.active.take() {
            Some(txn) => txn,
            None => self.begin_transaction(!implicit)?,
        };
        let instance = self.instance.clone();
        let engine = instance.engine();
        let mut deadlines = WriteDeadlines {
            transaction: txn.deadline(),
            statement: self
                .timeout(Key::QueryTimeout)
                .and_then(|timeout| started.checked_add(timeout)),
            lock: None,
        };
        let lock_timeout = self.timeout(Key::TransactionLockTimeout);
        let mut finish_failed = false;
        let result = (|| loop {
            let probe = self.cancellation_probe();
            let control = match self.check_write(&deadlines)? {
                Some((deadline, WriteTimeout::Transaction)) => {
                    ExecContext::transaction_deadline(deadline, None)
                }
                Some((deadline, _)) => ExecContext::new(deadline, None),
                None => ExecContext::default(),
            }.with_cancellation_probe(&probe);
            let statement = engine.begin_statement(&txn)?;
            let mut pending = crate::rows::DeferredChecks::default();
            let attempt = (|| {
                let snapshot = engine.statement_snapshot(&statement)?;
                let access = Access {
                    settings: Some((self.config.as_ref(), &self.settings)),
                    path: self.search_path(),
                    bindings: Default::default(),
                    reads: None,
                    owner: Some(&txn),
                    instance: &instance,
                    snapshot,
                };
                let notice = |message| self.function_notice(message);
                let mut writer = Writer {
                    details: Default::default(),
                    date_style: sql_types::postgres::DateStyle::parse(self.date_style()),
                    sequences: &self.sequences,
                    notice: &notice,
                    references: Default::default(),
                    row_actions: Vec::new(),
                    transitions: Vec::new(),
                    rows: row_store::RowWriter::new(engine.statement_writes(&txn, &statement)).as_role(self.settings.current_user()),
                    engine,
                    tx: &txn,
                    snapshot: &access.snapshot,
                    resolver: access.resolver()?,
                    authorized_functions: Default::default(),
                };
                let value = operation(self, &access, &mut writer, control, &mut pending)?;
                control.check()?;
                Ok::<_, error::Error>(value)
            })();
            if let Err(error) = engine.end_statement(&txn, &statement, attempt.is_err()) {
                finish_failed = true;
                return match attempt {
                    Err(ref error)
                        if matches!(transaction_failure(error), Some(Deadlock | TimedOut)) =>
                    {
                        attempt
                    }
                    _ if deadlines
                        .transaction
                        .is_some_and(|deadline| Instant::now() >= deadline) =>
                    {
                        Err(WriteTimeout::Transaction.error())
                    }
                    _ => Err(error.into()),
                };
            }
            drop(statement);
            if attempt.is_ok() {
                self.deferred.append(pending);
            }
            match attempt {
                Err(ref error) if error.is::<RowConflict>() => {
                    if let Some(RowConflict(Some(release))) = error.downcast_ref() {
                        if deadlines.lock.is_none() {
                            deadlines.lock =
                                lock_timeout.and_then(|limit| Instant::now().checked_add(limit));
                        }
                        // The watch owns no statement boundary. Wait with only the
                        // enclosing transaction and release it before the next attempt.
                        loop {
                            // The condition variable wakes on lock release. Only
                            // client disconnects and shutdown need periodic checks.
                            let check_client = Duration::from_millis(50);
                            let wait = self.check_write(&deadlines)?.map_or(
                                check_client,
                                |(deadline, _)| {
                                    deadline
                                        .saturating_duration_since(Instant::now())
                                        .min(check_client)
                                },
                            );
                            if release.wait(wait) {
                                break;
                            }
                        }
                    }
                }
                Err(ref error)
                    if transaction_failure(error) == Some(StaleWrite)
                        && (implicit || txn.isolation() == Isolation::ReadCommitted) => {}
                Err(ref error) if implicit && transaction_failure(error) == Some(StaleSchema) => {}
                Err(ref error)
                    if matches!(
                        error.downcast_ref::<executor::ReadInterruption>(),
                        Some(
                            executor::ReadInterruption::TimedOut
                                | executor::ReadInterruption::TransactionTimedOut
                        )
                    ) =>
                {
                    self.check_write(&deadlines)?;
                    return Err(executor::ReadInterruption::TimedOut.into());
                }
                result => return result,
            }
            if implicit {
                engine.refresh_retry_snapshot(&txn)?;
            }
        })();

        if implicit && result.is_ok() {
            let pending = std::mem::take(&mut self.deferred);
            if let Err(error) = self.validate_pending(&txn, &pending) {
                let _ = engine.abort(&txn);
                return Err(error);
            }
            if let Err(error) = engine.commit(&txn) {
                let _ = engine.abort(&txn);
                return Err(error.into());
            }
        } else if implicit
            || finish_failed
            || result.as_ref().is_err_and(|error| {
                error.is::<crate::OutputError>()
                    || matches!(
                        transaction_failure(error),
                        Some(
                            Deadlock
                                | StaleWrite
                                | StaleSchema
                                | TimedOut
                                | TxFailure::RollbackRequired
                        )
                    )
            })
        {
            if let Err(error) = engine.abort(&txn) {
                if !implicit {
                    self.active = Some(txn);
                }
                return Err(error.into());
            }
            if !implicit {
                self.settings.finish(false);
            }
        } else {
            self.active = Some(txn);
        }
        result
    }

    pub(super) fn timeout(&self, key: Key) -> Option<Duration> {
        let pg_key = match key {
            Key::QueryTimeout => Some(Key::StatementTimeout),
            Key::TransactionLockTimeout => Some(Key::LockTimeout),
            _ => None,
        };
        // Preserve explicitly selected legacy limits. A fresh PG session has
        // no implicit statement or lock deadline when its settings show zero.
        if let Some(pg_key) = pg_key.filter(|pg| self.settings.configured(*pg) || !self.settings.configured(key)) {
            let Some(Setting::Integer(ms)) = self.settings.get(pg_key) else { unreachable!() };
            return (*ms != 0).then(|| Duration::from_millis(*ms));
        }
        let setting = self.settings.get(key)?;
        let micros = match setting {
            Setting::Integer(value) => *value,
            Setting::Signed(value) => u64::try_from(*value).ok()?,
            _ => return None,
        };
        Some(Duration::from_micros(micros))
    }

    fn check_write(
        &self,
        deadlines: &WriteDeadlines,
    ) -> error::Result<Option<(Instant, WriteTimeout)>> {
        if (self.disconnected)() {
            return Err(crate::OutputError(io::Error::new(
                io::ErrorKind::BrokenPipe,
                "connection closed during write",
            ))
            .into());
        }
        let earliest = deadlines.earliest();
        if let Some((deadline, reason)) = earliest {
            if Instant::now() >= deadline {
                return Err(reason.error());
            }
        }
        Ok(earliest)
    }
}
