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

use crate::rows::{Access, RelationDependency};
use variables::instance::{Config, Input};
use variables::{Decimal, Key, Isolation as ConfigIsolation, SessionSettings, Value as Setting};
use values::{ScalarValue,ColumnarBatch,ColumnarBatchWriter};
use std::cell::RefCell;
use std::time::Instant;
use std::{io, num::NonZeroUsize, sync::Arc};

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

#[derive(Debug, Clone)]
pub enum QueryError {
    Syntax,
    InvalidParameters,
    ChangedResultType,
    ChangedRelation,
    FailedTransaction,
    TooManyParameters,
    Unsupported,
    Storage(Arc<engine::Error>),
    Catalog(Arc<native_catalog::Error>),
    Tablet(Arc<engine::TabletError>),
    InvalidRow,
    RowTooLarge,
    UnknownTable,
    UnknownColumn,
    DuplicateColumn,
    UnknownVariable,
    Configuration(Arc<io::Error>),
    ActiveTransaction,
    Output(Arc<io::Error>),
    StatementTimeout,
    TransactionTimeout,
    Cancelled,
    DivisionByZero,
    NumericOverflow,
    Evaluation(String),
    Transaction(engine::TransactionError),
    RowConflict(Option<engine::LockRelease>),
}

impl From<scalar::Error> for QueryError {
    fn from(error: scalar::Error) -> Self {
        use scalar::{Error as Eval, ExecutionInterruption};
        match error {
            Eval::Interrupted(ExecutionInterruption::TransactionTimedOut) => Self::TransactionTimeout,
            Eval::Interrupted(ExecutionInterruption::TimedOut) => Self::StatementTimeout,
            Eval::Interrupted(_) => Self::Cancelled,
            Eval::DivisionByZero => Self::DivisionByZero,
            Eval::Overflow { .. }
            | Eval::UnsignedOverflow { .. }
            | Eval::NegationOverflow
            | Eval::NumericFunctionOverflow
            | Eval::FloatingOverflow { .. }
            | Eval::SignedSubtractOverflow { .. }
            | Eval::MixedIntegerOverflow { .. } => Self::NumericOverflow,
            other => Self::Evaluation(format!("{other:?}")),
        }
    }
}

impl From<executor::ReadInterruption> for QueryError {
    fn from(error: executor::ReadInterruption) -> Self {
        scalar::Error::Interrupted(error).into()
    }
}

impl From<executor::MemoryLimit> for QueryError {
    fn from(_: executor::MemoryLimit) -> Self {
        Self::RowTooLarge
    }
}

pub enum Reply {
    Command(&'static str, Option<u64>),
    Rows,
}

fn result_writer(columns: &[crate::SelectColumn], rows: usize) -> ColumnarBatchWriter {
    ColumnarBatchWriter::with_types(
        rows,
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
                if let Some(c) = column.logical_type.max_chars() {
                    (c as usize).saturating_mul(4).saturating_add(4)
                } else if let Some(b) = column.logical_type.binary_width() {
                    (b as usize).saturating_add(4)
                } else {
                    return NonZeroUsize::MIN;
                }
            }
        };
        row_bytes = row_bytes.saturating_add(width).saturating_add(1);
    }
    NonZeroUsize::new((PAYLOAD_BUDGET / row_bytes).min(MAX_ROWS)).unwrap_or(NonZeroUsize::MIN)
}

pub(crate) type QueryRows = (Vec<crate::SelectColumn>, Vec<Vec<ScalarValue>>);

impl From<io::Error> for QueryError {
    fn from(error: io::Error) -> Self {
        Self::Output(Arc::new(error))
    }
}

impl QueryError {
    pub(crate) fn storage(error: engine::Error) -> Self {
        match error {
            engine::Error::Transaction(error) => Self::Transaction(error),
            engine::Error::Tablet(error) => Self::tablet(error),
            error => Self::Storage(Arc::new(error)),
        }
    }
    pub(crate) fn catalog(error: native_catalog::Error) -> Self {
        match error {
            native_catalog::Error::Transaction(error) => Self::Transaction(error),
            native_catalog::Error::Tablet(error) => Self::tablet(error),
            error => Self::Catalog(Arc::new(error)),
        }
    }

    pub(crate) fn tablet(error: engine::TabletError) -> Self {
        match error {
            engine::TabletError::Transaction(error) => Self::Transaction(error),
            error => Self::Tablet(Arc::new(error)),
        }
    }

    pub(crate) fn plan(error: crate::StatementError<Self>) -> Self {
        match error {
            crate::StatementError::Catalog(error) => error,
            crate::StatementError::Evaluation(error) => error.into(),
            crate::StatementError::Syntax => Self::Syntax,
            crate::StatementError::UnknownColumn => Self::UnknownColumn,
            _ => Self::Unsupported,
        }
    }

}

#[derive(Clone)]
pub struct PreparedMetadata {
    database: String,
    dependencies: Vec<RelationDependency>,
    pub parameters: Vec<Option<types::LogicalType>>,
    pub columns: Vec<crate::SelectColumn>,
}

fn parse(source: &[u8], settings: crate::CompileSettings) -> Result<crate::ParsedStatement<'_>, QueryError> {
    crate::parse_statement(
        source,
        crate::StackBounds { low: 0, high: usize::MAX },
        settings,
    ).map_err(|_| QueryError::Syntax)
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
    -> Result<ReadPlan, QueryError>
{
    crate::prepare_select(access.database, query, parameters, || Ok(Access {
        instance: access.instance,
        snapshot: access.snapshot.clone(),
        database: access.database,
        dependencies: access.dependencies,
    })).map_err(QueryError::plan)
}

fn compile_write(access: &Access<'_>, source: crate::WriteSource<'_>, parameters: bool)
    -> Result<crate::CompiledWrite<Table>, QueryError>
{
    crate::prepare_write(source, parameters, |table, _| {
        access.write_table(table).map_err(crate::StatementError::Catalog)
    }).map_err(QueryError::plan)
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
    pub fn database_exists(&self, database: &str) -> Result<bool, QueryError> {
        let snapshot = self.engine().snapshot(None).map_err(QueryError::Transaction)?;
        Catalog::new(self.engine())
            .database_exists(&snapshot, database)
            .map_err(QueryError::catalog)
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

    pub fn start(&mut self, database: Option<&str>) -> Result<(), QueryError> {
        if !self.started {
            if let Some(database) = database {
                self.select_database(database.as_bytes())?;
            }
            self.started = true;
        }
        Ok(())
    }

    fn select_database(&mut self, database: &[u8]) -> Result<(), QueryError> {
        let database = std::str::from_utf8(database).map_err(|_| QueryError::Syntax)?;
        if !self.instance.database_exists(database)? {
            return Err(QueryError::catalog(native_catalog::Error::DatabaseNotFound));
        }
        self.database = database.to_owned();
        Ok(())
    }

    fn compile_settings(&self) -> crate::CompileSettings {
        crate::CompileSettings { connection_collation: self.settings.connection_collation(), ..Default::default() }
    }

    pub fn rolls_back_to_savepoint(&self, sql: &[u8]) -> bool {
        parse(sql, self.compile_settings()).is_ok_and(|statement| {
            matches!(statement.classify::<QueryError>(),
                Ok(Statement::Session(SessionCommand::Savepoint(SavepointCommand::Rollback(_)))))
        })
    }

    pub fn describe_prepared(&self, source: &[u8]) -> Result<PreparedMetadata, QueryError> {
        let parsed = parse(source, self.compile_settings())?;
        let count = usize::from(parsed.parameter_count().map_err(|error| match error {
            crate::PrepareError::Unsupported => QueryError::Unsupported,
            crate::PrepareError::TooManyParameters => QueryError::TooManyParameters,
        })?);
        let statement = parsed.classify::<QueryError>().map_err(QueryError::plan)?;
        let dependencies = RefCell::new(Vec::new());
        let (parameters, columns) = match statement {
            Statement::Session(SessionCommand::ReadVariables { projections, has_row }) if count == 0 => {
                let (columns, _) = self.read_variables(projections, has_row.ok_or(QueryError::Unsupported)?)?;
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
            _ => return Err(QueryError::Unsupported),
        };
        Ok(PreparedMetadata {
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
    ) -> Result<Access<'s>, QueryError> {
        let snapshot = self.instance.engine().snapshot(self.active.as_ref())
            .map_err(QueryError::Transaction)?;
        Ok(Access { instance: &self.instance, snapshot, database, dependencies })
    }

    pub fn query(
        &mut self,
        query: &[u8],
        prepared: Option<(&PreparedMetadata, &[ScalarValue])>,
        failed_transaction: bool,
        mut emit: impl FnMut(
            &[crate::SelectColumn],
            ColumnarBatch,
        ) -> Result<(), QueryError>,
    ) -> Result<Reply, QueryError> {
        let settings = self.compile_settings();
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
            let count = parsed.parameter_count().map_err(|_| QueryError::InvalidParameters)?;
            if usize::from(count) != values.len() {
                return Err(QueryError::InvalidParameters);
            }
        }
        let statement = parsed.classify::<QueryError>().map_err(QueryError::plan)?;
        if failed_transaction && !matches!(statement,
            Statement::Transaction(TransactionCommand::Commit | TransactionCommand::Rollback)
            | Statement::Session(SessionCommand::Savepoint(SavepointCommand::Rollback(_))))
        {
            return Err(QueryError::FailedTransaction);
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
                ).ok_or(QueryError::Unsupported)?;
                self.settings.set_names(rule);
                Ok(Reply::Command("SET", None))
            }
            Statement::Session(SessionCommand::SetVariable(Some(variable))) => {
                self.set_session(variable).map(|()| Reply::Command("SET", None))
            }
            Statement::Session(SessionCommand::SetGlobalVariables(variables)) => {
                let changes = variables.into_iter().map(|variable| {
                    let key = Key::named(variable.name).ok_or(QueryError::UnknownVariable)?;
                    Ok((key, setting_input(variable.value)?))
                }).collect::<Result<Vec<_>, QueryError>>()?;
                self.update_global(&changes).map(|()| Reply::Command("SET", None))
            }
            Statement::Session(SessionCommand::ReadVariables { projections, has_row }) => {
                let rows = self.read_variables(projections, has_row.ok_or(QueryError::Unsupported)?)?;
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
            _ => Err(QueryError::Unsupported),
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
            ColumnarBatch,
        ) -> Result<(), QueryError>,
    ) -> Result<Reply, QueryError> {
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
        emit: &mut impl FnMut(&[crate::SelectColumn], ColumnarBatch) -> Result<(), QueryError>,
        compile: impl FnOnce(&Access<'_>, &mut PointReads) -> Result<ReadExecution, QueryError>,
    ) -> Result<Reply, QueryError> {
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
                Default::default(),
                |mut batches| {
                    let limit = output_batch_size(plan);
                    while let Some(batch) = batches.next_columns(limit)? {
                        emit(columns, batch)?;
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
                .map_err(|_| QueryError::InvalidRow)?,
        )?;
        Ok(Reply::Rows)
    }

    fn with_read_access<T>(
        &mut self,
        database: &[u8],
        operation: impl FnOnce(&Access<'_>, &mut PointReads) -> Result<T, QueryError>,
    ) -> Result<T, QueryError> {
        let temporary = self.active.is_none()
            && self.autocommit()
            && (self.next.isolation.is_some() || self.next.read_only.is_some());
        if self.active.is_none() && (!self.autocommit() || temporary) {
            self.begin()?;
        }
        let result = (|| {
            let access = Access {
                instance: &self.instance,
                snapshot: self.instance.engine().snapshot(self.active.as_ref())
                    .map_err(QueryError::Transaction)?,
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

    fn update_global(&self, changes: &[(Key, Option<Input>)]) -> Result<(), QueryError> {
        self.config.update(changes).map_err(|error| QueryError::Configuration(Arc::new(error)))
    }

    fn set_session(&mut self, variable: VariableAssignment<'_>) -> Result<(), QueryError> {
        let key = Key::named(variable.name).filter(|key| key.session()).ok_or(QueryError::UnknownVariable)?;
        key.require_writable(true).map_err(|error| QueryError::Configuration(Arc::new(error)))?;
        let value = match setting_input(variable.value)? {
            Some(input) => input.parse(key).map_err(|error| QueryError::Configuration(Arc::new(error)))?,
            None => self.config.snapshot().effective.get(key).clone(),
        };
        self.set_session_value(key, value)
    }

    fn set_session_value(&mut self, key: Key, value: Setting) -> Result<(), QueryError> {
        if key == Key::AUTOCOMMIT && value == Setting::Bool(true) && !self.autocommit() {
            self.transaction(TransactionCommand::Commit)?;
        }
        if let (Key::TRANSACTION_ISOLATION, Setting::Isolation(isolation)) = (key, &value) {
            if let Some(tx) = self.active.as_mut() {
                self.instance.engine().update_idle_isolation(tx, transaction_isolation(*isolation))
                    .map_err(QueryError::Transaction)?;
            }
        }
        self.settings.set(key, value);
        Ok(())
    }

    fn autocommit(&self) -> bool {
        self.settings.boolean(Key::AUTOCOMMIT)
    }

    fn isolation(&self) -> Isolation {
        transaction_isolation(self.settings.isolation())
    }

    fn read_only(&self) -> bool {
        self.settings.boolean(Key::TRANSACTION_READ_ONLY)
    }

    fn emit_rows(
        &self,
        (columns, rows): QueryRows,
        emit: &mut impl FnMut(&[crate::SelectColumn], ColumnarBatch) -> Result<(), QueryError>,
    ) -> Result<Reply, QueryError> {
        let mut batch = result_writer(&columns, rows.len());
        for (row_index, row) in rows.into_iter().enumerate() {
            if row.len() != columns.len() {
                return Err(QueryError::InvalidRow);
            }
            for (slot, value) in row.into_iter().enumerate() {
                batch
                    .column(slot)
                    .and_then(|column| column.set(row_index, value))
                    .map_err(|_| QueryError::InvalidRow)?;
            }
        }
        emit(
            &columns,
            batch.finish().map_err(|_| QueryError::InvalidRow)?,
        )?;
        Ok(Reply::Rows)
    }

    fn read_variables(&self, projections: Vec<VariableProjection<'_>>, has_row: bool)
        -> Result<QueryRows, QueryError>
    {
        let snapshot = self.config.snapshot();
        let mut columns = Vec::with_capacity(projections.len());
        let mut row = Vec::with_capacity(projections.len());
        for projection in projections {
            let value = match projection.value.ok_or(QueryError::Unsupported)? {
                SessionValue::Version => sql_value(snapshot.effective.get(Key::VERSION)),
                SessionValue::VersionComment => sql_value(snapshot.effective.get(Key::VERSION_COMMENT)),
                SessionValue::GlobalVariable(name) => {
                    sql_value(snapshot.effective.get(Key::named(name).filter(|key| key.global()).ok_or(QueryError::UnknownVariable)?))
                }
                SessionValue::Variable(name, scope) => {
                    let key = Key::named(name).ok_or(QueryError::UnknownVariable)?;
                    match self.settings.get(key) {
                        Some(value) => sql_value(value),
                        None if scope == VariableScope::Session => return Err(QueryError::UnknownVariable),
                        None => sql_value(snapshot.effective.get(key)),
                    }
                },
            };
            columns.push(system_view::column(projection.name.ok_or(QueryError::Unsupported)?, &value));
            row.push(value);
        }
        Ok((columns, if has_row { vec![row] } else { Vec::new() }))
    }

    fn show_variables(&self, scope: VariableScope, like: Option<(&[u8], &[u8])>)
        -> Result<QueryRows, QueryError>
    {
        let snapshot = self.config.snapshot();
        let mut rows = Vec::new();
        for key in Key::all().filter(|key| scope != VariableScope::Global || key.global()) {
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

    fn set_transaction(&mut self, settings: TransactionSetting) -> Result<(), QueryError> {
        let read_only = match settings.access {
            TransactionAccess::Default => None,
            TransactionAccess::ReadOnly => Some(true),
            TransactionAccess::ReadWrite => Some(false),
        };
        let isolation = match settings.isolation {
            TransactionIsolation::Default => None,
            TransactionIsolation::ReadCommitted => Some(Isolation::ReadCommitted),
            TransactionIsolation::RepeatableRead => Some(Isolation::RepeatableRead),
            _ => return Err(QueryError::Unsupported),
        };
        match settings.scope {
            VariableScope::Session => {
                if let Some(isolation) = isolation {
                    self.set_session_value(Key::TRANSACTION_ISOLATION, Setting::Isolation(config_isolation(isolation)))?;
                }
                if let Some(read_only) = read_only {
                    self.settings.set(Key::TRANSACTION_READ_ONLY, Setting::Bool(read_only));
                }
            }
            VariableScope::Default if self.active.is_none() => {
                self.next.isolation = isolation.or(self.next.isolation);
                self.next.read_only = read_only.or(self.next.read_only);
            }
            VariableScope::Default => return Err(QueryError::ActiveTransaction),
            VariableScope::Global => {
                let mut changes = Vec::new();
                if let Some(isolation) = isolation {
                    changes.push((Key::TRANSACTION_ISOLATION, Some(Input::Text(config_isolation(isolation).name().to_owned()))));
                }
                if let Some(read_only) = read_only {
                    changes.push((Key::TRANSACTION_READ_ONLY, Some(Input::Text(read_only.to_string()))));
                }
                self.update_global(&changes)?;
            }
        }
        Ok(())
    }

    fn begin(&mut self) -> Result<(), QueryError> {
        self.active = Some(self.begin_transaction(true)?);
        Ok(())
    }

    fn begin_transaction(&mut self, explicit: bool) -> Result<Transaction, QueryError> {
        let isolation = self.next.isolation.unwrap_or(self.isolation());
        let read_only = self.next.read_only.unwrap_or(self.read_only());
        let deadline = self.timeout(b"ob_trx_timeout").and_then(|timeout| Instant::now().checked_add(timeout));
        let tx = self.instance.engine().begin_client_transaction(
            isolation, read_only, deadline, self.client_id, explicit,
        ).map_err(QueryError::Transaction)?;
        self.next = TransactionOverrides::default();
        Ok(tx)
    }

    fn savepoint(&mut self, command: SavepointCommand<'_>) -> Result<(), QueryError> {
        let instance = self.instance.clone();
        let engine = instance.engine();
        let result = match command {
            SavepointCommand::Create(name) => {
                if self.active.is_none() && !self.autocommit() {
                    self.begin()?;
                }
                match self.active.as_ref() {
                    Some(tx) => engine.savepoint_named(tx, name),
                    None => Ok(()),
                }
            }
            SavepointCommand::Rollback(name) => self
                .active
                .as_ref()
                .ok_or(engine::TransactionError::InvalidSavepoint)
                .and_then(|tx| engine.rollback_to_named(tx, name)),
            SavepointCommand::Release(name) => self
                .active
                .as_ref()
                .ok_or(engine::TransactionError::InvalidSavepoint)
                .and_then(|tx| engine.release_savepoint_named(tx, name)),
        };
        result.map_err(QueryError::Transaction)
    }

    fn transaction(&mut self, command: TransactionCommand) -> Result<(), QueryError> {
        let engine = self.instance.engine();
        if let Some(tx) = self.active.take() {
            let result = if matches!(command, TransactionCommand::Rollback) {
                engine.abort(&tx).map_err(QueryError::Transaction)
            } else {
                engine.commit(&tx).map(drop).map_err(QueryError::storage)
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

fn setting_input(value: VariableValue<'_>) -> Result<Option<Input>, QueryError> {
    let text = match value {
        VariableValue::Default => return Ok(None),
        VariableValue::Null => return Ok(Some(Input::Null)),
        VariableValue::Integer(value) => value.to_string(),
        VariableValue::Text(value) => std::str::from_utf8(value)
            .map_err(|_| QueryError::Unsupported)?.to_owned(),
        VariableValue::Decimal { text, negative } => {
            let text = std::str::from_utf8(text).map_err(|_| QueryError::Unsupported)?;
            if negative { format!("-{text}") } else { text.to_owned() }
        }
        VariableValue::Invalid => return Err(QueryError::Unsupported),
    };
    Ok(Some(Input::Text(text)))
}

fn sql_value(value: &Setting) -> ScalarValue {
    match value {
        Setting::Null => ScalarValue::NULL,
        Setting::Charset(charset) => {
            ScalarValue::bigint(i64::from(charset.default_collation().catalog_id()))
        }
        Setting::Collation(rule) => ScalarValue::bigint(i64::from(rule.catalog_id())),
        Setting::Signed(value) => ScalarValue::bigint(*value),
        Setting::Decimal(value) => ScalarValue::decimal(
            Decimal::from_sql_text(value.as_bytes()).expect("validated variable decimal"),
        )
        .expect("validated variable decimal"),
        Setting::Bool(value) => ScalarValue::bigint(i64::from(*value)),
        Setting::Integer(value) | Setting::DurationMicros(value) => {
            i64::try_from(*value).map_or(ScalarValue::unsigned(*value), ScalarValue::bigint)
        }
        Setting::Text(value) => system_view::text(value.as_bytes()),
        other => system_view::text(other.to_string()),
    }
}

fn matches_pattern(name: &[u8], pattern: &[u8], escape: &[u8]) -> Result<bool, QueryError> {
    let escape = match escape {
        [] => None,
        [byte] => Some(*byte),
        _ => return Err(QueryError::Unsupported),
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
