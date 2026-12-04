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

//! Logical state for an authenticated native SQL connection.

use std::collections::BTreeMap;
use std::time::Duration;

use sql_parser::{LiteralKind, ParseMode, Parsed, SqlMode, StackBounds, TransactionCommand};

use crate::bridge::ffi::{NativeConnectionCode as Code, NativeConnectionResult as Reply};
use crate::native_catalog::{CatalogError, Session, SessionIdentity};
use crate::native_transaction::{ActiveTransaction, ExecutionError};

pub struct NativeConnection {
    session: Session,
    transaction: Option<ActiveTransaction>,
    prepared: BTreeMap<u32, Parsed>,
    next_statement: u32,
}

pub fn new_native_connection(
    tenant: u64, connection: u32, user: u64, roles: &[u64],
) -> Box<NativeConnection> {
    Box::new(NativeConnection {
        session: Session::new(SessionIdentity::from_authenticated_user(
            tenant, connection, user, roles.to_vec(),
        ), None),
        transaction: None,
        prepared: BTreeMap::new(),
        next_statement: 1,
    })
}

impl NativeConnection {
    pub fn native_in_transaction(&self) -> bool {
        self.transaction.is_some()
    }

    pub fn native_use_database(&mut self, name: &[u8]) -> Reply {
        match self.session.use_database(name) {
            Ok(()) => reply(Code::Ok),
            Err(CatalogError::AccessDenied) => reply(Code::AccessDenied),
            Err(CatalogError::UnknownDatabase | CatalogError::InvalidIdentifier) => {
                reply(Code::UnknownDatabase)
            }
            Err(CatalogError::Engine(error)) => Reply { engine_error: error, ..reply(Code::Engine) },
            Err(_) => reply(Code::CatalogChanged),
        }
    }

    pub fn native_transaction_command(&mut self, sql: &[u8], timeout_us: u64) -> Reply {
        match sql_parser::transaction_command(
            sql[..sql_parser::normalized_sql_length(sql)].trim_ascii(),
        ) {
            TransactionCommand::Begin => {
                if let Some(transaction) = self.transaction.take() {
                    if let Err(error) = transaction.commit() {
                        return execution_error(error);
                    }
                }
                match ActiveTransaction::begin(&self.session, Duration::from_micros(timeout_us)) {
                    Ok(transaction) => {
                        self.transaction = Some(transaction);
                        reply(Code::Ok)
                    }
                    Err(error) => execution_error(error),
                }
            }
            TransactionCommand::Commit => match self.transaction.take() {
                Some(transaction) => finish(transaction.commit()),
                None => reply(Code::Ok),
            },
            TransactionCommand::Rollback => match self.transaction.take() {
                Some(transaction) => finish(transaction.rollback()),
                None => reply(Code::Ok),
            },
            _ => reply(Code::Unsupported),
        }
    }

    pub fn native_prepare(&mut self, sql: &[u8], low: usize, high: usize) -> Reply {
        let Ok(parsed) = sql_parser::parse(
            sql, SqlMode::default(), ParseMode::Sql, StackBounds { low, high },
        ) else {
            return reply(Code::Syntax);
        };
        let Some(query) = parsed.root().as_query() else {
            return reply(Code::Unsupported);
        };
        // At this stage the only prepare shape has no catalog-dependent
        // result metadata. Table and projection binding enter with execution.
        if query.projections().len() == 0
            || query.projections().any(|projection| {
                projection.alias().is_some() || projection.expression().literal()
                    .is_none_or(|literal| literal.kind != LiteralKind::Placeholder)
            })
            || query.projections().len() != parsed.parameters()
            || parsed.named_parameters()
            || !query.sources().is_empty()
            || query.has_into()
        {
            return reply(Code::Unsupported);
        }
        let Ok(count) = u16::try_from(parsed.parameters()) else {
            return reply(Code::TooManyStatements);
        };
        let id = self.next_statement;
        let Some(next) = id.checked_add(1).filter(|_| self.prepared.len() < 16_382) else {
            return reply(Code::TooManyStatements);
        };
        self.next_statement = next;
        self.prepared.insert(id, parsed);
        Reply { statement_id: id, count, ..reply(Code::Ok) }
    }

    pub fn native_execute_status(&self, id: u32) -> Reply {
        reply(if self.prepared.contains_key(&id) { Code::Unsupported } else { Code::UnknownStatement })
    }

    pub fn native_close_statement(&mut self, id: u32) {
        self.prepared.remove(&id);
    }

    pub fn native_disconnect(&mut self) -> Reply {
        self.prepared.clear();
        match self.transaction.take() {
            Some(transaction) => finish(transaction.rollback()),
            None => reply(Code::Ok),
        }
    }
}

fn reply(code: Code) -> Reply {
    Reply { code, engine_error: 0, statement_id: 0, count: 0 }
}

fn finish(result: Result<(), ExecutionError>) -> Reply {
    result.map_or_else(execution_error, |_| reply(Code::Ok))
}

fn execution_error(error: ExecutionError) -> Reply {
    match error {
        ExecutionError::Engine(code) => Reply { engine_error: code, ..reply(Code::Engine) },
        _ => reply(Code::Internal),
    }
}
