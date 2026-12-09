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

use crate::rows::{Access, Table, Writer, DATABASE};
use executor::StatementReader;
use row_data::Value;
use std::net::TcpStream;
use std::{io, num::NonZeroUsize, sync::Arc};

use engine_runtime::Instance;
use sql_engine::{
    DdlStatement, SessionCommand, StackBounds, Statement, TextStatement, TransactionCommand,
    VariableValue,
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
    UnknownTable,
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
    Rows(Vec<sql_engine::SelectColumn>, Vec<Vec<Value>>),
}

impl QueryError {
    pub(crate) fn storage(error: engine_runtime::Error) -> Self {
        Self::Storage(Arc::new(error))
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

    pub(crate) fn send(self, stream: &mut TcpStream) -> io::Result<()> {
        let (code, state, message) = match self {
            Self::Syntax => (1064, b"42000", "Invalid SQL"),
            Self::Unsupported => (1235, b"42000", "SQL statement is not supported"),
            Self::Storage(error) if matches!(*error, engine_runtime::Error::TableExists) => {
                (1050, b"42S01", "Table already exists")
            }
            Self::Storage(error) if matches!(*error, engine_runtime::Error::TableNotFound) => {
                (1051, b"42S02", "Unknown table")
            }
            Self::UnknownTable => (1146, b"42S02", "Unknown table"),
            Self::InvalidRow => (1366, b"HY000", "Invalid row value"),
            Self::Transaction(transaction::Error::DuplicateKey { .. }) => {
                (1062, b"23000", "Duplicate key")
            }
            Self::Transaction(transaction::Error::Conflict) => {
                (1205, b"HY000", "Row lock conflict")
            }
            Self::Transaction(transaction::Error::Deadlock) => (1213, b"40001", "Deadlock"),
            error => return send_error(stream, 1, 1105, b"HY000", format!("{error:?}").as_bytes()),
        };
        send_error(stream, 1, code, state, message.as_bytes())
    }
}

pub(crate) struct Session<'a> {
    instance: &'a Instance,
    active: Option<Transaction>,
    autocommit: bool,
}

impl<'a> Session<'a> {
    pub(crate) fn new(instance: &'a Instance) -> Self {
        Self {
            instance,
            active: None,
            autocommit: true,
        }
    }

    pub(crate) fn status(&self) -> u16 {
        u16::from(self.autocommit) * SERVER_STATUS_AUTOCOMMIT
            | u16::from(self.active.is_some()) * SERVER_STATUS_IN_TRANS
    }

    pub(crate) fn query(&mut self, query: &[u8]) -> Result<Reply, QueryError> {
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
                    Statement::Ddl { command, source } => {
                        self.ddl(command, source).map(|()| Reply::Ok(0))
                    }
                    Statement::Select {
                        query,
                        explain: false,
                    } => self.read(query),
                    Statement::Write(write) => self.write(write),
                    _ => Err(QueryError::Unsupported),
                }
            }
        }
    }

    fn read(&mut self, query: sql_engine::QuerySource<'_>) -> Result<Reply, QueryError> {
        self.with_statement(|access, _| {
            let plan = sql_engine::prepare_select(DATABASE, query, false, || {
                Ok(Access {
                    instance: access.instance,
                    snapshot: access.snapshot.clone(),
                })
            })
            .map_err(QueryError::plan)?;
            let mut rows = Vec::new();
            let mut bytes = 0_usize;
            let columns = plan.execute(access, NonZeroUsize::new(64).unwrap(), |_, batch| {
                for row in &batch {
                    bytes = bytes
                        .saturating_add(row.len().saturating_mul(std::mem::size_of::<Value>()));
                    for value in row {
                        match value {
                            Value::Text(value, _) | Value::Binary(value) => {
                                bytes = bytes.saturating_add(value.len());
                            }
                            Value::Null | Value::Signed(_) | Value::Unsigned(_) => {}
                            _ => return Err(QueryError::Unsupported),
                        }
                    }
                }
                if bytes > 32 * 1024 * 1024 {
                    return Err(QueryError::Unsupported);
                }
                rows.extend(batch);
                Ok(())
            })?;
            Ok(Reply::Rows(columns, rows))
        })
    }

    fn write(&mut self, write: sql_engine::WriteSource<'_>) -> Result<Reply, QueryError> {
        self.with_statement(|access, writer| {
            let plan = sql_engine::prepare_write(write, false, |source, _| {
                access
                    .write_table(source)
                    .map_err(sql_engine::QueryError::Catalog)
            })
            .map_err(QueryError::plan)?;
            let storage = access.prepare(&plan.table)?;
            let (_, changed) = plan.execute(writer, &storage, &[])?;
            Ok(Reply::Ok(changed))
        })
    }

    fn with_statement<T>(
        &mut self,
        operation: impl FnOnce(&mut Access<'_>, &mut Writer<'_>) -> Result<T, QueryError>,
    ) -> Result<T, QueryError> {
        let instance = self.instance;
        let engine = instance.engine();
        sql_engine::run_statement(
            &Host(instance),
            &mut self.active,
            self.autocommit,
            |(tx, statement)| {
                let snapshot = engine
                    .statement_snapshot(statement)
                    .map_err(QueryError::Transaction)?;
                operation(
                    &mut Access { instance, snapshot },
                    &mut Writer {
                        instance,
                        tx,
                        statement,
                    },
                )
            },
        )
    }

    fn ddl(&mut self, command: DdlStatement<'_>, source: &[u8]) -> Result<(), QueryError> {
        match command {
            DdlStatement::CreateTable(table)
                if table.target.database.is_none_or(|db| db == DATABASE) =>
            {
                let columns = table
                    .bind_elements::<()>()
                    .map_err(|_| QueryError::Unsupported)?;
                if !columns.indexes.is_empty() {
                    return Err(QueryError::Unsupported);
                }
                Table::layout_for(columns.columns)?;
                let name =
                    std::str::from_utf8(table.target.name).map_err(|_| QueryError::Syntax)?;
                self.transaction(TransactionCommand::Commit)?;
                match self.instance.create_table(name, source) {
                    Ok(_) => Ok(()),
                    Err(engine_runtime::Error::TableExists) if table.if_not_exists => Ok(()),
                    Err(error) => Err(QueryError::storage(error)),
                }
            }
            DdlStatement::DropTables {
                relations,
                if_exists,
            } => {
                let [table] = relations.as_slice() else {
                    return Err(QueryError::Unsupported);
                };
                if table.database.is_some_and(|db| db != DATABASE) {
                    return Err(QueryError::Unsupported);
                }
                let name = std::str::from_utf8(table.name).map_err(|_| QueryError::Syntax)?;
                self.transaction(TransactionCommand::Commit)?;
                match self.instance.drop_table(name) {
                    Ok(_) => Ok(()),
                    Err(engine_runtime::Error::TableNotFound) if if_exists => Ok(()),
                    Err(error) => Err(QueryError::storage(error)),
                }
            }
            _ => Err(QueryError::Unsupported),
        }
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
            self.active = Some(
                engine
                    .begin(Isolation::RepeatableRead, false)
                    .map_err(QueryError::Transaction)?,
            );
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

struct Host<'a>(&'a Instance);

impl sql_engine::StatementHost for Host<'_> {
    type Transaction = Transaction;
    type Statement<'tx> = (&'tx Transaction, transaction::Statement);
    type Error = QueryError;

    fn begin(&self) -> Result<Transaction, QueryError> {
        self.0
            .engine()
            .begin(Isolation::RepeatableRead, false)
            .map_err(QueryError::Transaction)
    }

    fn begin_statement<'tx>(
        &self,
        tx: &'tx mut Transaction,
    ) -> Result<Self::Statement<'tx>, QueryError> {
        let statement = self
            .0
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
        self.0
            .engine()
            .end_statement(tx, &statement, !succeeded)
            .map_err(QueryError::Transaction)
    }

    fn commit(&self, tx: Transaction) -> Result<(), QueryError> {
        self.0
            .engine()
            .commit(&tx)
            .map(|_| ())
            .map_err(QueryError::Transaction)
    }

    fn rollback(&self, tx: Transaction) -> Result<(), QueryError> {
        self.0.engine().abort(&tx).map_err(QueryError::Transaction)
    }

    fn is_write_conflict(&self, error: &QueryError) -> bool {
        matches!(
            error,
            QueryError::Transaction(
                transaction::Error::Conflict
                    | transaction::Error::Deadlock
                    | transaction::Error::StaleWrite
                    | transaction::Error::RollbackRequired
            )
        )
    }
}
