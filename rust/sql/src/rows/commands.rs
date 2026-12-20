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
}

#[derive(Default)]
struct Commands {
    heap: row_store::HeapPages,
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
    // Only the owning session writes a temporary tablet. Skip the unused
    // offsets at the end of each page in the same physical key sequence.
    pub(crate) fn heap_placement<'a>(
        &'a self, engine: &'a engine::StorageEngine, tx: &'a engine::Transaction, table: &Relation,
    ) -> error::Result<Option<impl Fn(u64, usize) -> error::Result<u64> + 'a>> {
        if !table.is_temporary() || !super::has_heap_locator(table) {
            return Ok(None);
        }
        let tablet = table.leaf()?.base.tablet;
        Ok(Some(move |id: u64, size| {
            self.local_buffer_limit()?;
            let block = self.commands.borrow_mut().tables.entry(tablet).or_default().heap.place(size, 100);
            let first = block * u64::from(u16::MAX) + 1;
            if let Some(count) = std::num::NonZeroU64::new(first.saturating_sub(id)) {
                let ids = engine.reserve_row_ids(tx, tablet, count, tx.deadline())?;
                Ok(ids.end - 1)
            } else {
                Ok(id)
            }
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

    pub(crate) fn raw(&self, tablet: TabletId, id: i64) -> u32 {
        self.tables.get(&tablet).map_or(0, |commands| commands.at(id).raw)
    }
}
