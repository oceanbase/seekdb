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

use super::{execution_error, finish, reply, ActiveTransaction, Code, ExecutionError, NativeConnection, Reply};
use crate::{native_catalog::Session, native_transaction::Statement};
use sql_engine::{StatementDeadline, TransactionCommand};
use std::sync::atomic::AtomicBool;
use std::time::Duration;

impl NativeConnection {
    pub(super) fn transaction_command(&mut self, command: TransactionCommand, timeout: Duration)
        -> Reply
    {
        match command {
            TransactionCommand::Begin => {
                if let Some(transaction) = self.transaction.take() {
                    if let Err(error) = commit_open_connection(transaction, self.closed.as_deref()) {
                        return execution_error(error);
                    }
                }
                match ActiveTransaction::begin(&self.session, timeout) {
                    Ok(transaction) => {
                        self.transaction = Some(transaction);
                        reply(Code::Ok)
                    }
                    Err(error) => execution_error(error),
                }
            }
            TransactionCommand::Commit => match self.transaction.take() {
                Some(transaction) => finish(commit_open_connection(transaction, self.closed.as_deref())),
                None => reply(Code::Ok),
            },
            TransactionCommand::Rollback => match self.transaction.take() {
                Some(transaction) => finish(transaction.rollback()),
                None => reply(Code::Ok),
            },
        }
    }
}

pub(super) struct SessionStatementHost<'a> {
    pub session: &'a Session,
    pub transaction_timeout: Duration,
    pub deadline: StatementDeadline,
    pub closed: Option<&'a AtomicBool>,
    pub cancelled: Option<&'a AtomicBool>,
}

impl<'session> sql_engine::StatementHost for SessionStatementHost<'session> {
    type Transaction = ActiveTransaction;
    type Statement<'txn> = Statement<'txn, 'session>;
    type Error = ExecutionError;

    fn begin(&self) -> Result<Self::Transaction, Self::Error> {
        ActiveTransaction::begin(self.session, self.transaction_timeout)
    }

    fn begin_statement<'txn>(&self, transaction: &'txn mut Self::Transaction)
        -> Result<Self::Statement<'txn>, Self::Error>
    {
        if super::signaled(self.closed) || super::signaled(self.cancelled) {
            return Err(ExecutionError::Engine(super::QUERY_INTERRUPTED));
        }
        if std::time::Instant::now() >= self.deadline.instant {
            return Err(ExecutionError::Engine(super::QUERY_TIMEOUT));
        }
        transaction.statement_before(self.session, self.deadline.timestamp)
    }

    fn finish_statement(&self, statement: Self::Statement<'_>, succeeded: bool)
        -> Result<(), Self::Error>
    {
        if succeeded && (super::signaled(self.closed) || super::signaled(self.cancelled)) {
            statement.finish_statement(false)?;
            return Err(ExecutionError::Engine(super::QUERY_INTERRUPTED));
        }
        statement.finish_statement(succeeded)
    }

    fn commit(&self, transaction: Self::Transaction) -> Result<(), Self::Error> {
        if super::signaled(self.cancelled) {
            transaction.rollback()?;
            return Err(ExecutionError::Engine(super::QUERY_INTERRUPTED));
        }
        commit_open_connection(transaction, self.closed)
    }

    fn is_write_conflict(&self, error: &Self::Error) -> bool {
        matches!(error, ExecutionError::WriteConflict)
    }

    fn rollback(&self, transaction: Self::Transaction) -> Result<(), Self::Error> {
        transaction.rollback()
    }
}

pub(super) fn commit_open_connection(
    transaction: ActiveTransaction, closed: Option<&AtomicBool>,
) -> Result<(), ExecutionError> {
    if super::signaled(closed) {
        transaction.rollback()?;
        return Err(ExecutionError::Engine(super::QUERY_INTERRUPTED));
    }
    transaction.commit()
}
