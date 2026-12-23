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

use super::*;

/// Collect distinct keys while an unpublished index scans a stable snapshot.
/// The guard also removes the observer on cancellation or a failed build.
pub struct IndexChanges<'a> {
    engine: &'a Engine,
    tablet: TabletId,
}

impl Engine {
    pub fn track_index_changes(
        &self,
        tx: &Transaction,
        tablet: TabletId,
        relation: NonZeroU64,
    ) -> Result<IndexChanges<'_>> {
        self.reader.check_owner(&tx.owner)?;
        {
            let mut state = self.reader.state.write().unwrap();
            state.running()?;
            state.check_write_target(tx.id, tablet)?;
            let Entry::Vacant(slot) = state.live.index_builds.entry(tablet) else {
                return Err(TxFailure::Conflict.into());
            };
            slot.insert(Mutex::default());
        }
        let guard = IndexChanges { engine: self, tablet };
        self.wait_for_holders(tx, relation, ObjectLockMode::Share, Some(tablet))?;
        Ok(guard)
    }
}

impl IndexChanges<'_> {
    /// The caller has fenced new writes and drained prior writers.
    pub fn finish(self) -> BTreeSet<Vec<u8>> {
        let state = self.engine.reader.state.read().unwrap();
        let mut keys = state.live.index_builds[&self.tablet].lock().unwrap();
        std::mem::take(&mut *keys)
    }
}

impl Drop for IndexChanges<'_> {
    fn drop(&mut self) {
        let mut state = self.engine.reader.state.write().unwrap();
        let removed = state.live.index_builds.remove(&self.tablet);
        drop(state);
        drop(removed);
    }
}
