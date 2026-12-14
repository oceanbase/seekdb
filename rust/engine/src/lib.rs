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

mod access;
pub use access::WriteError;
pub use transaction::{
    Error as TransactionError, Isolation, LockRelease, Mutation, ScanRange, Snapshot, Statement,
    TabletId, Transaction, WriteTarget,
};

pub mod kv;
mod tablet;
mod tablet_lifecycle;
mod layout;
mod checkpoint;
mod maintenance;
mod pool;
mod worker;
pub use worker::MaintenanceWorker;
mod wake;
pub use wake::{MaintenanceControl, MaintenanceWait};
mod startup;

pub use tablet::{
    BlockSampleRange, BlockSampleScan, Error as TabletError, IndexColumn, KeyScan, PhysicalTablet,
    ScanScope, TableLayout, TabletRead, TabletScan, TabletStore, VisibleRow, LAYOUT_PREFIX, MAX_ROW_BYTES,
};
pub use storage::sstable::{BlockPolicy, Compression, RowStoreType};
pub use tablet_lifecycle::{StagedTablet, METADATA_TABLET};
pub use maintenance::{MaintenanceReport, DEFAULT_MAINTENANCE_INTERVAL};
pub use startup::{StorageDirectory, StorageOptions};
pub use file_io::DirectoryDurability;
pub use wal::SegmentSize;

use std::io;
use std::sync::{Arc, Mutex};

use file_io::ExclusiveFile;
use transaction::Engine;
use wal::{Env, Stream};

use checkpoint::CheckpointStore;

#[derive(Debug)]
pub enum Error {
    Io(io::Error),
    DirectorySync(file_io::DirectorySyncError),
    Wal(wal::Error),
    Transaction(transaction::Error),
    Tablet(TabletError),
    TabletWalMismatch(transaction::TabletPublication),
    MissingWal,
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

impl From<crate::kv::Error> for Error {
    fn from(error: crate::kv::Error) -> Self {
        Self::Tablet(error.into())
    }
}

pub struct StorageEngine {
    engine: Arc<Engine>,
    tablet_lifecycle: Mutex<()>,
    tablets: TabletStore,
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

    pub fn close_admission(&self) -> Result<(), TransactionError> {
        self.engine.close_admission()
    }

    pub fn transactions_drained(&self) -> Result<bool, TransactionError> {
        self.engine.transactions_drained()
    }

    pub fn tablets(&self) -> &TabletStore {
        &self.tablets
    }

    /// Select a durable transaction checkpoint before advancing WAL retention.
    pub fn checkpoint(&self) -> Result<u64, Error> {
        maintenance::flush_applied_tablets(self, None)?;
        self.engine.reclaim_outcomes(None).map_err(Error::Transaction)?;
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
