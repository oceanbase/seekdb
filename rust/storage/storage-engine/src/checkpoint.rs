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

use tablet_storage::TabletStore;
use transaction::{CheckpointRecords, Engine, TabletId};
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
    pub(super) fn recovery_image(tablets: &TabletStore) -> Result<Option<Vec<u8>>, Error> {
        tablets.recovery_records().map_err(Error::Tablet)?
            .map(|records| CheckpointRecords::restore_image(&records.head, records.entries))
            .transpose().map_err(Error::Transaction)
    }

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
        let recycle = stream.checkpoint_recycle_boundary().map_err(Error::Wal)?;
        let roots = tablets.pin_all().map_err(Error::Tablet)?;
        let coverage = roots
            .iter()
            .filter_map(|root| root.coverage().map(|p| (p.tablet, p)))
            .collect();
        let records = engine
            .checkpoint_records_with_publications(None, &coverage)
            .map_err(Error::Transaction)?;
        tablets
            .check_checkpoint_coverage(records.required_publications())
            .map_err(Error::Tablet)?;
        tablets
            .publish_checkpoint_records(&records)
            .map_err(Error::Tablet)?;
        engine
            .acknowledge_checkpoint_records(&records)
            .map_err(Error::Transaction)?;
        *selected.selected_scn = records.replay_scn();
        recycle.advance().map_err(Error::Wal)
    }

    pub(super) fn reclaim_retired(
        &self,
        engine: &Engine,
        tablets: &TabletStore,
        tablet: TabletId,
        retired_scn: u64,
        budget: NonZeroUsize,
    ) -> Result<(), Error> {
        let selected = self.pin_selection()?;
        // An older checkpoint can still replay the tablet's creation.
        if retired_scn <= *selected.selected_scn
            && engine
                .can_release_tablet(tablet)
                .map_err(Error::Transaction)?
        {
            tablets
                .remove_retired_tablet(tablet, budget)
                .map_err(Error::Tablet)?;
        }
        Ok(())
    }
}
