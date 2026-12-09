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
use executor::StatementReader;
use row_data::Value;
use std::net::TcpStream;
use std::time::{Duration, Instant};
use std::{io, num::NonZeroUsize, sync::Arc};

use engine_runtime::Instance;
use sql_engine::{
    DdlStatement, SavepointCommand, SessionCommand, StackBounds, Statement, StatementAttempt,
    TextStatement, TransactionAccess, TransactionCommand, TransactionIsolation, TransactionSetting,
    VariableScope, VariableValue,
};
use transaction::{Isolation, Transaction};

use crate::connection::send_error;

const SERVER_STATUS_IN_TRANS: u16 = 1;
const SERVER_STATUS_AUTOCOMMIT: u16 = 2;

#[derive(Debug, Clone)]
pub(crate) enum QueryError {
    Syntax,
    Unsupported,
    Storage(Arc<engine_runtime::Error>),
    Tablet(Arc<tablet_storage::Error>),
    InvalidRow,
    RowTooLarge,
    UnknownTable,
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

pub(crate) enum Reply {
    Ok(u64),
    Rows,
}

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

    fn plan(error: sql_engine::QueryError<Self>) -> Self {
        match error {
            sql_engine::QueryError::Catalog(error) => error,
            sql_engine::QueryError::Evaluation(error) => Self::Evaluation(error),
            sql_engine::QueryError::Syntax => Self::Syntax,
            _ => Self::Unsupported,
        }
    }

    pub(crate) fn send(self, stream: &mut TcpStream, sequence: u8) -> io::Result<()> {
        let (code, state, message) = match self {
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

pub(crate) struct Session<'a> {
    instance: &'a Instance,
    database: String,
    active: Option<Transaction>,
    autocommit: bool,
    isolation: Isolation,
    read_only: bool,
    next: TransactionOverrides,
}

#[derive(Clone, Copy, Default)]
struct TransactionOverrides {
    isolation: Option<Isolation>,
    read_only: Option<bool>,
}

impl<'a> Session<'a> {
    pub(crate) fn new(instance: &'a Instance) -> Self {
        Self {
            instance,
            database: engine_runtime::DEFAULT_DATABASE.to_owned(),
            active: None,
            autocommit: true,
            isolation: Isolation::RepeatableRead,
            read_only: false,
            next: TransactionOverrides::default(),
        }
    }

    pub(crate) fn status(&self) -> u16 {
        u16::from(self.autocommit) * SERVER_STATUS_AUTOCOMMIT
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

    pub(crate) fn query(
        &mut self,
        query: &[u8],
        mut emit: impl FnMut(
            u16,
            &[sql_engine::SelectColumn],
            Vec<Vec<Value>>,
        ) -> Result<(), QueryError>,
    ) -> Result<Reply, QueryError> {
        let parsed = sql_engine::parse_text(
            query,
            StackBounds {
                low: 0,
                high: usize::MAX,
            },
        )
        .map_err(|_| QueryError::Syntax)?;
        match parsed {
            TextStatement::Transaction(command) => self.transaction(command).map(|()| Reply::Ok(0)),
            TextStatement::Sql(statement) => {
                match statement
                    .classify::<QueryError>()
                    .map_err(QueryError::plan)?
                {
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
                    Statement::Session(SessionCommand::SetVariable(Some(variable)))
                        if variable.name.eq_ignore_ascii_case(b"autocommit") =>
                    {
                        let enabled = match variable.value {
                            VariableValue::Integer(0) => false,
                            VariableValue::Integer(1) | VariableValue::Default => true,
                            _ => return Err(QueryError::Unsupported),
                        };
                        if enabled && !self.autocommit {
                            self.transaction(TransactionCommand::Commit)?;
                        }
                        self.autocommit = enabled;
                        Ok(Reply::Ok(0))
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
                        explain: false,
                    } => self.read(query, &mut emit),
                    Statement::Write(write) => self.write(write),
                    _ => Err(QueryError::Unsupported),
                }
            }
        }
    }

    fn read(
        &mut self,
        query: sql_engine::QuerySource<'_>,
        emit: &mut impl FnMut(
            u16,
            &[sql_engine::SelectColumn],
            Vec<Vec<Value>>,
        ) -> Result<(), QueryError>,
    ) -> Result<Reply, QueryError> {
        let temporary = self.active.is_none()
            && self.autocommit
            && (self.next.isolation.is_some() || self.next.read_only.is_some());
        if self.active.is_none() && (!self.autocommit || temporary) {
            self.begin()?;
        }
        let status = if temporary {
            self.status() & !SERVER_STATUS_IN_TRANS
        } else {
            self.status()
        };
        let result = (|| {
            let snapshot = self
                .instance
                .engine()
                .snapshot(self.active.as_ref())
                .map_err(QueryError::Transaction)?;
            let mut access = Access {
                instance: self.instance,
                snapshot,
                database: self.database.as_bytes(),
            };
            let plan = sql_engine::prepare_select(access.database, query, false, || {
                Ok(Access {
                    instance: access.instance,
                    snapshot: access.snapshot.clone(),
                    database: access.database,
                })
            })
            .map_err(QueryError::plan)?;
            // A single row can contain a large LOB. Let socket backpressure
            // suspend the scan before the executor materializes the next row.
            plan.execute(&mut access, NonZeroUsize::MIN, |columns, batch| {
                emit(status, columns, batch)
            })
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

    fn write(&mut self, write: sql_engine::WriteSource<'_>) -> Result<Reply, QueryError> {
        self.with_statement(|access, writer| {
            let plan = sql_engine::prepare_write(write, false, |source, _| {
                access
                    .write_table(source)
                    .map_err(sql_engine::QueryError::Catalog)
            })
            .map_err(QueryError::plan)?;
            if writer.tx.is_read_only() {
                return Err(QueryError::Transaction(transaction::Error::ReadOnly));
            }
            let storage = access.prepare(&plan.table)?;
            let (_, changed) = plan.execute(writer, &storage, &[])?;
            Ok(Reply::Ok(changed))
        })
    }

    fn with_statement<T>(
        &mut self,
        mut operation: impl FnMut(&mut Access<'_>, &mut Writer<'_>) -> Result<T, QueryError>,
    ) -> Result<T, QueryError> {
        let instance = self.instance;
        let database = self.database.as_bytes();
        let engine = instance.engine();
        let host = Host {
            instance,
            isolation: self.isolation,
            read_only: self.read_only,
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
        let result = if self.autocommit && self.active.is_none() {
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
            sql_engine::run_statement(&host, &mut self.active, self.autocommit, run)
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
        if active_read_only || self.read_only {
            return Err(QueryError::Transaction(transaction::Error::ReadOnly));
        }
        Ok(())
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
                    if let Some(tx) = self.active.as_mut() {
                        self.instance
                            .engine()
                            .update_idle_isolation(tx, isolation)
                            .map_err(QueryError::Transaction)?;
                    }
                    self.isolation = isolation;
                }
                if let Some(read_only) = read_only {
                    self.read_only = read_only;
                }
            }
            VariableScope::Default if self.active.is_none() => {
                self.next.isolation = isolation.or(self.next.isolation);
                self.next.read_only = read_only.or(self.next.read_only);
            }
            VariableScope::Default => return Err(QueryError::ActiveTransaction),
            VariableScope::Global => return Err(QueryError::Unsupported),
        }
        Ok(())
    }

    fn begin(&mut self) -> Result<(), QueryError> {
        let isolation = self.next.isolation.unwrap_or(self.isolation);
        let read_only = self.next.read_only.unwrap_or(self.read_only);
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
                if self.active.is_none() && !self.autocommit {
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
