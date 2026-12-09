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

use std::io;
use std::net::TcpStream;

use engine_runtime::Instance;
use sql_engine::{
    DdlStatement, SessionCommand, StackBounds, Statement, TextStatement, TransactionCommand,
    VariableValue,
};
use transaction::{Isolation, Transaction};

use crate::connection::send_error;

const SERVER_STATUS_IN_TRANS: u16 = 1;
const SERVER_STATUS_AUTOCOMMIT: u16 = 2;

pub(crate) enum QueryError {
    Syntax,
    Unsupported,
    Storage(engine_runtime::Error),
    Transaction(transaction::Error),
}

impl QueryError {
    pub(crate) fn send(self, stream: &mut TcpStream) -> io::Result<()> {
        let (code, state, message) = match self {
            Self::Syntax => (1064, b"42000", "Invalid SQL"),
            Self::Unsupported => (1235, b"42000", "SQL statement is not supported"),
            Self::Storage(engine_runtime::Error::TableExists) => {
                (1050, b"42S01", "Table already exists")
            }
            Self::Storage(engine_runtime::Error::TableNotFound) => {
                (1051, b"42S02", "Unknown table")
            }
            Self::Storage(error) => {
                return send_error(stream, 1, 1105, b"HY000", format!("{error:?}").as_bytes())
            }
            Self::Transaction(error) => {
                return send_error(stream, 1, 1105, b"HY000", format!("{error:?}").as_bytes())
            }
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

    pub(crate) fn query(&mut self, query: &[u8]) -> Result<(), QueryError> {
        let parsed = sql_engine::parse_text(
            query,
            StackBounds {
                low: 0,
                high: usize::MAX,
            },
        )
        .map_err(|_| QueryError::Syntax)?;
        match parsed {
            TextStatement::Transaction(command) => self.transaction(command),
            TextStatement::Sql(statement) => {
                match statement.classify::<()>().map_err(|error| match error {
                    sql_engine::QueryError::Syntax => QueryError::Syntax,
                    _ => QueryError::Unsupported,
                })? {
                    Statement::Session(SessionCommand::SetNames { charset, collation })
                        if charset.eq_ignore_ascii_case(b"utf8mb4")
                            && collation
                                .is_none_or(|name| name.eq_ignore_ascii_case(b"utf8mb4_bin")) =>
                    {
                        Ok(())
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
                        Ok(())
                    }
                    Statement::Ddl { command, source } => self.ddl(command, source),
                    _ => Err(QueryError::Unsupported),
                }
            }
        }
    }

    fn ddl(&mut self, command: DdlStatement<'_>, source: &[u8]) -> Result<(), QueryError> {
        match command {
            DdlStatement::CreateTable(table) if table.target.database.is_none() => {
                let columns = table
                    .bind_elements::<()>()
                    .map_err(|_| QueryError::Unsupported)?;
                if !columns.indexes.is_empty() {
                    return Err(QueryError::Unsupported);
                }
                let name =
                    std::str::from_utf8(table.target.name).map_err(|_| QueryError::Syntax)?;
                self.transaction(TransactionCommand::Commit)?;
                match self.instance.create_table(name, source) {
                    Ok(_) => Ok(()),
                    Err(engine_runtime::Error::TableExists) if table.if_not_exists => Ok(()),
                    Err(error) => Err(QueryError::Storage(error)),
                }
            }
            DdlStatement::DropTables {
                relations,
                if_exists,
            } => {
                let [table] = relations.as_slice() else {
                    return Err(QueryError::Unsupported);
                };
                if table.database.is_some() {
                    return Err(QueryError::Unsupported);
                }
                let name = std::str::from_utf8(table.name).map_err(|_| QueryError::Syntax)?;
                self.transaction(TransactionCommand::Commit)?;
                match self.instance.drop_table(name) {
                    Ok(_) => Ok(()),
                    Err(engine_runtime::Error::TableNotFound) if if_exists => Ok(()),
                    Err(error) => Err(QueryError::Storage(error)),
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
