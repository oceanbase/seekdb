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

use super::{missing, ObjectNames, Portals, Reply, Session, State};
use crate::session::{
    functions::Calls,
    output_batch_size, parse, plan_read,
    portal::{self, Query, Stored},
    prepared,
    record::RecordCasts,
    ReadExecution, ScanParameters,
};
use crate::{PreparedStatement, SelectColumn, SessionCommand, Statement};
use parser::CursorMotion as Motion;
use sql_error::{Diagnostic, SqlState};
use std::num::NonZeroUsize;
use std::sync::Arc;
use values::ScalarValue;

#[derive(Clone)]
pub struct PortalDescription {
    pub statement: Option<Arc<PreparedStatement>>,
    pub formats: Vec<i16>,
    cursor: Option<Vec<SelectColumn>>,
    pub(super) relations: Vec<catalog::Oid>,
}

impl PortalDescription {
    pub fn returns_rows(&self) -> bool {
        self.cursor.is_some() || self.statement.as_ref().is_some_and(|s| s.metadata.returns_rows)
    }

    pub fn columns(&self) -> &[SelectColumn] {
        self.statement
            .as_ref()
            .map_or_else(|| self.cursor.as_deref().unwrap_or_default(), |s| s.metadata.columns.as_slice())
    }
}

fn portal_busy(name: &str) -> error::Error {
    Diagnostic::error(SqlState::OBJECT_NOT_IN_PREREQUISITE_STATE, format!(r#"portal "{name}" cannot be run"#)).into()
}

impl super::Portal {
    fn fail(&mut self) {
        if let State::Ready(cursor) = &mut self.state {
            self.wire = Some(PortalDescription {
                statement: None,
                formats: Vec::new(),
                cursor: Some(std::mem::take(&mut cursor.columns)),
                relations: Vec::new(),
            });
        }
        self.input = None;
        self.state = State::Failed;
    }
}

impl Portals {
    pub(in crate::session) fn fail_since(&mut self, mark: u64) {
        self.entries.retain(|_, portal| {
            if portal.serial <= mark {
                return true;
            }
            portal.fail();
            portal.wire.is_some()
        });
    }

    pub(in crate::session) fn abort_transaction(&mut self) -> Self {
        let entries = self
            .entries
            .extract_if(.., |_, portal| {
                if portal.cursor().is_some_and(|cursor| cursor.retention == super::Retention::Held) {
                    return false;
                }
                portal.fail();
                true
            })
            .collect();
        Self { entries, serial: self.serial }
    }

    pub(in crate::session) fn restore_failed(&mut self, failed: Self) {
        self.entries.extend(failed.entries);
    }
}

impl Session {
    pub fn bind_portal(
        &mut self,
        name: &str,
        statement: Option<Arc<PreparedStatement>>,
        mut parameters: Vec<ScalarValue>,
        formats: Vec<i16>,
    ) -> error::Result<()> {
        self.portals.available(name)?;
        if name.is_empty() {
            self.close_portal(name)?;
        } else {
            self.activity.cursors.get_mut().available(name)?;
        }
        let sql = statement.as_ref().map_or(&[][..], |stmt| stmt.sql.as_bytes());
        if let Some(stmt) = &statement {
            let types = stmt.metadata.binding_parameters();
            if crate::relation_names::has_names(types, &parameters) {
                let access = self.read_access()?;
                parameters = crate::relation_names::bind(&access, types, &parameters)?.into_owned();
            }
        }
        let mut memory = self.memory.reserve();
        memory.grow(size_of::<super::Portal>() + name.len() + sql.len() + size_of_val(formats.as_slice()))?;
        let mut input = self.memory.reserve();
        input.grow(portal::row_bytes(&parameters))?;
        if let Some(stmt) = &statement {
            memory.grow(portal::column_bytes(&stmt.metadata.columns))?;
        }
        let plan = match &statement {
            Some(stmt) => self.bind_read(stmt, &parameters)?,
            None => Plan::Deferred(Strategy::Command),
        };
        let (state, relations) = match plan {
            Plan::Read(stream, relations) => {
                input.grow(Query::STREAM_BYTES + relations.len() * size_of::<crate::rows::Binding>())?;
                (State::Stream(stream), relations)
            }
            Plan::Deferred(strategy) => (State::Bound(parameters, strategy), Vec::new()),
        };
        let portals = self.activity.cursors.get_mut();
        portals.begin(name, sql)?;
        let portal = portals.entries.get_mut(name).ok_or_else(|| missing(name))?;
        portal.memory = Some(memory);
        portal.input = Some(input);
        portal.wire = Some(PortalDescription { statement, formats, cursor: None, relations });
        portal.state = state;
        Ok(())
    }

    pub fn close_portal(&mut self, name: &str) -> error::Result<()> {
        let portals = self.activity.cursors.get_mut();
        if portals.contains(name) {
            portals.close(name)?;
        } else if self.portals.contains(name) {
            self.portals.close(name, false)?;
        }
        Ok(())
    }

    pub(in crate::session) fn clear_bound_portals(&mut self) {
        self.activity.cursors.get_mut().entries.retain(|_, portal| portal.wire.is_none());
    }

    pub fn portal_description(&self, name: &str) -> error::Result<PortalDescription> {
        let portals = self.activity.cursors.borrow();
        if let Some(description) = portals.entries.get(name).and_then(|p| p.wire.as_ref()) {
            return Ok(description.clone());
        }
        let (columns, formats) = if self.portals.contains(name) {
            (self.portals.columns(name)?, Vec::new())
        } else {
            let portal = portals.entries.get(name).ok_or_else(|| {
                Diagnostic::error(SqlState::INVALID_CURSOR_NAME, format!(r#"portal "{name}" does not exist"#))
            })?;
            let cursor = portal.cursor().ok_or_else(|| portal_busy(name))?;
            (cursor.columns.clone(), if cursor.binary { vec![1] } else { Vec::new() })
        };
        Ok(PortalDescription { statement: None, formats, cursor: Some(columns), relations: Vec::new() })
    }
}

pub(super) enum Strategy {
    Command,
    Common(Box<engine::Snapshot>),
    Locked,
    Store(&'static str),
}

enum Plan {
    Read(Box<Stream>, Vec<catalog::Oid>),
    Deferred(Strategy),
}

enum Source {
    Query(Box<Query>),
    Stored(Box<Stored>),
}

pub(super) struct Stream {
    source: Option<Source>,
    tag: &'static str,
    counted: bool,
    batch: NonZeroUsize,
    position: usize,
}

impl Stream {
    fn query(query: Query, batch: NonZeroUsize) -> Box<Self> {
        Box::new(Self {
            source: Some(Source::Query(Box::new(query))), batch, position: 0, tag: "SELECT", counted: true,
        })
    }

    fn fetch(
        &mut self,
        session: &mut Session,
        columns: &[SelectColumn],
        motion: Motion,
        move_only: bool,
        mut emit: impl FnMut(&[SelectColumn], Vec<Vec<ScalarValue>>, ObjectNames<'_>) -> error::Result<()>,
    ) -> error::Result<usize> {
        let on_row = self.position != 0 && self.source.is_some();
        let distance = match motion {
            Motion::Traverse(n) | Motion::Relative(n) => n,
            Motion::Absolute(n) if n >= 0 => n.saturating_sub(self.position as i64),
            Motion::Absolute(_) => return Err(super::Cursor::forward_only()),
        };
        if distance < 0 || distance == 0 && on_row && (!move_only || matches!(motion, Motion::Absolute(_))) {
            return Err(super::Cursor::forward_only());
        }
        let mut count = usize::from(distance == 0 && on_row);
        if let Some(source) = &mut self.source {
            let limit = distance as usize;
            if limit > 0 {
                let skip = if matches!(motion, Motion::Traverse(_)) { 0 } else { limit - 1 };
                let mut seen = 0;
                let deliver = |fields: &[SelectColumn], mut rows: Vec<Vec<ScalarValue>>, names: ObjectNames<'_>| {
                    let offset = skip.saturating_sub(seen);
                    seen += rows.len();
                    if !move_only && offset < rows.len() {
                        rows.drain(..offset);
                        emit(fields, rows, names)?;
                    }
                    Ok(())
                };
                let n = match source {
                    Source::Query(query) => query.read(session, columns, self.batch, limit, deliver)?,
                    Source::Stored(stored) => stored.read(limit, deliver)?,
                };
                self.position += n;
                if n < limit {
                    self.source = None;
                    self.position += 1;
                }
                count = n.saturating_sub(skip);
            }
        }
        if !move_only && count == 0 {
            emit(columns, Vec::new(), ObjectNames::new(None))?;
        }
        Ok(count)
    }
}

impl Session {
    fn bind_read(&mut self, statement: &PreparedStatement, parameters: &[ScalarValue]) -> error::Result<Plan> {
        use Strategy::{Command, Locked, Store};
        let metadata = &statement.metadata;
        let source = statement.sql.as_bytes();
        let settings = self.compile_settings();
        let types = metadata.binding_parameters();
        let Some(variables::Value::Text(mode)) = self.settings.get(variables::Key::PlanCacheMode) else {
            return Err(sql_error::invalid_row());
        };
        let custom = mode == "force_custom_plan";
        let generic = mode == "force_generic_plan";
        if generic || (mode == "auto" && metadata.usage.sampled_custom_plans()) {
            if let Some(value) = metadata.point_parameter(source, parameters) {
                return self.bind_stream(metadata, generic, |access, cache| {
                    cache.generic(access, source, settings, metadata, value, || {
                        let parsed = parse(source, settings)?;
                        let Statement::Select { query, explain: None } = parsed.classify()? else {
                            return Err(sql_error::invalid_row());
                        };
                        plan_read(access, query, types, ScanParameters::Execute(parameters))
                            .map_err(|err| parsed.locate(err))
                    })
                });
            }
        }
        let parsed = parse(source, settings)?;
        let mut query = match parsed.classify()? {
            Statement::Select { query, explain: None } => query,
            Statement::Session(SessionCommand::ShowParameter(_)) => return Ok(Plan::Deferred(Store("SHOW"))),
            Statement::Select { explain: Some(_), .. }
            | Statement::Session(SessionCommand::Execute { explain: Some(_), .. }) => {
                return Ok(Plan::Deferred(Store("EXPLAIN")));
            }
            Statement::Write(_)
            | Statement::Session(SessionCommand::Cursor(_) | SessionCommand::Execute { .. })
                if metadata.returns_rows =>
            {
                return Ok(Plan::Deferred(Store("SELECT")))
            }
            Statement::Ddl(_) if !metadata.columns.is_empty() => return Ok(Plan::Deferred(Store("EXPLAIN"))),
            _ => return Ok(Plan::Deferred(Command)),
        };
        let rewritten = self.read_cte_policy(query, types)?;
        if let Some(node) = &rewritten {
            query.node = node;
        }
        if query.node.contains_query_lock() {
            return Ok(Plan::Deferred(Locked));
        }
        let materialized = query.node.requires_cte_materialization();
        if materialized && query.node.materialized_with_clause().definitions().any(|d| d.query.as_query().is_none()) {
            return Ok(Plan::Deferred(Store("SELECT")));
        }
        if materialized {
            self.begin_wire_read()?;
            let access = self.read_access()?;
            metadata.records.validate(access.resolver()?, true)?;
            self.function_definitions(&access, query, types, None)?;
            return Ok(Plan::Deferred(Strategy::Common(Box::new(access.snapshot))));
        }
        self.bind_stream(metadata, generic, |access, _| {
            let mut plan = plan_read(access, query, types, ScanParameters::Execute(parameters))?;
            metadata.validate_result(plan.columns())?;
            if custom && !parameters.is_empty() {
                plan.specialize_primary_key(parameters);
            }
            Ok(ReadExecution::Ordinary(plan, parameters.to_vec()))
        }).map_err(|err| parsed.locate(err))
    }

    fn begin_wire_read(&mut self) -> error::Result<()> {
        self.ensure_extended_transaction()?;
        self.mode_fixed = true;
        self.reset_wait_limits();
        Ok(())
    }

    fn bind_stream(
        &mut self, metadata: &crate::PreparedMetadata, generic: bool,
        compile: impl Fn(&crate::rows::Access<'_>, &mut crate::session::PointReads) -> error::Result<ReadExecution>,
    ) -> error::Result<Plan> {
        self.begin_wire_read()?;
        let active_workers = self.instance.active_workers.clone();
        let probe = self.cancellation_probe();
        let control = self.read_control(&probe, &active_workers).with_sort_target(self.sort_target());
        self.with_read_access(
            |access, cache| {
                metadata.records.validate(access.resolver()?, true)?;
                compile(access, cache)
            },
            |session, access, execution| {
                if execution.parts().0.locks_rows {
                    return Ok(Plan::Deferred(Strategy::Locked));
                }
                let relations = access.bindings.borrow().iter().map(|b| b.table.oid()).collect();
                let shared = matches!(execution, ReadExecution::Point(..));
                let (query, batch) = session.start_wire_read(access, execution, control)?;
                metadata.usage.record(metadata.parameters.is_empty() || generic || shared);
                Ok(Plan::Read(Stream::query(query, batch), relations))
            },
        )
    }

    fn start_wire_read(
        &self, access: &crate::rows::Access<'_>, mut execution: ReadExecution,
        control: executor::ExecContext<'_>,
    ) -> error::Result<(Query, NonZeroUsize)> {
        let casts = RecordCasts::capture(access.resolver()?, execution.parts().0, false)?;
        let functions = Calls::new(self, access);
        prepared::keys::initialize(&mut execution, access, &functions)?;
        let batch = output_batch_size(execution.parts().0, access)?;
        Ok((Query::start(execution, access, casts, control), batch))
    }

    fn with_wire<T>(
        &mut self,
        name: &str,
        run: impl FnOnce(&mut Self, &mut State, &PreparedStatement) -> error::Result<T>,
    ) -> error::Result<T> {
        let portal = self.activity.cursors.get_mut().entries.get_mut(name).ok_or_else(|| missing(name))?;
        let statement = portal.wire.as_ref().and_then(|w| w.statement.clone()).ok_or_else(|| missing(name))?;
        if matches!(portal.state, State::Done | State::Failed | State::Running) {
            return Err(portal_busy(name));
        }
        let serial = portal.serial;
        let mut state = std::mem::replace(&mut portal.state, State::Running);
        let result = run(self, &mut state, &statement);
        if let Some(portal) = self.activity.cursors.get_mut().entries.get_mut(name) {
            if portal.serial == serial && matches!(portal.state, State::Running) {
                if result.is_err() {
                    portal.fail();
                } else {
                    if !matches!(&state, State::Stream(s) if matches!(s.source, Some(Source::Query(_)))) {
                        portal.input = None;
                    }
                    portal.state = state;
                }
            }
        }
        result
    }

    fn materialize_wire(&mut self, state: &mut State, statement: &PreparedStatement) -> error::Result<()> {
        if let State::Bound(values, Strategy::Common(snapshot)) = state {
            let metadata = &statement.metadata;
            let types = metadata.binding_parameters();
            let parsed = parse(statement.sql.as_bytes(), self.compile_settings())?;
            let Statement::Select { mut query, .. } = parsed.classify()? else { return Err(sql_error::invalid_row()) };
            let rewritten = self.read_cte_policy(query, types)?;
            if let Some(node) = &rewritten { query.node = node; }
            let mut access = self.read_access()?;
            access.snapshot = (**snapshot).clone();
            let probe = self.cancellation_probe();
            let control = self.read_control(&probe, &self.instance.active_workers).with_sort_target(self.sort_target());
            let common = self.function_definitions(&access, query, types, Some((values, control)))?;
            let scope = access.with_common(&common);
            let body = query.node.without_with_clause();
            query.node = &body;
            let plan = plan_read(&scope, query, types, ScanParameters::Execute(values))?;
            metadata.validate_result(plan.columns())?;
            let (mut execution, batch) = self.start_wire_read(
                &scope, ReadExecution::Ordinary(plan, std::mem::take(values)), control,
            )?;
            drop(scope);
            execution.retain_common(common)?;
            metadata.usage.record(metadata.parameters.is_empty() || self.force_generic_plan());
            *state = State::Stream(Stream::query(execution, batch));
            return Ok(());
        }
        let State::Bound(values, Strategy::Store(default_tag)) = state else { return Ok(()) };
        let active_workers = self.instance.active_workers.clone();
        let probe = self.cancellation_probe();
        let mut stored = Stored::new(self.memory.for_execution(self.read_control(&probe, &active_workers)));
        let reply = self.query(
            statement.sql.as_bytes(),
            Some((&statement.metadata, values)),
            false,
            |columns, rows, names| stored.append(columns, rows, names),
        )?;
        let (tag, counted) = match reply {
            Reply::Command(tag, rows) => (tag, rows.is_some()),
            Reply::Rows => (*default_tag, *default_tag == "SELECT"),
            _ => return Err(sql_error::invalid_row()),
        };
        *state = State::Stream(Box::new(Stream {
            source: Some(Source::Stored(Box::new(stored))),
            tag,
            counted,
            batch: NonZeroUsize::MIN,
            position: 0,
        }));
        Ok(())
    }

    pub(super) fn fetch_wire(
        &mut self,
        name: &str,
        motion: Motion,
        move_only: bool,
        emit: &mut impl FnMut(&[SelectColumn], Vec<Vec<ScalarValue>>, ObjectNames<'_>) -> error::Result<()>,
    ) -> error::Result<Reply> {
        self.with_wire(name, |session, state, statement| {
            session.materialize_wire(state, statement)?;
            let State::Stream(stream) = state else { return Err(sql_error::unsupported()) };
            let count = stream.fetch(session, &statement.metadata.columns, motion, move_only, emit)?;
            Ok(Reply::Command(if move_only { "MOVE" } else { "FETCH" }, Some(count as u64)))
        })
    }

    pub fn execute_portal(
        &mut self,
        name: &str,
        limit: usize,
        failed: bool,
        mut emit: impl FnMut(&[SelectColumn], Vec<Vec<ScalarValue>>, ObjectNames<'_>) -> error::Result<()>,
    ) -> error::Result<Option<Reply>> {
        let portal = self.portal_description(name)?;
        if failed {
            let sql = portal.statement.as_ref().map_or(&[][..], |stmt| stmt.sql.as_bytes());
            if portal.cursor.is_some() {
                return Err(Diagnostic::error(
                    SqlState::IN_FAILED_SQL_TRANSACTION,
                    "current transaction is aborted, commands ignored until end of transaction block",
                )
                .into());
            }
            self.check_transaction_exit(sql, true)?;
        }
        let demand = if limit == 0 { i64::MAX } else { limit as i64 };
        let motion = Motion::Traverse(demand);
        let complete = |n: usize| (n != limit || limit == 0).then_some(Reply::Command("SELECT", Some(n as u64)));
        if portal.cursor.is_some() {
            let reply = if self.portals.contains(name) {
                self.run_cursor(parser::CursorCommand::Fetch { name, motion, is_move: false }, &mut emit)?
            } else {
                self.fetch_declared(name, motion, false, false, &mut emit)?
            };
            let Reply::Command(_, Some(rows)) = reply else { return Err(sql_error::invalid_row()) };
            return Ok(complete(rows as usize));
        }
        if portal.statement.is_none() {
            return Ok(Some(Reply::Empty));
        }
        self.with_wire(name, |session, state, statement| {
            let _activity = if matches!(state, State::Stream(_) | State::Bound(_, Strategy::Common(_))) {
                let sql = statement.sql.as_bytes();
                let (activity, identify) = session.start_activity(sql);
                if identify {
                    let parsed = parse(sql, session.compile_settings())?;
                    session.identify_activity(activity.as_ref(), identify, &parsed, &parsed.classify()?, false);
                }
                session.reset_wait_limits();
                activity
            } else { None };
            session.materialize_wire(state, statement)?;
            if let State::Stream(stream) = state {
                let n = stream.fetch(session, &statement.metadata.columns, motion, false, emit)?;
                return Ok((n != limit || limit == 0)
                    .then_some(Reply::Command(stream.tag, stream.counted.then_some(n as u64))));
            }
            let State::Bound(values, strategy) = state else { return Err(sql_error::invalid_row()) };
            if limit > 0 && matches!(strategy, Strategy::Locked) {
                return Err(Diagnostic::error(
                    SqlState::FEATURE_NOT_SUPPORTED,
                    "limited Execute is not supported for row-locking queries",
                )
                .into());
            }
            let result =
                session.query(statement.sql.as_bytes(), Some((&statement.metadata, values)), failed, emit)?;
            *state = State::Done;
            Ok(Some(result))
        })
    }
}
