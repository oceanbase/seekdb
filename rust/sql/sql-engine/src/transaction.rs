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
}

/// Run one SQL statement. Existing transactions remain open, including after
/// a failed statement. Only transactions opened for this autocommit statement
/// are committed or rolled back here.
pub fn run_statement<H, T>(
    host: &H, active: &mut Option<H::Transaction>, autocommit: bool,
    operation: impl FnOnce(&mut H::Statement<'_>) -> Result<T, H::Error>,
) -> Result<T, H::Error>
where
    H: StatementHost,
{
    let run = |transaction: &mut H::Transaction| {
        let mut statement = host.begin_statement(transaction)?;
        let result = operation(&mut statement);
        let finish = host.finish_statement(statement, result.is_ok());
        result.and_then(|value| finish.map(|()| value))
    };

    if let Some(transaction) = active {
        return run(transaction);
    }
    let mut transaction = host.begin()?;
    if !autocommit {
        return run(active.insert(transaction));
    }
    match run(&mut transaction) {
        Ok(value) => {
            host.commit(transaction)?;
            Ok(value)
        }
        Err(error) => {
            // The statement failure is the primary diagnostic, even if cleanup fails.
            let _ = host.rollback(transaction);
            Err(error)
        }
    }
}
