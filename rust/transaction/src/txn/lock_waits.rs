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
    sync::{Arc, Condvar, Mutex, Weak, atomic::{AtomicBool, Ordering}},
    time::{Duration, Instant},
};

use super::{
    Decision, Engine, Error, LockObject, ObjectLock, ObjectLockAction, ObjectLockMode, ObjectLockOwner,
    ObjectLockUpdate, Outcome, Result, SchemaLockMode, SchemaResource, State, StorageEffect, Transaction, OperationHandle, TransactionOperation,
    TxId,
};

/// Observe a live writer's next release. Recheck the write after a release.
#[derive(Clone)]
pub struct LockRelease(Arc<WaitEdge>);

impl std::fmt::Debug for LockRelease {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("LockRelease").field("holder", &self.holder()).finish()
    }
}

#[derive(Clone, Copy)]
pub(super) enum WaitEnd {
    Cancelled,
    Expired,
}

struct WaitEdge {
    holder: TxId,
    waiter_operation: Arc<OperationHandle>,
    released: Arc<LockReleaseSignal>,
    cancelled: AtomicBool,
}

impl LockRelease {
    pub fn holder(&self) -> TxId {
        self.0.holder
    }

    pub fn is_ready(&self) -> bool {
        // SQL already parked this statement with its own lock deadline.
        // Expiring its transaction rolls back writes without shortening that wait.
        self.0.cancelled.load(Ordering::Acquire)
            || self.0.released.is_ready()
    }
    /// Wait for the holder to release locks or the watch to be cancelled.
    pub fn wait(&self, timeout: Duration) -> bool {
        self.0.released.wait_until(timeout, || self.0.cancelled.load(Ordering::Acquire))
    }

}

#[derive(Default)]
struct LockReleaseSignal {
    released: Mutex<bool>,
    ready: Condvar,
}

impl LockReleaseSignal {
    fn notify(&self) {
        *self.released.lock().unwrap() = true;
        self.ready.notify_all();
    }

    fn is_ready(&self) -> bool {
        *self.released.lock().unwrap()
    }

    fn wait(&self, timeout: Duration) -> bool {
        self.wait_until(timeout, || false)
    }

    fn wait_until(&self, timeout: Duration, cancelled: impl Fn() -> bool) -> bool {
        let notified = self.released.lock().unwrap();
        let (ready, _) = self.ready.wait_timeout_while(notified, timeout, |ready| !*ready && !cancelled()).unwrap();
        *ready || cancelled()
    }
}

// Process-local wait graph and object-lock queue, protected by the transaction State lock.
#[derive(Default)]
pub(super) struct LockWaits {
    object_lock_waiters: BTreeMap<(u8, u64), (TxId, Vec<(LockObject, ObjectLockMode)>)>,
    object_lock_ticket: u64,
    object_locks_changed: Arc<LockReleaseSignal>,
    schema_lock_waiters: BTreeSet<TxId>,
    schema_locks_changed: Arc<LockReleaseSignal>,
    release_watches: BTreeMap<TxId, Weak<LockReleaseSignal>>,
    waits: BTreeMap<TxId, Weak<WaitEdge>>,
}

impl LockWaits {
    fn waiting_edge(&self, tx: TxId) -> Option<Arc<WaitEdge>> {
        self.waits
            .get(&tx)
            .and_then(Weak::upgrade)
            .filter(|edge| !edge.released.is_ready())
    }

    pub(super) fn notify_release(&mut self, holder: TxId) {
        if let Some(signal) = self.release_watches.remove(&holder).and_then(|weak| weak.upgrade()) {
            signal.notify();
        }
        self.notify_write_admission_waiters(holder);
    }

    pub(super) fn notify_write_admission_waiters(&mut self, holder: TxId) {
        self.notify_object_lock_waiters();
        if self.schema_lock_waiters.contains(&holder) {
            self.notify_schema_lock_waiters();
        }
    }

    pub(super) fn wake_all(&mut self) {
        self.waits.clear();
        for watch in std::mem::take(&mut self.release_watches).into_values() {
            if let Some(signal) = watch.upgrade() {
                signal.notify();
            }
        }
        self.notify_object_lock_waiters();
        self.notify_schema_lock_waiters();
    }

    fn notify_object_lock_waiters(&mut self) {
        if !self.object_lock_waiters.is_empty() {
            std::mem::take(&mut self.object_locks_changed).notify();
        }
    }

    pub(super) fn notify_schema_lock_waiters(&mut self) {
        // The waiter clones the signal under the same State lock that releases
        // schema locks. An unshared signal has no waiter capable of missing a wake.
        if Arc::strong_count(&self.schema_locks_changed) > 1 {
            std::mem::take(&mut self.schema_locks_changed).notify();
        }
    }

    pub(super) fn finish(&mut self, tx: TxId, reason: WaitEnd) {
        let edge = self.waits.remove(&tx);
        if let (WaitEnd::Cancelled, Some(edge)) = (reason, edge.and_then(|edge| edge.upgrade())) {
            // Synchronize cancellation with the transition into Condvar::wait.
            let _notification = edge.released.released.lock().unwrap();
            edge.cancelled.store(true, Ordering::Release);
            edge.released.ready.notify_all();
        }
        self.notify_release(tx);
    }

    pub(super) fn needs_finish(&self, tx: TxId) -> bool {
        !self.object_lock_waiters.is_empty() || self.schema_lock_waiters.contains(&tx)
            || self.release_watches.contains_key(&tx) || self.waits.contains_key(&tx)
    }

    pub(super) fn objects_idle(&self) -> bool {
        self.object_lock_waiters.is_empty()
    }

    pub(super) fn has_conflicting_request(&self, tx: TxId, object: LockObject, mode: ObjectLockMode) -> bool {
        self.object_lock_waiters.values().any(|(owner, locks)| {
            *owner != tx && locks.iter().any(|&(target, requested)| target == object && !requested.compatible(mode))
        })
    }

    fn register(&mut self, tx: &Transaction, holder: TxId) -> LockRelease {
        let entry = self.release_watches.entry(holder).or_default();
        let released = entry.upgrade().unwrap_or_else(|| {
            let released = Arc::new(LockReleaseSignal::default());
            *entry = Arc::downgrade(&released);
            released
        });
        let edge = Arc::new(WaitEdge {
            holder,
            waiter_operation: Arc::clone(&tx.operation),
            released,
            cancelled: AtomicBool::new(false),
        });
        self.waits.insert(tx.id, Arc::downgrade(&edge));
        LockRelease(edge)
    }
}

impl State {
    fn deadlock_victim(
        &self,
        waiter: TxId,
        mut holder: TxId,
    ) -> Option<(TxId, Option<Arc<WaitEdge>>)> {
        let mut victim = (waiter, None);
        // Registered edges are acyclic. Transaction IDs follow admission order.
        while holder != waiter {
            if let Some(child) = self.suspended_child(holder) {
                // The parent runs no statement while the child is active.
                // A SQL worker can only unwind a transaction with a real wait.
                holder = child;
                continue;
            }
            let edge = self.live.lock_waits.waiting_edge(holder)?;
            if holder > victim.0 {
                victim = (holder, Some(Arc::clone(&edge)));
            }
            holder = edge.holder;
        }
        Some(victim)
    }

    fn suspended_child(&self, parent: TxId) -> Option<TxId> {
        let child = self.transactions.get(&parent)?.workspace().suspended_on?;
        (self.transactions.get(&child)?.outcome() == Outcome::Active).then_some(child)
    }
}

impl Engine {
    /// Reserve a schema resource until the transaction is decided, waiting at
    /// most `timeout` for a conflicting holder to release.
    pub fn wait_for_schema_lock(
        &self,
        tx: &Transaction,
        resource: SchemaResource,
        mode: SchemaLockMode,
        timeout: Duration,
    ) -> Result<()> {
        self.reader.check_owner(&tx.owner)?;
        if tx.read_only {
            return Err(TxFailure::ReadOnly.into());
        }
        let started = Instant::now();
        let mut registered = false;
        let result = loop {
            let attempt = (|| {
                let _operation = self.lock_active_operation(tx)?;
                let mut state = self.reader.state.write().unwrap();
                state.running()?;
                if state.transactions[&tx.id].outcome() != Outcome::Active {
                    return Err(Error::Finished);
                }
                self.wal.check_local_append_enabled().map_err(Error::Wal)?;
                match Self::acquire_schema_lock(&mut state, tx.id, resource, mode) {
                    Err(Error::Outcome(TxFailure::Conflict)) if !timeout.is_zero() => {
                        let waits = &mut state.live.lock_waits;
                        if !registered {
                            if !waits.schema_lock_waiters.insert(tx.id) {
                                return Err(TxFailure::Conflict.into());
                            }
                            registered = true;
                        }
                        Ok(Some(Arc::clone(&waits.schema_locks_changed)))
                    }
                    result => result.map(|()| None),
                }
            })();
            match attempt {
                Ok(Some(signal)) => {
                    if !signal.wait(timeout.saturating_sub(started.elapsed())) || started.elapsed() >= timeout {
                        break Err(Error::Outcome(TxFailure::Conflict));
                    }
                }
                Ok(None) => break Ok(()),
                Err(error) => break Err(error),
            }
        };
        if registered {
            self.reader.state.write().unwrap().live.lock_waits.schema_lock_waiters.remove(&tx.id);
        }
        result
    }

    /// Register that a suspended transaction is waiting for a new autonomous child.
    /// The dependency ends with the child's decision. Only a transaction with an
    /// actual lock wait can become a deadlock victim through this relationship.
    pub fn register_suspended_parent(&self, child: &Transaction, parent: TxId) -> Result<()> {
        self.reader.check_owner(&child.owner)?;
        let _operation = self.lock_active_operation(child)?;
        let mut state = self.reader.state.write().unwrap();
        state.running()?;
        if parent >= child.id
            || state.transactions.get(&parent).is_none_or(|entry| entry.outcome() != Outcome::Active)
            || state.transactions[&child.id].outcome() != Outcome::Active
            || state.live.lock_waits.waiting_edge(parent).is_some()
            || state.live.lock_waits.waiting_edge(child.id).is_some()
            || state.suspended_child(child.id).is_some()
            || state.suspended_child(parent).is_some_and(|existing| existing != child.id)
        {
            return Err(TxFailure::Conflict.into());
        }
        state.transactions.get_mut(&parent).unwrap().workspace_mut().suspended_on = Some(child.id);
        Ok(())
    }

    pub(super) fn watch_row_blocker(
        &self,
        tx: &Transaction,
        find_blocker: impl Fn(&State) -> Result<Option<TxId>>,
    ) -> Result<Option<LockRelease>> {
        self.reader.check_owner(&tx.owner)?;
        let _operation = self.lock_active_operation(tx)?;
        loop {
            let mut state = self.reader.state.write().unwrap();
            if state.suspended_child(tx.id).is_some() {
                return Err(TxFailure::Conflict.into());
            }
            let Some(holder) = find_blocker(&state)? else {
                return Ok(None);
            };
            if let Some(edge) = state.live.lock_waits.waiting_edge(tx.id) {
                return if edge.holder == holder {
                    Ok(Some(LockRelease(edge)))
                } else {
                    Err(Error::Outcome(TxFailure::Conflict))
                };
            }
            match state.deadlock_victim(tx.id, holder) {
                None => return Ok(Some(state.live.lock_waits.register(tx, holder))),
                Some((victim, None)) => {
                    drop(state);
                    self.decide_locked(victim, Decision::Abort, WaitEnd::Cancelled)?;
                    return Err(TxFailure::Deadlock.into());
                }
                Some((victim, Some(edge))) => {
                    // The waiting transaction ordinarily has no operation in flight.
                    // Do not wait for its operation lock while holding the state lock.
                    let mut operation = edge.waiter_operation.state.try_lock().map_err(|_| TxFailure::Conflict)?;
                    if !matches!(*operation, TransactionOperation::Idle | TransactionOperation::Unmodified(_)) {
                        return Err(TxFailure::Conflict.into());
                    }
                    drop(state);
                    self.decide_locked(victim, Decision::Abort, WaitEnd::Cancelled)?;
                    *operation = TransactionOperation::DeadlockVictim;
                    // The abort might have changed the keys and the wait graph.
                }
            }
        }
    }

    /// Wait for a batch until it can be granted atomically. Among overlapping
    /// incompatible batches, smaller priority values run first, then FIFO.
    pub fn wait_for_object_locks(
        &self,
        tx: &Transaction,
        locks: Vec<(LockObject, ObjectLockMode)>,
        owner: ObjectLockOwner,
        match_held_owner: bool,
        durable: Option<ObjectLockAction>,
        priority: u8,
        timeout: Duration,
    ) -> Result<()> {
        self.reader.check_owner(&tx.owner)?;
        if tx.read_only {
            return Err(TxFailure::ReadOnly.into());
        }
        if locks.is_empty() {
            return Err(Error::InvalidBatch);
        }
        let started = Instant::now();
        let effect = if let Some(action) = durable {
            let durable_locks: Vec<_> = locks.iter().map(|&(object, mode)| ObjectLock { object, owner, mode }).collect();
            Some(ObjectLockUpdate::encode(&durable_locks, action)?)
        } else {
            None
        };
        let mut ticket = None;
        let result = loop {
            let attempt = (|| {
                let _operation = self.lock_active_operation(tx)?;
                let mut state = self.reader.state.write().unwrap();
                state.running()?;
                if ticket.is_some() && started.elapsed() >= timeout {
                    return Err(TxFailure::Conflict.into());
                }
                let waits = &state.live.lock_waits;
                let order = ticket.unwrap_or((priority, waits.object_lock_ticket));
                let release = durable == Some(ObjectLockAction::Release);
                let blocked = !release && waits.object_lock_waiters.range(..order).any(|(_, (other, waiting))| {
                    *other != tx.id && locks.iter().any(|&(object, mode)| {
                        let already_held = durable.is_none() && state.live.transient_object_locks.get(&tx.id).is_some_and(|held| {
                            held.iter().any(|&(target, granted)| target == object && granted.covers(mode))
                        });
                        !already_held && waiting.iter().any(|&(target, requested)| {
                            target == object && !mode.compatible(requested)
                        })
                    })
                });
                let result = if blocked {
                    Err(Error::Outcome(TxFailure::Conflict))
                } else if let Some(effect) = &effect {
                    self.stage_effect(&mut state, tx.id, StorageEffect { kind: effect.kind, payload: &effect.payload })
                } else {
                    Self::acquire_transient_locks(&mut state, tx.id, &locks, match_held_owner.then_some(owner))
                };
                if result != Err(Error::Outcome(TxFailure::Conflict)) || timeout.is_zero() {
                    return result.map(|()| None);
                }
                let waits = &mut state.live.lock_waits;
                if ticket.is_none() {
                    waits.object_lock_ticket = waits.object_lock_ticket.checked_add(1).ok_or(Error::Exhausted)?;
                    let claims = if release { Vec::new() } else { locks.clone() };
                    waits.object_lock_waiters.insert(order, (tx.id, claims));
                    ticket = Some(order);
                }
                Ok(Some(Arc::clone(&waits.object_locks_changed)))
            })();
            match attempt {
                Ok(Some(signal)) => {
                    signal.wait(timeout.saturating_sub(started.elapsed()));
                }
                Ok(None) => break Ok(()),
                Err(error) => break Err(error),
            }
        };
        if let Some(ticket) = ticket {
            let mut state = self.reader.state.write().unwrap();
            state.live.lock_waits.object_lock_waiters.remove(&ticket);
            state.live.lock_waits.notify_object_lock_waiters();
        }
        result
    }
}
