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

mod tablet_lifecycle;
mod checkpoint;
mod maintenance;
#[cfg(any(target_os = "linux", target_os = "android", target_vendor = "apple", target_os = "redox"))]
mod replication;
mod startup;

pub use tablet_lifecycle::METADATA_TABLET;
pub use maintenance::MaintenanceReport;
#[cfg(any(target_os = "linux", target_os = "android", target_vendor = "apple", target_os = "redox"))]
pub use replication::{Baseline, Standby};

use std::io;
use std::sync::{Arc, Mutex};

use file_io::ExclusiveFile;
use tablet_storage::TabletStore;
use transaction::Engine;
use wal::{Env, Stream};

use checkpoint::CheckpointStore;

#[derive(Debug)]
pub enum Error {
    Io(io::Error),
    DirectorySync(file_io::DirectorySyncError),
    Wal(wal::Error),
    Transaction(transaction::Error),
    Tablet(tablet_storage::Error),
    TabletWalMismatch(transaction::TabletPublication),
    MissingWal,
    StandbyRole,
    DemotedRole,
    ReplicationPosition,
    InvalidTabletEffect,
    CommitUnknown(Box<Error>),
}

impl From<io::Error> for Error {
    fn from(error: io::Error) -> Self {
        Self::Io(error)
    }
}

impl From<wal::Error> for Error {
    fn from(error: wal::Error) -> Self {
        Self::Wal(error)
    }
}

impl From<storage_metadata::Error> for Error {
    fn from(error: storage_metadata::Error) -> Self {
        Self::Tablet(error.into())
    }
}

pub struct StorageEngine {
    engine: Arc<Engine>,
    tablet_lifecycle: Mutex<()>,
    tablets: TabletStore,
    metadata: storage_metadata::Store,
    stream: Stream,
    wal: Env,
    checkpoint: CheckpointStore,
    maintenance: Mutex<maintenance::Maintenance>,
    _lock: ExclusiveFile,
}

impl StorageEngine {
    pub fn transaction_engine(&self) -> &Engine {
        &self.engine
    }

    pub fn begin_client_transaction(
        &self, isolation: transaction::Isolation, read_only: bool,
        deadline: Option<std::time::Instant>, client_id: u32, explicit: bool,
    ) -> transaction::Result<transaction::Transaction> {
        match deadline {
            Some(deadline) => self.engine.begin_for_client_until(isolation, read_only, deadline, client_id, explicit),
            None => self.engine.begin(isolation, read_only),
        }
    }

    /// Instance-local metadata shared by components. First key bytes 0 through
    /// 11 are reserved for tablet storage.
    pub fn metadata(&self) -> &storage_metadata::Store {
        &self.metadata
    }

    pub fn tablets(&self) -> &TabletStore {
        &self.tablets
    }

    /// Select a durable transaction checkpoint before advancing WAL retention.
    pub fn checkpoint(&self) -> Result<u64, Error> {
        maintenance::flush_applied_tablets(self)?;
        self.publish_checkpoint()
    }

    fn publish_checkpoint(&self) -> Result<u64, Error> {
        self.checkpoint
            .publish(&self.stream, &self.engine, &self.tablets)
    }
}

impl Drop for StorageEngine {
    fn drop(&mut self) {
        self.engine.retire();
        self.wal.stop();
    }
}


#[cfg(test)]
impl StorageEngine {
    fn allocate_test_tablet(&self) -> transaction::TabletId {
        let tx = self.engine.begin(transaction::Isolation::ReadCommitted, false).unwrap();
        let tablet = self.stage_create_tablet(&tx).unwrap();
        self.commit(&tx).unwrap();
        tablet
    }

    fn retire_test_tablet(&self, tablet: transaction::TabletId) {
        let tx = self.engine.begin(transaction::Isolation::ReadCommitted, false).unwrap();
        self.engine.stage_tablet_removal(&tx, &[tablet]).unwrap();
        self.commit(&tx).unwrap();
    }
}
