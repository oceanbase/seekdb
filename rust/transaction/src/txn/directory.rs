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

use std::{collections::BTreeMap, num::NonZeroU64, ops::Index, sync::OnceLock};

use super::{Outcome, TxEntry, TxId};

// Keep the original allocations intact until the caller releases the directory lock.
type RetiredEntries = Vec<Box<TxEntry>>;

/// Keeps transaction operations on the active set. Completed outcomes remain
/// available to retained handles and checkpoint rows until reclamation.
#[derive(Default)]
pub(crate) struct TransactionDirectory {
    active: BTreeMap<TxId, Box<TxEntry>>,
    admissions: Admissions,
    decided: BTreeMap<TxId, Box<TxEntry>>,
}

/// One in-memory page of durably reserved IDs. A surviving entry keeps its
/// original allocation when the page rotates or its decision is published.
#[derive(Default)]
pub(super) struct Admissions {
    first: u64,
    slots: Box<[(TxId, OnceLock<Box<TxEntry>>)]>,
}

impl Admissions {
    pub(super) fn new(after: u64, through: u64) -> Self {
        let first = after + 1;
        let slots = (first..=through).map(|id| (TxId(id), OnceLock::new())).collect();
        Self { first, slots }
    }

    fn index(&self, id: TxId) -> Option<usize> {
        let i = usize::try_from(id.0.checked_sub(self.first)?).ok()?;
        (i < self.slots.len()).then_some(i)
    }
}

impl TransactionDirectory {
    pub(crate) fn get(&self, id: &TxId) -> Option<&TxEntry> {
        self.admissions.index(*id).and_then(|i| self.admissions.slots[i].1.get().map(Box::as_ref))
            .or_else(|| self.active.get(id).or_else(|| self.decided.get(id)).map(Box::as_ref))
    }

    pub(crate) fn get_mut(&mut self, id: &TxId) -> Option<&mut TxEntry> {
        if let Some(i) = self.admissions.index(*id) {
            if let Some(entry) = self.admissions.slots[i].1.get_mut() {
                return Some(entry.as_mut());
            }
        }
        self.active.get_mut(id).or_else(|| self.decided.get_mut(id)).map(Box::as_mut)
    }

    pub(super) fn reserve_admissions(&mut self, admissions: Admissions) -> (Admissions, RetiredEntries) {
        // The caller drops the old page after releasing State. Completed local
        // transactions are common and destroying their allocations can be slow.
        let mut previous = std::mem::replace(&mut self.admissions, admissions);
        let closed = self.take_closed_admissions();
        for (id, slot) in &mut previous.slots {
            if let Some(entry) = slot.get() {
                let active = entry.outcome() == Outcome::Active;
                if active || entry.part != 0 || entry.live.handle.strong_count() != 0 {
                    let destination = if active { &mut self.active } else { &mut self.decided };
                    assert!(destination.insert(*id, slot.take().unwrap()).is_none());
                }
            }
        }
        (previous, closed)
    }

    pub(crate) fn admit(&self, id: TxId, entry: TxEntry) {
        let i = self.admissions.index(id).expect("transaction ID has a reserved slot");
        assert!(self.admissions.slots[i].1.set(Box::new(entry)).is_ok());
    }

    pub(crate) fn restore(&mut self, id: TxId, entry: TxEntry) {
        let entry = Box::new(entry);
        if entry.outcome() == Outcome::Active {
            assert!(self.active.insert(id, entry).is_none());
        } else {
            assert!(self.decided.insert(id, entry).is_none());
        }
    }

    pub(crate) fn replay_entry(&mut self, id: TxId) -> &mut TxEntry {
        self.decided.get_mut(&id).unwrap_or_else(|| self.active.entry(id).or_default())
    }

    pub(crate) fn decide(&mut self, id: TxId, part: u64, outcome: Outcome, end_scn: Option<NonZeroU64>) {
        let recent = self.admissions.index(id).and_then(|i| self.admissions.slots[i].1.take());
        let mut entry = recent.or_else(|| self.active.remove(&id)).unwrap_or_default();
        entry.part = part;
        entry.end_scn = end_scn;
        entry.visibility.publish(outcome);
        assert!(self.decided.insert(id, entry).is_none());
    }

    pub(super) fn admission_limit(&self) -> u64 {
        self.admissions.slots.last().map_or(0, |(id, _)| id.0)
    }

    pub(crate) fn active_entries(&self) -> impl Iterator<Item = (&TxId, &TxEntry)> {
        self.active.iter().chain(self.admissions.slots.iter().filter_map(|(id, slot)| {
            slot.get().map(|entry| (id, entry))
        })).filter(|(_, entry)| entry.outcome() == Outcome::Active)
            .map(|(id, entry)| (id, entry.as_ref()))
    }

    fn take_closed_admissions(&mut self) -> RetiredEntries {
        // A transaction may finish after its admission page rotated. Preserve
        // outcomes with live handles, and release the rest outside the state lock.
        self.active.extract_if(.., |_, entry| {
            entry.outcome() != Outcome::Active && entry.live.handle.strong_count() == 0
        }).map(|(_, entry)| entry).collect()
    }

    pub(super) fn prepare_outcome_sweep(&mut self) -> (Option<TxId>, RetiredEntries) {
        let closed = self.take_closed_admissions();
        for (id, slot) in &mut self.admissions.slots {
            if slot.get().is_some_and(|entry| entry.outcome() != Outcome::Active) {
                self.decided.insert(*id, slot.take().unwrap());
            }
        }
        (self.decided.last_key_value().map(|(&id, _)| id), closed)
    }

    pub(super) fn collect_expired(&mut self, from: TxId, through: TxId, oldest_pending: Option<u64>) -> (Option<TxId>, RetiredEntries) {
        const BATCH_SIZE: usize = 4_096;
        let mut candidates = self.decided.range(from..=through);
        let ids: Vec<_> = candidates.by_ref().take(BATCH_SIZE).filter_map(|(&id, entry)| {
            let needed_by_storage = entry.part != 0 && oldest_pending.is_some_and(|boundary| {
                entry.end_scn.is_none_or(|end| end.get() > boundary)
            });
            (!needed_by_storage
                && entry.visibility.resident_rows.load(std::sync::atomic::Ordering::Acquire) == 0
                && entry.live.handle.strong_count() == 0).then_some(id)
        }).collect();
        let next = candidates.next().map(|(&id, _)| id);
        let expired = ids.into_iter().map(|id| self.decided.remove(&id).unwrap()).collect();
        (next, expired)
    }

    pub(crate) fn checkpoint_entries(&self) -> impl Iterator<Item = (&TxId, &TxEntry)> {
        let mut active = self.active_entries().peekable();
        let mut decided = self.decided.iter().map(|(id, entry)| (id, entry.as_ref())).peekable();
        std::iter::from_fn(move || match (active.peek(), decided.peek()) {
            (Some((left, _)), Some((right, _))) if left < right => active.next(),
            (_, Some(_)) => decided.next(),
            _ => active.next(),
        })
    }
}

impl Index<&TxId> for TransactionDirectory {
    type Output = TxEntry;

    fn index(&self, id: &TxId) -> &TxEntry {
        self.get(id).expect("transaction entry is retained")
    }
}
