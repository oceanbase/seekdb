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

pub use transaction::catalog_step;

mod access;
pub use access::{RowConflict, WriteError};
pub use transaction::{
    Error as TransactionError, Isolation, LockRelease, Mutation, ScanRange, Snapshot, Statement,
    TabletId, Transaction, WriteTarget, ObjectLockMode, LockObject, ObjectLockKind, StatementLocks,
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

use transaction::Engine;
use wal::{Env, Stream};

use checkpoint::CheckpointStore;

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("storage I/O failure: {0}")]
    Io(#[from] io::Error),
    #[error("storage directory sync failure: {0}")]
    DirectorySync(#[source] file_io::DirectorySyncError),
    #[error("storage WAL failure: {0}")]
    Wal(#[from] wal::Error),
    #[error("transaction failure: {0}")]
    Transaction(#[source] transaction::Error),
    #[error("tablet failure: {0}")]
    Tablet(#[source] TabletError),
    #[error("tablet publication disagrees with WAL: {0:?}")]
    TabletWalMismatch(transaction::TabletPublication),
    #[error("missing WAL")]
    MissingWal,
    #[error("invalid tablet effect")]
    InvalidTabletEffect,
    #[error("commit outcome unknown: {0}")]
    CommitUnknown(#[source] Box<Error>),
}

impl From<crate::kv::Error> for Error {
    fn from(error: crate::kv::Error) -> Self {
        Self::Tablet(error.into())
    }
}

/// Outcome of the caller's transaction. Never retry based on a nested
/// metadata transaction or a cause hidden behind an uncertain commit.
pub fn transaction_failure(error: &error::Error) -> Option<error::transaction::Failure> {
    use error::transaction::Failure;

    for cause in error.chain() {
        if cause.is::<kv::Error>() {
            return None;
        }
        if matches!(cause.downcast_ref(), Some(Error::CommitUnknown(_)))
            || matches!(cause.downcast_ref(), Some(TabletError::CommitUnknown(_)))
        {
            return Some(Failure::CommitUnknown);
        }
        if cause.is::<RowConflict>() {
            return Some(Failure::Conflict);
        }
        if let Some(failure) = cause.downcast_ref::<Failure>() {
            return Some(*failure);
        }
    }
    None
}

pub struct StorageEngine {
    engine: Arc<Engine>,
    tablets: TabletStore,
    stream: Stream,
    wal: Env,
    checkpoint: CheckpointStore,
    maintenance: Mutex<maintenance::Maintenance>,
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
