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


//! PostgreSQL's temporary heap command word is physical tuple metadata.
//! Rollback restores visibility through MVCC, not the old command word.
use catalog::Relation;
use engine::TabletId;
use sql_types::postgres::TupleId;
use std::collections::BTreeMap;

#[derive(Default)]
pub(crate) struct HeapCommands {
    transaction: Option<u64>,
    current: u32,
    combinations: BTreeMap<(u32, u32), u32>,
    tables: BTreeMap<TabletId, Commands>,
    // Updates reuse their key. Keep the retired version's command word
    // until the transaction can no longer roll back to it.
    replaced: Vec<(TabletId, i64, Word)>,
    savepoints: Vec<(Vec<u8>, usize)>,
}

#[derive(Default)]
struct Commands {
    heap: row_store::HeapPages,
    last_locator: u64,
    // Consecutive inserted keys share a run until a page break, key gap
    // or update interrupts the correspondence between keys and offsets.
    placements: BTreeMap<u64, TupleId>,
    last_block: u64,
    offset: u16,
    // Adjacent rows inserted or retired by one command share a run.
    runs: BTreeMap<i64, Word>,
}

#[derive(Clone, Copy, Default, PartialEq)]
struct Word {
    creator: Option<u64>,
    inserted: u32,
    raw: u32,
    replacement: Option<i64>,
}

impl Commands {
    fn place(&mut self, size: usize) -> error::Result<TupleId> {
        let block = self.heap.place(size, 100);
        if self.last_block != block {
            self.last_block = block;
            self.offset = 0;
        }
        self.offset = self.offset.checked_add(1).ok_or_else(sql_error::invalid_row)?;
        Ok(TupleId::new(block.try_into()?, self.offset))
    }

    fn original(&self, id: u64) -> Option<TupleId> {
        let (&first, &tid) = self.placements.range(..=id).next_back()?;
        let offset = tid.offset().checked_add((id - first).try_into().ok()?)?;
        Some(TupleId::new(tid.block(), offset))
    }

    fn at(&self, id: i64) -> Word {
        self.runs.range(..=id).next_back().map(|(_, word)| *word).unwrap_or_default()
    }

    fn set(&mut self, id: i64, word: Word) {
        let after = self.at(id.saturating_add(1));
        if self.at(id - 1) == word {
            self.runs.remove(&id);
        } else {
            self.runs.insert(id, word);
        }
        if let Some(next) = id.checked_add(1) {
            if after == word {
                self.runs.remove(&next);
            } else {
                self.runs.insert(next, after);
            }
        }
    }
}

impl crate::Session {
    // A pending tablet can rewind its sequence at a savepoint. Keep
    // identifiers returned by a rolled-back statement out of circulation.
    pub(crate) fn heap_placement<'a>(
        &'a self, engine: &'a engine::DatabaseStore, tx: &'a engine::Transaction, table: &Relation,
    ) -> error::Result<Option<impl Fn(u64, usize) -> error::Result<u64> + 'a>> {
        if !table.is_temporary() || !super::has_heap_locator(table) {
            return Ok(None);
        }
        let tablet = table.leaf()?.base.tablet;
        Ok(Some(move |id: u64, size| {
            self.local_buffer_limit()?;
            let mut commands = self.commands.borrow_mut();
            let state = commands.tables.entry(tablet).or_default();
            let tid = state.place(size)?;
            let first = state.last_locator.checked_add(1).ok_or_else(sql_error::invalid_row)?;
            state.last_locator = if let Some(count) = std::num::NonZeroU64::new(first.saturating_sub(id)) {
                engine.reserve_row_ids(tx, tablet, count, tx.deadline())?.end - 1
            } else {
                id
            };
            if state.last_locator != first || state.original(first).map(TupleId::packed) != Some(tid.packed()) {
                state.placements.insert(state.last_locator, tid);
            }
            Ok(state.last_locator)
        }))
    }
}

impl HeapCommands {
    // A modifying statement consumes an ID even when it affects no rows.
    // An executor retry is still the same command.
    pub(crate) fn begin(&mut self, tx: u64) -> error::Result<()> {
        if self.transaction == Some(tx) {
            self.current = self.current.checked_add(1).ok_or_else(sql_error::invalid_row)?;
        } else {
            self.transaction = Some(tx);
            self.current = 0;
            self.combinations.clear();
        }
        Ok(())
    }

    pub(crate) fn insert(&mut self, table: &Relation, key: &[u8]) -> error::Result<()> {
        if table.is_temporary() && super::has_heap_locator(table) {
            let locator = row_store::LocatorBitmap::locator(key)?;
            let word = Word { creator: self.transaction, inserted: self.current, raw: self.current, replacement: None };
            self.tables.entry(table.leaf()?.base.tablet).or_default().set(locator, word);
        }
        Ok(())
    }

    pub(crate) fn retire(&mut self, table: &Relation, row: &[values::ScalarValue]) -> error::Result<()> {
        if table.is_temporary() && super::has_heap_locator(table) {
            let id = row[table.codec().primary_slot()].as_i64().map_err(scalar::Error::from)?
                .ok_or_else(sql_error::invalid_row)?;
            let commands = self.tables.entry(table.leaf()?.base.tablet).or_default();
            let mut word = commands.at(id);
            word.raw = if word.creator.is_some() && word.creator == self.transaction {
                let next = u32::try_from(self.combinations.len()).map_err(|_| sql_error::invalid_row())?;
                *self.combinations.entry((word.inserted, self.current)).or_insert(next)
            } else {
                self.current
            };
            commands.set(id, word);
        }
        Ok(())
    }

    pub(crate) fn replace(&mut self, table: &Relation, key: &[u8], after: &[values::ScalarValue]) -> error::Result<Option<(i64, u32)>> {
        if table.is_temporary() && super::has_heap_locator(table) {
            let tablet = table.leaf()?.base.tablet;
            let id = row_store::LocatorBitmap::locator(key)?;
            let previous = self.tuple_id(tablet, id.try_into()?).ok_or_else(sql_error::invalid_row)?;
            let codec = table.codec();
            let image = codec.encode_before(after).map_err(row_store::Error::from)?;
            let size = codec.heap_tuple_bytes(key, &image).map_err(row_store::Error::from)?;
            let state = self.tables.entry(tablet).or_default();
            let tid = state.place(size)?;
            let old = state.at(id);
            self.replaced.push((tablet, id, old));
            state.set(id, Word {
                creator: self.transaction, inserted: self.current, raw: self.current,
                replacement: Some(tid.packed()),
            });
            return Ok(Some((previous.packed(), old.raw)));
        }
        Ok(None)
    }

    // A replacement keeps its storage key but moves to a new heap slot.
    // Split the original key runs at moved rows and page/insert boundaries.
    // Snapshot the ranges, not row images: MVCC still decides visibility.
    pub(super) fn scan_ranges(&self, table: &Relation) -> error::Result<Vec<(i64, i64)>> {
        if !table.is_temporary() || !super::has_heap_locator(table) { return Ok(Vec::new()); }
        let tablet = table.leaf()?.base.tablet;
        let Some(state) = self.tables.get(&tablet) else { return Ok(Vec::new()) };
        let mut starts = Vec::new();
        for (&id, word) in &state.runs {
            if word.replacement.is_some() {
                starts.push(id);
                if let Some(next) = id.checked_add(1) { starts.push(next); }
            }
        }
        if starts.is_empty() { return Ok(Vec::new()); }
        starts.extend(state.placements.keys().map(|&id| id as i64));
        starts.sort_unstable();
        starts.dedup();
        let mut runs = Vec::with_capacity(starts.len());
        for (i, &first) in starts.iter().enumerate() {
            let last = starts.get(i + 1).map_or(i64::MAX, |next| next - 1);
            let tid = self.tuple_id(tablet, first.try_into()?).ok_or_else(sql_error::invalid_row)?;
            runs.push((tid.packed(), first, last));
        }
        runs.sort_unstable();
        let mut ranges: Vec<(i64, i64)> = Vec::new();
        for (_, first, last) in runs {
            if let Some(prev) = ranges.last_mut().filter(|prev| prev.1.checked_add(1) == Some(first)) {
                prev.1 = last;
            } else {
                ranges.push((first, last));
            }
        }
        if ranges.len() == 1 { ranges.clear(); }
        Ok(ranges)
    }

    pub(crate) fn page_at(&self, tablet: TabletId, id: u64, mark: usize) -> Option<u64> {
        // Looking up one pin must not reconstruct the entire cursor view.
        let key = i64::try_from(id).ok()?;
        let tid = match self.replaced.get(mark..)?.iter().find(|(t, k, _)| *t == tablet && *k == key) {
            Some((_, _, word)) => match word.replacement {
                Some(value) => TupleId::unpack(value)?,
                None => self.tables.get(&tablet)?.original(id)?,
            },
            None => self.tuple_id(tablet, id)?,
        };
        Some(tid.block().into())
    }

    pub(crate) fn tuple_id(&self, tablet: TabletId, id: u64) -> Option<TupleId> {
        let state = self.tables.get(&tablet)?;
        match state.at(id.try_into().ok()?).replacement {
            Some(value) => TupleId::unpack(value),
            None => state.original(id),
        }
    }

    pub(crate) fn savepoint(&mut self, name: &[u8]) {
        self.savepoints.push((name.to_vec(), self.replaced.len()));
    }

    pub(crate) fn release(&mut self, name: &[u8]) {
        if let Some(pos) = self.savepoints.iter().rposition(|(key, _)| key == name) {
            self.savepoints.truncate(pos);
        }
    }

    // A deferred scan reads the tuple versions visible at DECLARE. A
    // retirement changes their command words, but replacement versions
    // belong to later statements. Rewind only the read-side metadata.
    pub(crate) fn cursor_view(&self, mark: usize) -> Option<Self> {
        let changes = self.replaced.get(mark..)?;
        if changes.is_empty() { return None; }
        let mut view = Self::default();
        for (&tablet, state) in &self.tables {
            view.tables.insert(tablet, Commands {
                placements: state.placements.clone(),
                runs: state.runs.clone(),
                ..Commands::default()
            });
        }
        for &(tablet, id, old) in changes.iter().rev() {
            view.tables.get_mut(&tablet)?.set(id, old);
        }
        Some(view)
    }

    pub(crate) fn mark(&self) -> usize {
        self.replaced.len()
    }

    pub(crate) fn restore(&mut self, start: usize) {
        for (tablet, id, word) in self.replaced.drain(start..).rev() {
            self.tables.entry(tablet).or_default().set(id, word);
        }
    }

    pub(crate) fn rollback_to(&mut self, name: &[u8]) {
        if let Some(pos) = self.savepoints.iter().rposition(|(key, _)| key == name) {
            self.savepoints.truncate(pos + 1);
            self.restore(self.savepoints[pos].1);
        }
    }

    pub(crate) fn finish(&mut self, commit: bool) {
        if commit { self.replaced.clear(); } else { self.restore(0); }
        self.savepoints.clear();
    }

    pub(crate) fn raw(&self, tablet: TabletId, id: i64) -> u32 {
        self.tables.get(&tablet).map_or(0, |commands| commands.at(id).raw)
    }
}
