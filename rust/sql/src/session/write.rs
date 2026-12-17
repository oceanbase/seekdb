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

use error::transaction::Failure as TxFailure;
use std::io;

use values::ScalarValue;
use std::time::{Duration, Instant};

use engine::Isolation;
use executor::ExecContext;
use variables::{Key, Value as Setting};

use super::{compile_write, Reply, Session};
use crate::rows::{Access, Writer};

#[derive(Clone, Copy)]
enum WriteTimeout {
    Transaction,
    Statement,
    Lock,
}

impl WriteTimeout {
    fn error(self) -> error::Error {
        match self {
            Self::Transaction => TxFailure::TimedOut.into(),
            Self::Statement => executor::ReadInterruption::TimedOut.into(),
            Self::Lock => TxFailure::Conflict.into(),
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
        write: crate::WriteSource<'_>,
        prepared: Option<(&super::PreparedMetadata, &[ScalarValue])>,
    ) -> error::Result<Reply> {
        let implicit = self.autocommit() && self.active.is_none();
        let (reply, changes) = self.with_statement(|access, writer, control| {
            let (types, parameters) = super::execution_parameters(prepared);
            let plan = compile_write(access, write, types);
            // Keep the read snapshot and the statement's write view together.
            // Retry before invoking any function or producing any rows.
            if (implicit || access.owner.is_some_and(|tx| tx.isolation() == Isolation::ReadCommitted))
                && access.needs_rebind(&plan)?
            {
                return Err(TxFailure::StaleWrite.into());
            }
            let plan = plan?;
            if access.owner.is_some_and(|tx| tx.is_read_only()) {
                return Err(TxFailure::ReadOnly.into());
            }
            let table = access.resolve(&plan.table)?;
            let functions = super::Functions::new(access);
            let changed = plan
                .execute(
                    access, writer,
                    &table,
                    parameters,
                    functions.context(),
                    control,
                )
                .map_err(|error| functions.execution_error(error))
                .map_err(|error| crate::diagnostic::with_assignment_target(error, &table))?;
            let tag = match plan.kind {
                crate::WriteKind::Insert => "INSERT",
                crate::WriteKind::Update => "UPDATE",
                crate::WriteKind::Delete => "DELETE",
            };
            Ok((Reply::Command(tag, Some(changed)), functions.changes()))
        })?;
        self.publish_settings(changes);
        Ok(reply)
    }

    fn with_statement<T>(
        &mut self,
        mut operation: impl FnMut(&Access<'_>, &mut Writer<'_>, ExecContext<'_>) -> error::Result<T>,
    ) -> error::Result<T> {
        use engine::{transaction_failure, RowConflict};
        use error::transaction::Failure::{Deadlock, StaleSchema, StaleWrite, TimedOut};
        let started = Instant::now();
        let implicit = self.autocommit() && self.active.is_none();
        let txn = match self.active.take() {
            Some(txn) => txn,
            None => self.begin_transaction(!implicit)?,
        };
        let instance = self.instance.clone();
        let engine = instance.engine();
        let mut deadlines = WriteDeadlines {
            transaction: txn.deadline(),
            statement: self
                .timeout(Key::QueryTimeout)
                .and_then(|timeout| started.checked_add(timeout)),
            lock: None,
        };
        let lock_timeout = self.timeout(Key::TransactionLockTimeout);
        let mut finish_failed = false;
        let result = (|| loop {
            let probe = self.cancellation_probe();
            let control = match self.check_write(&deadlines)? {
                Some((deadline, WriteTimeout::Transaction)) => {
                    ExecContext::transaction_deadline(deadline, None)
                }
                Some((deadline, _)) => ExecContext::new(deadline, None),
                None => ExecContext::default(),
            }.with_cancellation_probe(&probe);
            let statement = engine.begin_statement(&txn)?;
            let attempt = (|| {
                let snapshot = engine.statement_snapshot(&statement)?;
                let access = Access {
                    state: &self.state,
                    bindings: Default::default(),
                    reads: None,
                    owner: Some(&txn),
                    instance: &instance,
                    snapshot,
                };
                let mut writer = Writer {
                    rows: row_store::RowWriter::new(engine.statement_writes(&txn, &statement)),
                    access: &access,
                };
                let value = operation(&access, &mut writer, control)?;
                control.check()?;
                Ok::<_, error::Error>(value)
            })();
            if let Err(error) = engine.end_statement(&txn, &statement, attempt.is_err()) {
                finish_failed = true;
                return match attempt {
                    Err(ref error)
                        if matches!(transaction_failure(error), Some(Deadlock | TimedOut)) =>
                    {
                        attempt
                    }
                    _ if deadlines
                        .transaction
                        .is_some_and(|deadline| Instant::now() >= deadline) =>
                    {
                        Err(WriteTimeout::Transaction.error())
                    }
                    _ => Err(error.into()),
                };
            }
            drop(statement);
            match attempt {
                Err(ref error) if error.is::<RowConflict>() => {
                    if let Some(RowConflict(Some(release))) = error.downcast_ref() {
                        if deadlines.lock.is_none() {
                            deadlines.lock =
                                lock_timeout.and_then(|limit| Instant::now().checked_add(limit));
                        }
                        // The watch owns no statement boundary. Wait with only the
                        // enclosing transaction and release it before the next attempt.
                        loop {
                            // The condition variable wakes on lock release. Only
                            // client disconnects and shutdown need periodic checks.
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
                Err(ref error)
                    if transaction_failure(error) == Some(StaleWrite)
                        && (implicit || txn.isolation() == Isolation::ReadCommitted) => {}
                Err(ref error) if implicit && transaction_failure(error) == Some(StaleSchema) => {}
                Err(ref error)
                    if matches!(
                        error.downcast_ref::<executor::ReadInterruption>(),
                        Some(
                            executor::ReadInterruption::TimedOut
                                | executor::ReadInterruption::TransactionTimedOut
                        )
                    ) =>
                {
                    self.check_write(&deadlines)?;
                    return Err(executor::ReadInterruption::TimedOut.into());
                }
                result => return result,
            }
            if implicit {
                engine.refresh_retry_snapshot(&txn)?;
            }
        })();

        if implicit && result.is_ok() {
            if let Err(error) = engine.commit(&txn) {
                let _ = engine.abort(&txn);
                return Err(error.into());
            }
        } else if implicit
            || finish_failed
            || result.as_ref().is_err_and(|error| {
                error.is::<crate::OutputError>()
                    || matches!(
                        transaction_failure(error),
                        Some(
                            Deadlock
                                | StaleWrite
                                | StaleSchema
                                | TimedOut
                                | TxFailure::RollbackRequired
                        )
                    )
            })
        {
            if let Err(error) = engine.abort(&txn) {
                if !implicit {
                    self.active = Some(txn);
                }
                return Err(error.into());
            }
            if !implicit {
                self.state.finish(false);
            }
        } else {
            self.active = Some(txn);
        }
        result
    }

    pub(super) fn timeout(&self, key: Key) -> Option<Duration> {
        let setting = self.settings.get(key)?;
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
    ) -> error::Result<Option<(Instant, WriteTimeout)>> {
        if (self.disconnected)() {
            return Err(crate::OutputError(io::Error::new(
                io::ErrorKind::BrokenPipe,
                "connection closed during write",
            ))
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
