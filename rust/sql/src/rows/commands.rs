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
    // Buffer pins use page boundaries, independently of row identity.
    page_starts: BTreeMap<u64, u64>,
    // Adjacent rows inserted or retired by one command share a run.
    runs: BTreeMap<i64, Word>,
}

#[derive(Clone, Copy, Default, PartialEq)]
struct Word {
    creator: Option<u64>,
    inserted: u32,
    raw: u32,
}

impl Commands {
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
            let block = state.heap.place(size, 100);
            let first = state.last_locator.checked_add(1).ok_or_else(sql_error::invalid_row)?;
            state.last_locator = if let Some(count) = std::num::NonZeroU64::new(first.saturating_sub(id)) {
                engine.reserve_row_ids(tx, tablet, count, tx.deadline())?.end - 1
            } else {
                id
            };
            if state.page_starts.last_key_value().is_none_or(|(_, page)| *page != block) {
                state.page_starts.insert(state.last_locator, block);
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
            let word = Word { creator: self.transaction, inserted: self.current, raw: self.current };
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

    pub(crate) fn replace(&mut self, table: &Relation, key: &[u8]) -> error::Result<()> {
        if table.is_temporary() && super::has_heap_locator(table) {
            let tablet = table.leaf()?.base.tablet;
            let id = row_store::LocatorBitmap::locator(key)?;
            self.replaced.push((tablet, id, self.tables.entry(tablet).or_default().at(id)));
            self.insert(table, key)?;
        }
        Ok(())
    }

    pub(crate) fn page(&self, tablet: TabletId, id: u64) -> Option<u64> {
        self.tables.get(&tablet)?.page_starts.range(..=id).next_back().map(|(_, page)| *page)
    }

    pub(crate) fn savepoint(&mut self, name: &[u8]) {
        self.savepoints.push((name.to_vec(), self.replaced.len()));
    }

    pub(crate) fn release(&mut self, name: &[u8]) {
        if let Some(pos) = self.savepoints.iter().rposition(|(key, _)| key == name) {
            self.savepoints.truncate(pos);
        }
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

    pub(crate) fn single_page(&self, tablet: TabletId) -> bool {
        self.tables.get(&tablet).is_some_and(|state| state.heap.is_single_page())
    }

    pub(crate) fn raw(&self, tablet: TabletId, id: i64) -> u32 {
        self.tables.get(&tablet).map_or(0, |commands| commands.at(id).raw)
    }
}
