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

#[cfg(feature = "test-support")]
pub mod test_support;

use storage_row::catalog_step;

mod access;
mod database;
pub use database::DatabaseStore;
mod catalog;
mod online_index;
pub use catalog::CatalogTransaction;
pub use access::{
    AdvisoryKey, AdvisoryScope, LockWaitKind, RowLockMode, SnapshotImport, TransactionIds, TransactionStatus,
    Isolation, LockObject, LockRelease, ObjectLockKind, ObjectLockMode, RowConflict, ScannedRows, Snapshot,
    Statement, StatementLocks, StatementWrites, Transaction, WriteError, WritePosition,
};
mod block_reads;
pub use block_reads::WorkerIo;

/// Number of blocks read by the calling thread and its joined workers.
pub fn thread_block_reads() -> u64 {
    storage::io::thread_block_reads()
}
pub use storage_row::{Mutation, ScanRange, TabletId, WriteTarget};

use kv_api as kv;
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
    BlockSampleRange, BlockSampleScan, Error as TabletError, IndexColumn, KeyScan, ManifestError,
    SstableError,
    ScanScope, ScanVersion, TableLayout, TabletRead, TabletScan, VisibleRow, MAX_ROW_BYTES,
};
use tablet::TabletStore;
pub use catalog_storage::METADATA_TABLET;
pub use tablet_lifecycle::StagedTablet;
pub use maintenance::{MaintenanceReport, DEFAULT_MAINTENANCE_INTERVAL};
pub use startup::{StorageDirectory, StorageOptions};
pub use file_io::DirectoryDurability;
pub use startup::SegmentSize;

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
    Wal(#[source] WalError),
    #[error("transaction failure: {0}")]
    Transaction(#[source] TransactionError),
    #[error("tablet failure: {0}")]
    Tablet(#[source] TabletError),
    #[error("tablet publication disagrees with WAL: {0:?}")]
    TabletWalMismatch(TabletPublication),
    #[error("missing WAL")]
    MissingWal,
    #[error("invalid tablet effect")]
    InvalidTabletEffect,
    #[error("commit outcome unknown: {0}")]
    CommitUnknown(#[source] Box<Error>),
}

/// Recovery coverage that disagreed with the installed WAL.
#[derive(Debug)]
pub struct TabletPublication {
    pub tablet: TabletId,
    pub from_exclusive: u64,
    pub through: u64,
    pub replay_lsn: u64,
}

#[derive(Debug, thiserror::Error)]
#[error("{0}")]
pub struct WalError(#[source] wal::Error);

/// Decisions that a caller can act on without inspecting the transaction engine.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum TransactionError {
    #[error("{0}")]
    Outcome(#[from] error::transaction::Failure),
    #[error("transaction engine fenced")]
    Fenced,
    #[error("{0}")]
    Internal(#[source] TransactionFault),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[error("{0}")]
pub struct TransactionFault(#[source] transaction::Error);

impl TransactionError {
    fn internal(&self) -> Option<transaction::Error> {
        match self {
            Self::Internal(TransactionFault(error)) => Some(*error),
            Self::Outcome(_) | Self::Fenced => None,
        }
    }

    fn classify(error: transaction::Error) -> Self {
        match error {
            transaction::Error::Outcome(failure) => Self::Outcome(failure),
            transaction::Error::Fenced => Self::Fenced,
            error => Self::Internal(TransactionFault(error)),
        }
    }
}

impl Error {
    fn transaction(error: transaction::Error) -> Self {
        Self::Transaction(TransactionError::classify(error))
    }

    fn wal(error: wal::Error) -> Self {
        Self::Wal(WalError(error))
    }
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

/// Selected retained bytes for one engine. Fields are disjoint estimates.
/// Excludes WAL internals, temporary buffers, allocator overhead and view metadata.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MemoryUsage {
    pub row_bytes: usize,
    pub buffered_redo_bytes: usize,
    pub sstable_index_bytes: usize,
    /// Unavailable if a cache shard could not be sampled without waiting.
    pub span_cache_bytes: Option<usize>,
}

pub struct StorageEngine {
    engine: Arc<Engine>,
    validation: online_index::Validation,
    tablets: Arc<TabletStore>,
    stream: Stream,
    wal: Env,
    checkpoint: CheckpointStore,
    maintenance: Mutex<maintenance::Maintenance>,
}

impl StorageEngine {
    fn transaction_engine(&self) -> &Engine {
        &self.engine
    }

    /// Sample existing accounts without waiting for writers. The fields
    /// can reflect slightly different times.
    pub fn memory_usage(&self) -> MemoryUsage {
        let tx = self.engine.memory_usage();
        let cache = self.tablets.cache_usage();
        MemoryUsage {
            row_bytes: tx.row_bytes,
            buffered_redo_bytes: tx.buffered_redo_bytes,
            sstable_index_bytes: cache.index_bytes,
            span_cache_bytes: cache.span_bytes,
        }
    }

    /// The durable end of the WAL stream, independent of apply progress.
    pub fn current_wal_lsn(&self) -> Result<u64, Error> {
        Ok(self.stream.recovery_bounds().map_err(Error::wal)?.durable_end_lsn)
    }

    pub fn close_admission(&self) -> Result<(), TransactionError> {
        self.engine.close_admission().map_err(TransactionError::classify)
    }

    pub fn transactions_drained(&self) -> Result<bool, TransactionError> {
        self.engine.transactions_drained().map_err(TransactionError::classify)
    }

    fn tablets(&self) -> &TabletStore {
        &self.tablets
    }

    /// Select a durable transaction checkpoint before advancing WAL retention.
    pub fn checkpoint(&self) -> Result<u64, Error> {
        maintenance::flush_applied_tablets(self, None)?;
        self.engine.reclaim_outcomes(None).map_err(Error::transaction)?;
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
