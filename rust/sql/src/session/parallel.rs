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

use super::{functions, Access, Key, ReadPlan, Session, Setting};
use executor::ExecContext;
use query::ParallelSafety;
use sql_error::{Diagnostic, SqlState};
use std::cell::Cell;
use std::num::NonZeroUsize;
use std::time::Instant;
use values::ScalarValue;

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Mode {
    Serial,
    Restricted,
    SingleCopy,
}

impl Mode {
    pub(super) fn for_plan(access: &Access<'_>, plan: &ReadPlan) -> Self {
        let Some(safety) = plan.scalar_safety else {
            return Self::Serial;
        };
        let Some((_, settings)) = access.settings else {
            return Self::Serial;
        };
        if matches!(
            settings.get(Key::MaxParallelWorkersPerGather),
            Some(Setting::Integer(0))
        ) {
            return Self::Serial;
        }
        if !matches!(settings.get(Key::DebugParallelQuery), Some(Setting::Text(value)) if value == "on") {
            return Self::Serial;
        }
        match safety {
            ParallelSafety::Safe => Self::SingleCopy,
            ParallelSafety::Restricted => Self::Restricted,
            ParallelSafety::Unsafe => Self::Serial,
        }
    }
}

pub(super) struct Worker {
    pub snapshot: engine::Snapshot,
    pub deadline: Option<Instant>,
    pub transaction_deadline: Option<Instant>,
    pub temporary: Option<catalog::TemporaryNamespace>,
}

pub(super) struct LeaderGuard<'a> {
    leader: &'a Cell<bool>,
    previous: bool,
}

impl Drop for LeaderGuard<'_> {
    fn drop(&mut self) {
        self.leader.set(self.previous);
    }
}

fn worker_context(context: &mut Option<String>) {
    *context = Some(match context.take() {
        Some(context) => format!("{context}\nparallel worker"),
        None => "parallel worker".into(),
    });
}

fn worker_error(error: error::Error) -> error::Error {
    if engine::transaction_failure(&error).is_some() {
        return error;
    }
    match crate::into_diagnostic(error) {
        Ok(mut report) => {
            worker_context(&mut report.context);
            report.into()
        }
        Err(cause) => crate::OutputError(cause).into(),
    }
}

impl Session {
    pub(super) fn parallel_leader(&self) -> LeaderGuard<'_> {
        // A restricted function may analyze another query on this leader.
        LeaderGuard { leader: &self.leader, previous: self.leader.replace(true) }
    }

    pub(super) fn check_worker_read(&self, access: &Access<'_>, plan: &ReadPlan) -> error::Result<()> {
        if self.worker.is_some() {
            if plan.locks_rows {
                return Err(Diagnostic::error(
                    SqlState::INVALID_TRANSACTION_STATE,
                    "cannot modify data in a parallel worker",
                )
                .into());
            }
            if access
                .bindings
                .borrow()
                .iter()
                .any(|b| b.table.is_temporary())
            {
                return Err(Diagnostic::error(
                    SqlState::INVALID_TRANSACTION_STATE,
                    "cannot access temporary tables during a parallel operation",
                )
                .into());
            }
        }
        Ok(())
    }

    pub(super) fn in_parallel(&self) -> bool {
        self.worker.is_some() || self.leader.get()
    }

    pub(super) fn check_parallel_write(&self, tag: &str) -> error::Result<()> {
        if self.in_parallel() {
            return Err(crate::diagnostic::parallel_write(tag));
        }
        Ok(())
    }

    pub(super) fn gather(
        &self,
        access: &Access<'_>,
        plan: &ReadPlan,
        parameters: &[ScalarValue],
        control: ExecContext<'_>,
    ) -> error::Result<Option<(Vec<Vec<ScalarValue>>, u64)>> {
        control.check()?;
        // Single-copy debug plans also fall back to the leader if no worker
        // can launch. Preserve the planned Gather for EXPLAIN.
        let workers = control.reserve_workers(1);
        if workers.count() == 0 {
            return Ok(None);
        }
        let owner = access.owner.ok_or_else(sql_error::invalid_row)?;
        let context = Worker {
            snapshot: access.snapshot.clone(),
            deadline: control.deadline(),
            transaction_deadline: owner.deadline(),
            temporary: self.temporary.get().cloned(),
        };
        let store = self.instance.clone();
        let config = self.config.clone();
        let settings = self.settings.clone();
        let system_user = self.system_user.clone();
        let memory = self.memory.clone();
        let state = self.state.worker_snapshot();
        let timestamp = self.transaction_timestamp;
        let disconnected = self.disconnected.clone();
        // Only the leader owns the transaction, temporary namespace and connection
        // registration. The worker borrows the owner until its one result is joined.
        std::thread::scope(|scope| {
            let worker = std::thread::Builder::new()
                .name("sql-single-copy".into())
                .stack_size(4 * 1024 * 1024)
                .spawn_scoped(scope, move || {
                    let mut session =
                        Session::new(store, config, move || disconnected(), state.client_id());
                    session.memory = memory;
                    session.state = state;
                    session.settings = settings;
                    session.system_user = system_user;
                    session.transaction_timestamp = timestamp;
                    session.worker = Some(context);
                    let metrics = control.worker_metrics(0);
                    let control = metrics.as_ref().map_or(control, |m| control.with_metrics(m));
                    let start = engine::thread_block_reads();
                    let result = session
                        .run_copy(owner, plan, parameters, control.without_workers())
                        .map(|batch| (batch, engine::thread_block_reads().wrapping_sub(start)));
                    (result, session.notices.take())
                });
            // As in nodeGather, only failure to launch permits leader execution.
            let Ok(worker) = worker else { return Ok(None) };
            let (result, mut notices) = worker.join().map_err(|_| {
                Diagnostic::error(
                    SqlState::INTERNAL_ERROR,
                    "parallel worker exited unexpectedly",
                )
            })?;
            for notice in &mut notices {
                worker_context(&mut notice.context);
            }
            self.notices.borrow_mut().extend(notices);
            let batch = result.map_err(worker_error)?;
            control.check()?;
            Ok(Some(batch))
        })
    }

    fn run_copy(
        &self,
        owner: &engine::Transaction,
        plan: &ReadPlan,
        parameters: &[ScalarValue],
        control: ExecContext<'_>,
    ) -> error::Result<Vec<Vec<ScalarValue>>> {
        if (self.disconnected)() {
            return Err(executor::ReadInterruption::Cancelled.into());
        }
        let access = Access {
            memory: &self.memory,
            statement: None,
            prepared: Some(&self.statements),
            cursors: Some(crate::session::cursor::View { sql: &self.activity.cursors, procedural: &self.portals }),
            transaction_micros: Some(self.transaction_timestamp),
            statement_settings: None,
            common: &[],
            transition_tables: &[],
            path: self.search_path(),
            settings: Some((self.config.as_ref(), &self.settings)),
            bindings: Default::default(),
            owner: Some(owner),
            reads: None,
            instance: &self.instance,
            snapshot: self
                .worker
                .as_ref()
                .ok_or_else(sql_error::invalid_row)?
                .snapshot
                .clone(),
        };
        let calls = functions::Calls::new(self, &access);
        let mut result = Vec::new();
        calls.evaluate(|eval| {
            plan.execute(parameters, &access, control, eval, |mut batches| {
                let batch = batches
                    .next_batch(NonZeroUsize::MIN)?
                    .ok_or_else(sql_error::invalid_row)?;
                if batch.len() != 1 || batches.next_batch(NonZeroUsize::MIN)?.is_some() {
                    return Err(sql_error::invalid_row());
                }
                result = batch;
                Ok(())
            })
        })?;
        Ok(result)
    }
}
