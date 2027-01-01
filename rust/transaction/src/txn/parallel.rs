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

use error::transaction::Failure as TxFailure;
use std::{
    collections::{BTreeMap, BTreeSet},
    time::Instant,
    sync::{
        Arc, Condvar, Mutex,
        atomic::{AtomicBool, Ordering},
    },
};

use super::{
    Engine, Error, InsertBase, LockRelease, Mutation, Outcome, OwnWrites, Result, BranchGrants, RowLockMode, Savepoint,
    Snapshot, Statement, TabletId, Transaction, TransactionOperation, WriteMode, WriteTarget,
    log::{self, Event, UndoRange},
};

#[derive(Default)]
pub(super) struct ParallelScope {
    state: Mutex<Participation>,
    changed: Condvar,
}

#[derive(Default)]
struct Participation {
    sealed: bool,
    cancelled: bool,
    active: usize,
    partitioned_writers: Option<bool>,
    next_writer: u64,
    tablet_writers: BTreeMap<TabletId, u64>,
    blocked_lock: Option<BlockedLock>,
}

struct BlockedLock {
    tablet: TabletId,
    keys: Vec<Box<[u8]>>,
    deadline: Instant,
}

pub struct ParallelLockWait {
    pub tablet: TabletId,
    pub deadline: Instant,
    pub release: LockRelease,
}

impl ParallelScope {
    fn enter(self: &Arc<Self>) -> Result<Participant> {
        let mut state = self.state.lock().unwrap();
        if state.sealed {
            return Err(Error::InvalidStatement);
        }
        state.active = state.active.checked_add(1).ok_or(Error::Exhausted)?;
        Ok(Participant {
            scope: Arc::clone(self),
            succeeded: false,
        })
    }

    fn writer_id(&self, partitioned: bool) -> Result<u64> {
        let mut state = self.state.lock().unwrap();
        if state.sealed || state.partitioned_writers.is_some_and(|mode| mode != partitioned) {
            return Err(Error::InvalidStatement);
        }
        state.partitioned_writers = Some(partitioned);
        state.next_writer = state.next_writer.checked_add(1).ok_or(Error::Exhausted)?;
        Ok(state.next_writer)
    }

    fn claim_tablet(&self, writer: u64, tablet: TabletId) -> Result<()> {
        let mut state = self.state.lock().unwrap();
        if state.cancelled || *state.tablet_writers.entry(tablet).or_insert(writer) != writer {
            return Err(Error::InvalidStatement);
        }
        Ok(())
    }

    pub(super) fn seal(&self, cancel: bool) {
        let mut state = self.state.lock().unwrap();
        state.sealed = true;
        state.cancelled |= cancel;
    }

    fn drain(&self) -> bool {
        let state = self.state.lock().unwrap();
        let state = self
            .changed
            .wait_while(state, |state| state.active != 0)
            .unwrap();
        state.cancelled
    }

    pub(super) fn check_write(&self) -> Result<()> {
        if self.state.lock().unwrap().cancelled {
            Err(Error::InvalidStatement)
        } else {
            Ok(())
        }
    }
}

struct Participant {
    scope: Arc<ParallelScope>,
    succeeded: bool,
}

impl Drop for Participant {
    fn drop(&mut self) {
        let mut state = self.scope.state.lock().unwrap();
        if !self.succeeded {
            state.sealed = true;
            state.cancelled = true;
        }
        state.active -= 1;
        if state.active == 0 {
            self.scope.changed.notify_all();
        }
    }
}

struct Access {
    engine: Arc<Engine>,
    tx: Transaction,
    statement: Statement,
    scope: Arc<ParallelScope>,
}

/// Coordinates the read view and decision for one parallel write statement.
pub struct ParallelStatement(Arc<Access>);

/// Holds one scheduled task group until its execution resources are released.
pub struct ParallelLaunch {
    access: Arc<Access>,
    participant: Participant,
    writer: bool,
}

/// Writes under the coordinator's statement. The coordinator decides its outcome.
pub struct WriteBranch {
    access: Arc<Access>,
    participant: Participant,
}

/// A parallel writer with ownership of its target Tablets and a local savepoint.
pub struct PartitionWriteBranch {
    writer: WriteBranch,
    id: u64,
    tablets: BTreeSet<TabletId>,
    savepoint: Option<BranchSavepoint>,
}

struct BranchSavepoint {
    redo: Vec<UndoRange>,
    locks: Option<BranchGrants>,
    views_valid: Arc<AtomicBool>,
}

impl BranchSavepoint {
    fn record_redo(&mut self, range: UndoRange) {
        if let Some(tail) = self.redo.last_mut() {
            if tail.through == range.after {
                tail.through = range.through;
                return;
            }
        }
        self.redo.push(range);
    }
}

pub(super) struct BranchRead {
    pub(super) tablets: BTreeSet<TabletId>,
    pub(super) input: Option<OwnWrites>,
    trial_valid: Option<Arc<AtomicBool>>,
}

impl BranchRead {
    pub(super) fn is_valid(&self) -> bool {
        self.trial_valid.as_ref().is_none_or(|valid| valid.load(Ordering::Acquire))
    }
}

impl ParallelStatement {
    pub fn register_launch(&self, writer: bool) -> Result<ParallelLaunch> {
        Ok(ParallelLaunch {
            participant: self.0.scope.enter()?,
            access: Arc::clone(&self.0),
            writer,
        })
    }

    fn cancel(&self) {
        self.0.scope.seal(true);
    }

    /// Release the workers and return write access to the coordinator while
    /// keeping the outer statement's rollback boundary.
    pub fn join(&self) -> Result<()> {
        let Access { tx, scope, .. } = &*self.0;
        scope.seal(false);
        if scope.drain() {
            return Err(Error::InvalidStatement);
        }
        let mut operation = tx.lock_operation()?;
        match &*operation {
            TransactionOperation::Parallel(active) if Arc::ptr_eq(active, scope) => {
                // An abort may have cancelled this scope during the drain.
                scope.check_write()?;
                *operation = TransactionOperation::Idle;
                Ok(())
            }
            _ => Err(Error::InvalidStatement),
        }
    }

    /// Finish worker execution, roll back the failed statement, and recheck its
    /// blocked lock for the caller that owns the request.
    pub fn finish_and_watch(self, rollback: bool) -> Result<Option<ParallelLockWait>> {
        let access = Arc::clone(&self.0);
        self.finish(rollback)?;
        let Some(blocked) = access.scope.state.lock().unwrap().blocked_lock.take() else {
            return Ok(None);
        };
        if blocked.deadline <= Instant::now() {
            return Err(TxFailure::TimedOut.into());
        }
        let keys: Vec<_> = blocked.keys.iter().map(AsRef::as_ref).collect();
        access.engine.watch_write_blocker(&access.tx, blocked.tablet, &keys).map(|watch| {
            watch.map(|release| ParallelLockWait {
                tablet: blocked.tablet,
                deadline: blocked.deadline,
                release,
            })
        })
    }

    pub fn finish(self, rollback: bool) -> Result<()> {
        let Access {
            engine,
            tx,
            statement,
            scope,
        } = &*self.0;
        scope.seal(rollback);
        let cancelled = scope.drain();
        let mut operation = tx.lock_operation()?;
        let TransactionOperation::Parallel(active) = &*operation else {
            return Err(Error::InvalidStatement);
        };
        if !Arc::ptr_eq(active, scope) {
            return Err(Error::InvalidStatement);
        }
        engine.end_statement_locked(tx, statement, rollback || cancelled)?;
        *operation = TransactionOperation::Idle;
        if cancelled && !rollback {
            Err(Error::InvalidStatement)
        } else {
            Ok(())
        }
    }
}

impl Drop for ParallelStatement {
    fn drop(&mut self) {
        self.cancel();
    }
}

impl ParallelLaunch {
    pub fn open_writer(&self) -> Result<WriteBranch> {
        self.open_branch(false).map(|(writer, _)| writer)
    }

    pub fn open_partition_writer(&self) -> Result<PartitionWriteBranch> {
        let (writer, id) = self.open_branch(true)?;
        Ok(PartitionWriteBranch {
            writer,
            id,
            tablets: BTreeSet::new(),
            savepoint: None,
        })
    }

    fn open_branch(&self, partitioned: bool) -> Result<(WriteBranch, u64)> {
        if !self.writer {
            return Err(Error::InvalidStatement);
        }
        let id = self.access.scope.writer_id(partitioned)?;
        let writer = WriteBranch {
            participant: self.access.scope.enter()?,
            access: Arc::clone(&self.access),
        };
        Ok((writer, id))
    }

    pub fn finish(mut self) {
        self.participant.succeeded = true;
    }
}

impl WriteBranch {
    pub fn statement_snapshot(&self) -> Result<Snapshot> {
        self.access.engine.statement_snapshot(&self.access.statement)
    }

    pub fn insert_batch(
        &self,
        target: impl Into<WriteTarget>,
        mutations: &[Mutation<'_>],
        base: InsertBase<'_>,
    ) -> Result<()> {
        let Access {
            engine,
            tx,
            statement,
            scope,
        } = &*self.access;
        let result = engine.insert_batch_inner(
            tx,
            target.into(),
            mutations,
            base,
            statement,
            Some(scope),
        );
        if result.is_err() {
            scope.seal(true);
        }
        result.map(|_| ())
    }

    /// Update or delete rows routed to this worker by the statement executor.
    pub fn write_batch(&self, target: impl Into<WriteTarget>, mutations: &[Mutation<'_>]) -> Result<()> {
        self.write_batch_inner(target.into(), mutations, None).map(|_| ())
    }

    pub fn write_batch_count(
        &self,
        target: impl Into<WriteTarget>,
        mutations: &[Mutation<'_>],
    ) -> Result<usize> {
        let mut affected_rows = 0;
        self.write_batch_inner(target.into(), mutations, Some(&mut affected_rows))?;
        Ok(affected_rows)
    }

    fn write_batch_inner(
        &self,
        target: WriteTarget,
        mutations: &[Mutation<'_>],
        affected_rows: Option<&mut usize>,
    ) -> Result<UndoRange> {
        let Access { engine, tx, statement, scope } = &*self.access;
        engine.apply_batch(
            tx, target, mutations, statement, WriteMode::Write, Some(scope), affected_rows,
        )
            .inspect_err(|_| scope.seal(true))
    }

    /// Reserve keys before re-probing a physical base with unstable uniqueness coverage.
    pub fn lock_keys(&self, target: impl Into<WriteTarget>, keys: &[&[u8]]) -> Result<()> {
        self.lock_keys_inner(target.into(), keys, None)
    }

    /// Remember the failed batch so the request owner can observe a release after draining.
    pub fn lock_keys_until(
        &self,
        target: impl Into<WriteTarget>,
        keys: &[&[u8]],
        deadline: Instant,
    ) -> Result<()> {
        self.lock_keys_inner(target.into(), keys, Some(deadline))
    }

    fn lock_keys_inner(&self, target: WriteTarget, keys: &[&[u8]], deadline: Option<Instant>) -> Result<()> {
        let Access { engine, tx, statement, scope } = &*self.access;
        let result = engine.reserve_rows(tx, statement, target, keys, RowLockMode::Update, Some(scope), None);
        if let Err(error) = &result {
            let mut state = scope.state.lock().unwrap();
            if let (Error::Outcome(TxFailure::Conflict), Some(deadline)) = (error, deadline) {
                state.blocked_lock.get_or_insert_with(|| BlockedLock {
                    tablet: target.tablet,
                    keys: keys.iter().map(|&key| Box::from(key)).collect(),
                    deadline,
                });
            }
            state.sealed = true;
            state.cancelled = true;
        }
        result
    }

    pub fn finish(mut self) {
        self.participant.succeeded = true;
    }
}

impl PartitionWriteBranch {
    fn claim(&mut self, target: WriteTarget) -> Result<()> {
        if !self.tablets.contains(&target.tablet) {
            let scope = &self.writer.access.scope;
            scope.claim_tablet(self.id, target.tablet).inspect_err(|_| scope.seal(true))?;
            self.tablets.insert(target.tablet);
        }
        Ok(())
    }

    pub fn begin_savepoint(&mut self) -> Result<()> {
        let Access { engine, tx, scope, .. } = &*self.writer.access;
        let _operation = engine.lock_write_operation(tx, Some(scope))?;
        if self.savepoint.is_some() {
            return Err(TxFailure::InvalidSavepoint.into());
        }
        self.savepoint = Some(BranchSavepoint {
            redo: Vec::new(),
            locks: None,
            views_valid: Arc::new(AtomicBool::new(true)),
        });
        Ok(())
    }

    pub fn finish_savepoint(&mut self, rollback: bool) -> Result<()> {
        let point = self.savepoint.take().ok_or(Error::Outcome(TxFailure::InvalidSavepoint))?;
        if !rollback {
            return Ok(());
        }
        point.views_valid.store(false, Ordering::Release);
        let Access { engine, tx, scope, .. } = &*self.writer.access;
        engine.undo_parallel_writes(tx, scope, &point).inspect_err(|_| scope.seal(true))
    }

    /// See the worker's own writes on its Tablets and the fixed input elsewhere.
    pub fn current_snapshot(&self) -> Result<Snapshot> {
        let Access { engine, tx, scope, statement } = &*self.writer.access;
        let _operation = engine.lock_write_operation(tx, Some(scope))?;
        let mut snapshot = engine.current_statement_snapshot(tx, statement)?;
        snapshot.branch = Some(Arc::new(BranchRead {
            tablets: self.tablets.clone(),
            input: statement.snapshot.view.transaction,
            trial_valid: self.savepoint.as_ref().map(|trial| Arc::clone(&trial.views_valid)),
        }));
        Ok(snapshot)
    }

    pub fn statement_snapshot(&self) -> Result<Snapshot> {
        self.writer.statement_snapshot()
    }

    /// A duplicate is a conflict to handle within this branch's savepoint.
    pub fn insert_batch(
        &mut self,
        target: impl Into<WriteTarget>,
        mutations: &[Mutation<'_>],
        base: InsertBase<'_>,
    ) -> Result<()> {
        let target = target.into();
        self.claim(target)?;
        let Access { engine, tx, statement, scope } = &*self.writer.access;
        let result = engine.insert_batch_inner(tx, target, mutations, base, statement, Some(scope));
        if result.is_err_and(|error| !matches!(error, Error::Outcome(TxFailure::DuplicateKey { .. }))) {
            scope.seal(true);
        }
        self.record_redo(result)
    }

    pub fn write_batch(&mut self, target: impl Into<WriteTarget>, mutations: &[Mutation<'_>]) -> Result<()> {
        self.write_batch_inner(target, mutations, None)
    }

    pub fn write_batch_count(
        &mut self,
        target: impl Into<WriteTarget>,
        mutations: &[Mutation<'_>],
    ) -> Result<usize> {
        let mut affected_rows = 0;
        self.write_batch_inner(target, mutations, Some(&mut affected_rows))?;
        Ok(affected_rows)
    }

    fn write_batch_inner(
        &mut self,
        target: impl Into<WriteTarget>,
        mutations: &[Mutation<'_>],
        affected_rows: Option<&mut usize>,
    ) -> Result<()> {
        let target = target.into();
        self.claim(target)?;
        let result = self.writer.write_batch_inner(target, mutations, affected_rows);
        self.record_redo(result)
    }

    fn record_redo(&mut self, result: Result<UndoRange>) -> Result<()> {
        let range = result?;
        if let Some(point) = &mut self.savepoint {
            point.record_redo(range);
        }
        Ok(())
    }

    pub fn lock_keys(&mut self, target: impl Into<WriteTarget>, keys: &[&[u8]]) -> Result<()> {
        let target = target.into();
        self.claim(target)?;
        let Access { engine, tx, statement, scope } = &*self.writer.access;
        let new_locks = self.savepoint.as_mut().map(|point| &mut point.locks);
        engine.reserve_rows(tx, statement, target, keys, RowLockMode::Update, Some(scope), new_locks)
            .inspect_err(|_| scope.seal(true))
    }

    pub fn finish(self) {
        if self.savepoint.is_none() {
            self.writer.finish();
        }
    }
}

impl Engine {
    fn undo_parallel_writes(
        &self,
        tx: &Transaction,
        scope: &Arc<ParallelScope>,
        point: &BranchSavepoint,
    ) -> Result<()> {
        let _operation = self.lock_write_operation(tx, Some(scope))?;
        let mut part = {
            let state = self.reader.state.read().unwrap();
            state.running()?;
            let entry = &state.transactions[&tx.id];
            if entry.outcome() != Outcome::Active {
                return Err(Error::Finished);
            }
            entry.part
        };
        for ranges in point.redo.chunks(log::max_branch_undo_ranges(self.wal.max_log_body_size())) {
            part = part.checked_add(1).ok_or(Error::Exhausted)?;
            let apply = self.append(self.encode_log(tx.id, part, Event::BranchUndo(ranges))?)?;
            let mut state = self.reader.state.write().unwrap();
            state.include_wal_change(apply.position().scn);
            state.transactions.records.mark(tx.id);
            let entry = state.transactions.get_mut(&tx.id).unwrap();
            for range in ranges {
                entry.undo(range.after, range.through);
            }
            entry.part = part;
            drop(state);
            self.check_append(apply.mark_applied())?;
        }
        if !point.redo.is_empty() || point.locks.is_some() {
            let mut state = self.reader.state.write().unwrap();
            if let Some(branch) = &point.locks { state.release_branch_row_locks(tx.id, branch); }
            state.live.lock_waits.notify_release(tx.id);
        }
        Ok(())
    }

    pub fn enable_parallel(
        self: &Arc<Self>,
        tx: &Transaction,
        statement: &Statement,
    ) -> Result<ParallelStatement> {
        self.reader.check_owner(&tx.owner)?;
        if tx.is_read_only() {
            return Err(TxFailure::ReadOnly.into());
        }
        let mut operation = self.lock_active_operation(tx)?;
        let state = self.reader.state.read().unwrap();
        self.validate_statement(&state, tx.id, statement)?;
        let entry = &state.transactions[&tx.id];
        if entry.view_clock() != statement.boundary.index
            || statement.snapshot.view.transaction.map(|own| own.sequence) != Some(entry.current_sequence())
        {
            return Err(Error::InvalidStatement);
        }
        let scope = Arc::new(ParallelScope::default());
        *operation = TransactionOperation::Parallel(Arc::clone(&scope));
        Ok(ParallelStatement(Arc::new(Access {
            engine: Arc::clone(self),
            tx: Transaction {
                owner: Arc::clone(&tx.owner),
                id: tx.id,
                isolation: tx.isolation,
                read_only: tx.read_only,
                read_only_scope: std::sync::atomic::AtomicU64::new(u64::MAX),
                writer_id: std::sync::atomic::AtomicU64::new(tx.writer_id.load(std::sync::atomic::Ordering::Acquire)),
                deadline: tx.deadline,
                lock_timeout: tx.lock_timeout,
                cancelled: tx.cancelled.clone(),
                statement_deadline: tx.statement_deadline,
                operation: Arc::clone(&tx.operation),
            },
            statement: Statement {
                assist: Default::default(),
                temporary: Default::default(),
                snapshot: statement.snapshot.clone(),
                boundary: Savepoint {
                    owner: Arc::clone(&statement.boundary.owner),
                    tx: statement.boundary.tx,
                    index: statement.boundary.index,
                },
            },
            scope,
        })))
    }
}
