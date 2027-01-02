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

#[cfg(feature = "catalog-test")]
use storage_row::catalog_step;

mod change_stream;
mod checkpoint;
use storage_row as column_row;
mod log;
mod metadata;
pub use metadata::MetadataKey;
mod redo;
mod mvcc;
mod recovery;
mod txn;

pub use change_stream::{
    BatchCheckpoint, ChangeCheckpoint, ChangeCommit, ChangePoll, ChangeStream,
    ChangedRow, CommittedChanges, NetChanges,
};
pub use checkpoint::{
    Checkpoint, CheckpointDirectory, CheckpointRecords, RestoredCheckpoint, PageSource, FrozenRows, CommittedTablet, FrozenMemtable, FrozenTablet, TabletFreezeBoundary, TabletPublication,
};
pub use log::{EffectKind, ExternalEffectId, StorageEffect};
pub use mvcc::{
    Dml, FrozenRowVersion, FrozenTabletData, FrozenTabletRow, Mutation, PhysicalRowVersion, ChangeValue, PointChange, RowData,
    RowSource, ScanChange, ScanRange, SharedChange, TabletId, VisibleVersion,
};
pub use recovery::{Recovery, ReplayEffectCommit};
pub use txn::{
    MemoryUsage, ResidentPressure,
    AdvisoryActivity, AdvisoryKey, AdvisoryScope, RowLockMode,
    HeldObjectLock, LockObject, ObjectLock, ObjectLockAction, ObjectLockKind, ObjectLockMode, ObjectLockOwner,
    BaseRow, CommitHandle, CommitProgress, DecisionBoundary, DmlCounts, EffectCommit, EffectCommitError, Engine, Error, InsertBase, Isolation, LockRelease, Outcome,
    ParallelLaunch, ParallelLockWait, ParallelStatement, PartitionWriteBranch, PhysicalReadLease, PhysicalTxPin, ReadTransaction, Reader, Result, Savepoint, SavepointScope, SchemaLockMode, SchemaResource,
    StatementLocks, Snapshot, SnapshotImport, WritePosition, TransactionIds, TransactionStatus, SnapshotId, SnapshotPoint, Statement, TabletWriteBarrier, Transaction, LockWaitKind, LockActivity, LockOwner, LockSnapshot, TransactionActivity, TxId, WriteBranch, WriteReservationId, WriteTarget,
};

/// Materialize a sparse row over its validated physical predecessor.
pub fn apply_column_delta(predecessor: &[u8], delta: &[u8]) -> Result<Vec<u8>> {
    column_row::overlay(predecessor, delta).ok_or(Error::InvalidBatch)
}

/// Extract a sorted, unique set of column IDs from a stored row.
pub fn project_column_row(row: &[u8], columns: &[u32]) -> Result<Vec<u8>> {
    column_row::project(row, std::iter::empty(), columns, row.len()).ok_or(Error::InvalidBatch)
}

/// Visit the stored columns in ID order. An explicit SQL NULL has no bytes.
pub fn visit_column_row<'a>(
    row: &'a [u8],
    mut visit: impl FnMut(u32, Option<&'a [u8]>),
) -> Result<()> {
    let mut fields = column_row::Fields::new(row).ok_or(Error::InvalidBatch)?;
    while let Some((id, bytes)) = fields.next_value().ok_or(Error::InvalidBatch)? {
        visit(id, bytes);
    }
    Ok(())
}
