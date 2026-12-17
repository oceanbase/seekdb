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

use crate::rows::Access;
use variables::instance::{Configuration, Input, Change};
use variables::{Key, Isolation as ConfigIsolation, SessionSettings, Value as Setting};
use values::ScalarValue;
use std::cell::RefCell;
use std::time::Instant;
use std::{num::NonZeroUsize, sync::Arc};

use catalog::ClusterCatalog;
use crate::catalog::Parameters;
use sql_types::{SqlType, Oid};
use crate::{PointRead, RowStore};
use crate::{
    SavepointCommand, SessionCommand, Statement,
    TransactionAccess, TransactionCommand, TransactionIsolation, TransactionSetting,
    SessionValue, VariableAssignment, VariableProjection, VariableScope, VariableValue,
};
use engine::{Isolation, Transaction};

use crate::system_view;

mod ddl;
mod point_reads;
pub(crate) mod environment;
mod functions;
pub(crate) use functions::Functions;
mod write;
#[cfg(test)]
mod tests;

use point_reads::PointReads;

pub enum Reply {
    DeallocateAll,
    Command(&'static str, Option<u64>),
    Rows,
}

// Bound the input and output rows held before the next socket write.
// Large or unknown payloads and ordered diagnostics stay row-at-a-time.
fn output_batch_size(plan: &ReadPlan, access: &Access<'_>) -> error::Result<NonZeroUsize> {
    const MAX_ROWS: usize = 1024;
    const MEMORY_BUDGET: usize = 64 * 1024;
    let Some(table) = plan.streaming_scan() else {
        return Ok(NonZeroUsize::MIN);
    };
    let relation = access.resolve(table)?;
    let layout = relation.codec().layout();
    let mut row_bytes = 2 * size_of::<Vec<ScalarValue>>();
    for column in layout
        .columns()
        .iter()
        .chain(plan.columns().iter().map(|c| &c.descriptor))
    {
        let declaration = &column.sql_type;
        row_bytes = row_bytes.saturating_add(size_of::<ScalarValue>());
        if declaration.is_text() || declaration.is_binary_string() {
            let Some(payload) = declaration.max_bytes() else {
                return Ok(NonZeroUsize::MIN);
            };
            row_bytes = row_bytes.saturating_add(payload as usize);
        } else if declaration.is_decimal() {
            return Ok(NonZeroUsize::MIN);
        }
    }
    Ok(NonZeroUsize::new((MEMORY_BUDGET / row_bytes).min(MAX_ROWS)).unwrap_or(NonZeroUsize::MIN))
}

pub(crate) type QueryRows = (Vec<crate::SelectColumn>, Vec<Vec<ScalarValue>>);

/// Ordinary prepared statements rebind under current relation locks on
/// every execution. Only parameter and result types survive across DDL.
/// Literal point plans rebind by OID and catalog revision.
#[derive(Clone)]
pub struct PreparedMetadata {
    pub parameters: Vec<Option<SqlType>>,
    pub columns: Vec<crate::SelectColumn>,
}

fn parse(source: &[u8], settings: crate::CompileSettings) -> error::Result<crate::ParsedStatement<'_>> {
    crate::statement::parse_postgres(
        source,
        crate::StackBounds { low: 0, high: usize::MAX },
        settings,
    ).map_err(error::Error::from)
}

type ReadPlan = crate::CompiledQuery<crate::rows::RelationVersion, catalog::Oid>;

enum ReadExecution {
    Ordinary(ReadPlan, Vec<ScalarValue>),
    Point(Arc<ReadPlan>, ScalarValue),
}

impl ReadExecution {
    fn parts(&self) -> (&ReadPlan, &[ScalarValue]) {
        match self {
            Self::Ordinary(plan, values) => (plan, values),
            Self::Point(plan, value) => (plan, std::slice::from_ref(value)),
        }
    }
}

fn execution_parameters<'a>(
    prepared: Option<(&'a PreparedMetadata, &'a [ScalarValue])>,
) -> (Parameters<'a>, &'a [ScalarValue]) {
    match prepared {
        Some((metadata, values)) => (Parameters::Prepared(&metadata.parameters), values),
        None => (Parameters::Simple, &[]),
    }
}

fn compile_read(access: &Access<'_>, query: crate::QuerySource<'_>, parameters: Parameters<'_>)
    -> error::Result<ReadPlan>
{
    crate::prepare_select(access.resolver()?, b"", query, parameters, || Ok(access))
}

fn compile_write(access: &Access<'_>, source: crate::WriteSource<'_>, parameters: Parameters<'_>)
    -> error::Result<crate::CompiledWrite<crate::rows::RelationVersion, catalog::Oid>>
{
    let resolver = access.resolver()?;
    crate::prepare_write(resolver, source, parameters, |table, _| access.write_table(table),
        |query, targets| {
            let purpose = crate::select::SelectPurpose::Insert(parameters, targets);
            crate::select::analyze_select(resolver, b"", query, purpose, || Ok(access))?.plan(resolver)
        })
}

pub struct Session {
    instance: RowStore,
    disconnected: Arc<dyn Fn() -> bool + Send + Sync>,
    state: sql_session::SessionState,
    config: Arc<dyn Configuration>,
    active: Option<Transaction>,
    settings: SessionSettings,
    next: TransactionOverrides,
    point_reads: PointReads,
}

#[derive(Clone, Copy, Default)]
struct TransactionOverrides {
    isolation: Option<Isolation>,
    read_only: Option<bool>,
}

impl RowStore {
    pub fn database_exists(&self, database: &str) -> error::Result<bool> {
        let snapshot = self.engine().snapshot(None)?;
        Ok(ClusterCatalog.database_exists(&snapshot, database)?)
    }
}

impl Session {
    pub fn new(
        instance: RowStore,
        config: Arc<dyn Configuration>,
        disconnected: impl Fn() -> bool + Send + Sync + 'static,
        client_id: u32,
    ) -> Self {
        let snapshot = config.snapshot();
        Self {
            instance,
            disconnected: Arc::new(disconnected),
            state: sql_session::SessionState::new(client_id),
            config,
            active: None,
            settings: SessionSettings::inherit(snapshot),
            next: TransactionOverrides::default(),
            point_reads: PointReads::default(),
        }
    }

    pub fn register_backend(&mut self, pid: i32, application: &str) {
        self.state.register_backend(pid as u32, application);
    }

    pub fn start(&mut self, database: Option<&str>) -> error::Result<()> {
        if self.instance.connection.is_none() {
            let name = database.unwrap_or(catalog::DEFAULT_DATABASE);
            self.instance.connection = Some(Arc::new(self.instance.directory.connect(self.instance.engine().as_ref(), name)?));
        }
        Ok(())
    }

    fn compile_settings(&self) -> crate::CompileSettings {
        let mut settings = crate::CompileSettings::default();
        settings.sql_mode = settings.sql_mode.with_pipes_as_concat();
        settings.connection_collation = self.settings.connection_collation();
        settings
    }

    /// Undo failed work before the frontend receives the error. The wire
    /// transaction stays failed until COMMIT, ROLLBACK or ROLLBACK TO.
    pub fn abort_failed_scope(&mut self) -> error::Result<()> {
        if let Some(tx) = self.active.as_ref() {
            if let Some(name) = self.state.last_savepoint() {
                if self.instance.engine().rollback_to_named(tx, name).is_ok() {
                    let name = name.to_vec();
                    self.state.rollback_to(&name);
                    return Ok(());
                }
            }
            return self.transaction(TransactionCommand::Rollback);
        }
        self.state.finish(false);
        Ok(())
    }

    pub fn rolls_back_to_savepoint(&self, sql: &[u8]) -> bool {
        self.active.is_some() && parse(sql, self.compile_settings()).is_ok_and(|statement| {
            matches!(statement.classify(),
                Ok(Statement::Session(SessionCommand::Savepoint(SavepointCommand::Rollback(_)))))
        })
    }

    fn reset_wait_limits(&mut self) {
        if self.active.is_some() {
            let statement=self.timeout(Key::QueryTimeout);
            let lock=self.timeout(Key::TransactionLockTimeout);
            self.active.as_mut().unwrap().set_wait_limits(statement,lock);
        }
    }

    pub fn describe_prepared(
        &mut self, source: &[u8], supplied: &[Option<SqlType>],
    ) -> error::Result<PreparedMetadata> {
        self.reset_wait_limits();
        let parsed = parse(source, self.compile_settings())?;
        let count = usize::from(parsed.parameter_count().map_err(|error| match error {
            crate::PrepareError::Unsupported => sql_error::unsupported(),
            crate::PrepareError::TooManyParameters => sql_error::Diagnostic::error(sql_error::SqlState::PROGRAM_LIMIT_EXCEEDED, "too many statement parameters").into(),
        })?);
        let statement = parsed.classify()?;
        let hints = Parameters::Prepared(supplied);
        let (mut parameters, columns) = match statement {
            Statement::Session(SessionCommand::ShowSearchPath) => {
                (Vec::new(), self.show_search_path().0)
            }
            Statement::Session(SessionCommand::ReadVariables { projections, has_row }) if count == 0 => {
                let (columns, _) = self.read_variables(projections, has_row.ok_or_else(sql_error::unsupported)?)?;
                (Vec::new(), columns)
            }
            Statement::Session(SessionCommand::ShowVariables { scope, like }) if count == 0 => {
                let (columns, _) = self.show_variables(scope, like)?;
                (Vec::new(), columns)
            }
            Statement::Transaction(_) | Statement::Ddl(_) | Statement::Session(_) if count == 0 => {
                (Vec::new(), Vec::new())
            }
            Statement::Select { query, explain: None } => {
                if let Some(relation) = query.single_table().and_then(system_view::resolve) {
                    let plan = system_view::select_plan(&self.read_access()?, query, relation, hints)?;
                    (plan.parameter_types(count), plan.columns().to_vec())
                } else {
                    let access = self.read_access()?;
                    let plan = compile_read(&access, query, hints)?;
                    (plan.parameter_types(count), plan.columns().to_vec())
                }
            }
            Statement::Write(write) => {
                let access = self.read_access()?;
                (compile_write(&access, write, hints)?.parameter_types(count), Vec::new())
            }
            _ => return Err(sql_error::unsupported()),
        };
        for (slot, hint) in parameters.iter_mut().zip(supplied) {
            if hint.is_some() {
                slot.clone_from(hint);
            }
        }
        Ok(PreparedMetadata {
            parameters,
            columns,
        })
    }

    fn read_access<'s>(
        &'s self,
    ) -> error::Result<Access<'s>> {
        Ok(Access {
            state: &self.state,
            bindings: Default::default(),
            instance: &self.instance,
            owner: self.active.as_ref(),
            reads: None,
            snapshot: self.instance.engine().snapshot(self.active.as_ref())?,
        })
    }

    /// Execute a statement. Prepared payloads arrive validated against their parameter declarations.
    pub fn query(
        &mut self,
        query: &[u8],
        prepared: Option<(&PreparedMetadata, &[ScalarValue])>,
        failed_transaction: bool,
        mut emit: impl FnMut(
            &[crate::SelectColumn],
            Vec<Vec<ScalarValue>>,
        ) -> error::Result<()>,
    ) -> error::Result<Reply> {
        let settings = self.compile_settings();
        self.reset_wait_limits();
        let point = (!failed_transaction && prepared.is_none()).then(|| PointRead::recognize(query)).flatten();
        if let Some(point) = point.filter(|point| self.point_reads.contains(*point, settings)) {
            return self.execute_read(&mut emit, |access, cache| {
                cache.compile(access, point, None, settings)
            });
        }
        let parsed = parse(query, settings)?;
        if let Some((metadata, values)) = prepared {
            let count = parsed.parameter_count().map_err(|_| sql_error::invalid_parameters())?;
            if usize::from(count) != values.len() || metadata.parameters.len() != values.len() {
                return Err(sql_error::invalid_parameters());
            }
            for (value, declaration) in values.iter().zip(&metadata.parameters) {
                if let Some(declaration) = declaration {
                    value.view(declaration).map_err(|_| sql_error::invalid_parameters())?;
                }
            }
        }
        let statement = parsed.classify()?;
        if failed_transaction && !matches!(statement,
            Statement::Transaction(TransactionCommand::Commit | TransactionCommand::Rollback)
            | Statement::Session(SessionCommand::Savepoint(SavepointCommand::Rollback(_))))
        {
            return Err(sql_error::Diagnostic::error(sql_error::SqlState::IN_FAILED_SQL_TRANSACTION, "current transaction is aborted").into());
        }
        match statement {
            Statement::Transaction(command) => {
                let (command, tag) = match command {
                    TransactionCommand::Begin => (command, "BEGIN"),
                    TransactionCommand::Commit if !failed_transaction => (command, "COMMIT"),
                    _ => (TransactionCommand::Rollback, "ROLLBACK"),
                };
                self.transaction(command).map(|()| Reply::Command(tag, None))
            },
            Statement::Session(SessionCommand::ShowSearchPath) => {
                self.emit_rows(self.show_search_path(), &mut emit)
            }
            Statement::Session(SessionCommand::LockRelation(lock)) => {
                use engine::ObjectLockMode as Mode;
                use parser::RelationLockMode::*;
                if self.active.is_none() {
                    return Err(crate::diagnostic::no_transaction());
                }
                let mode = match lock.mode {
                    AccessShare => Mode::AccessShare,
                    RowShare => Mode::RowShare,
                    RowExclusive => Mode::RowExclusive,
                    ShareUpdateExclusive => Mode::ShareUpdateExclusive,
                    Share => Mode::Share,
                    ShareRowExclusive => Mode::ShareRowExclusive,
                    Exclusive => Mode::Exclusive,
                    AccessExclusive => Mode::AccessExclusive,
                };
                let relation = crate::TableReference {
                    schema: lock.relation.schema.map(parser::Node::as_text),
                    name: lock.relation.table.as_text(),
                };
                let access = self.read_access()?;
                let name = crate::rows::table_name(relation)?;
                access.lookup_with_wait(name, mode, lock.nowait)?.ok_or_else(|| crate::diagnostic::missing_relation(name.table))?;
                Ok(Reply::Command("LOCK TABLE", None))
            }
            Statement::Session(SessionCommand::SetSearchPath { names, local }) => {
                if !local || self.active.is_some() {
                    self.set_search_path(names, local)?;
                }
                Ok(Reply::Command("SET", None))
            }
            Statement::Session(SessionCommand::ResetSearchPath) => {
                self.set_search_path(&[], false)?;
                Ok(Reply::Command("RESET", None))
            }
            Statement::Session(SessionCommand::DeallocateAll) => {
                self.point_reads = PointReads::default();
                Ok(Reply::DeallocateAll)
            }
            Statement::Session(SessionCommand::UseDatabase(_)) => Err(sql_error::unsupported()),
            Statement::Session(SessionCommand::SetNames { charset, collation }) => {
                let rule = charset::TextCollation::resolve(
                    Some(charset), collation, charset::TextCollation::DEFAULT,
                ).ok_or_else(sql_error::unsupported)?;
                self.settings.set_names(rule);
                Ok(Reply::Command("SET", None))
            }
            Statement::Session(SessionCommand::SetVariable(Some(variable))) => {
                self.set_session(variable).map(|()| Reply::Command("SET", None))
            }
            Statement::Session(SessionCommand::SetGlobalVariables(variables)) => {
                self.set_globals(variables)?;
                Ok(Reply::Command("SET", None))
            }
            Statement::Session(SessionCommand::AlterSystem(changes)) => {
                self.set_globals(changes)?;
                Ok(Reply::Command("ALTER SYSTEM", None))
            }
            Statement::Session(SessionCommand::ReadVariables { projections, has_row }) => {
                let rows = self.read_variables(projections, has_row.ok_or_else(sql_error::unsupported)?)?;
                self.emit_rows(rows, &mut emit)
            }
            Statement::Session(SessionCommand::ShowVariables { scope, like }) => {
                let rows = self.show_variables(scope, like)?;
                self.emit_rows(rows, &mut emit)
            }
            Statement::Session(SessionCommand::SetTransaction(settings)) => {
                self.set_transaction(settings).map(|()| Reply::Command("SET", None))
            }
            Statement::Session(SessionCommand::Savepoint(point)) => {
                if failed_transaction && self.active.is_none() {
                    return Err(engine::TransactionError::Outcome(error::transaction::Failure::InvalidSavepoint).into());
                }
                let tag = match point {
                    SavepointCommand::Create(_) => "SAVEPOINT",
                    SavepointCommand::Rollback(_) => "ROLLBACK TO",
                    SavepointCommand::Release(_) => "RELEASE",
                };
                self.savepoint(point).map(|()| Reply::Command(tag, None))
            }
            Statement::Ddl(command) => self.ddl(command, &parsed).map(|tag| Reply::Command(tag, None)),
            Statement::Select {
                query,
                explain: None,
            } => self.read(query, prepared, point, &mut emit),
            Statement::Write(write) => self.write(write, prepared),
            _ => Err(sql_error::unsupported()),
        }
    }

    fn read(
        &mut self,
        query: crate::QuerySource<'_>,
        prepared: Option<(&PreparedMetadata, &[ScalarValue])>,
        point: Option<PointRead<'_>>,
        emit: &mut impl FnMut(
            &[crate::SelectColumn],
            Vec<Vec<ScalarValue>>,
        ) -> error::Result<()>,
    ) -> error::Result<Reply> {
        let (types, parameters) = execution_parameters(prepared);
        if let Some(relation) = query.single_table().and_then(system_view::resolve) {
            let rows = match relation {
                system_view::Relation::Settings => system_view::settings(self.config.as_ref(), &self.settings),
                system_view::Relation::FileSettings => system_view::file_settings(self.config.as_ref())?,
            };
            let access = self.read_access()?;
            let probe = self.cancellation_probe();
            let control = self.read_control(&probe);
            let plan = system_view::select_plan(&access, query, relation, types)?;
            let functions = Functions::new(&access);
            let rows = system_view::select(plan, relation, rows, parameters, &functions, control)
                .map_err(|error| functions.execution_error(error))?;
            let reply = self.emit_rows(rows, emit)?;
            self.publish_read(functions.changes(), control)?;
            return Ok(reply);
        }
        let settings = self.compile_settings();
        self.execute_read(emit, |access, cache| {
            if let Some(point) = point {
                return cache.compile(access, point, Some(query), settings);
            }
            let plan = compile_read(access, query, types)?;
            let parameters = parameters.to_vec();
            Ok(ReadExecution::Ordinary(plan, parameters))
        })
    }

    fn execute_read(
        &mut self,
        emit: &mut impl FnMut(
            &[crate::SelectColumn],
            Vec<Vec<ScalarValue>>,
        ) -> error::Result<()>,
        compile: impl Fn(&Access<'_>, &mut PointReads) -> error::Result<ReadExecution>,
    ) -> error::Result<Reply> {
        let implicit = self.active.is_none() && self.autocommit();
        let probe = self.cancellation_probe();
        let control = self.read_control(&probe);
        let mut run = |access: &Access<'_>, execution: ReadExecution| {
            let (plan, parameters) = execution.parts();
            let limit = output_batch_size(plan, access)?;
            let functions = Functions::new(access);
            let columns = plan.columns();
            plan.execute(parameters, access, control, functions.context(), |mut batches| {
                while let Some(batch) = batches.next_batch(limit)? {
                    let output = functions.output_columns(columns, &batch)?;
                    emit(&output, batch)?;
                }
                Ok(())
            }).map_err(|error| functions.execution_error(error))?;
            Ok::<_, error::Error>((columns.to_vec(), functions.changes()))
        };
        if implicit {
            let reads = RefCell::new(catalog::StatementReads::default());
            let access = Access {
                state: &self.state,
                bindings: Default::default(),
                instance: &self.instance,
                owner: None,
                reads: Some(&reads),
                snapshot: self.instance.engine().snapshot(None)?,
            };
            let execution = compile(&access, &mut self.point_reads);
            if let Some(_locks) = access.snapshot.try_statement_locks(reads.take().into_keys())? {
                self.next = TransactionOverrides::default();
                let (columns, changes) = run(&access, execution?)?;
                emit(&columns, Vec::new())?;
                self.publish_read(changes, control)?;
                return Ok(Reply::Rows);
            }
        }
        // Rebind under a normal owner when a lock needs to wait. No rows
        // have been sent. The entire query uses one post-wait data view.
        let (columns, changes) = self.with_read_access(|access, cache| {
            let mut execution = compile(access, cache);
            if implicit || access.owner.is_some_and(|tx| tx.isolation() == Isolation::ReadCommitted) {
                let owner = if implicit { None } else { access.owner };
                let latest = access.instance.engine().snapshot(owner)?;
                // A relation lock can wait across a change to pg_proc or
                // pg_operator. Drop stale bindings, including a lookup error
                // from the pre-wait snapshot, before evaluating any function.
                let rebind = latest.version() != access.snapshot.version() && access.needs_rebind(&execution)?;
                access.snapshot = latest;
                if rebind {
                    control.check()?;
                    access.bindings.get_mut().clear();
                    execution = compile(access, cache);
                }
            }
            run(access, execution?)
        })?;
        emit(&columns, Vec::new())?;
        self.publish_read(changes, control)?;
        Ok(Reply::Rows)
    }

    fn with_read_access<T>(
        &mut self,
        operation: impl FnOnce(&mut Access<'_>, &mut PointReads) -> error::Result<T>,
    ) -> error::Result<T> {
        let temporary = self.active.is_none() && self.autocommit();
        if self.active.is_none() {
            self.active = Some(self.begin_transaction(!temporary)?);
        }
        let result = (|| {
            let mut access = Access {
                state: &self.state,
                bindings: Default::default(),
                owner: self.active.as_ref(),
                reads: None,
                instance: &self.instance,
                snapshot: self.instance.engine().snapshot(self.active.as_ref())?,
            };
            operation(&mut access, &mut self.point_reads)
        })();
        if temporary {
            let command = if result.is_ok() {
                TransactionCommand::Commit
            } else {
                TransactionCommand::Rollback
            };
            let finish = self.transaction(command);
            result.and_then(|value| finish.map(|()| value))
        } else {
            result
        }
    }

    fn set_globals(&self, assignments: Vec<VariableAssignment<'_>>) -> error::Result<()> {
        let snapshot = self.config.snapshot();
        let changes = assignments.into_iter().map(|assignment| {
            let key = Key::named(assignment.name).ok_or_else(crate::diagnostic::unknown_variable)?;
            let value = self.setting_input(assignment.value, &snapshot.effective)?;
            Ok(Change::new(key, value))
        }).collect::<error::Result<Vec<_>>>()?;
        self.update_global(&changes)
    }

    fn update_global(&self, changes: &[Change]) -> error::Result<()> {
        self.config.update(changes).map_err(crate::diagnostic::configuration)
    }

    fn variable<'a>(&'a self, name: &[u8], scope: VariableScope, global: &'a variables::Settings)
        -> error::Result<&'a Setting>
    {
        let key = Key::named(name).ok_or_else(crate::diagnostic::unknown_variable)?;
        match scope {
            VariableScope::Global => Ok(global.get(key)),
            VariableScope::Session => self.settings.get(key).ok_or_else(crate::diagnostic::unknown_variable),
            VariableScope::Default => Ok(self.settings.get(key).unwrap_or_else(|| global.get(key))),
        }
    }

    fn setting_input(&self, value: VariableValue<'_>, global: &variables::Settings) -> error::Result<Option<Input>> {
        let text = match value {
            VariableValue::Reference(name, scope) => self.variable(name, scope, global)?.to_string(),
            VariableValue::Default => return Ok(None),
            VariableValue::Null => return Ok(Some(Input::Null)),
            VariableValue::Integer(value) => value.to_string(),
            VariableValue::Text(value) => std::str::from_utf8(value)
                .map_err(|_| sql_error::unsupported())?.to_owned(),
            VariableValue::Decimal { text, negative } => {
                let text = std::str::from_utf8(text).map_err(|_| sql_error::unsupported())?;
                if negative { format!("-{text}") } else { text.to_owned() }
            }
            VariableValue::Invalid => return Err(sql_error::unsupported()),
        };
        Ok(Some(Input::Text(text)))
    }

    fn set_session(&mut self, variable: VariableAssignment<'_>) -> error::Result<()> {
        let key = Key::named(variable.name).filter(|key| key.session()).ok_or_else(crate::diagnostic::unknown_variable)?;
        let snapshot = self.config.snapshot();
        let value = match self.setting_input(variable.value, &snapshot.effective)? {
            Some(input) => input.parse(key).map_err(crate::diagnostic::configuration)?,
            None => snapshot.effective.get(key).clone(),
        };
        self.set_session_value(key, value)
    }

    fn set_session_value(&mut self, key: Key, value: Setting) -> error::Result<()> {
        if key == Key::Autocommit && value == Setting::Bool(true) && !self.autocommit() {
            self.transaction(TransactionCommand::Commit)?;
        }
        if let (Key::TransactionIsolation, Setting::Isolation(isolation)) = (key, &value) {
            if let Some(tx) = self.active.as_mut() {
                self.instance.engine().update_idle_isolation(tx, transaction_isolation(*isolation))?;
            }
        }
        self.settings.set(key, value);
        Ok(())
    }

    fn autocommit(&self) -> bool {
        self.settings.boolean(Key::Autocommit)
    }

    fn isolation(&self) -> Isolation {
        transaction_isolation(self.settings.isolation())
    }

    fn read_only(&self) -> bool {
        self.settings.boolean(Key::TransactionReadOnly)
    }

    fn emit_rows(
        &self,
        (columns, rows): QueryRows,
        emit: &mut impl FnMut(&[crate::SelectColumn], Vec<Vec<ScalarValue>>) -> error::Result<()>,
    ) -> error::Result<Reply> {
        for row in &rows {
            if row.len() != columns.len() {
                return Err(sql_error::invalid_row());
            }
            for (value, column) in row.iter().zip(&columns) {
                value.validate_type(&column.descriptor.sql_type)
                    .map_err(|_| sql_error::invalid_row())?;
            }
        }
        emit(&columns, rows)?;
        Ok(Reply::Rows)
    }

    fn read_variables(&self, projections: Vec<VariableProjection<'_>>, has_row: bool)
        -> error::Result<QueryRows>
    {
        let snapshot = self.config.snapshot();
        let mut columns = Vec::with_capacity(projections.len());
        let mut row = Vec::with_capacity(projections.len());
        for projection in projections {
            let (ty, value) = match projection.value.ok_or_else(sql_error::unsupported)? {
                SessionValue::Version => sql_value(snapshot.effective.get(Key::Version)),
                SessionValue::VersionComment => sql_value(snapshot.effective.get(Key::VersionComment)),
                SessionValue::Variable(name, scope) => sql_value(self.variable(name, scope, &snapshot.effective)?),
            }?;
            columns.push(system_view::column(projection.name.ok_or_else(sql_error::unsupported)?, ty));
            row.push(value);
        }
        Ok((columns, if has_row { vec![row] } else { Vec::new() }))
    }

    fn show_variables(&self, scope: VariableScope, like: Option<(&[u8], &[u8])>)
        -> error::Result<QueryRows>
    {
        let snapshot = self.config.snapshot();
        let mut rows = Vec::new();
        for key in Key::all() {
            if let Some((pattern, escape)) = like {
                if !matches_pattern(key.name().as_bytes(), pattern, escape)? {
                    continue;
                }
            }
            let value = if scope == VariableScope::Global {
                snapshot.effective.get(key)
            } else {
                self.settings.get(key).unwrap_or_else(|| snapshot.effective.get(key))
            };
            rows.push(vec![system_view::text(key.name()), system_view::text(value.to_string())]);
        }
        Ok((vec![
            system_view::column(b"Variable_name", Oid::TEXT),
            system_view::column(b"Value", Oid::TEXT),
        ], rows))
    }

    fn set_transaction(&mut self, settings: TransactionSetting) -> error::Result<()> {
        let read_only = match settings.access {
            TransactionAccess::Default => None,
            TransactionAccess::ReadOnly => Some(true),
            TransactionAccess::ReadWrite => Some(false),
        };
        let isolation = match settings.isolation {
            TransactionIsolation::Default => None,
            TransactionIsolation::ReadCommitted => Some(Isolation::ReadCommitted),
            TransactionIsolation::RepeatableRead => Some(Isolation::RepeatableRead),
            _ => return Err(sql_error::unsupported()),
        };
        match settings.scope {
            VariableScope::Session => {
                if let Some(isolation) = isolation {
                    self.set_session_value(Key::TransactionIsolation, Setting::Isolation(config_isolation(isolation)))?;
                }
                if let Some(read_only) = read_only {
                    self.settings.set(Key::TransactionReadOnly, Setting::Bool(read_only));
                }
            }
            VariableScope::Default if self.active.is_none() => {
                self.next.isolation = isolation.or(self.next.isolation);
                self.next.read_only = read_only.or(self.next.read_only);
            }
            VariableScope::Default => return Err(sql_error::Diagnostic::error(sql_error::SqlState::ACTIVE_SQL_TRANSACTION, "transaction is in progress").into()),
            VariableScope::Global => {
                let mut changes = Vec::new();
                if let Some(isolation) = isolation {
                    changes.push(Change::new(Key::TransactionIsolation, Some(Input::Text(config_isolation(isolation).name().to_owned()))));
                }
                if let Some(read_only) = read_only {
                    changes.push(Change::new(Key::TransactionReadOnly, Some(Input::Text(read_only.to_string()))));
                }
                self.update_global(&changes)?;
            }
        }
        Ok(())
    }

    fn begin(&mut self) -> error::Result<()> {
        self.active = Some(self.begin_transaction(true)?);
        Ok(())
    }

    fn begin_transaction(&mut self, explicit: bool) -> error::Result<Transaction> {
        let isolation = self.next.isolation.unwrap_or(self.isolation());
        let read_only = self.next.read_only.unwrap_or(self.read_only());
        let deadline = self.timeout(Key::TransactionTimeout).and_then(|timeout| Instant::now().checked_add(timeout));
        let mut tx = self.instance.engine().begin_client_transaction(
            isolation, read_only, deadline, self.state.client_id(), explicit,
        )?;
        tx.set_cancellation(self.disconnected.clone());
        tx.set_wait_limits(self.timeout(Key::QueryTimeout), self.timeout(Key::TransactionLockTimeout));
        self.next = TransactionOverrides::default();
        Ok(tx)
    }

    fn savepoint(&mut self, command: SavepointCommand<'_>) -> error::Result<()> {
        let instance = self.instance.clone();
        let engine = instance.engine();
        if self.active.is_none() && self.autocommit() {
            return Err(crate::diagnostic::no_transaction());
        }
        let result = match command {
            SavepointCommand::Create(name) => {
                if self.active.is_none() && !self.autocommit() {
                    self.begin()?;
                }
                match self.active.as_ref() {
                    Some(tx) => engine.savepoint_named(tx, name),
                    None => Err(engine::TransactionError::Outcome(error::transaction::Failure::InvalidSavepoint)),
                }
            }
            SavepointCommand::Rollback(name) => self
                .active
                .as_ref()
                .ok_or(engine::TransactionError::Outcome(error::transaction::Failure::InvalidSavepoint))
                .and_then(|tx| engine.rollback_to_named(tx, name)),
            SavepointCommand::Release(name) => self
                .active
                .as_ref()
                .ok_or(engine::TransactionError::Outcome(error::transaction::Failure::InvalidSavepoint))
                .and_then(|tx| engine.release_savepoint_named(tx, name)),
        };
        result?;
        if self.active.is_some() {
            match command {
                SavepointCommand::Create(name) => self.state.savepoint(name),
                SavepointCommand::Rollback(name) => self.state.rollback_to(name),
                SavepointCommand::Release(name) => self.state.release(name),
            }
        }
        Ok(())
    }

    fn transaction(&mut self, command: TransactionCommand) -> error::Result<()> {
        if matches!(command, TransactionCommand::Begin) {
            return if self.active.is_some() { Ok(()) } else { self.begin() };
        }
        let engine = &self.instance.engine;
        if let Some(tx) = self.active.take() {
            let result = if matches!(command, TransactionCommand::Rollback) {
                engine.abort(&tx).map_err(error::Error::from)
            } else {
                engine.commit(&tx).map(drop).map_err(error::Error::from)
            };
            self.state.finish(result.is_ok() && !matches!(command, TransactionCommand::Rollback));
            if let Err(error) = result {
                let _ = engine.abort(&tx);
                return Err(error);
            }
        }
        Ok(())
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        if let Some(tx) = self.active.take() {
            let _ = self.instance.engine().abort(&tx);
        }
    }
}

fn transaction_isolation(isolation: ConfigIsolation) -> Isolation {
    match isolation {
        ConfigIsolation::ReadCommitted => Isolation::ReadCommitted,
        ConfigIsolation::RepeatableRead => Isolation::RepeatableRead,
    }
}

fn config_isolation(isolation: Isolation) -> ConfigIsolation {
    match isolation {
        Isolation::ReadCommitted => ConfigIsolation::ReadCommitted,
        Isolation::RepeatableRead => ConfigIsolation::RepeatableRead,
    }
}

fn sql_value(value: &Setting) -> error::Result<(Oid, ScalarValue)> {
    Ok(match value {
        Setting::Charset(None) => (Oid::TEXT, ScalarValue::NULL),
        Setting::Signed(value) => (Oid::INT8, ScalarValue::bigint(*value)),
        Setting::Bool(value) => (Oid::INT8, ScalarValue::bigint(i64::from(*value))),
        Setting::Integer(value) => match i64::try_from(*value) {
            Ok(n) => (Oid::INT8, ScalarValue::bigint(n)),
            Err(_) => (
                Oid::NUMERIC,
                ScalarValue::decimal(values::Decimal::from_integer((*value).into()))
                    .map_err(|_| sql_error::invalid_row())?,
            ),
        },
        Setting::Text(value) => (Oid::TEXT, system_view::text(value.as_bytes())),
        other => (Oid::TEXT, system_view::text(other.to_string())),
    })
}

fn matches_pattern(name: &[u8], pattern: &[u8], escape: &[u8]) -> error::Result<bool> {
    let escape = match escape {
        [] => None,
        [byte] => Some(*byte),
        _ => return Err(sql_error::unsupported()),
    };
    let mut matched = vec![false; name.len() + 1];
    matched[0] = true;
    let mut pattern = pattern.iter().copied();
    while let Some(byte) = pattern.next() {
        if escape == Some(byte) {
            let literal = pattern.next().unwrap_or(byte);
            for index in (1..=name.len()).rev() {
                matched[index] = matched[index - 1] && literal.eq_ignore_ascii_case(&name[index - 1]);
            }
            matched[0] = false;
        } else if byte == b'%' {
            for index in 1..=name.len() {
                matched[index] |= matched[index - 1];
            }
        } else {
            for index in (1..=name.len()).rev() {
                matched[index] = matched[index - 1] && (byte == b'_' || byte.eq_ignore_ascii_case(&name[index - 1]));
            }
            matched[0] = false;
        }
    }
    Ok(matched[name.len()])
}
