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

/// Only instrumented recovery-test servers respond to fault requests.
#[inline]
pub fn catalog_step(label: &'static str) {
    #[cfg(feature = "catalog-test")]
    {
        use std::sync::{OnceLock, atomic::{AtomicUsize, Ordering}};
        static TARGET: OnceLock<Option<(String, usize)>> = OnceLock::new();
        static TOTAL: AtomicUsize = AtomicUsize::new(0);
        static CALLS: AtomicUsize = AtomicUsize::new(0);
        let target = TARGET.get_or_init(|| {
            let spec = std::env::var("SEEKDB_TEST_CRASH").ok()?;
            let (name, step) = spec.split_once(':')?;
            Some((name.to_owned(), step.parse().ok()?))
        });
        let Some((name, step)) = target else { return };
        let total = TOTAL.fetch_add(1, Ordering::Relaxed) + 1;
        if (name == label || name == "*")
            && CALLS.fetch_add(1, Ordering::Relaxed) + 1 == *step
        {
            eprintln!("catalog crash point {label} at step {step} total {total}");
            std::process::exit(86);
        }
    }
    #[cfg(not(feature = "catalog-test"))]
    let _ = label;
}

mod change_stream;
mod checkpoint;
use storage_row as column_row;
mod log;
mod memtable;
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
    Dml, FrozenRowVersion, FrozenTabletData, FrozenTabletRow, Mutation, PhysicalRowVersion, PointChange, RowData,
    RowSource, ScanChange, ScanRange, TabletId, VisibleVersion,
};
pub use recovery::{Recovery, ReplayEffectCommit};
pub use txn::{
    HeldObjectLock, LockObject, ObjectLock, ObjectLockAction, ObjectLockKind, ObjectLockMode, ObjectLockOwner,
    BaseRow, CommitProgress, DmlCounts, EffectCommit, EffectCommitError, Engine, Error, InsertBase, Isolation, LockRelease, Outcome,
    ParallelLaunch, ParallelLockWait, ParallelStatement, PartitionWriteBranch, PhysicalReadLease, PhysicalTxPin, ReadTransaction, Reader, Result, Savepoint, SavepointScope, SchemaLockMode, SchemaResource,
    StatementLocks, Snapshot, SnapshotId, SnapshotPoint, Statement, TabletWriteBarrier, Transaction, TransactionActivity, TxId, WriteBranch, WriteReservationId, WriteTarget,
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
