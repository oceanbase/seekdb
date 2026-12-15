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

//! Best-effort tail evacuation through normal durable view replacement.
use super::{PinnedTable, Error, TabletStore};
use std::sync::TryLockError;
use std::time::Instant;
use transaction::TabletId;

impl TabletStore {
    pub fn scrub(&self) -> Result<(), Error> {
        Ok(self.tables.scrub()?)
    }

    pub fn reclaim_space(&self) -> Result<bool, Error> {
        Ok(self.tables.reclaim()?)
    }

    pub(crate) fn maintain_space(
        &self,
        after: &mut Option<TabletId>,
        reserve: u64,
        budget: u64,
        deadline: Instant,
    ) -> Result<u64, Error> {
        for _ in 0..8 {
            if Instant::now() >= deadline || !self.tables.reclaim()? {
                break;
            }
        }
        let file = self.tables.data_file()?;
        let released = file.trim_tail(reserve).map_err(storage::sstable::Error::from).map_err(Error::sstable)?;
        let Some(limit) = file.evacuation_boundary(reserve) else {
            *after = None;
            return Ok(released);
        };
        let batch = self.tables.view_batch(*after, 1024)?;
        if batch.is_empty() {
            *after = None;
            return Ok(released);
        }
        for tablet in batch {
            if Instant::now() >= deadline {
                break;
            }
            *after = Some(tablet);
            let _guard = match self.publisher(tablet)?.try_lock() {
                Ok(g) => g,
                Err(TryLockError::WouldBlock) => continue,
                Err(TryLockError::Poisoned(_)) => return Err(tablet_metadata::Error::Poisoned.into()),
            };
            let Some(view) = self.tables.pin_existing(tablet)? else {
                continue;
            };
            let Some(index) = view.tables.iter().position(|t| t.extends_past(limit)) else {
                continue;
            };
            let replacement = match view.tables[index].relocate_before(file, limit, budget) {
                Ok(Some(table)) => PinnedTable::new(table),
                // Other writers may have claimed the holes. Retry on a later pass.
                Ok(None) | Err(storage::sstable::Error::Block(storage::io::BlockError::Exhausted)) => break,
                Err(e) => return Err(Error::sstable(e)),
            };
            replacement
                .bind_decisions(|id,_| view.tables[index].decision(id).ok_or(transaction::Error::ReplayIncomplete))
                .map_err(Error::transaction)?;
            let mut tables = view.tables.clone();
            tables[index] = replacement;
            let next = view.with_tables(tables);
            self.tables.publish(super::sstable_manifest::Change::Replace(view, next))?;
            break;
        }
        Ok(released + file.trim_tail(reserve).map_err(storage::sstable::Error::from).map_err(Error::sstable)?)
    }
}
