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

mod catalog;
mod checkpoint;
mod maintenance;
mod replication;
mod rows;
mod startup;

pub use catalog::{
    Index, IndexBuildId, IndexBuildJob, IndexBuildProgress, IndexBuildSource, IndexBuildWrite,
    IndexDefinition, IndexKind, Table, TableName, View, DEFAULT_DATABASE, MAX_PARTITIONS,
};
pub use maintenance::{Maintenance, MaintenanceReport};
pub use replication::{Baseline, Standby};
pub use rows::{IndexKeys, PinnedRows, RowWrite, RowWriteTarget};

use std::{collections::BTreeMap, io};
use std::path::PathBuf;
use std::sync::{Arc, Mutex, OnceLock};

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
    RowConflict(Option<transaction::LockRelease>),
    Tablet(tablet_storage::Error),
    TabletWalMismatch(transaction::TabletPublication),
    MissingWal,
    StandbyRole,
    DemotedRole,
    ReplicationPosition,
    InvalidCatalog,
    DatabaseExists,
    DatabaseNotFound,
    TableExists,
    IndexExists,
    TooManyIndexes,
    IndexNotFound,
    IndexBuildCancelled,
    TableNotFound,
    CommitUnknown(Box<Error>),
}

impl From<io::Error> for Error {
    fn from(error: io::Error) -> Self {
        Self::Io(error)
    }
}

type IndexCancellationNotifier = Box<dyn Fn(IndexBuildId) + Send + Sync>;

pub struct Instance {
    engine: Arc<Engine>,
    ddl: Mutex<()>,
    capture_attempts: Mutex<BTreeMap<transaction::TabletId, usize>>,
    index_cancel_notifier: OnceLock<IndexCancellationNotifier>,
    tablets: TabletStore,
    stream: Stream,
    wal: Env,
    directory: PathBuf,
    checkpoint: CheckpointStore,
    _lock: ExclusiveFile,
}

impl Instance {
    pub fn engine(&self) -> &Engine {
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

    pub fn tablets(&self) -> &TabletStore {
        &self.tablets
    }

    /// Select a durable transaction checkpoint before advancing WAL retention.
    pub fn checkpoint(&self) -> Result<u64, Error> {
        self.checkpoint
            .publish(&self.directory, &self.stream, &self.engine, &self.tablets)
    }
}

impl Drop for Instance {
    fn drop(&mut self) {
        self.engine.retire();
        self.wal.stop();
    }
}
