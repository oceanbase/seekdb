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

use std::fs::{self, OpenOptions};
use std::io::{self, Write};
use std::num::NonZeroUsize;
use std::path::Path;
use std::sync::{Mutex, MutexGuard};

use tablet_storage::TabletStore;
use transaction::{Engine, TabletId};
use wal::Stream;

use crate::Error;

pub(super) const FILE_NAME: &str = "transaction.checkpoint";

/// Serializes checkpoint selection with physical removal of retired tablets.
pub(super) struct CheckpointStore {
    selected_scn: Mutex<u64>,
}

pub(super) struct SelectionGuard<'a> {
    selected_scn: MutexGuard<'a, u64>,
}

impl CheckpointStore {
    pub(super) fn load(directory: &Path) -> Result<Option<Vec<u8>>, Error> {
        match fs::read(directory.join(FILE_NAME)) {
            Ok(image) => Ok(Some(image)),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(error) => Err(error.into()),
        }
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
        directory: &Path,
        stream: &Stream,
        engine: &Engine,
        tablets: &TabletStore,
    ) -> Result<u64, Error> {
        let mut selected = self.pin_selection()?;
        let base = stream.applied_segment_boundary().map_err(Error::Wal)?;
        let image = engine.checkpoint().map_err(Error::Transaction)?;
        tablets
            .prepare_checkpoint(image.replay_lsn(), image.required_publications())
            .map_err(Error::Tablet)?;

        let pending = directory.join("transaction.checkpoint.pending");
        let mut file = OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(true)
            .open(&pending)?;
        file.write_all(image.bytes())?;
        file_io::order_file_writes(&file)?;
        file_io::close_file(file)?;
        fs::rename(pending, directory.join(FILE_NAME))?;
        file_io::sync_directory(directory).map_err(Error::DirectorySync)?;

        engine
            .acknowledge_checkpoint(&image)
            .map_err(Error::Transaction)?;
        *selected.selected_scn = image.replay_scn();
        stream
            .set_base_lsn(base.curr_lsn)
            .map(|progress| progress.base_lsn)
            .map_err(Error::Wal)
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
