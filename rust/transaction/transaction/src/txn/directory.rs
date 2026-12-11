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

use std::{collections::BTreeMap, num::NonZeroU64, ops::Index, sync::{OnceLock, atomic::Ordering}};

use super::{Outcome, TxEntry, TxId};

// Keep the original allocations intact until the caller releases the directory lock.
type RetiredEntries = Vec<Box<TxEntry>>;

/// Keeps transaction operations on the active set. Completed outcomes remain
/// available to retained handles and checkpoint rows until reclamation.
#[derive(Default)]
pub(crate) struct TransactionDirectory {
    active: BTreeMap<TxId, Box<TxEntry>>,
    admissions: Admissions,
    decided: Decisions,
    next_gc_probe: u64,
    pub(crate) records: crate::checkpoint::RecordTracker,
}

// Transaction IDs are allocated in sequence, but recovery and recycling can leave gaps.
#[derive(Default)]
struct Decisions(BTreeMap<u64, Box<DecisionPage>>);

const PAGE_SIZE: usize = 32;

#[derive(Default)]
struct DecisionPage {
    slots: [Option<(TxId, Box<TxEntry>)>; PAGE_SIZE],
    used: u32,
}

impl Decisions {
    fn position(id: TxId) -> (u64, usize) {
        (id.0 / PAGE_SIZE as u64, id.0 as usize % PAGE_SIZE)
    }

    fn get(&self, id: &TxId) -> Option<&Box<TxEntry>> {
        let (page, slot) = Self::position(*id);
        Some(&self.0.get(&page)?.slots[slot].as_ref()?.1)
    }

    fn get_mut(&mut self, id: &TxId) -> Option<&mut Box<TxEntry>> {
        let (page, slot) = Self::position(*id);
        Some(&mut self.0.get_mut(&page)?.slots[slot].as_mut()?.1)
    }

    fn insert(&mut self, id: TxId, entry: Box<TxEntry>) -> Option<Box<TxEntry>> {
        let (page, slot) = Self::position(id);
        let page = self.0.entry(page).or_default();
        let old = page.slots[slot].replace((id, entry));
        if old.is_none() { page.used += 1; }
        old.map(|(_, entry)| entry)
    }

    fn remove_if(&mut self, id: TxId, removable: impl FnOnce(&TxEntry) -> bool) -> Option<Box<TxEntry>> {
        let (number, slot) = Self::position(id);
        let std::collections::btree_map::Entry::Occupied(mut page) = self.0.entry(number) else { return None };
        let page_data = page.get_mut();
        if !removable(&page_data.slots[slot].as_ref()?.1) { return None; }
        let (_, entry) = page_data.slots[slot].take()?;
        page_data.used -= 1;
        if page_data.used == 0 { page.remove(); }
        Some(entry)
    }

    fn range(&self, from: TxId, through: TxId) -> impl DoubleEndedIterator<Item = (&TxId, &TxEntry)> {
        self.0.range(Self::position(from).0..=Self::position(through).0)
            .flat_map(|(_, page)| page.slots.iter().flatten())
            .filter(move |(id, _)| from <= *id && *id <= through)
            .map(|(id, entry)| (id, entry.as_ref()))
    }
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
                if active || entry.part != 0 || entry.visibility.handle_live.load(Ordering::Acquire) {
                    let entry = slot.take().unwrap();
                    let old = if active { self.active.insert(*id, entry) } else { self.decided.insert(*id, entry) };
                    assert!(old.is_none());
                }
            }
        }
        (previous, closed)
    }

    pub(crate) fn admit(&self, entry: TxEntry) {
        let i = self.admissions.index(entry.visibility.id()).expect("transaction ID has a reserved slot");
        assert!(self.admissions.slots[i].1.set(Box::new(entry)).is_ok());
    }

    pub(crate) fn restore(&mut self, entry: TxEntry) {
        let id = entry.visibility.id();
        let entry = Box::new(entry);
        if entry.outcome() == Outcome::Active {
            assert!(self.active.insert(id, entry).is_none());
        } else {
            assert!(self.decided.insert(id, entry).is_none());
        }
    }

    pub(crate) fn replay_entry(&mut self, id: TxId) -> &mut TxEntry {
        self.records.mark(id);
        self.decided.get_mut(&id).unwrap_or_else(|| self.active.entry(id).or_insert_with(|| Box::new(TxEntry::new(id))))
    }

    pub(crate) fn decide(&mut self, id: TxId, part: u64, outcome: Outcome, end_scn: Option<NonZeroU64>) {
        if part != 0 { self.records.mark(id); }
        let recent = self.admissions.index(id).and_then(|i| self.admissions.slots[i].1.take());
        let mut entry = recent.or_else(|| self.active.remove(&id)).unwrap_or_else(|| Box::new(TxEntry::new(id)));
        entry.part = part;
        entry.end_scn = end_scn;
        entry.visibility.publish(outcome);
        assert!(self.decided.insert(id, entry).is_none());
    }

    // The last resident version was released under State, and storage
    // certified that no installed pending row can request this decision.
    pub(crate) fn take_unreferenced_decision(&mut self, id: TxId) -> Option<Box<TxEntry>> {
        let removed = self.decided.remove_if(id, |entry| !entry.visibility.handle_live.load(Ordering::Acquire)
            && entry.visibility.physical_refs.load(Ordering::Acquire) == 0);
        if removed.as_ref().is_some_and(|entry| entry.part != 0) { self.records.mark(id); }
        removed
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
            entry.outcome() != Outcome::Active && !entry.visibility.handle_live.load(Ordering::Acquire)
        }).map(|(_, entry)| entry).collect()
    }

    pub(super) fn prepare_outcome_sweep(&mut self) -> (Option<TxId>, RetiredEntries) {
        let closed = self.take_closed_admissions();
        for (id, slot) in &mut self.admissions.slots {
            if slot.get().is_some_and(|entry| entry.outcome() != Outcome::Active) {
                self.decided.insert(*id, slot.take().unwrap());
            }
        }
        (self.decided.range(TxId(0), TxId(u64::MAX)).next_back().map(|(&id, _)| id), closed)
    }

    /// Bound the idle maintenance probe even when many decisions are retained by readers.
    pub(super) fn has_reclaimable_outcomes(&mut self) -> bool {
        let mut candidates = self.decided.range(TxId(self.next_gc_probe), TxId(u64::MAX));
        let found = candidates.by_ref().take(4096).any(|(_, entry)| can_reclaim_outcome(entry, None));
        self.next_gc_probe = candidates.next().map_or(0, |(id, _)| id.0);
        found
    }

    pub(super) fn collect_expired(&mut self, from: TxId, through: TxId, oldest_pending: Option<u64>) -> (Option<TxId>, RetiredEntries) {
        const BATCH_SIZE: usize = 4_096;
        let mut candidates = self.decided.range(from, through);
        let ids: Vec<_> = candidates.by_ref().take(BATCH_SIZE).filter_map(|(&id, entry)| {
            can_reclaim_outcome(entry, oldest_pending).then_some(id)
        }).collect();
        let next = candidates.next().map(|(&id, _)| id);
        drop(candidates);
        let expired = ids.into_iter().map(|id| {
            let entry = self.decided.remove_if(id, |_| true).unwrap();
            if entry.part != 0 { self.records.mark(id); }
            entry
        }).collect();
        (next, expired)
    }

    pub(crate) fn checkpoint_entries(&self) -> impl Iterator<Item = (&TxId, &TxEntry)> {
        let mut active = self.active_entries().peekable();
        let mut decided = self.decided.range(TxId(0), TxId(u64::MAX)).peekable();
        std::iter::from_fn(move || match (active.peek(), decided.peek()) {
            (Some((left, _)), Some((right, _))) if left < right => active.next(),
            (_, Some(_)) => decided.next(),
            _ => active.next(),
        })
    }
}

fn can_reclaim_outcome(entry: &TxEntry, oldest_pending: Option<u64>) -> bool {
    let needed_by_storage = entry.part != 0 && oldest_pending.is_some_and(|boundary| {
        entry.end_scn.is_none_or(|end| end.get() > boundary)
    });
    !needed_by_storage && entry.visibility.physical_refs.load(Ordering::Acquire) == 0
        && entry.visibility.resident_rows.load(Ordering::Acquire) == 0
        && !entry.visibility.handle_live.load(Ordering::Acquire)
}

impl Index<&TxId> for TransactionDirectory {
    type Output = TxEntry;

    fn index(&self, id: &TxId) -> &TxEntry {
        self.get(id).expect("transaction entry is retained")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn recycling_sparse_ids_preserves_live_decisions_and_checkpoint_order() {
        let mut directory = TransactionDirectory::default();
        let boundary = PAGE_SIZE as u64;
        let last = TxId(u64::MAX);
        let kept = TxId(boundary);
        for id in [last, kept, TxId(boundary - 1), TxId(boundary + 1)] {
            let entry = TxEntry::new(id);
            entry.visibility.publish(Outcome::Committed { version: 1 });
            entry.visibility.handle_live.store(id == kept, Ordering::Release);
            directory.restore(entry);
        }

        let (next, retired) = directory.collect_expired(TxId(boundary - 1), TxId(boundary + 1), None);
        assert_eq!(next, None);
        assert_eq!(retired.len(), 2);
        let checkpoint: Vec<_> = directory.checkpoint_entries().map(|(&id, _)| id).collect();
        assert_eq!(checkpoint, [kept, last]);
        assert!(directory.take_unreferenced_decision(kept).is_none());

        directory.get(&kept).unwrap().visibility.handle_live.store(false, Ordering::Release);
        assert!(directory.take_unreferenced_decision(kept).is_some());
        assert!(directory.take_unreferenced_decision(last).is_some());
        assert!(directory.checkpoint_entries().next().is_none());
    }
}
