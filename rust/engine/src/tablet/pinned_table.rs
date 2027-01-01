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

//! A tablet view keeps the physical root and its transaction decisions alive
//! together. Readers may still need both after a replacement is published.

use std::collections::BTreeMap;
use std::ops::Deref;
use std::sync::{Arc, OnceLock};

use storage::sstable::Sstable;
use transaction::{PhysicalTxPin, Reader, TxId};

#[derive(Clone)]
pub(crate) struct PinnedTable(Arc<Inner>);

struct Inner {
    table: Sstable,
    pins: OnceLock<BTreeMap<TxId, Arc<PhysicalTxPin>>>,
}

impl AsRef<Sstable> for PinnedTable {
    fn as_ref(&self) -> &Sstable {
        &self.0.table
    }
}

impl Deref for PinnedTable {
    type Target = Sstable;

    fn deref(&self) -> &Sstable {
        self.as_ref()
    }
}

impl PinnedTable {
    pub fn new(table: Sstable) -> Self {
        Self(Arc::new(Inner {
            table,
            pins: OnceLock::new(),
        }))
    }

    pub fn metadata_size(&self) -> usize {
        size_of::<Inner>() + self.span_bytes() + self.reference().length.get() as usize
    }

    pub fn same_root(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.0, &other.0)
    }

    pub fn has_single_owner(&self) -> bool {
        Arc::strong_count(&self.0) == 1
    }

    pub fn bind_transactions(&self, reader: &Reader) -> transaction::Result<()> {
        self.bind_decisions(|id, sequence| {
            reader.pin_pending_transaction(id, sequence).map(Arc::new)
        })
    }

    pub fn bind_decisions(
        &self,
        mut resolve: impl FnMut(TxId, u64) -> transaction::Result<Arc<PhysicalTxPin>>,
    ) -> transaction::Result<()> {
        if self.has_pending() && self.0.pins.get().is_none() {
            let pins = self
                .pending_writes()
                .map(|(id, sequence)| Ok((id, resolve(id, sequence)?)))
                .collect::<transaction::Result<_>>()?;
            let _ = self.0.pins.set(pins);
        }
        Ok(())
    }

    fn pending_pin(&self, id: TxId, sequence: u64) -> transaction::Result<&PhysicalTxPin> {
        if sequence == 0
            || self
                .last_pending_sequence(id)
                .is_none_or(|last| sequence > last)
        {
            return Err(transaction::Error::InvalidVersion);
        }
        self.0
            .pins
            .get()
            .and_then(|pins| pins.get(&id))
            .map(AsRef::as_ref)
            .ok_or(transaction::Error::ReplayIncomplete)
    }

    pub fn is_undone(&self, id: TxId, sequence: u64) -> transaction::Result<bool> {
        Ok(self.pending_pin(id, sequence)?.is_undone(sequence))
    }

    pub fn pending_outcome(
        &self,
        id: TxId,
        sequence: u64,
    ) -> transaction::Result<transaction::Outcome> {
        Ok(self.pending_pin(id, sequence)?.outcome(sequence))
    }

    pub fn pending_visibility(
        &self,
        lease: &transaction::PhysicalReadLease,
        id: TxId,
        sequence: u64,
    ) -> transaction::Result<Option<transaction::VisibleVersion>> {
        self.pending_pin(id, sequence)?.visible(lease, sequence)
    }

    pub fn decision(&self, id: TxId) -> Option<Arc<PhysicalTxPin>> {
        self.0.pins.get()?.get(&id).cloned()
    }

    pub fn outcome_at(&self, id: TxId, boundary: transaction::DecisionBoundary) -> transaction::Result<transaction::Outcome> {
        self.0
            .pins
            .get()
            .and_then(|pins| pins.get(&id))
            .map(|pin| pin.outcome_at(boundary))
            .ok_or(transaction::Error::ReplayIncomplete)
    }
}
