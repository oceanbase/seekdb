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

//! Transaction ID visibility at a pinned read frontier. WAL versions order
//! commits, while transaction IDs order admissions. Neither implies the other.

use super::{
    Arc, Error, Ordering, Outcome, Reader, Result, Snapshot, SnapshotReservation, State, Transaction, TxId,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TransactionStatus {
    InProgress,
    Committed,
    Aborted,
    Unknown,
    Future,
}

pub struct TransactionIds {
    pub xmin: u64,
    pub xmax: u64,
    pub in_progress: Vec<u64>,
}

pub(super) struct Frontier {
    upper: u64,
    active: Vec<u64>,
}

impl Transaction {
    pub fn writer_id(&self) -> TxId {
        self.exposed_id();
        TxId(self.writer_id.load(Ordering::Acquire))
    }

    pub fn id_is_exposed(&self) -> bool {
        self.operation.visibility.exposed.load(Ordering::Acquire)
    }

    /// An ID returned to SQL can outlive even a read-only transaction.
    pub fn exposed_id(&self) -> TxId {
        self.operation
            .visibility
            .exposed
            .store(true, Ordering::Release);
        self.id
    }
}

impl State {
    fn xid_frontier(&self) -> Arc<Frontier> {
        // A completed ID passed through the state write lock. All earlier
        // admissions are therefore installed, even with concurrent BEGINs.
        let upper = self.live.highest_completed.saturating_add(1);
        let mut active: Vec<_> = self
            .transactions
            .active_entries()
            .filter_map(|(id, _)| (id.0 < upper).then_some(id.0))
            .collect();
        active.sort_unstable();
        Arc::new(Frontier { upper, active })
    }

    pub(super) fn remember_xid(&mut self, id: TxId, outcome: Outcome) {
        const RETAINED_IDS: usize = 4096;
        self.live.exposed_outcomes.insert(id, outcome);
        if self.live.exposed_outcomes.len() > RETAINED_IDS {
            self.live.exposed_outcomes.pop_first();
        }
    }

    /// Invalidate before deciding the owner. Only readers that will outlive
    /// the publication need a frozen copy of the old active set.
    pub(super) fn finish_xid(&mut self, id: TxId, outcome: Outcome) {
        // The storage directory can release a read-only decision immediately.
        // Retain only recent IDs published to clients, without pinning rows,
        // workspaces or the WAL history required for a full transaction handle.
        let mut highest = id.0;
        if let Some(entry) = self.transactions.get(&id).filter(|entry| entry.visibility.exposed.load(Ordering::Acquire)) {
            let children = entry.workspace.get().and_then(|ws| {
                let mut read = ws.read.lock().unwrap();
                read.savepoints.as_mut().map(|points| std::mem::take(&mut points.children))
            });
            self.remember_xid(id, outcome);
            for child in children.into_iter().flat_map(|ids| ids.into_values()) {
                highest = highest.max(child.0);
                self.remember_xid(child, outcome);
            }
        }
        let mut old = None;
        for index in 0..self.live.current_read_pins.len() {
            let Some(pin) = self.live.current_read_pins[index].take() else {
                continue;
            };
            pin.current.store(false, Ordering::Release);
            // A fast read can still be upgrading a weak reference. Retire
            // the last strong owner atomically or preserve the old frontier.
            if let Err(pin) = Arc::try_unwrap(pin) {
                pin.xids
                    .get_or_init(|| Arc::clone(old.get_or_insert_with(|| self.xid_frontier())));
            }
        }
        self.live.highest_completed = self.live.highest_completed.max(highest);
    }
}

impl Reader {
    pub(super) fn current_pin(&self, state: &State) -> Arc<SnapshotReservation> {
        let shard = super::SNAPSHOT_SHARD.with(|shard| *shard);
        Arc::clone(state.live.current_read_pins[shard].get_or_init(|| {
            let mut pin = self.snapshots.reserve(state.latest_version);
            pin.catalog_generation = state.live.last_invalidation;
            *pin.current.get_mut() = true;
            Arc::new(pin)
        }))
    }
}

impl Snapshot {
    /// Status is a live observation independent of the read snapshot's age.
    pub fn transaction_status(&self, id: TxId) -> Result<TransactionStatus> {
        let state = self.reader().state.read().unwrap();
        state.running()?;
        if id.0 > state.live.last_id.load(Ordering::Acquire) {
            return Ok(TransactionStatus::Future);
        }
        // Admission IDs are shared with internal transactions. Only IDs
        // exposed to clients or published as row writers are SQL XIDs.
        let outcome = state.transactions.get(&id)
            .filter(|entry| entry.visibility.exposed.load(Ordering::Acquire))
            .map(|entry| entry.outcome())
            .or_else(|| state.live.exposed_outcomes.get(&id).copied())
            .or_else(|| state.transactions.active_entries().find_map(|(_, entry)| {
                if !entry.visibility.exposed.load(Ordering::Acquire) { return None; }
                let read = entry.workspace.get()?.read.lock().unwrap();
                read.savepoints.as_ref()?.children.values().any(|&child| child == id)
                    .then_some(Outcome::Active)
            }));
        Ok(match outcome {
            Some(Outcome::Active) => TransactionStatus::InProgress,
            Some(Outcome::Committed { .. }) => TransactionStatus::Committed,
            Some(Outcome::Aborted) => TransactionStatus::Aborted,
            None => TransactionStatus::Unknown,
        })
    }

    pub fn transaction_ids(&self) -> Result<TransactionIds> {
        let pin = &self._reservation;
        let frontier = if let Some(saved) = pin.xids.get() {
            saved
        } else {
            let state = self.reader().state.read().unwrap();
            if pin.current.load(Ordering::Acquire) {
                pin.xids.get_or_init(|| state.xid_frontier())
            } else {
                pin.xids.get().ok_or(Error::InvalidSnapshot)?
            }
        };
        let owner = self.view.transaction.as_ref().map(|own| own.tx.0);
        // PostgreSQL includes the caller in xmin but omits it from xip.
        Ok(TransactionIds {
            xmin: frontier.active.first().copied().unwrap_or(frontier.upper),
            xmax: frontier.upper,
            in_progress: frontier
                .active
                .iter()
                .copied()
                .filter(|id| Some(*id) != owner)
                .collect(),
        })
    }
}
