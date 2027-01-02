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

mod advisory;
pub use advisory::{AdvisoryKey, AdvisoryScope};

use error::transaction::Failure as TxFailure;
use std::{
    num::NonZeroU64,
    collections::{BTreeMap, BTreeSet},
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Condvar, Mutex, Weak,
    },
    time::{Duration, Instant},
};

use super::{HeldObjectLock, TabletId, TabletWriteReservation, WriteReservationId, SNAPSHOT_SHARDS,
    Decision, Engine, Error, LockObject, ObjectLock, ObjectLockAction, ObjectLockKind,
    ObjectLockMode, ObjectLockOwner, ObjectLockUpdate, Outcome, Result,
    SchemaLockMode, SchemaResource, Publication, StorageEffect, Transaction, TransactionOperation, TxId,
};

/// Observe a live writer's next release. Recheck the write after a release.
#[derive(Clone)]
pub struct LockRelease(Arc<WaitEdge>);

impl std::fmt::Debug for LockRelease {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("LockRelease")
            .field("holder", &self.holder())
            .finish()
    }
}

#[derive(Clone, Copy)]
pub(super) enum WaitEnd {
    Cancelled,
    Expired,
}

struct WaitEdge {
    holder: TxId,
    since: std::time::SystemTime,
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
        self.0.cancelled.load(Ordering::Acquire) || self.0.released.is_ready()
    }
    /// Wait for the holder to release locks or the watch to be cancelled.
    pub fn wait(&self, timeout: Duration) -> bool {
        self.0
            .released
            .wait_until(timeout, || self.0.cancelled.load(Ordering::Acquire))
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
        let (ready, _) = self
            .ready
            .wait_timeout_while(notified, timeout, |ready| !*ready && !cancelled())
            .unwrap();
        *ready || cancelled()
    }
}

struct ObjectWait {
    tx: TxId,
    claims: Vec<(LockObject, ObjectLockMode)>,
    since: std::time::SystemTime,
}

#[derive(Default)]
struct SchemaLocks {
    grants: BTreeMap<TxId, BTreeMap<SchemaResource, SchemaLockMode>>,
    waiters: BTreeSet<TxId>,
    changed: Arc<LockReleaseSignal>,
}

impl SchemaLocks {
    fn acquire(
        &mut self,
        tx: TxId,
        resource: SchemaResource,
        mode: SchemaLockMode,
    ) -> Result<()> {
        if self.grants.iter().any(|(&owner, locks)| {
            owner != tx
                && locks.get(&resource).is_some_and(|&held| {
                    mode == SchemaLockMode::Exclusive || held == SchemaLockMode::Exclusive
                })
        }) {
            return Err(TxFailure::Conflict.into());
        }
        let held = self.grants
            .entry(tx)
            .or_default()
            .entry(resource)
            .or_insert(mode);
        if mode == SchemaLockMode::Exclusive {
            *held = mode;
        }
        Ok(())
    }

    fn notify(&mut self) {
        // The waiter clones the signal under the same mutex that releases
        // schema locks. An unshared signal has no waiter capable of missing a wake.
        if Arc::strong_count(&self.changed) > 1 {
            std::mem::take(&mut self.changed).notify();
        }
    }
}

// Object batches and their FIFO queue change under the publication barrier.
// Schema grants and row waits can change concurrently on its shared side.
#[derive(Default)]
pub(crate) struct LockManager {
    pub(crate) held_write_reservations: BTreeMap<TabletId, WriteReservationId>,
    pub(crate) held_object_locks: BTreeMap<ObjectLock, HeldObjectLock>,
    pub(super) statement_readers: [Mutex<Vec<NonZeroU64>>; SNAPSHOT_SHARDS],
    pub(super) tablet_write_reservations: BTreeMap<TabletId, TabletWriteReservation>,
    pub(super) advisory: advisory::AdvisoryLocks,
    object_lock_waiters: BTreeMap<(u8, u64), ObjectWait>,
    object_lock_ticket: u64,
    object_locks_changed: Arc<LockReleaseSignal>,
    pub(super) transient_object_locks: BTreeMap<TxId, Vec<(LockObject, ObjectLockMode)>>,
    pub(super) object_lock_transactions: BTreeSet<TxId>,
    schema: Mutex<SchemaLocks>,
    rows: Mutex<RowWaitGraph>,
}

// Hold the publication barrier before this mutex. The shared barrier keeps
// the observed holder from releasing its grant. The mutex makes cycle
// detection and registration one operation across concurrent waiters.
#[derive(Default)]
struct RowWaitGraph {
    release_watches: BTreeMap<TxId, Weak<LockReleaseSignal>>,
    waits: BTreeMap<TxId, Weak<WaitEdge>>,
}

impl RowWaitGraph {
    fn waiting_edge(&self, tx: TxId) -> Option<Arc<WaitEdge>> {
        self.waits
            .get(&tx)
            .and_then(Weak::upgrade)
            .filter(|edge| !edge.released.is_ready())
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
            since: std::time::SystemTime::now(),
            released,
            cancelled: AtomicBool::new(false),
        });
        self.waits.insert(tx.id, Arc::downgrade(&edge));
        LockRelease(edge)
    }
}

impl LockManager {
    pub(super) fn notify_release(&mut self, holder: TxId) {
        if let Some(signal) = self.rows.get_mut().unwrap()
            .release_watches
            .remove(&holder)
            .and_then(|weak| weak.upgrade())
        {
            signal.notify();
        }
        self.notify_write_admission_waiters(holder);
    }

    pub(super) fn notify_write_admission_waiters(&mut self, holder: TxId) {
        self.notify_object_lock_waiters();
        let schema = self.schema.get_mut().unwrap();
        if schema.waiters.contains(&holder) {
            schema.notify();
        }
    }

    pub(super) fn wake_all(&mut self) {
        self.advisory.notify();
        let rows = self.rows.get_mut().unwrap();
        rows.waits.clear();
        for watch in std::mem::take(&mut rows.release_watches).into_values() {
            if let Some(signal) = watch.upgrade() {
                signal.notify();
            }
        }
        self.notify_object_lock_waiters();
        self.schema.get_mut().unwrap().notify();
    }

    pub(super) fn notify_object_lock_waiters(&mut self) {
        if !self.object_lock_waiters.is_empty() {
            std::mem::take(&mut self.object_locks_changed).notify();
        }
    }

    pub(super) fn finish(&mut self, tx: TxId, reason: WaitEnd) {
        let schema = self.schema.get_mut().unwrap();
        if schema.grants.remove(&tx).is_some() {
            schema.notify();
        }
        self.object_lock_transactions.remove(&tx);
        self.transient_object_locks.remove(&tx);
        self.advisory.finish(tx);
        let edge = self.rows.get_mut().unwrap().waits.remove(&tx);
        if let (WaitEnd::Cancelled, Some(edge)) = (reason, edge.and_then(|edge| edge.upgrade())) {
            // Synchronize cancellation with the transition into Condvar::wait.
            let _notification = edge.released.released.lock().unwrap();
            edge.cancelled.store(true, Ordering::Release);
            edge.released.ready.notify_all();
        }
        self.notify_release(tx);
    }

    pub(super) fn holds_schema(&self, tx: TxId) -> bool {
        self.schema.lock().unwrap().grants.contains_key(&tx)
    }

    pub(super) fn needs_finish(&self, tx: TxId) -> bool {
        // Row waits and schema requests consume Unmodified before registering.
        // Incoming watches are checked under the holder’s read mutex.
        !self.object_lock_waiters.is_empty()
            || self.advisory.count(tx) != 0
    }

    pub(super) fn objects_idle(&self) -> bool {
        self.object_lock_waiters.is_empty()
    }

    pub(super) fn has_conflicting_request(
        &self,
        tx: TxId,
        object: LockObject,
        mode: ObjectLockMode,
    ) -> bool {
        self.object_lock_waiters.values().any(|wait| {
            wait.tx != tx
                && wait.claims
                    .iter()
                    .any(|&(target, requested)| target == object && !requested.compatible(mode))
        })
    }
}

impl Publication {
    // A transaction can be waiting for either a row or a batch of objects.
    // Follow live owners and earlier incompatible queue entries under Publication.
    fn local_blockers<'a>(
        &'a self,
        requests: &'a [(LockObject, ObjectLockMode)],
    ) -> impl Iterator<Item = TxId> + 'a {
        requests
            .iter()
            .flat_map(|&(obj, mode)| self.relation_blockers(obj, mode))
    }

    fn already_holds(&self, tx: TxId, object: LockObject, mode: ObjectLockMode) -> bool {
        self.transactions[&tx].has_relation_lock(object, |held| held.covers(mode))
            || self.locks.transient_object_locks.get(&tx).is_some_and(|locks| {
                locks.iter().any(|&(target, held)| target == object && held.covers(mode))
            })
    }

    // Report immediate owners from the same graph used by deadlock detection.
    fn blockers(&self, rows: &RowWaitGraph, id: TxId, owners: &mut Vec<TxId>) {
        self.advisory_blockers(id, owners);
        let waits = &self.locks;
        if let Some(child) = self.suspended_child(id) {
            owners.push(child);
        }
        if let Some(edge) = rows.waiting_edge(id) {
            owners.push(edge.holder);
        }
        if let Some((order, wait)) = waits
            .object_lock_waiters
            .iter()
            .find(|(_, wait)| wait.tx == id)
        {
            let requests = &wait.claims;
            let conflicts = |held: &[(LockObject, ObjectLockMode)]| {
                requests.iter().any(|&(obj, mode)| {
                    held.iter()
                        .any(|&(other, granted)| obj == other && !mode.compatible(granted))
                })
            };
            owners.extend(self.local_blockers(requests).filter(|&owner| owner != id));
            for (&owner, held) in &self.locks.transient_object_locks {
                if owner != id && conflicts(held) {
                    owners.push(owner);
                }
            }
            for (_, earlier) in waits.object_lock_waiters.range(..*order) {
                if earlier.tx != id && conflicts(&earlier.claims) {
                    owners.push(earlier.tx);
                }
            }
        }
    }

    fn reaches_waiter(&self, target: TxId, first: TxId) -> bool {
        self.reaches_waiter_with(&self.locks.rows.lock().unwrap(), target, first)
    }

    fn reaches_waiter_with(&self, rows: &RowWaitGraph, target: TxId, first: TxId) -> bool {
        // Without queued object locks the live wait graph consists of acyclic
        // chains. Follow the single blocker without allocating a traversal set.
        if self.locks.objects_idle() && self.locks.advisory.idle() {
            let mut id = first;
            while id != target {
                if let Some(child) = self.suspended_child(id) {
                    id = child;
                } else if let Some(edge) = rows.waiting_edge(id) {
                    id = edge.holder;
                } else {
                    return false;
                }
            }
            return true;
        }

        let mut pending = vec![first];
        let mut seen = BTreeSet::new();
        while let Some(id) = pending.pop() {
            if id == target {
                return true;
            }
            if !seen.insert(id) {
                continue;
            }
            self.blockers(rows, id, &mut pending);
        }
        false
    }

    fn suspended_child(&self, parent: TxId) -> Option<TxId> {
        let child = self.transactions.get(&parent)?.workspace().suspended_on?;
        (self.transactions.get(&child)?.outcome() == Outcome::Active).then_some(child)
    }
}

impl super::Snapshot {
    pub fn lock_activity(&self) -> Result<super::LockSnapshot> {
        let state = self.handles.reader.state.read().unwrap();
        state.running()?;
        let mut snapshot = super::LockSnapshot::default();
        let rows = state.locks.rows.lock().unwrap();
        for (&id, entry) in state.transactions.active_entries() {
            let workspace = entry.workspace();
            let client_id = workspace.client_id;
            if client_id == 0 || entry.outcome() != Outcome::Active {
                continue;
            }
            let waiting_for = rows.waiting_edge(id).map(|edge| (edge.holder, edge.since));
            snapshot.owners.push(super::LockOwner { id, client_id, waiting_for });
            let mut record = |object, mode, fast_path, waiting_since| {
                snapshot.objects.push(super::LockActivity {
                    id, client_id, object, mode, fast_path, waiting_since,
                });
            };
            for &(key, mode) in &entry.read_state().relations {
                let object = LockObject { kind: ObjectLockKind::Table, id: key };
                record(object, mode, true, None);
            }
            if let Some(locks) = state.locks.transient_object_locks.get(&id) {
                for &(object, mode) in locks {
                    record(object, mode, false, None);
                }
            }
        }
        for wait in state.locks.object_lock_waiters.values() {
            let Some(entry) = state.transactions.get(&wait.tx) else { continue };
            let client_id = entry.workspace().client_id;
            if client_id == 0 || entry.outcome() != Outcome::Active {
                continue;
            }
            for &(object, mode) in &wait.claims {
                snapshot.objects.push(super::LockActivity {
                    id: wait.tx, client_id, object, mode, fast_path: false,
                    waiting_since: Some(wait.since),
                });
            }
        }
        snapshot.advisory = state.locks.advisory.activity();
        Ok(snapshot)
    }

}

impl Engine {
    /// Take one consistent snapshot of queued lock requests. A release watch
    /// without a waiting transaction is not a lock wait.
    pub fn lock_waiting_clients(&self) -> BTreeMap<u32, super::LockWaitKind> {
        use super::LockWaitKind;
        let state = self.reader.state.read().unwrap();
        let waits = &state.locks;
        let mut clients = BTreeMap::new();
        let mut record = |id: TxId, kind| {
            if let Some(entry) = state.transactions.get(&id).filter(|e| e.outcome() == Outcome::Active) {
                let client = entry.workspace().client_id;
                if client != 0 {
                    clients.insert(client, kind);
                }
            }
        };
        let rows = waits.rows.lock().unwrap();
        for &id in rows.waits.keys() {
            if rows.waiting_edge(id).is_some() {
                record(id, LockWaitKind::Transaction);
            }
        }
        for wait in waits.object_lock_waiters.values() {
            let relation = wait.claims.iter().all(|(obj, _)| obj.kind == ObjectLockKind::Table);
            record(wait.tx, if relation { LockWaitKind::Relation } else { LockWaitKind::Object });
        }
        for &id in &waits.schema.lock().unwrap().waiters {
            record(id, LockWaitKind::Object);
        }
        for id in waits.advisory.waiting_transactions() {
            record(id, LockWaitKind::Advisory);
        }
        clients
    }

    pub fn blocking_clients(&self, client: u32) -> BTreeSet<u32> {
        let state = self.reader.state.read().unwrap();
        let mut clients = BTreeSet::new();
        let mut owners = Vec::new();
        let rows = state.locks.rows.lock().unwrap();
        for (&id, entry) in state.transactions.active_entries() {
            if entry.outcome() == Outcome::Active && entry.workspace().client_id == client {
                // Session advisory locks can survive their granting transaction.
                clients.extend(state.locks.advisory.blocking_clients(id));
                state.blockers(&rows, id, &mut owners);
            }
        }
        clients.extend(owners.into_iter().filter_map(|owner| {
            state.transactions.get(&owner).map(|entry| entry.workspace().client_id)
        }));
        clients.remove(&client);
        clients.remove(&0);
        clients
    }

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
        if tx.is_read_only() {
            return Err(TxFailure::ReadOnly.into());
        }
        let started = Instant::now();
        let mut registered = false;
        let result = loop {
            let attempt = (|| {
                let _operation = self.lock_active_operation(tx)?;
                let state = self.reader.state.read().unwrap();
                state.running()?;
                if state.transactions[&tx.id].outcome() != Outcome::Active {
                    return Err(Error::Finished);
                }
                self.wal.check_local_append_enabled().map_err(Error::Wal)?;
                let mut schema = state.locks.schema.lock().unwrap();
                match schema.acquire(tx.id, resource, mode) {
                    Err(Error::Outcome(TxFailure::Conflict)) if !timeout.is_zero() => {
                        if !registered {
                            if !schema.waiters.insert(tx.id) {
                                return Err(TxFailure::Conflict.into());
                            }
                            registered = true;
                        }
                        Ok(Some(Arc::clone(&schema.changed)))
                    }
                    result => result.map(|()| None),
                }
            })();
            match attempt {
                Ok(Some(signal)) => {
                    if !signal.wait(timeout.saturating_sub(started.elapsed()))
                        || started.elapsed() >= timeout
                    {
                        break Err(Error::Outcome(TxFailure::Conflict));
                    }
                }
                Ok(None) => break Ok(()),
                Err(error) => break Err(error),
            }
        };
        if registered {
            self.reader
                .state
                .read()
                .unwrap()
                .locks
                .schema.lock().unwrap().waiters
                .remove(&tx.id);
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
            || state
                .transactions
                .get(&parent)
                .is_none_or(|entry| entry.outcome() != Outcome::Active)
            || state.transactions[&child.id].outcome() != Outcome::Active
            || state.locks.rows.get_mut().unwrap().waiting_edge(parent).is_some()
            || state.locks.rows.get_mut().unwrap().waiting_edge(child.id).is_some()
            || state.suspended_child(child.id).is_some()
            || state
                .suspended_child(parent)
                .is_some_and(|existing| existing != child.id)
        {
            return Err(TxFailure::Conflict.into());
        }
        state
            .transactions
            .get_mut(&parent)
            .unwrap()
            .workspace_mut()
            .suspended_on = Some(child.id);
        Ok(())
    }

    /// Wait for the current conflicting holders without queuing a lock
    /// request that would prevent new compatible work from passing.
    pub fn wait_for_relation_holders(
        &self, tx: &Transaction, relation: std::num::NonZeroU64, mode: ObjectLockMode,
    ) -> Result<()> {
        self.wait_for_holders(tx, relation, mode, None)
    }

    pub(super) fn wait_for_holders(
        &self, tx: &Transaction, relation: std::num::NonZeroU64, mode: ObjectLockMode,
        source: Option<crate::mvcc::TabletId>,
    ) -> Result<()> {
        let start = Instant::now();
        self.reader.check_owner(&tx.owner)?;
        let object = LockObject { kind: ObjectLockKind::Table, id: relation };
        let conflicts = |&(held, granted): &(LockObject, ObjectLockMode)| held == object && !mode.compatible(granted);
        let holders = {
            // Take one snapshot of both local and shared grants. Drop the
            // exclusive guard before waiting so new writers can proceed.
            let state = self.reader.state.write().unwrap();
            state.running()?;
            let mut holders = BTreeSet::new();
            holders.extend(state.relation_blockers(object, mode));
            for (&owner, locks) in &state.locks.transient_object_locks {
                if locks.iter().any(conflicts) {
                    holders.insert(owner);
                }
            }
            // Storage writers may not own SQL relation locks. Their changes
            // before registration must be visible in the initial snapshot.
            if let Some(tablet) = source {
                for (&id, entry) in state.transactions.active_entries() {
                    if entry.workspace().writer.lock().unwrap().tablets.contains_key(&tablet) {
                        holders.insert(id);
                    }
                }
            }
            holders.remove(&tx.id);
            holders
        };
        for holder in holders {
            self.wait_for_holder(tx, start, holder, |state| {
                state.locks.transient_object_locks.get(&holder)
                    .is_some_and(|locks| locks.iter().any(conflicts))
                    || source.is_some_and(|tablet| state.transactions.get(&holder).is_some_and(|entry| {
                        entry.outcome() == Outcome::Active &&
                            entry.workspace().writer.lock().unwrap().tablets.contains_key(&tablet)
                    }))
                    || state.transactions.get(&holder).is_some_and(|entry| {
                        entry.outcome() == Outcome::Active
                            && entry.has_relation_lock(object, |held| !mode.compatible(held))
                    })
            })?;
        }
        Ok(())
    }

    pub(super) fn wait_for_holder(
        &self, tx: &Transaction, start: Instant, holder: TxId, held: impl Fn(&Publication) -> bool,
    ) -> Result<()> {
        while let Some(watch) = self.watch_row_blocker(tx, |state| {
            state.running()?;
            Ok(held(state).then_some(holder))
        })? {
            let (timeout, expired) = tx.wait_limit(start);
            let remaining = timeout.saturating_sub(start.elapsed());
            if remaining.is_zero() || !tx.wait_interruptible(remaining, |duration| watch.wait(duration))? {
                return Err(expired);
            }
        }
        Ok(())
    }

    pub(super) fn watch_row_blocker(
        &self,
        tx: &Transaction,
        find_blocker: impl Fn(&Publication) -> Result<Option<TxId>>,
    ) -> Result<Option<LockRelease>> {
        self.reader.check_owner(&tx.owner)?;
        let _operation = self.lock_active_operation(tx)?;
        let state = self.reader.state.read().unwrap();
        if state.suspended_child(tx.id).is_some() {
            return Err(TxFailure::Conflict.into());
        }
        let Some(holder) = find_blocker(&state)? else {
            return Ok(None);
        };
        let mut rows = state.locks.rows.lock().unwrap();
        if let Some(edge) = rows.waiting_edge(tx.id) {
            return if edge.holder == holder {
                Ok(Some(LockRelease(edge)))
            } else {
                Err(Error::Outcome(TxFailure::Conflict))
            };
        }
        if state.reaches_waiter_with(&rows, tx.id, holder) {
            drop(rows);
            drop(state);
            self.decide_locked(tx.id, Decision::Abort, WaitEnd::Cancelled)?;
            return Err(TxFailure::Deadlock.into());
        }
        // DDL can wait for an unmodified relation reader. Its fast commit
        // shares the publication barrier with us. Either it has published
        // already, or it must go through normal release and wake this edge.
        let entry = &state.transactions[&holder];
        let mut read = entry.read_state();
        if entry.outcome() != Outcome::Active {
            return Ok(None);
        }
        read.watched = true;
        Ok(Some(rows.register(tx, holder)))
    }

    // The local list is append-only between savepoints, including upgrades.
    // Reacquiring a held lock must not queue behind a waiting exclusive lock.
    fn try_relation_lock(
        &self,
        tx: &Transaction,
        object: LockObject,
        mode: ObjectLockMode,
    ) -> Result<bool> {
        let mut operation = tx.operation.state.lock().unwrap();
        if !matches!(
            *operation,
            TransactionOperation::Unmodified(_) | TransactionOperation::Idle
        ) {
            return Ok(false);
        }
        self.check_deadline_locked(tx)?;
        // Reentry cannot change the set of conflicting owners. The operation
        // guard excludes rollback and new decisions. Never take the publication
        // barrier while holding the private read mutex.
        if tx.operation.read.lock().unwrap().relations.contains(&(object.id, mode)) {
            if self.reader.fenced.load(Ordering::Acquire) {
                return Err(Error::Fenced);
            }
            if tx.operation.visibility.outcome() != Outcome::Active {
                return Err(Error::Finished);
            }
            return Ok(true);
        }
        let state = self.reader.state.read().unwrap();
        state.running()?;
        if tx.operation.visibility.outcome() != Outcome::Active {
            return Err(Error::Finished);
        }
        // Strong grants and queue changes require exclusive publication. Keep the
        // shared guard from the conflict check through publication of the grant.
        if !state.locks.held_object_locks.is_empty()
            || !state.locks.object_lock_transactions.is_empty()
            || state.locks.has_conflicting_request(tx.id, object, mode)
            || state.check_live_object_locks(tx.id, object, mode).is_err()
            || state.locks.transient_object_locks.get(&tx.id)
                .is_some_and(|held| held.contains(&(object, mode)))
        {
            return Ok(false);
        }
        if mode != ObjectLockMode::AccessShare {
            *operation = TransactionOperation::Idle;
        }
        tx.operation.read.lock().unwrap().relations.push((object.id, mode));
        Ok(true)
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
        if tx.is_read_only()
            && (durable.is_some()
                || locks
                    .iter()
                    .any(|(_, mode)| *mode != ObjectLockMode::AccessShare))
        {
            return Err(Error::Outcome(TxFailure::ReadOnly));
        }
        if locks.is_empty() {
            return Err(Error::InvalidBatch);
        }
        if let [(object, mode)] = locks.as_slice() {
            if durable.is_none()
                && object.kind == ObjectLockKind::Table
                && mode.local_relation_mode()
                && self.try_relation_lock(tx, *object, *mode)?
            {
                return Ok(());
            }
        }
        let started = Instant::now();
        let effect = if let Some(action) = durable {
            let durable_locks: Vec<_> = locks
                .iter()
                .map(|&(object, mode)| ObjectLock {
                    object,
                    owner,
                    mode,
                })
                .collect();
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
                let waits = &state.locks;
                let order = ticket.unwrap_or((priority, waits.object_lock_ticket));
                let release = durable == Some(ObjectLockAction::Release);
                let blocked = !release
                    && waits
                        .object_lock_waiters
                        .range(..order)
                        .any(|(_, wait)| {
                            wait.tx != tx.id
                                && locks.iter().any(|&(object, mode)| {
                                    let already_held = durable.is_none()
                                        && state.already_holds(tx.id, object, mode);
                                    !already_held
                                        && wait.claims.iter().any(|&(target, requested)| {
                                            target == object && !mode.compatible(requested)
                                        })
                                })
                        });
                let result = if blocked {
                    Err(Error::Outcome(TxFailure::Conflict))
                } else if let Some(effect) = &effect {
                    self.stage_effect(
                        &mut state,
                        tx.id,
                        StorageEffect {
                            kind: effect.kind,
                            payload: &effect.payload,
                        },
                    )
                } else {
                    Self::acquire_transient_locks(
                        &mut state,
                        tx.id,
                        &locks,
                        match_held_owner.then_some(owner),
                    )
                };
                if result != Err(Error::Outcome(TxFailure::Conflict)) || timeout.is_zero() {
                    return result.map(|()| None);
                }
                let conflicts = |held: &[(LockObject, ObjectLockMode)]| {
                    locks.iter().any(|&(obj, mode)| {
                        held.iter()
                            .any(|&(other, granted)| obj == other && !mode.compatible(granted))
                    })
                };
                let cycle = state
                    .local_blockers(&locks)
                    .any(|other| other != tx.id && state.reaches_waiter(tx.id, other))
                    || state
                        .locks.transient_object_locks
                        .iter()
                        .any(|(&other, held)| {
                            other != tx.id && conflicts(held) && state.reaches_waiter(tx.id, other)
                        })
                    || state
                        .locks
                        .object_lock_waiters
                        .range(..order)
                        .any(|(_, earlier)| {
                            earlier.tx != tx.id
                                && conflicts(&earlier.claims)
                                && state.reaches_waiter(tx.id, earlier.tx)
                        });
                if cycle {
                    drop(state);
                    self.decide_locked(tx.id, Decision::Abort, WaitEnd::Cancelled)?;
                    return Err(Error::Outcome(TxFailure::Deadlock));
                }
                let waits = &mut state.locks;
                if ticket.is_none() {
                    waits.object_lock_ticket = waits
                        .object_lock_ticket
                        .checked_add(1)
                        .ok_or(Error::Exhausted)?;
                    let claims = if release { Vec::new() } else { locks.clone() };
                    waits.object_lock_waiters.insert(order, ObjectWait {
                        tx: tx.id,
                        claims,
                        since: std::time::SystemTime::now(),
                    });
                    ticket = Some(order);
                }
                Ok(Some(Arc::clone(&waits.object_locks_changed)))
            })();
            match attempt {
                Ok(Some(signal)) => {
                    let remaining = timeout.saturating_sub(started.elapsed());
                    if let Err(error) = tx.wait_interruptible(remaining, |time| signal.wait(time)) {
                        break Err(error);
                    }
                }
                Ok(None) => break Ok(()),
                Err(error) => break Err(error),
            }
        };
        if let Some(ticket) = ticket {
            let mut state = self.reader.state.write().unwrap();
            state.locks.object_lock_waiters.remove(&ticket);
            state.locks.notify_object_lock_waiters();
        }
        result
    }
}
