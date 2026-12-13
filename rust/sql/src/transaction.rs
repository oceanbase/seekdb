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

/// Opens and finishes the storage transaction and its statement savepoint.
/// The caller owns the active transaction slot and supplies authorization and cancellation.
pub trait StatementHost {
    type Transaction;
    type Statement<'txn>;
    type Error;

    fn begin(&self) -> Result<Self::Transaction, Self::Error>;
    fn begin_statement<'txn>(
        &self, transaction: &'txn mut Self::Transaction,
    ) -> Result<Self::Statement<'txn>, Self::Error>;
    fn finish_statement(
        &self, statement: Self::Statement<'_>, succeeded: bool,
    ) -> Result<(), Self::Error>;
    fn commit(&self, transaction: Self::Transaction) -> Result<(), Self::Error>;
    fn rollback(&self, transaction: Self::Transaction) -> Result<(), Self::Error>;

    /// A row lock conflict that storage reported while executing the statement.
    fn is_write_conflict(&self, _error: &Self::Error) -> bool { false }
}

pub enum StatementAttempt<T> {
    Complete(T),
    Retry,
}

/// Run one SQL statement. Ordinary failures roll back the statement savepoint.
/// Restartable transaction conflicts roll back the enclosing transaction.
pub fn run_statement<H, T>(
    host: &H, active: &mut Option<H::Transaction>, autocommit: bool,
    operation: impl FnOnce(&mut H::Statement<'_>) -> Result<T, H::Error>,
) -> Result<T, H::Error>
where
    H: StatementHost,
{
    match run_attempt(host, active, autocommit, false, operation)? {
        StatementAttempt::Complete(value) => Ok(value),
        StatementAttempt::Retry => unreachable!("this caller cannot retry statements"),
    }
}

/// Return a retry only for a failed operation whose rollback completed.
pub fn run_retryable_statement<H, T>(
    host: &H, active: &mut Option<H::Transaction>, autocommit: bool,
    operation: impl FnOnce(&mut H::Statement<'_>) -> Result<T, H::Error>,
) -> Result<StatementAttempt<T>, H::Error>
where
    H: StatementHost,
{
    run_attempt(host, active, autocommit, true, operation)
}

fn run_attempt<H, T>(
    host: &H, active: &mut Option<H::Transaction>, autocommit: bool, allow_retry: bool,
    operation: impl FnOnce(&mut H::Statement<'_>) -> Result<T, H::Error>,
) -> Result<StatementAttempt<T>, H::Error>
where
    H: StatementHost,
{
    let run = |transaction: &mut H::Transaction| {
        let mut statement = host.begin_statement(transaction)?;
        let result = operation(&mut statement);
        let finish = host.finish_statement(statement, result.is_ok());
        if allow_retry && result.as_ref().is_err_and(|error| host.is_write_conflict(error)) {
            finish?;
            return Ok(StatementAttempt::Retry);
        }
        result.and_then(|value| finish.map(|()| StatementAttempt::Complete(value)))
    };

    if active.is_some() || !autocommit {
        if active.is_none() {
            *active = Some(host.begin()?);
        }
        let result = run(active.as_mut().expect("active transaction was initialized"));
        if result.as_ref().is_err_and(|error| host.is_write_conflict(error)) {
            host.rollback(active.take().expect("active transaction was initialized"))?;
        }
        return result;
    }
    let mut transaction = host.begin()?;
    match run(&mut transaction) {
        Ok(StatementAttempt::Complete(value)) => {
            host.commit(transaction)?;
            Ok(StatementAttempt::Complete(value))
        }
        Ok(StatementAttempt::Retry) => {
            host.rollback(transaction)?;
            Ok(StatementAttempt::Retry)
        }
        Err(error) => {
            let rollback = host.rollback(transaction);
            if host.is_write_conflict(&error) {
                rollback?;
            }
            Err(error)
        }
    }
}
