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

#[cfg(feature = "cxx-bridge")]
mod bridge;
mod change_stream;
mod checkpoint;
mod log;
mod mvcc;
mod recovery;
mod txn;

pub use change_stream::{
    BatchCheckpoint, ChangeBatch, ChangeBootstrap, ChangeCheckpoint, ChangeCheckpointKey, ChangeCommit, ChangeEvent,
    ChangePoll, ChangeReader, ChangeStream, ChangedRow, CommittedChanges, ExternalWalRecord, NetChanges,
};
pub use checkpoint::{
    Checkpoint, CommittedRow, FrozenCheckpoint, FrozenTablet, TabletFreezeBoundary, TabletPublication,
};
pub use log::{EffectKind, StorageEffect};
pub use mvcc::{
    Dml, FrozenTabletData, FrozenTabletRow, Mutation, PhysicalRowVersion, PointChange, RowData,
    RowSource, ScanChange, ScanRange, ScanRow, TabletId, VersionRef, Visibility, VisibleVersion,
};
pub use recovery::{Recovery, ReplayEffectCommit};
pub use txn::{
    HeldObjectLock, LockObject, ObjectLock, ObjectLockAction, ObjectLockKind, ObjectLockMode, ObjectLockOwner,
    BaseRow, CommitProgress, DmlCounts, EffectCommit, Engine, Error, InsertBase, Isolation, LockRelease, Outcome,
    OutcomeReclamation, ParallelLaunch, ParallelLockWait, ParallelStatement, PartitionWriteBranch, PhysicalReadLease, ReadTransaction, Reader, Result, Savepoint, SavepointScope, SchemaLockMode, SchemaResource,
    Snapshot, SnapshotId, Statement, TabletWriteBarrier, Transaction, TransactionActivity, TxId, WriteBranch, WriteReservationId, WriteTarget,
};

#[cfg(test)]
mod tests;
