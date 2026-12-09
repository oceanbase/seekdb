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

use crate::rows::{table_name, Access, Table, Writer};
use variables::instance::{Config, Input};
use variables::{Decimal, Key, Isolation as ConfigIsolation, SessionSettings, Value as Setting};
use executor::ScanReader;
use mysql_wire::prepared::Parameter;
use row_data::Value;
use std::net::TcpStream;
use std::time::{Duration, Instant};
use std::{io, num::NonZeroUsize, sync::Arc};

use engine_runtime::Instance;
use sql_engine::{
    DdlStatement, SavepointCommand, SessionCommand, Statement, StatementAttempt,
    TransactionAccess, TransactionCommand, TransactionIsolation, TransactionSetting,
    SessionValue, VariableAssignment, VariableProjection, VariableScope, VariableValue,
};
use transaction::{Isolation, Transaction};

use crate::{connection::send_error, settings_view};

const SERVER_STATUS_IN_TRANS: u16 = 1;
pub(crate) const SERVER_STATUS_AUTOCOMMIT: u16 = 2;

#[derive(Debug, Clone)]
pub(crate) enum QueryError {
    Syntax,
    UnknownStatement,
    MalformedExecute,
    TooManyStatements,
    PacketTooLarge,
    Unsupported,
    Storage(Arc<engine_runtime::Error>),
    Tablet(Arc<tablet_storage::Error>),
    InvalidRow,
    RowTooLarge,
    UnknownTable,
    UnknownVariable,
    Configuration(Arc<io::Error>),
    ActiveTransaction,
    Output(Arc<io::Error>),
    Evaluation(scalar::Error),
    Transaction(transaction::Error),
}

impl From<scalar::Error> for QueryError {
    fn from(error: scalar::Error) -> Self {
        Self::Evaluation(error)
    }
}

impl From<executor::ReadInterruption> for QueryError {
    fn from(error: executor::ReadInterruption) -> Self {
        Self::Evaluation(scalar::Error::Interrupted(error))
    }
}

impl From<executor::MemoryLimit> for QueryError {
    fn from(_: executor::MemoryLimit) -> Self {
        Self::RowTooLarge
    }
}

pub(crate) enum Reply {
    Ok(u64),
    Rows,
}

pub(crate) type SettingsResult = (Vec<sql_engine::SelectColumn>, Vec<Vec<Value>>);

impl From<io::Error> for QueryError {
    fn from(error: io::Error) -> Self {
        Self::Output(Arc::new(error))
    }
}

impl QueryError {
    pub(crate) fn storage(error: engine_runtime::Error) -> Self {
        match error {
            engine_runtime::Error::Transaction(error) => Self::Transaction(error),
            engine_runtime::Error::Tablet(error) => Self::tablet(error),
            error => Self::Storage(Arc::new(error)),
        }
    }
    pub(crate) fn tablet(error: tablet_storage::Error) -> Self {
        match error {
            tablet_storage::Error::Transaction(error) => Self::Transaction(error),
            error => Self::Tablet(Arc::new(error)),
        }
    }

    pub(crate) fn plan(error: sql_engine::StatementError<Self>) -> Self {
        match error {
            sql_engine::StatementError::Catalog(error) => error,
            sql_engine::StatementError::Evaluation(error) => Self::Evaluation(error),
            sql_engine::StatementError::Syntax => Self::Syntax,
            _ => Self::Unsupported,
        }
    }

    pub(crate) fn send(self, stream: &mut TcpStream, sequence: u8) -> io::Result<()> {
        let (code, state, message) = match self {
            Self::UnknownStatement => (1243, b"HY000", "Unknown prepared statement handler"),
            Self::MalformedExecute => (1210, b"HY000", "Incorrect arguments to prepared statement"),
            Self::TooManyStatements => (1461, b"42000", "Too many prepared statements"),
            Self::PacketTooLarge => (1153, b"08S01", "Prepared statement data exceeds the packet limit"),
            Self::Syntax => (1064, b"42000", "Invalid SQL"),
            Self::Unsupported => (1235, b"42000", "SQL statement is not supported"),
            Self::Storage(error) if matches!(*error, engine_runtime::Error::IndexExists) => {
                (1061, b"42000", "Duplicate key name")
            }
            Self::Storage(error) if matches!(*error, engine_runtime::Error::IndexNotFound) => {
                (1091, b"42000", "Index does not exist")
            }
            Self::Storage(error) if matches!(*error, engine_runtime::Error::TableExists) => {
                (1050, b"42S01", "Table already exists")
            }
            Self::Storage(error) if matches!(*error, engine_runtime::Error::TableNotFound) => {
                (1051, b"42S02", "Unknown table")
            }
            Self::Storage(error) if matches!(*error, engine_runtime::Error::DatabaseExists) => {
                (1007, b"HY000", "Database already exists")
            }
            Self::Storage(error) if matches!(*error, engine_runtime::Error::DatabaseNotFound) => {
                (1049, b"42000", "Unknown database")
            }
            Self::ActiveTransaction => (
                1568,
                b"25001",
                "Transaction characteristics cannot be changed while a transaction is in progress",
            ),
            Self::UnknownVariable => (1193, b"HY000", "Unknown system variable"),
            Self::Configuration(error) => {
                let code = if error.kind() == io::ErrorKind::InvalidInput { 1231 } else { 1105 };
                return send_error(stream, sequence, code, b"HY000", error.to_string().as_bytes());
            }
            Self::UnknownTable => (1146, b"42S02", "Unknown table"),
            Self::RowTooLarge => (1118, b"42000", "Row exceeds the storage size limit"),
            Self::InvalidRow => (1366, b"HY000", "Invalid row value"),
            Self::Transaction(transaction::Error::InvalidSavepoint) => {
                (1305, b"42000", "SAVEPOINT does not exist")
            }
            Self::Transaction(transaction::Error::ReadOnly) => (
                1792,
                b"25006",
                "Cannot execute statement in a READ ONLY transaction",
            ),
            Self::Transaction(transaction::Error::DuplicateKey { .. }) => {
                (1062, b"23000", "Duplicate key")
            }
            Self::Transaction(transaction::Error::Conflict) => {
                (1205, b"HY000", "Row lock conflict")
            }
            Self::Transaction(transaction::Error::StaleSchema) => {
                (1412, b"HY000", "Table definition has changed")
            }
            Self::Transaction(transaction::Error::StaleWrite) => (
                1213,
                b"40001",
                "Concurrent update invalidated the transaction snapshot",
            ),
            Self::Transaction(transaction::Error::Deadlock) => (1213, b"40001", "Deadlock"),
            Self::Output(error) => return Err(io::Error::new(error.kind(), error)),
            error => {
                return send_error(
                    stream,
                    sequence,
                    1105,
                    b"HY000",
                    format!("{error:?}").as_bytes(),
                )
            }
        };
        send_error(stream, sequence, code, state, message.as_bytes())
    }
}

pub(crate) struct PreparedMetadata {
    pub parameters: Vec<Option<sql_types::SqlType>>,
    pub columns: Vec<sql_engine::SelectColumn>,
}

fn parse(source: &[u8]) -> Result<sql_engine::ParsedStatement<'_>, QueryError> {
    sql_engine::parse_statement(
        source,
        sql_engine::StackBounds { low: 0, high: usize::MAX },
        Default::default(),
    ).map_err(|_| QueryError::Syntax)
}

fn compile_read(access: &Access<'_>, query: sql_engine::QuerySource<'_>, parameters: bool)
    -> Result<sql_engine::CompiledQuery<Table, transaction::TabletId>, QueryError>
{
    sql_engine::prepare_select(access.database, query, parameters, || Ok(Access {
        instance: access.instance,
        snapshot: access.snapshot.clone(),
        database: access.database,
    })).map_err(QueryError::plan)
}

fn compile_write(access: &Access<'_>, source: sql_engine::WriteSource<'_>, parameters: bool)
    -> Result<sql_engine::CompiledWrite<Table>, QueryError>
{
    sql_engine::prepare_write(source, parameters, |table, _| {
        access.write_table(table).map_err(sql_engine::StatementError::Catalog)
    }).map_err(QueryError::plan)
}

fn bind_parameters(
    parameters: Option<&[Parameter<'_>]>,
    types: impl FnOnce(usize) -> Vec<Option<sql_types::SqlType>>,
) -> Result<Vec<Value>, QueryError> {
    let Some(parameters) = parameters else { return Ok(Vec::new()) };
    parameters.iter().copied().zip(types(parameters.len()))
        .map(|(value, ty)| parameter_value(value, ty)).collect()
}

fn parameter_value(value: Parameter<'_>, expected: Option<sql_types::SqlType>) -> Result<Value, QueryError> {
    use sql_types::{CollationCoercibility, SqlType, TextCollation, TextType};

    Ok(match value {
        Parameter::Null => Value::Null,
        Parameter::Signed(value) => Value::Signed(value),
        Parameter::Unsigned(value) => Value::Unsigned(value),
        Parameter::Float(value) => Value::Float32(value),
        Parameter::Double(value) => Value::Float64(value),
        Parameter::Decimal(value) => Value::Decimal(
            scalar::Decimal::from_sql_text(value).map_err(|_| QueryError::MalformedExecute)?.into(),
        ),
        Parameter::Bytes(bytes, binary) => {
            let text = match expected {
                Some(SqlType::Varchar(ty) | SqlType::Char(ty)) => Some(ty.text),
                Some(SqlType::Text(ty)) => Some(ty.text),
                Some(SqlType::Varbinary(_) | SqlType::Binary(_) | SqlType::Blob(_)) => None,
                _ if !binary => Some(TextType::utf8mb4(TextCollation::Utf8mb4Bin, CollationCoercibility::Coercible)),
                _ => None,
            };
            match text {
                Some(text) => Value::Text(bytes.into(), text),
                None => Value::Binary(bytes.into()),
            }
        }
    })
}

pub(crate) struct Session<'a> {
    instance: &'a Instance,
    database: String,
    config: &'a Config,
    active: Option<Transaction>,
    settings: SessionSettings,
    next: TransactionOverrides,
}

#[derive(Clone, Copy, Default)]
struct TransactionOverrides {
    isolation: Option<Isolation>,
    read_only: Option<bool>,
}

impl<'a> Session<'a> {
    pub(crate) fn new(instance: &'a Instance, config: &'a Config) -> Self {
        let snapshot = config.snapshot();
        Self {
            instance,
            database: engine_runtime::DEFAULT_DATABASE.to_owned(),
            config,
            active: None,
            settings: SessionSettings::inherit(Arc::clone(&snapshot.effective)),
            next: TransactionOverrides::default(),
        }
    }

    pub(crate) fn status(&self) -> u16 {
        u16::from(self.autocommit()) * SERVER_STATUS_AUTOCOMMIT
            | u16::from(self.active.is_some()) * SERVER_STATUS_IN_TRANS
    }

    pub(crate) fn select_database(&mut self, database: &[u8]) -> Result<(), QueryError> {
        let database = std::str::from_utf8(database).map_err(|_| QueryError::Syntax)?;
        let snapshot = self
            .instance
            .engine()
            .snapshot(None)
            .map_err(QueryError::Transaction)?;
        if !self
            .instance
            .database_exists(&snapshot, database)
            .map_err(QueryError::storage)?
        {
            return Err(QueryError::storage(engine_runtime::Error::DatabaseNotFound));
        }
        self.database = database.to_owned();
        Ok(())
    }

    pub(crate) fn database(&self) -> &str {
        &self.database
    }

    pub(crate) fn describe_prepared(&self, source: &[u8]) -> Result<PreparedMetadata, QueryError> {
        let parsed = parse(source)?;
        let count = usize::from(parsed.parameter_count().map_err(|error| match error {
            sql_engine::PrepareError::Unsupported => QueryError::Unsupported,
            sql_engine::PrepareError::TooManyParameters => QueryError::TooManyStatements,
        })?);
        let statement = parsed.classify::<QueryError>().map_err(QueryError::plan)?;
        let (parameters, columns) = match statement {
            Statement::Transaction(_) => (Vec::new(), Vec::new()),
            Statement::Select { query, explain: None } => {
                let access = self.read_access(self.database.as_bytes())?;
                let plan = compile_read(&access, query, true)?;
                (plan.parameter_types(count), plan.columns().to_vec())
            }
            Statement::Write(write) => {
                let access = self.read_access(self.database.as_bytes())?;
                (compile_write(&access, write, true)?.parameter_types(count), Vec::new())
            }
            _ => return Err(QueryError::Unsupported),
        };
        Ok(PreparedMetadata { parameters, columns })
    }

    fn read_access<'s>(&self, database: &'s [u8]) -> Result<Access<'s>, QueryError>
    where
        'a: 's,
    {
        let snapshot = self.instance.engine().snapshot(self.active.as_ref())
            .map_err(QueryError::Transaction)?;
        Ok(Access { instance: self.instance, snapshot, database })
    }

    pub(crate) fn query(
        &mut self,
        query: &[u8],
        prepared: Option<(&str, &[Parameter<'_>])>,
        mut emit: impl FnMut(
            u16,
            &[sql_engine::SelectColumn],
            Vec<Vec<Value>>,
        ) -> Result<(), QueryError>,
    ) -> Result<Reply, QueryError> {
        let parsed = parse(query)?;
        let current_database;
        let (database, parameters) = match prepared {
            Some((database, parameters)) => (database, Some(parameters)),
            None => {
                current_database = self.database.clone();
                (current_database.as_str(), None)
            }
        };
        match parsed.classify::<QueryError>().map_err(QueryError::plan)? {
            Statement::Transaction(command) => self.transaction(command).map(|()| Reply::Ok(0)),
            Statement::Session(SessionCommand::UseDatabase(database)) => {
                self.select_database(database).map(|()| Reply::Ok(0))
            }
            Statement::Session(SessionCommand::SetNames { charset, collation })
                if charset.eq_ignore_ascii_case(b"utf8mb4")
                    && collation
                        .is_none_or(|name| name.eq_ignore_ascii_case(b"utf8mb4_bin")) =>
            {
                Ok(Reply::Ok(0))
            }
            Statement::Session(SessionCommand::SetVariable(Some(variable))) => {
                self.set_session(variable).map(|()| Reply::Ok(0))
            }
            Statement::Session(SessionCommand::SetGlobalVariables(variables)) => {
                let changes = variables.into_iter().map(|variable| {
                    let key = Key::named(variable.name).ok_or(QueryError::UnknownVariable)?;
                    Ok((key, setting_input(variable.value)?))
                }).collect::<Result<Vec<_>, QueryError>>()?;
                self.update_global(&changes).map(|()| Reply::Ok(0))
            }
            Statement::Session(SessionCommand::ReadVariables { projections, has_row }) => {
                let rows = self.read_variables(projections, has_row.ok_or(QueryError::Unsupported)?)?;
                self.emit_settings(rows, &mut emit)
            }
            Statement::Session(SessionCommand::ShowVariables { scope, like }) => {
                let rows = self.show_variables(scope, like)?;
                self.emit_settings(rows, &mut emit)
            }
            Statement::Session(SessionCommand::SetTransaction(settings)) => {
                self.set_transaction(settings).map(|()| Reply::Ok(0))
            }
            Statement::Session(SessionCommand::Savepoint(point)) => {
                self.savepoint(point).map(|()| Reply::Ok(0))
            }
            Statement::Ddl { command, source } => {
                self.ddl(command, source).map(|()| Reply::Ok(0))
            }
            Statement::Select {
                query,
                explain: None,
            } => self.read(database.as_bytes(), query, parameters, &mut emit),
            Statement::Write(write) => self.write(database.as_bytes(), write, parameters),
            _ => Err(QueryError::Unsupported),
        }
    }

    fn read(
        &mut self,
        database: &[u8],
        query: sql_engine::QuerySource<'_>,
        parameters: Option<&[Parameter<'_>]>,
        emit: &mut impl FnMut(
            u16,
            &[sql_engine::SelectColumn],
            Vec<Vec<Value>>,
        ) -> Result<(), QueryError>,
    ) -> Result<Reply, QueryError> {
        if parameters.is_none() && query.single_table().is_some_and(settings_view::matches) {
            let rows = settings_view::select(database, query, &self.config.snapshot())?;
            return self.emit_settings(rows, emit);
        }
        let temporary = self.active.is_none()
            && self.autocommit()
            && (self.next.isolation.is_some() || self.next.read_only.is_some());
        if self.active.is_none() && (!self.autocommit() || temporary) {
            self.begin()?;
        }
        let status = if temporary {
            self.status() & !SERVER_STATUS_IN_TRANS
        } else {
            self.status()
        };
        let result = (|| {
            let access = self.read_access(database)?;
            let plan = compile_read(&access, query, parameters.is_some())?;
            // A single row can contain a large LOB. Let socket backpressure
            // suspend the scan before the executor materializes the next row.
            let columns = plan.columns();
            let parameters = bind_parameters(parameters, |count| plan.parameter_types(count))?;
            plan.execute(&parameters, &access, Default::default(), Default::default(), |mut batches| {
                while let Some(batch) = batches.next_batch(NonZeroUsize::MIN)? {
                    emit(status, columns, batch)?;
                }
                Ok(())
            })?;
            Ok(columns.to_vec())
        })();
        let columns = if temporary {
            let command = if result.is_ok() {
                TransactionCommand::Commit
            } else {
                TransactionCommand::Rollback
            };
            let finish = self.transaction(command);
            result.and_then(|columns| finish.map(|()| columns))?
        } else {
            result?
        };
        emit(status, &columns, Vec::new())?;
        Ok(Reply::Rows)
    }

    fn write(&mut self, database: &[u8], write: sql_engine::WriteSource<'_>,
        parameters: Option<&[Parameter<'_>]>) -> Result<Reply, QueryError> {
        self.with_statement(database, |access, writer| {
            let plan = compile_write(access, write, parameters.is_some())?;
            if writer.tx.is_read_only() {
                return Err(QueryError::Transaction(transaction::Error::ReadOnly));
            }
            let storage = access.prepare(&plan.table)?;
            let parameters = bind_parameters(parameters, |count| plan.parameter_types(count))?;
            let (_, changed) = plan.execute(writer, &storage, &parameters, Default::default(), Default::default())?;
            Ok(Reply::Ok(changed))
        })
    }

    fn with_statement<T>(
        &mut self,
        database: &[u8],
        mut operation: impl FnMut(&mut Access<'_>, &mut Writer<'_>) -> Result<T, QueryError>,
    ) -> Result<T, QueryError> {
        let instance = self.instance;
        let engine = instance.engine();
        let host = Host {
            instance,
            isolation: self.isolation(),
            read_only: self.read_only(),
            next: std::cell::Cell::new(self.next),
        };
        let mut run = |(tx, statement): &mut (&Transaction, transaction::Statement)| {
            let snapshot = engine
                .statement_snapshot(statement)
                .map_err(QueryError::Transaction)?;
            operation(
                &mut Access {
                    instance,
                    snapshot,
                    database,
                },
                &mut Writer {
                    instance,
                    tx,
                    statement,
                },
            )
        };
        let autocommit = self.autocommit();
        let result = if autocommit && self.active.is_none() {
            let retry_until = Instant::now() + Duration::from_secs(1);
            let mut delay = Duration::from_micros(50);
            loop {
                if Instant::now() >= retry_until {
                    break sql_engine::run_statement(&host, &mut self.active, true, &mut run);
                }
                match sql_engine::run_retryable_statement(&host, &mut self.active, true, &mut run) {
                    Ok(StatementAttempt::Complete(value)) => break Ok(value),
                    Ok(StatementAttempt::Retry) => {
                        host.next.set(self.next);
                        std::thread::sleep(delay);
                        delay = (delay * 2).min(Duration::from_millis(2));
                    }
                    Err(error) => break Err(error),
                }
            }
        } else {
            sql_engine::run_statement(&host, &mut self.active, autocommit, run)
        };
        self.next = host.next.get();
        result
    }

    fn ddl(&mut self, command: DdlStatement<'_>, source: &[u8]) -> Result<(), QueryError> {
        match command {
            DdlStatement::CreateDatabase {
                name,
                if_not_exists,
            } => {
                let database = std::str::from_utf8(name).map_err(|_| QueryError::Syntax)?;
                self.begin_ddl()?;
                match self.instance.create_database(database) {
                    Ok(()) => Ok(()),
                    Err(engine_runtime::Error::DatabaseExists) if if_not_exists => Ok(()),
                    Err(error) => Err(QueryError::storage(error)),
                }
            }
            DdlStatement::DropDatabase { name, if_exists } => {
                let database = std::str::from_utf8(name).map_err(|_| QueryError::Syntax)?;
                if database == engine_runtime::DEFAULT_DATABASE {
                    return Err(QueryError::Unsupported);
                }
                self.begin_ddl()?;
                match self.instance.drop_database(database) {
                    Ok(()) => Ok(()),
                    Err(engine_runtime::Error::DatabaseNotFound) if if_exists => Ok(()),
                    Err(error) => Err(QueryError::storage(error)),
                }
            }
            DdlStatement::CreateTable(table) => {
                let columns = table
                    .bind_elements_for_storage::<()>(true)
                    .map_err(|_| QueryError::Unsupported)?;
                if !columns.indexes.is_empty() {
                    return Err(QueryError::Unsupported);
                }
                Table::layout_for(columns.columns)?;
                self.begin_ddl()?;
                let name = table_name(self.database.as_bytes(), table.target)?;
                match self.instance.create_table(name, source) {
                    Ok(_) => Ok(()),
                    Err(engine_runtime::Error::TableExists) if table.if_not_exists => Ok(()),
                    Err(error) => Err(QueryError::storage(error)),
                }
            }
            DdlStatement::CreateIndex(index) => {
                self.begin_ddl()?;
                let snapshot = self
                    .instance
                    .engine()
                    .snapshot(None)
                    .map_err(QueryError::Transaction)?;
                let access = Access {
                    instance: self.instance,
                    snapshot,
                    database: self.database.as_bytes(),
                };
                let reference = sql_engine::TableReference {
                    database: index.database,
                    name: index.table,
                };
                let table = access.table(reference)?;
                let name = table_name(access.database, reference)?;
                let column = table.index_column(&index.column)?;
                match self.instance.create_index(
                    name,
                    table.revision(),
                    index.name,
                    column,
                    index.unique,
                    |primary, row| table.backfill_key(column, index.unique, primary, row),
                ) {
                    Ok(()) => Ok(()),
                    Err(engine_runtime::Error::IndexExists) if index.if_not_exists => Ok(()),
                    Err(error) => Err(QueryError::storage(error)),
                }
            }
            DdlStatement::DropIndex { table, name } => {
                self.begin_ddl()?;
                let table = table_name(self.database.as_bytes(), table)?;
                self.instance
                    .drop_index(table, name)
                    .map_err(QueryError::storage)
            }
            DdlStatement::DropTables {
                relations,
                if_exists,
            } => {
                let [table] = relations.as_slice() else {
                    return Err(QueryError::Unsupported);
                };
                self.begin_ddl()?;
                let name = table_name(self.database.as_bytes(), *table)?;
                match self.instance.drop_table(name) {
                    Ok(_) => Ok(()),
                    Err(engine_runtime::Error::TableNotFound) if if_exists => Ok(()),
                    Err(error) => Err(QueryError::storage(error)),
                }
            }
        }
    }

    fn begin_ddl(&mut self) -> Result<(), QueryError> {
        let active_read_only = self.active.as_ref().is_some_and(Transaction::is_read_only);
        self.transaction(TransactionCommand::Commit)?;
        // Catalog DDL commits separately and uses the session access mode.
        self.next.read_only = None;
        if active_read_only || self.read_only() {
            return Err(QueryError::Transaction(transaction::Error::ReadOnly));
        }
        Ok(())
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

    fn emit_settings(
        &self,
        (columns, rows): SettingsResult,
        emit: &mut impl FnMut(u16, &[sql_engine::SelectColumn], Vec<Vec<Value>>) -> Result<(), QueryError>,
    ) -> Result<Reply, QueryError> {
        emit(self.status(), &columns, rows)?;
        Ok(Reply::Rows)
    }

    fn read_variables(&self, projections: Vec<VariableProjection<'_>>, has_row: bool)
        -> Result<SettingsResult, QueryError>
    {
        let snapshot = self.config.snapshot();
        let mut columns = Vec::with_capacity(projections.len());
        let mut row = Vec::with_capacity(projections.len());
        for projection in projections {
            let value = match projection.value.ok_or(QueryError::Unsupported)? {
                SessionValue::MysqlPort => Value::Signed(i64::from(snapshot.effective.port())),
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
            columns.push(settings_view::column(projection.name.ok_or(QueryError::Unsupported)?, &value));
            row.push(value);
        }
        Ok((columns, if has_row { vec![row] } else { Vec::new() }))
    }

    fn show_variables(&self, scope: VariableScope, like: Option<(&[u8], &[u8])>)
        -> Result<SettingsResult, QueryError>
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
            rows.push(vec![settings_view::text(key.name()), settings_view::text(value.to_string())]);
        }
        let text = settings_view::text("");
        Ok((vec![
            settings_view::column(b"Variable_name", &text),
            settings_view::column(b"Value", &text),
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
        let isolation = self.next.isolation.unwrap_or(self.isolation());
        let read_only = self.next.read_only.unwrap_or(self.read_only());
        self.active = Some(
            self.instance
                .engine()
                .begin(isolation, read_only)
                .map_err(QueryError::Transaction)?,
        );
        self.next = TransactionOverrides::default();
        Ok(())
    }

    fn savepoint(&mut self, command: SavepointCommand<'_>) -> Result<(), QueryError> {
        let engine = self.instance.engine();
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
                .ok_or(transaction::Error::InvalidSavepoint)
                .and_then(|tx| engine.rollback_to_named(tx, name)),
            SavepointCommand::Release(name) => self
                .active
                .as_ref()
                .ok_or(transaction::Error::InvalidSavepoint)
                .and_then(|tx| engine.release_savepoint_named(tx, name)),
        };
        result.map_err(QueryError::Transaction)
    }

    fn transaction(&mut self, command: TransactionCommand) -> Result<(), QueryError> {
        let engine = self.instance.engine();
        if let Some(tx) = self.active.take() {
            let result = if matches!(command, TransactionCommand::Rollback) {
                engine.abort(&tx)
            } else {
                engine.commit(&tx).map(|_| ())
            };
            if let Err(error) = result {
                let _ = engine.abort(&tx);
                return Err(QueryError::Transaction(error));
            }
        }
        if matches!(command, TransactionCommand::Begin) {
            self.begin()?;
        }
        Ok(())
    }
}

impl Drop for Session<'_> {
    fn drop(&mut self) {
        if let Some(tx) = self.active.take() {
            let _ = self.instance.engine().abort(&tx);
        }
    }
}

struct Host<'a> {
    instance: &'a Instance,
    isolation: Isolation,
    read_only: bool,
    next: std::cell::Cell<TransactionOverrides>,
}

impl sql_engine::StatementHost for Host<'_> {
    type Transaction = Transaction;
    type Statement<'tx> = (&'tx Transaction, transaction::Statement);
    type Error = QueryError;

    fn begin(&self) -> Result<Transaction, QueryError> {
        let next = self.next.get();
        let tx = self
            .instance
            .engine()
            .begin(
                next.isolation.unwrap_or(self.isolation),
                next.read_only.unwrap_or(self.read_only),
            )
            .map_err(QueryError::Transaction)?;
        self.next.set(TransactionOverrides::default());
        Ok(tx)
    }

    fn begin_statement<'tx>(
        &self,
        tx: &'tx mut Transaction,
    ) -> Result<Self::Statement<'tx>, QueryError> {
        let statement = self
            .instance
            .engine()
            .begin_statement(tx)
            .map_err(QueryError::Transaction)?;
        Ok((tx, statement))
    }

    fn finish_statement(
        &self,
        (tx, statement): Self::Statement<'_>,
        succeeded: bool,
    ) -> Result<(), QueryError> {
        self.instance
            .engine()
            .end_statement(tx, &statement, !succeeded)
            .map_err(QueryError::Transaction)
    }

    fn commit(&self, tx: Transaction) -> Result<(), QueryError> {
        self.instance
            .engine()
            .commit(&tx)
            .map(|_| ())
            .map_err(QueryError::Transaction)
    }

    fn rollback(&self, tx: Transaction) -> Result<(), QueryError> {
        self.instance
            .engine()
            .abort(&tx)
            .map_err(QueryError::Transaction)
    }

    fn is_write_conflict(&self, error: &QueryError) -> bool {
        matches!(
            error,
            QueryError::Transaction(
                transaction::Error::Conflict
                    | transaction::Error::Deadlock
                    | transaction::Error::StaleSchema
                    | transaction::Error::StaleWrite
                    | transaction::Error::RollbackRequired
            )
        )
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

fn sql_value(value: &Setting) -> Value {
    match value {
        Setting::Null => Value::Null,
        Setting::Signed(value) => Value::Signed(*value),
        Setting::Decimal(value) => Value::Decimal(Arc::new(
            Decimal::from_sql_text(value.as_bytes()).expect("validated variable decimal"),
        )),
        Setting::Bool(value) => Value::Signed(i64::from(*value)),
        Setting::Integer(value) | Setting::DurationMicros(value) => {
            i64::try_from(*value).map_or(Value::Unsigned(*value), Value::Signed)
        }
        Setting::Text(value) => settings_view::text(value.as_bytes()),
        other => settings_view::text(other.to_string()),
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
