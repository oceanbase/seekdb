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
use std::sync::Arc;

use row_data::Value;
use std::time::{Duration, Instant};

use executor::{ExecContext, ScanReader};
use transaction::Isolation;
use variables::{Key, Value as Setting};

use super::{compile_insert_select, compile_joined_write, compile_write, QueryError, Reply, Session};
use crate::rows::{Access, Writer};

#[derive(Clone, Copy)]
enum WriteTimeout {
    Transaction,
    Statement,
    Lock,
}

impl WriteTimeout {
    fn error(self) -> QueryError {
        match self {
            Self::Transaction => QueryError::Transaction(transaction::Error::TimedOut),
            Self::Statement => executor::ReadInterruption::TimedOut.into(),
            Self::Lock => QueryError::Transaction(transaction::Error::Conflict),
        }
    }
}

struct WriteDeadlines {
    transaction: Option<Instant>,
    statement: Option<Instant>,
    lock: Option<Instant>,
}

impl WriteDeadlines {
    fn earliest(&self) -> Option<(Instant, WriteTimeout)> {
        [
            (self.transaction, WriteTimeout::Transaction),
            (self.statement, WriteTimeout::Statement),
            (self.lock, WriteTimeout::Lock),
        ]
        .into_iter()
        .filter_map(|(deadline, reason)| deadline.map(|deadline| (deadline, reason)))
        .min_by_key(|(deadline, _)| *deadline)
    }
}

impl Session {
    pub(super) fn write(
        &mut self,
        database: &[u8],
        write: sql_engine::WriteSource<'_>,
        parameters: Option<&[Value]>,
    ) -> Result<Reply, QueryError> {
        self.with_statement(database, |access, writer, control| {
            if let Some(source) = write.insert_select() {
                let plan = compile_insert_select(access, source, parameters.is_some())?;
                if writer.tx.is_read_only() {
                    return Err(QueryError::Transaction(transaction::Error::ReadOnly));
                }
                let storage = access.prepare(&plan.table)?;
                let changed = plan.execute(access, writer, &storage, parameters.unwrap_or_default(), control)?;
                return Ok(Reply::Command("INSERT", Some(changed)));
            }
            if write.is_joined_write() {
                let plan = compile_joined_write(access, write, parameters.is_some())?;
                if writer.tx.is_read_only() {
                    return Err(QueryError::Transaction(transaction::Error::ReadOnly));
                }
                let [left, right] = &plan.tables;
                let (left, right) = (access.prepare(left)?, access.prepare(right)?);
                let changed = plan.execute(writer, [&left, &right], parameters.unwrap_or_default(), control)?;
                let tag = if matches!(plan.kind, sql_engine::WriteKind::Update) { "UPDATE" } else { "DELETE" };
                return Ok(Reply::Command(tag, Some(changed)));
            }
            let plan = compile_write(access, write, parameters.is_some())?;
            if writer.tx.is_read_only() {
                return Err(QueryError::Transaction(transaction::Error::ReadOnly));
            }
            let storage = access.prepare(&plan.table)?;
            let parameters = parameters.unwrap_or_default();
            let (_, changed) =
                plan.execute(writer, &storage, parameters, Default::default(), control)?;
            let tag = match plan.kind {
                sql_engine::WriteKind::Insert | sql_engine::WriteKind::Replace => "INSERT",
                sql_engine::WriteKind::Update => "UPDATE",
                sql_engine::WriteKind::Delete => "DELETE",
            };
            Ok(Reply::Command(tag, Some(changed)))
        })
    }

    fn with_statement<T>(
        &mut self,
        database: &[u8],
        mut operation: impl FnMut(
            &mut Access<'_>,
            &mut Writer<'_>,
            ExecContext<'_>,
        ) -> Result<T, QueryError>,
    ) -> Result<T, QueryError> {
        use transaction::Error::{Deadlock, StaleSchema, StaleWrite, TimedOut};
        let started = Instant::now();
        let implicit = self.autocommit() && self.active.is_none();
        let txn = match self.active.take() {
            Some(txn) => txn,
            None => self.begin_transaction(!implicit)?,
        };
        let instance = Arc::clone(&self.instance);
        let engine = instance.engine();
        let mut deadlines = WriteDeadlines {
            transaction: txn.deadline(),
            statement: self
                .timeout(b"ob_query_timeout")
                .and_then(|timeout| started.checked_add(timeout)),
            lock: None,
        };
        let lock_timeout = self.timeout(b"ob_trx_lock_timeout");
        let mut finish_failed = false;
        let result = (|| loop {
            let control = match self.check_write(&deadlines)? {
                Some((deadline, WriteTimeout::Transaction)) => {
                    ExecContext::transaction_deadline(deadline, None)
                }
                Some((deadline, _)) => ExecContext::new(deadline, None),
                None => ExecContext::default(),
            };
            let statement = engine
                .begin_statement(&txn)
                .map_err(QueryError::Transaction)?;
            let attempt = (|| {
                let snapshot = engine
                    .statement_snapshot(&statement)
                    .map_err(QueryError::Transaction)?;
                let mut access = Access {
                    instance: &instance,
                    snapshot,
                    database,
                };
                let mut writer = Writer {
                    instance: &instance,
                    tx: &txn,
                    statement: &statement,
                    next_heap_row: &mut self.next_heap_row,
                    control,
                };
                operation(&mut access, &mut writer, control)
            })();
            if let Err(error) = engine.end_statement(&txn, &statement, attempt.is_err()) {
                finish_failed = true;
                return match attempt {
                    Err(QueryError::Transaction(Deadlock | TimedOut)) => attempt,
                    _ if deadlines
                        .transaction
                        .is_some_and(|deadline| Instant::now() >= deadline) =>
                    {
                        Err(WriteTimeout::Transaction.error())
                    }
                    _ => Err(QueryError::Transaction(error)),
                };
            }
            drop(statement);
            match attempt {
                Err(QueryError::RowConflict(release)) => {
                    if let Some(release) = release {
                        if deadlines.lock.is_none() {
                            deadlines.lock =
                                lock_timeout.and_then(|limit| Instant::now().checked_add(limit));
                        }
                        // The watch owns no statement boundary. Wait with only the
                        // enclosing transaction and release it before the next attempt.
                        loop {
                            // The condition variable wakes on lock release. Only
                            // socket EOF and process shutdown need periodic checks.
                            let check_client = Duration::from_millis(50);
                            let wait = self.check_write(&deadlines)?.map_or(
                                check_client,
                                |(deadline, _)| {
                                    deadline
                                        .saturating_duration_since(Instant::now())
                                        .min(check_client)
                                },
                            );
                            if release.wait(wait) {
                                break;
                            }
                        }
                    }
                }
                Err(QueryError::Transaction(StaleWrite))
                    if implicit || txn.isolation() == Isolation::ReadCommitted => {}
                Err(QueryError::Transaction(StaleSchema)) if implicit => {}
                Err(QueryError::Evaluation(scalar::Error::Interrupted(
                    scalar::ExecutionInterruption::TimedOut
                    | scalar::ExecutionInterruption::TransactionTimedOut,
                ))) => {
                    self.check_write(&deadlines)?;
                    return Err(executor::ReadInterruption::TimedOut.into());
                }
                result => return result,
            }
            if implicit {
                engine
                    .refresh_retry_snapshot(&txn)
                    .map_err(QueryError::Transaction)?;
            }
        })();

        if implicit && result.is_ok() {
            if let Err(error) = engine.commit(&txn) {
                let _ = engine.abort(&txn);
                return Err(QueryError::Transaction(error));
            }
        } else if implicit
            || finish_failed
            || matches!(
                &result,
                Err(QueryError::Transaction(
                    Deadlock
                        | StaleWrite
                        | StaleSchema
                        | TimedOut
                        | transaction::Error::RollbackRequired
                ) | QueryError::Output(_))
            )
        {
            if let Err(error) = engine.abort(&txn) {
                if !implicit {
                    self.active = Some(txn);
                }
                return Err(QueryError::Transaction(error));
            }
        } else {
            self.active = Some(txn);
        }
        result
    }

    pub(super) fn timeout(&self, name: &[u8]) -> Option<Duration> {
        let setting = self.settings.get(Key::named(name)?)?;
        let micros = match setting {
            Setting::Integer(value) => *value,
            Setting::Signed(value) => u64::try_from(*value).ok()?,
            _ => return None,
        };
        Some(Duration::from_micros(micros))
    }

    fn check_write(
        &self,
        deadlines: &WriteDeadlines,
    ) -> Result<Option<(Instant, WriteTimeout)>, QueryError> {
        if crate::shutdown::requested() || crate::postgres::closed(&self.socket) {
            return Err(io::Error::new(
                io::ErrorKind::BrokenPipe,
                "connection closed during write",
            )
            .into());
        }
        let earliest = deadlines.earliest();
        if let Some((deadline, reason)) = earliest {
            if Instant::now() >= deadline {
                return Err(reason.error());
            }
        }
        Ok(earliest)
    }
}
