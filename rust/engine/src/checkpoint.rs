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

use std::io;
use std::num::NonZeroUsize;
use std::sync::{Mutex, MutexGuard};

use crate::tablet::TabletStore;
use transaction::{Engine, TabletId};
use wal::Stream;

use crate::Error;

/// Serializes checkpoint selection with physical removal of retired tablets.
pub(super) struct CheckpointStore {
    selected_scn: Mutex<u64>,
}

pub(super) struct SelectionGuard<'a> {
    selected_scn: MutexGuard<'a, u64>,
}

impl CheckpointStore {
    pub(super) fn new(selected_scn: u64) -> Self {
        Self {
            selected_scn: Mutex::new(selected_scn),
        }
    }

    pub(super) fn pin_selection(&self) -> Result<SelectionGuard<'_>, Error> {
        let selected_scn = self
            .selected_scn
            .lock()
            .map_err(|_| io::Error::other("checkpoint lock poisoned"))?;
        Ok(SelectionGuard { selected_scn })
    }

    pub(super) fn publish(
        &self,
        stream: &Stream,
        engine: &Engine,
        tablets: &TabletStore,
    ) -> Result<u64, Error> {
        let mut selected = self.pin_selection()?;
        let recycle = stream.checkpoint_recycle_boundary().map_err(Error::wal)?;
        // Root coverage only advances. The selection guard excludes
        // retirement while a copied proof is checked and published.
        let ids = engine.tablets_requiring_coverage().map_err(Error::transaction)?;
        let coverage = tablets.checkpoint_coverage(&ids).map_err(Error::Tablet)?;
        let records = engine
            .capture_checkpoint_records(&coverage)
            .map_err(Error::transaction)?;
        tablets
            .check_checkpoint_coverage(records.required_publications())
            .map_err(Error::Tablet)?;
        tablets
            .publish_checkpoint_records(&records)
            .map_err(Error::Tablet)?;
        engine
            .acknowledge_checkpoint_records(&records)
            .map_err(Error::transaction)?;
        *selected.selected_scn = records.replay_scn();
        let recycled = recycle.advance_through(records.required_wal_lsn()).map_err(Error::wal)?;
        drop(selected);
        tracing::info!(
            replay_scn = records.replay_scn(), required_lsn = records.required_wal_lsn(),
            recycled_through = recycled, "checkpoint published"
        );
        Ok(recycled)
    }

    /// Return whether physical work was attempted. Blocked tablets wait for the
    /// next maintenance pass rather than repeatedly waking the worker.
    pub(super) fn reclaim_retired(
        &self,
        engine: &Engine,
        tablets: &TabletStore,
        candidates: &[(u64, TabletId)],
        budget: NonZeroUsize,
    ) -> Result<bool, Error> {
        let selected = self.pin_selection()?;
        let mut ready = std::collections::BTreeMap::new();
        for &(version, id) in candidates {
            if version <= *selected.selected_scn
                && engine.prepare_retirement(id, version).map_err(Error::transaction)?
            {
                ready.insert(id, version);
            }
        }
        if ready.is_empty() {
            return Ok(false);
        }
        let ids: Vec<_> = ready.keys().copied().collect();
        for id in tablets.remove_retired_tablets(&ids, budget).map_err(Error::Tablet)? {
            engine.finish_retirement(id, ready[&id]).map_err(Error::transaction)?;
        }
        Ok(true)
    }
}
