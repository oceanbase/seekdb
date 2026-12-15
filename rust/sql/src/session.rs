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
use crate::rows::{Access, RelationDependency};
use variables::instance::{Change, Config, Input};
use variables::{ Key, Isolation as ConfigIsolation, SessionSettings, Value as Setting};
use values::{DataChunk, DataChunkWriter, ScalarValue};
use std::cell::RefCell;
use std::time::Instant;
use std::{num::NonZeroUsize, sync::Arc};

use native_catalog::Catalog;
use crate::{PointRead, RowStore, Table};
use crate::{
    DdlStatement, SavepointCommand, SessionCommand, Statement,
    TransactionAccess, TransactionCommand, TransactionIsolation, TransactionSetting,
    SessionValue, VariableAssignment, VariableProjection, VariableScope, VariableValue,
};
use engine::{Isolation, Transaction};

use crate::system_view;

mod ddl;
mod point_reads;
mod write;
#[cfg(test)]
mod tests;

use point_reads::PointReads;

pub enum Reply {
    Command(&'static str, Option<u64>),
    Rows,
}

fn result_writer(columns: &[crate::SelectColumn], row_count: usize) -> DataChunkWriter {
    DataChunkWriter::with_types(
        row_count,
        columns.iter().map(|c| Some(&c.descriptor.logical_type)),
    )
}

// Limit read-ahead before the next socket write. Budget input and result
// payloads together, with room for validity and a selection index. Large or
// unknown widths and operations with ordered diagnostics stay row-at-a-time.
fn output_batch_size(plan: &ReadPlan) -> NonZeroUsize {
    const MAX_ROWS: usize = 1024;
    const PAYLOAD_BUDGET: usize = 64 * 1024;
    let Some(table) = plan.streaming_scan() else {
        return NonZeroUsize::MIN;
    };
    let layout = table.layout();
    let inputs = (0..layout.len()).filter_map(|slot| layout.column(slot));
    let mut row_bytes = size_of::<usize>();
    for column in inputs.chain(plan.columns().iter().map(|c| &c.descriptor)) {
        use types::PhysicalType::*;
        let width = match column.logical_type.physical_type() {
            Null => 0,
            U16 => 2,
            I32 | F32 => 4,
            I64 | U64 | F64 => 8,
            I128 => 16,
            I256 => 32,
            Bytes => {
                let Some(payload) = column.logical_type.max_bytes() else {
                    return NonZeroUsize::MIN;
                };
                (payload as usize).saturating_add(size_of::<i32>()) // Arrow offset
            }
        };
        row_bytes = row_bytes.saturating_add(width).saturating_add(1);
    }
    NonZeroUsize::new((PAYLOAD_BUDGET / row_bytes).min(MAX_ROWS)).unwrap_or(NonZeroUsize::MIN)
}

pub(crate) type QueryRows = (Vec<crate::SelectColumn>, Vec<Vec<ScalarValue>>);

#[derive(Clone)]
pub struct PreparedMetadata {
    database: String,
    settings: crate::CompileSettings,
    dependencies: Vec<RelationDependency>,
    pub parameters: Vec<Option<types::LogicalType>>,
    pub columns: Vec<crate::SelectColumn>,
}

impl PreparedMetadata {
    /// Only for wire parameters for which binding did not infer a text rule.
    pub fn connection_collation(&self) -> charset::TextCollation {
        self.settings.connection_collation
    }
}

fn parse(source: &[u8], settings: crate::CompileSettings) -> error::Result<crate::ParsedStatement<'_>> {
    crate::parse_statement(
        source,
        crate::StackBounds { low: 0, high: usize::MAX },
        settings,
    ).map_err(error::Error::from)
}

type ReadPlan = crate::CompiledQuery<Table, engine::TabletId>;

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

fn compile_read(access: &Access<'_>, query: crate::QuerySource<'_>, parameters: bool)
    -> error::Result<ReadPlan>
{
    crate::prepare_select(access.database, query, parameters, || Ok(Access {
        instance: access.instance,
        snapshot: access.snapshot.clone(),
        database: access.database,
        dependencies: access.dependencies,
    }))
}

fn compile_write(access: &Access<'_>, source: crate::WriteSource<'_>, parameters: bool)
    -> error::Result<crate::CompiledWrite<Table>>
{
    crate::prepare_write(source, parameters, |table, _| access.write_table(table))
}

pub struct Session {
    instance: RowStore,
    disconnected: Box<dyn Fn() -> bool + Send + Sync>,
    client_id: u32,
    database: String,
    started: bool,
    config: Arc<Config>,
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
        Catalog::new(self.engine())
            .database_exists(&snapshot, database)
            .map_err(error::Error::from)
    }
}

impl Session {
    pub fn new(
        instance: RowStore,
        config: Arc<Config>,
        disconnected: impl Fn() -> bool + Send + Sync + 'static,
        client_id: u32,
    ) -> Self {
        let snapshot = config.snapshot();
        Self {
            instance,
            disconnected: Box::new(disconnected),
            client_id,
            database: native_catalog::DEFAULT_DATABASE.to_owned(),
            started: false,
            config,
            active: None,
            settings: SessionSettings::inherit(Arc::clone(&snapshot.effective)),
            next: TransactionOverrides::default(),
            point_reads: PointReads::default(),
        }
    }

    pub fn start(&mut self, database: Option<&str>) -> error::Result<()> {
        if !self.started {
            if let Some(database) = database {
                self.select_database(database.as_bytes())?;
            }
            self.started = true;
        }
        Ok(())
    }

    fn select_database(&mut self, database: &[u8]) -> error::Result<()> {
        let database = std::str::from_utf8(database).map_err(|_| sql_error::syntax())?;
        if !self.instance.database_exists(database)? {
            return Err(native_catalog::Error::DatabaseNotFound.into());
        }
        self.database = database.to_owned();
        Ok(())
    }

    fn compile_settings(&self) -> crate::CompileSettings {
        crate::CompileSettings { connection_collation: self.settings.connection_collation(), ..Default::default() }
    }

    pub fn rolls_back_to_savepoint(&self, sql: &[u8]) -> bool {
        parse(sql, self.compile_settings()).is_ok_and(|statement| {
            matches!(statement.classify(),
                Ok(Statement::Session(SessionCommand::Savepoint(SavepointCommand::Rollback(_)))))
        })
    }

    pub fn describe_prepared(&self, source: &[u8]) -> error::Result<PreparedMetadata> {
        let settings = self.compile_settings();
        let parsed = parse(source, settings)?;
        let count = usize::from(parsed.parameter_count().map_err(|error| match error {
            crate::PrepareError::Unsupported => sql_error::unsupported(),
            crate::PrepareError::TooManyParameters => sql_error::Diagnostic::error(sql_error::SqlState::PROGRAM_LIMIT_EXCEEDED, "too many statement parameters").into(),
        })?);
        let statement = parsed.classify()?;
        let dependencies = RefCell::new(Vec::new());
        let (parameters, columns) = match statement {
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
                    let plan = system_view::select_plan(query, relation, true)?;
                    (plan.parameter_types(count), plan.columns().to_vec())
                } else {
                    let access = self.read_access(self.database.as_bytes(), Some(&dependencies))?;
                    let plan = compile_read(&access, query, true)?;
                    (plan.parameter_types(count), plan.columns().to_vec())
                }
            }
            Statement::Write(write) => {
                let access = self.read_access(self.database.as_bytes(), Some(&dependencies))?;
                (compile_write(&access, write, true)?.parameter_types(count), Vec::new())
            }
            _ => return Err(sql_error::unsupported()),
        };
        Ok(PreparedMetadata {
            settings,
            database: self.database.clone(),
            dependencies: dependencies.into_inner(),
            parameters,
            columns,
        })
    }

    fn read_access<'s>(
        &'s self,
        database: &'s [u8],
        dependencies: Option<&'s RefCell<Vec<RelationDependency>>>,
    ) -> error::Result<Access<'s>> {
        let snapshot = self.instance.engine().snapshot(self.active.as_ref())?;
        Ok(Access { instance: &self.instance, snapshot, database, dependencies })
    }

    pub fn query(
        &mut self,
        query: &[u8],
        prepared: Option<(&PreparedMetadata, &[ScalarValue])>,
        failed_transaction: bool,
        mut emit: impl FnMut(
            &[crate::SelectColumn],
            DataChunk,
        ) -> error::Result<()>,
    ) -> error::Result<Reply> {
        let settings = self.compile_settings();
        if let Some((metadata, _)) = prepared {
            // The wire values have already been decoded against this description.
            // Do not execute them with different implicit conversion rules.
            if !settings.same_plan_inputs(metadata.settings) {
                return Err(sql_error::invalid_parameters());
            }
        }
        let current_database = self.database.clone();
        let (database, parameters, dependencies) = prepared.map_or(
            (current_database.as_str(), None, &[][..]),
            |(metadata, values)| (metadata.database.as_str(), Some(values), metadata.dependencies.as_slice()),
        );
        let database = database.as_bytes();
        let point = (!failed_transaction && parameters.is_none()).then(|| PointRead::recognize(query)).flatten();
        if let Some(point) = point.filter(|point| self.point_reads.contains(database, *point, settings)) {
            return self.execute_read(database, &mut emit, |access, cache| {
                cache.compile(access, point, None, settings)
            });
        }
        let parsed = parse(query, settings)?;
        if let Some(values) = parameters {
            let count = parsed.parameter_count().map_err(|_| sql_error::invalid_parameters())?;
            if usize::from(count) != values.len() {
                return Err(sql_error::invalid_parameters());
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
            Statement::Session(SessionCommand::UseDatabase(database)) => {
                self.select_database(database).map(|()| Reply::Command("USE", None))
            }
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
                let tag = match point {
                    SavepointCommand::Create(_) => "SAVEPOINT",
                    SavepointCommand::Rollback(_) => "ROLLBACK TO",
                    SavepointCommand::Release(_) => "RELEASE",
                };
                self.savepoint(point).map(|()| Reply::Command(tag, None))
            }
            Statement::Ddl(command) => {
                let tag = match &command {
                    DdlStatement::CreateTable(_) => "CREATE TABLE",
                    DdlStatement::RenameTable { .. } | DdlStatement::AlterColumn { .. } => "ALTER TABLE",
                    DdlStatement::DropTables { .. } => "DROP TABLE",
                    DdlStatement::CreateIndex(_) => "CREATE INDEX",
                    DdlStatement::DropIndex { .. } => "DROP INDEX",
                    DdlStatement::CreateDatabase { .. } => "CREATE DATABASE",
                    DdlStatement::DropDatabase { .. } => "DROP DATABASE",
                };
                self.ddl(command).map(|()| Reply::Command(tag, None))
            }
            Statement::Select {
                query,
                explain: None,
            } => self.read(database, query, parameters, dependencies, point, &mut emit),
            Statement::Write(write) => self.write(database, write, parameters, dependencies),
            _ => Err(sql_error::unsupported()),
        }
    }

    fn read(
        &mut self,
        database: &[u8],
        query: crate::QuerySource<'_>,
        parameters: Option<&[ScalarValue]>,
        dependencies: &[RelationDependency],
        point: Option<PointRead<'_>>,
        emit: &mut impl FnMut(
            &[crate::SelectColumn],
            DataChunk,
        ) -> error::Result<()>,
    ) -> error::Result<Reply> {
        if let Some(relation) = query.single_table().and_then(system_view::resolve) {
            let config = self.config.snapshot();
            let select = |access: &Access<'_>| {
                system_view::select(access, query, relation, &config, parameters)
            };
            let rows = if relation == system_view::Relation::InstanceSettings {
                select(&self.read_access(database, None)?)?
            } else {
                self.with_read_access(database, |access, _| select(access))?
            };
            return self.emit_rows(rows, emit);
        }
        let settings = self.compile_settings();
        self.execute_read(database, emit, |access, cache| {
            if let Some(point) = point {
                return cache.compile(access, point, Some(query), settings);
            }
            access.check_dependencies(dependencies)?;
            let plan = compile_read(access, query, parameters.is_some())?;
            let parameters = parameters.unwrap_or_default().to_vec();
            Ok(ReadExecution::Ordinary(plan, parameters))
        })
    }

    fn execute_read(
        &mut self,
        database: &[u8],
        emit: &mut impl FnMut(&[crate::SelectColumn], DataChunk) -> error::Result<()>,
        compile: impl FnOnce(&Access<'_>, &mut PointReads) -> error::Result<ReadExecution>,
    ) -> error::Result<Reply> {
        let columns = self.with_read_access(database, |access, cache| {
            let execution = compile(access, cache)?;
            let (plan, parameters) = execution.parts();
            // A single row can contain a large LOB. Let socket backpressure
            // suspend the scan before the executor materializes the next row.
            let columns = plan.columns();
            plan.execute(
                parameters,
                access,
                Default::default(),
                crate::statement::evaluation_context(),
                |mut batches| {
                    let limit = output_batch_size(plan);
                    while let Some(chunk) = batches.next_chunk(limit)? {
                        emit(columns, chunk)?;
                    }
                    Ok(())
                },
            )?;
            Ok(columns.to_vec())
        })?;
        emit(
            &columns,
            result_writer(&columns, 0)
                .finish()
                .map_err(|_| sql_error::invalid_row())?,
        )?;
        Ok(Reply::Rows)
    }

    fn with_read_access<T>(
        &mut self,
        database: &[u8],
        operation: impl FnOnce(&Access<'_>, &mut PointReads) -> error::Result<T>,
    ) -> error::Result<T> {
        let temporary = self.active.is_none()
            && self.autocommit()
            && (self.next.isolation.is_some() || self.next.read_only.is_some());
        if self.active.is_none() && (!self.autocommit() || temporary) {
            self.begin()?;
        }
        let result = (|| {
            let access = Access {
                instance: &self.instance,
                snapshot: self.instance.engine().snapshot(self.active.as_ref())?,
                database,
                dependencies: None,
            };
            operation(&access, &mut self.point_reads)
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
            VariableValue::Reference(name, scope) => match self.variable(name, scope, global)? {
                Setting::Charset(None) => return Ok(Some(Input::Null)),
                value => value.to_string(),
            },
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
        emit: &mut impl FnMut(&[crate::SelectColumn], DataChunk) -> error::Result<()>,
    ) -> error::Result<Reply> {
        let mut writer = result_writer(&columns, rows.len());
        for (row_index, row) in rows.into_iter().enumerate() {
            if row.len() != columns.len() {
                return Err(sql_error::invalid_row());
            }
            for (slot, value) in row.into_iter().enumerate() {
                writer
                    .column(slot)
                    .and_then(|column| column.set(row_index, value))
                    .map_err(|_| sql_error::invalid_row())?;
            }
        }
        emit(
            &columns,
            writer.finish().map_err(|_| sql_error::invalid_row())?,
        )?;
        Ok(Reply::Rows)
    }

    fn read_variables(&self, projections: Vec<VariableProjection<'_>>, has_row: bool)
        -> error::Result<QueryRows>
    {
        let snapshot = self.config.snapshot();
        let mut columns = Vec::with_capacity(projections.len());
        let mut row = Vec::with_capacity(projections.len());
        for projection in projections {
            let value = match projection.value.ok_or_else(sql_error::unsupported)? {
                SessionValue::Version => sql_value(snapshot.effective.get(Key::Version)),
                SessionValue::VersionComment => sql_value(snapshot.effective.get(Key::VersionComment)),
                SessionValue::Variable(name, scope) => sql_value(self.variable(name, scope, &snapshot.effective)?),
            };
            columns.push(system_view::column(projection.name.ok_or_else(sql_error::unsupported)?, &value));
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
        let text = system_view::text("");
        Ok((vec![
            system_view::column(b"Variable_name", &text),
            system_view::column(b"Value", &text),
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
        let tx = self.instance.engine().begin_client_transaction(
            isolation, read_only, deadline, self.client_id, explicit,
        )?;
        self.next = TransactionOverrides::default();
        Ok(tx)
    }

    fn savepoint(&mut self, command: SavepointCommand<'_>) -> error::Result<()> {
        let instance = self.instance.clone();
        let engine = instance.engine();
        match command {
            SavepointCommand::Create(name) => {
                if self.active.is_none() && !self.autocommit() {
                    self.begin()?;
                }
                if let Some(tx) = &self.active {
                    engine.savepoint_named(tx, name)?;
                }
            }
            SavepointCommand::Rollback(name) => {
                let tx = self.active.as_ref().ok_or(TxFailure::InvalidSavepoint)?;
                engine.rollback_to_named(tx, name)?;
            }
            SavepointCommand::Release(name) => {
                let tx = self.active.as_ref().ok_or(TxFailure::InvalidSavepoint)?;
                engine.release_savepoint_named(tx, name)?;
            }
        }
        Ok(())
    }

    fn transaction(&mut self, command: TransactionCommand) -> error::Result<()> {
        let engine = self.instance.engine();
        if let Some(tx) = self.active.take() {
            let result = if matches!(command, TransactionCommand::Rollback) {
                engine.abort(&tx).map_err(error::Error::from)
            } else {
                engine.commit(&tx).map(drop).map_err(error::Error::from)
            };
            if let Err(error) = result {
                let _ = engine.abort(&tx);
                return Err(error);
            }
        }
        if matches!(command, TransactionCommand::Begin) {
            self.begin()?;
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

fn sql_value(value: &Setting) -> ScalarValue {
    match value {
        Setting::Charset(None) => ScalarValue::NULL,
        Setting::Charset(Some(charset)) => system_view::text(charset.sql_name()),
        Setting::Collation(rule) => system_view::text(rule.sql_name()),
        Setting::Signed(value) => ScalarValue::bigint(*value),
        Setting::Bool(value) => ScalarValue::bigint(i64::from(*value)),
        Setting::Integer(value) => {
            i64::try_from(*value).map_or(ScalarValue::unsigned(*value), ScalarValue::bigint)
        }
        Setting::Text(value) => system_view::text(value),
        other => system_view::text(other.to_string()),
    }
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
