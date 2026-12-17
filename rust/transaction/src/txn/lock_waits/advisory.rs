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

//! Process-local advisory locks share the transaction state guard and wait
//! graph with row and relation locks. A backend can hold both session and
//! transaction grants on the same key. Only the former count acquisitions.
use super::{
    Decision, Engine, Error, LockReleaseSignal, Outcome, Result, State, Transaction, TxFailure,
    TxId, WaitEnd,
};
use std::{
    collections::{BTreeMap, VecDeque},
    sync::Arc,
    time::Instant,
};

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum AdvisoryKey {
    Single(i64),
    Pair(i32, i32),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AdvisoryScope {
    Session,
    Transaction,
}

type Key = (u32, AdvisoryKey);

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
struct Grant {
    client: u32,
    transaction: Option<TxId>,
    shared: bool,
}

#[derive(Clone, Copy)]
struct Request {
    tx: TxId,
    key: Key,
    grant: Grant,
    waiting_since: Option<std::time::SystemTime>,
}

impl Request {
    fn conflicts(self, other: Grant) -> bool {
        self.grant.client != other.client && !(self.grant.shared && other.shared)
    }
}

#[derive(Default)]
pub(in crate::txn) struct AdvisoryLocks {
    grants: BTreeMap<Key, BTreeMap<Grant, usize>>,
    // Append in acquisition order so savepoint rollback can drop a suffix.
    transactions: BTreeMap<TxId, Vec<(Key, Grant)>>,
    waiting: VecDeque<Request>,
    changed: Arc<LockReleaseSignal>,
}

impl AdvisoryLocks {
    fn blockers(&self, request: Request) -> impl Iterator<Item = Grant> + '_ {
        let held = self
            .grants
            .get(&request.key)
            .into_iter()
            .flat_map(|owners| owners.keys().copied());
        // Reentrancy must work even when another backend is queued.
        let reentrant = held
            .clone()
            .any(|g| g.client == request.grant.client && (!g.shared || request.grant.shared));
        let earlier = self
            .waiting
            .iter()
            .take_while(move |other| !reentrant && other.tx != request.tx)
            .filter(move |other| other.key == request.key)
            .map(|other| other.grant);
        held.chain(earlier)
            .filter(move |&other| request.conflicts(other))
    }

    fn grant(&mut self, request: Request) -> Result<()> {
        let Request { key, grant, tx, .. } = request;
        let count = self
            .grants
            .entry(key)
            .or_default()
            .entry(grant)
            .or_default();
        if grant.transaction.is_some() {
            if *count == 0 {
                self.transactions.entry(tx).or_default().push((key, grant));
                *count = 1;
            }
        } else {
            *count = count.checked_add(1).ok_or(Error::Exhausted)?;
        }
        Ok(())
    }

    fn release(&mut self, key: Key, grant: Grant) -> bool {
        let Some(owners) = self.grants.get_mut(&key) else {
            return false;
        };
        let Some(count) = owners.get_mut(&grant) else {
            return false;
        };
        *count -= 1;
        if *count == 0 {
            owners.remove(&grant);
            if owners.is_empty() {
                self.grants.remove(&key);
            }
            self.notify();
        }
        true
    }

    pub(in crate::txn) fn count(&self, tx: TxId) -> usize {
        self.transactions.get(&tx).map_or(0, Vec::len)
    }

    pub(in crate::txn) fn rollback(&mut self, tx: TxId, keep: usize) {
        let Some(mut grants) = self.transactions.remove(&tx) else {
            return;
        };
        for (key, grant) in grants.drain(keep..) {
            self.release(key, grant);
        }
        if !grants.is_empty() {
            self.transactions.insert(tx, grants);
        }
    }

    pub(super) fn notify(&mut self) {
        if !self.waiting.is_empty() {
            std::mem::take(&mut self.changed).notify();
        }
    }

    pub(super) fn idle(&self) -> bool {
        self.waiting.is_empty()
    }

    fn dequeue(&mut self, tx: TxId) {
        if let Some(i) = self.waiting.iter().position(|w| w.tx == tx) {
            self.waiting.remove(i);
            self.notify();
        }
    }

    pub(super) fn finish(&mut self, tx: TxId) {
        self.dequeue(tx);
        self.rollback(tx, 0);
    }

    pub(super) fn activity(&self) -> Vec<super::super::AdvisoryActivity> {
        use super::super::AdvisoryActivity;
        let mut rows = Vec::new();
        for (&(database, key), grants) in &self.grants {
            // The same backend can hold the same mode at both session and
            // transaction scope. pg_locks reports it once per granted mode.
            let mut modes = std::collections::BTreeSet::new();
            for grant in grants.keys() {
                if modes.insert((grant.client, grant.shared)) {
                    rows.push(AdvisoryActivity {
                        database, key, client_id: grant.client,
                        shared: grant.shared, waiting_since: None,
                    });
                }
            }
        }
        rows.extend(self.waiting.iter().map(|request| AdvisoryActivity {
            database: request.key.0,
            key: request.key.1,
            client_id: request.grant.client,
            shared: request.grant.shared,
            waiting_since: request.waiting_since,
        }));
        rows
    }

    pub(super) fn waiting_transactions(&self) -> impl Iterator<Item = TxId> + '_ {
        self.waiting.iter().map(|request| request.tx)
    }

    pub(super) fn blocking_clients(&self, tx: TxId) -> impl Iterator<Item = u32> + '_ {
        self.waiting
            .iter()
            .find(|w| w.tx == tx)
            .into_iter()
            .flat_map(|w| self.blockers(*w))
            .map(|g| g.client)
    }
}

impl State {
    pub(super) fn advisory_blockers(&self, id: TxId, owners: &mut Vec<TxId>) {
        // Session locks survive transaction boundaries. Resolve the holder's
        // current transaction, not the one that originally acquired the lock.
        for client in self.live.lock_waits.advisory.blocking_clients(id) {
            owners.extend(
                self.transactions
                    .active_entries()
                    .filter_map(|(&id, entry)| {
                        (entry.outcome() == Outcome::Active
                            && entry.workspace().client_id == client)
                            .then_some(id)
                    }),
            );
        }
    }
}

impl Engine {
    pub fn advisory_lock(
        &self,
        tx: &Transaction,
        database: u32,
        key: AdvisoryKey,
        scope: AdvisoryScope,
        shared: bool,
        wait: bool,
    ) -> Result<bool> {
        self.reader.check_owner(&tx.owner)?;
        let start = Instant::now();
        let (timeout, expired) = tx.wait_limit(start);
        let mut queued = false;
        let result = (|| loop {
            let signal = {
                let _operation = self.lock_active_operation(tx)?;
                let mut state = self.reader.state.write().unwrap();
                state.running()?;
                let entry = &state.transactions[&tx.id];
                if entry.outcome() != Outcome::Active {
                    return Err(Error::Finished);
                }
                if queued && start.elapsed() >= timeout {
                    return Err(expired);
                }
                let request = Request {
                    tx: tx.id,
                    key: (database, key),
                    waiting_since: None,
                    grant: Grant {
                        client: entry.workspace().client_id,
                        transaction: (scope == AdvisoryScope::Transaction).then_some(tx.id),
                        shared,
                    },
                };
                let locks = &mut state.live.lock_waits.advisory;
                if locks.blockers(request).next().is_none() {
                    locks.grant(request)?;
                    return Ok(true);
                }
                if !wait {
                    return Ok(false);
                }
                if !queued {
                    locks.waiting.push_back(Request {
                        waiting_since: Some(std::time::SystemTime::now()),
                        ..request
                    });
                    queued = true;
                }
                let mut holders = Vec::new();
                state.advisory_blockers(tx.id, &mut holders);
                if holders
                    .into_iter()
                    .any(|id| state.reaches_waiter(tx.id, id))
                {
                    drop(state);
                    self.decide_locked(tx.id, Decision::Abort, WaitEnd::Cancelled)?;
                    return Err(TxFailure::Deadlock.into());
                }
                Arc::clone(&state.live.lock_waits.advisory.changed)
            };
            tx.wait_interruptible(timeout.saturating_sub(start.elapsed()), |time| {
                signal.wait(time)
            })?;
        })();
        if queued {
            self.reader
                .state
                .write()
                .unwrap()
                .live
                .lock_waits
                .advisory
                .dequeue(tx.id);
        }
        result
    }

    pub fn advisory_unlock(
        &self,
        client: u32,
        database: u32,
        key: AdvisoryKey,
        shared: bool,
    ) -> bool {
        let grant = Grant {
            client,
            transaction: None,
            shared,
        };
        self.reader
            .state
            .write()
            .unwrap()
            .live
            .lock_waits
            .advisory
            .release((database, key), grant)
    }

    pub fn advisory_unlock_all(&self, client: u32) {
        let mut state = self.reader.state.write().unwrap();
        let locks = &mut state.live.lock_waits.advisory;
        locks.grants.retain(|_, owners| {
            owners.retain(|grant, _| grant.client != client || grant.transaction.is_some());
            !owners.is_empty()
        });
        locks.notify();
    }
}
