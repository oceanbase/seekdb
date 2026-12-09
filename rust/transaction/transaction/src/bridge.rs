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

use std::{
    iter::Peekable,
    num::{NonZeroU64, NonZeroUsize},
    ops::Bound,
    sync::Arc,
    time::{Duration, Instant},
};

use crate::{
    ChangeCommit, ChangePoll, ChangeStream,
    CommitProgress, CommittedChanges, Dml, RowData, EffectKind, Engine, Error, FrozenTablet, FrozenTabletRow, Isolation, LockRelease, Mutation, NetChanges, Outcome,
    ReadTransaction, Recovery, Result, ScanRange, SchemaLockMode, SchemaResource, Snapshot,
    change_stream::ChangeBatch, LockObject, ObjectLockAction, ObjectLockKind, ObjectLockMode, ObjectLockOwner,
    txn::{ObjectLockActivity, Reader},
    Savepoint, Statement, StorageEffect, TabletId, TabletWriteBarrier, Transaction, TxId, VisibleVersion, WriteReservationId,
};

#[cxx::bridge(namespace = "oceanbase::transaction::transaction_rs")]
mod ffi {
    enum Code {
        Ok,
        InvalidHandle,
        InvalidSavepoint,
        InvalidSnapshot,
        InvalidBatch,
        InvalidLog,
        Conflict,
        Finished,
        Fenced,
        Exhausted,
        WalError,
        InvalidCheckpoint,
        ApplyPending,
        DuplicateKey,
        ReplayIncomplete,
        LocalAppendDisabled,
        InvalidStatement,
        InvalidVersion,
        InvalidSavepointName,
        AdmissionClosed,
        ReadOnly,
        PhysicalMergeRequired,
        StaleWrite,
        StaleSchema,
        Deadlock,
        TimedOut,
        SnapshotNotYetReadable,
        SnapshotExpired,
        RollbackRequired,
        CommitUnknown,
    }

    enum SchemaResourceKind {
        Catalog,
        DatabaseName,
        ObjectName,
        ObjectId,
    }

    enum ResultState {
        Unknown,
        Active,
        Committed,
        Aborted,
    }

    struct TransactionResult {
        code: Code,
        state: ResultState,
        version: u64,
    }

    enum StorageEffectKind {
        Invalid,
        CreateTablets,
        DdlSignal,
        DropTablets,
        WriteSchema,
        SnapshotRetention,
        CompleteTabletDdl,
        WriteReservation,
        TabletBinding,
        ForkTabletMetadata,
        ObjectLocks,
        CreateForkTablets,
        TruncateIndex,
        CreateNativeTablets,
        StageTabletBackfill,
        FinishTabletBackfill,
        ReserveTabletSequence,
    }

    #[repr(u8)]
    enum ObjectLockKind {
        Table = 1,
        Tablet = 2,
        OnlineDdlTable = 3,
        OnlineDdlTablet = 4,
        VectorRefresh = 5,
        Named = 6,
        Dbms = 7,
    }

    #[repr(u8)]
    enum ObjectLockMode {
        RowShare = 1,
        RowExclusive = 2,
        Share = 3,
        ShareRowExclusive = 4,
        Exclusive = 5,
    }

    struct ObjectLockTarget {
        kind: ObjectLockKind,
        object_id: u64,
        mode: ObjectLockMode,
    }

    struct ObjectLockObservation {
        kind: ObjectLockKind,
        object_id: u64,
        owner_category: u8,
        owner_id: u64,
        mode: ObjectLockMode,
        transaction_id: u64,
        version: u64,
        timestamp_us: u64,
        durable: bool,
    }

    struct ObjectLockObservations {
        code: Code,
        locks: Vec<ObjectLockObservation>,
    }

    struct CommitResult {
        code: Code,
        version: u64,
    }

    enum CatalogPollKind {
        CaughtUp,
        Yielded,
        Schema,
    }

    struct CatalogPoll {
        code: Code,
        kind: CatalogPollKind,
        end_lsn: u64,
        scn: u64,
        lsn: u64,
        schema_version: u64,
    }

    struct ByteRange {
        offset: usize,
        len: usize,
    }

    enum WriteKind {
        Insert,
        Update,
        Delete,
        Lock,
        UpdateColumns,
        UpdatePatch,
    }

    struct Write {
        key: ByteRange,
        // A delete carries the storage rowkey here when one is available.
        value: ByteRange,
        before: ByteRange,
        kind: WriteKind,
    }

    struct RowCursorSeed {
        replay_lsn: u64,
        delivered_through_lsn: u64,
        applied_scn: u64,
        catalog_version: u64,
    }

    struct ScanReplayFloor {
        code: Code,
        replay_lsn: u64,
        scanned_lsn: u64,
        catalog_version: u64,
    }

    enum RowPollKind {
        CaughtUp,
        Yielded,
        Commit,
    }

    struct RowPoll {
        code: Code,
        kind: RowPollKind,
        lsn: u64,
        end_lsn: u64,
        scn: u64,
        catalog_version: u64,
        tablets: Vec<u64>,
    }

    enum ChangeRowKind {
        Put,
        Delete,
        Insert,
        Update,
        DeleteWithBefore,
    }

    struct ChangeRow {
        kind: ChangeRowKind,
        key: ByteRange,
        payload: ByteRange,
        before: ByteRange,
        is_delta: bool,
    }

    struct ChangeCommitInfo {
        code: Code,
        tx_id: u64,
        commit_version: u64,
        first_lsn: u64,
    }

    struct OwnedChangeBatch {
        code: Code,
        tablet: u64,
        rows: Vec<ChangeRow>,
        bytes: Vec<u8>,
    }

    struct WriteTarget {
        tablet: u64,
        schema_version: u64,
    }

    struct InsertProbe {
        target: WriteTarget,
        upper_version: u64,
        physical_after: u64,
        physical_through: u64,
    }

    struct InsertResult {
        code: Code,
        // Defined only when code is DuplicateKey.
        duplicate_row: usize,
        // Prefix applied in complete WAL records, including on error.
        applied_rows: usize,
    }

    struct StatementResult {
        code: Code,
        affected_rows: usize,
    }

    struct FreezeTablets {
        code: Code,
        tablets: Vec<u64>,
    }

    struct TabletEviction {
        code: Code,
        more: bool,
    }

    enum BoundKind {
        Unbounded,
        Included,
        Excluded,
    }

    struct ScanBound {
        kind: BoundKind,
        key: ByteRange,
    }

    struct ScanRequest {
        lower: ScanBound,
        upper: ScanBound,
        limit: usize,
        reverse: bool,
    }

    struct PointChange {
        found: bool,
        deleted: bool,
        own_write: bool,
        version: u64,
        is_delta: bool,
        base_version: u64,
        base_sequence: u64,
        value: Vec<u8>,
    }

    struct PointChanges {
        code: Code,
        rows: Vec<PointChange>,
    }

    struct ScanChange {
        key: ScanSlice,
        value: ScanSlice,
        deleted: bool,
        own_write: bool,
        version: u64,
        is_delta: bool,
        base_version: u64,
        base_sequence: u64,
    }

    struct ScanSlice {
        address: usize,
        len: usize,
    }

    struct ScanChanges {
        code: Code,
        rows: Vec<ScanChange>,
        owner: Box<ScanPageOwner>,
    }

    struct TabletDmlCounts {
        tablet: u64,
        inserted: u64,
        updated: u64,
        deleted: u64,
    }

    struct TabletDmlStats {
        code: Code,
        counts: Vec<TabletDmlCounts>,
    }

    struct BoundedRowCount {
        code: Code,
        complete: bool,
        rows: usize,
    }

    struct RowCountDelta {
        code: Code,
        delta: i64,
    }

    struct TransactionActivity {
        id: u64,
        client_id: u32,
        explicit_start: bool,
        read_only: bool,
        sequence: u64,
        has_writes: bool,
        has_read_version: bool,
        read_version: u64,
    }

    struct TabletWriteBlocker {
        code: Code,
        transaction_id: u64,
    }

    struct ActiveTransactions {
        code: Code,
        transactions: Vec<TransactionActivity>,
    }

    struct TabletCoverage {
        tablet: u64,
        from_exclusive: u64,
        through: u64,
        replay_lsn: u64,
    }

    struct EncodedColumn {
        column_id: u32,
        offset: usize,
        tag: u32,
    }

    struct CheckpointPosition {
        code: Code,
        replay_lsn: u64,
        replay_scn: u64,
    }

    struct SubmitCommitResult {
        code: Code,
        accepted: bool,
    }

    unsafe extern "C++" {
        include!("rust/wal.h");
        include!("rust/transaction/transaction/include/commit_notification.h");
        fn before_wal_mark_applied();
        type CommitNotification;
        fn complete(self: Pin<&mut CommitNotification>, code: Code);

        #[namespace = "oceanbase::wal::wal_rs"]
        #[cxx_name = "Stream"]
        type WalStream = wal::Stream;
    }

    extern "Rust" {
        fn describe_column_row(bytes: &[u8], max_columns: u32, output: &mut [EncodedColumn]) -> i32;
        type ScanPageOwner;
        type RecoveryHandle;
        fn open_transaction_recovery(stream: &WalStream, image: &[u8]) -> Box<RecoveryHandle>;
        fn open_imported_transaction_recovery(
            stream: &WalStream,
            image: &[u8],
        ) -> Box<RecoveryHandle>;
        fn inspect_transaction_checkpoint(image: &[u8]) -> CheckpointPosition;
        type CatalogCursorHandle;
        fn open_catalog_cursor(
            stream: &WalStream, start_lsn: u64,
        ) -> Box<CatalogCursorHandle>;
        fn status(self: &CatalogCursorHandle) -> Code;
        fn poll(self: &mut CatalogCursorHandle, replayed_through: u64) -> CatalogPoll;
        type RowChangeCursorHandle;
        type ChangeRowReaderHandle;
        fn open_row_change_cursor(
            self: &EngineHandle, replay_lsn: u64, scanned_lsn: u64, catalog_version: u64,
        ) -> Box<RowChangeCursorHandle>;
        fn status(self: &RowChangeCursorHandle) -> Code;
        fn seed(self: &RowChangeCursorHandle) -> RowCursorSeed;
        fn poll(self: &mut RowChangeCursorHandle, replayed_through: u64) -> RowPoll;
        fn pending_row_transactions(self: &RowChangeCursorHandle, sorted_tablets: &[u64]) -> usize;
        fn skip(self: &mut RowChangeCursorHandle, lsn: u64) -> Code;
        fn scan_replay_floor(self: &RowChangeCursorHandle, durable_lsn: u64) -> ScanReplayFloor;
        fn confirm_scan_floor(self: &mut RowChangeCursorHandle, replay_lsn: u64) -> Code;
        fn dispatch(self: &RowChangeCursorHandle, lsn: u64) -> Box<ChangeRowReaderHandle>;
        fn status(self: &ChangeRowReaderHandle) -> Code;
        fn commit_info(self: &ChangeRowReaderHandle) -> ChangeCommitInfo;
        /// An empty successful batch marks exhaustion.
        fn next_batch(self: &mut ChangeRowReaderHandle) -> OwnedChangeBatch;
        /// Prepare a fresh net view of this commit for a transactional sink.
        fn prepare_net_changes(self: &mut ChangeRowReaderHandle) -> Code;
        fn status(self: &RecoveryHandle) -> Code;
        fn required_physical_tablets(self: &RecoveryHandle) -> Vec<u64>;
        fn validate_physical_coverage(self: &mut RecoveryHandle, installed: &[TabletCoverage]) -> Code;
        fn lookup_outcome(self: &RecoveryHandle, id: u64) -> TransactionResult;
        fn pending_row_outcome(self: &RecoveryHandle, id: u64, sequence: u64) -> TransactionResult;
        fn enable_history_retention(self: &mut RecoveryHandle);
        fn check_replay_start(self: &RecoveryHandle, lsn: u64, scn: u64) -> Code;
        fn apply_record(self: &mut RecoveryHandle, lsn: u64, scn: u64, payload: &[u8]) -> Code;
        fn effect_count(self: &RecoveryHandle, lsn: u64) -> usize;
        fn effect_kind(self: &RecoveryHandle, lsn: u64, index: usize) -> StorageEffectKind;
        fn effect_payload(self: &RecoveryHandle, lsn: u64, index: usize) -> &[u8];
        fn effect_source_version(self: &RecoveryHandle, lsn: u64) -> CommitResult;
        fn freeze_effect_source(
            self: &RecoveryHandle, lsn: u64, tablet: u64, lower: u64, through: u64,
        ) -> Box<FrozenTabletHandle>;
        fn acknowledge_effect_commit(self: &mut RecoveryHandle, lsn: u64) -> Code;
        fn admit_replayed_read(self: &mut RecoveryHandle, replayed_scn: u64) -> Box<SnapshotHandle>;
        fn seal(self: &mut RecoveryHandle, replayed_through: u64) -> Code;
        fn check_promotion(self: &RecoveryHandle) -> Code;
        fn promote_transaction_recovery(recovery: Box<RecoveryHandle>, memory_budget: usize) -> Box<EngineHandle>;

        type EngineHandle;
        type StorageCommitHandle;
        type FrozenTabletHandle;
        type TransactionHandle;
        type SnapshotHandle;
        type PhysicalReadHandle;
        type StatementHandle;
        type SavepointHandle;
        type LockReleaseHandle;
        type ReadTransactionHandle;
        fn begin_read_transaction(
            snapshot: Box<SnapshotHandle>, repeatable_read: bool, timeout_us: u64,
        ) -> Box<ReadTransactionHandle>;
        fn status(self: &ReadTransactionHandle) -> Code;
        fn requires_refresh(self: &ReadTransactionHandle) -> bool;
        fn refresh(self: &mut ReadTransactionHandle, snapshot: &SnapshotHandle) -> Code;
        fn snapshot(self: &ReadTransactionHandle) -> Box<SnapshotHandle>;
        fn savepoint(self: &mut ReadTransactionHandle, name: &[u8], replace: bool) -> Code;
        fn rollback_to(self: &mut ReadTransactionHandle, name: &[u8]) -> Code;
        fn release_savepoint(self: &mut ReadTransactionHandle, name: &[u8]) -> Code;

        /// Persist the full image before advancing WAL retention.
        type CheckpointHandle;
        fn checkpoint(self: &EngineHandle, oldest_pending: u64) -> Box<CheckpointHandle>;
        fn status(self: &CheckpointHandle) -> Code;
        fn replay_lsn(self: &CheckpointHandle) -> u64;
        fn replay_scn(self: &CheckpointHandle) -> u64;
        fn bytes(self: &CheckpointHandle) -> &[u8];
        fn acknowledge_checkpoint(self: &EngineHandle, checkpoint: &CheckpointHandle) -> Code;
        fn can_release_tablet(self: &EngineHandle, tablet: u64) -> bool;
        fn tablets_for_eviction(self: &EngineHandle) -> Vec<u64>;
        fn retained_row_bytes(self: &EngineHandle) -> usize;
        fn unpublished_tablet_bytes(
            self: &EngineHandle, tablet: u64, published_through: u64, limit: usize, sample: bool, idle: &mut bool,
        ) -> usize;
        fn seal_freeze_boundary(self: &EngineHandle, minimum: u64) -> Code;
        fn advance_history_floor(self: &EngineHandle, floor: u64) -> Code;
        fn tablets_for_freeze(self: &EngineHandle, minimum: u64) -> FreezeTablets;
        fn freeze_tablet(
            self: &EngineHandle,
            tablet: u64,
            lower_exclusive: u64,
            sparse_history: bool,
            include_pending: bool,
        ) -> Box<FrozenTabletHandle>;
        fn evict_published_tablet_rows(
            self: &EngineHandle,
            frozen: &FrozenTabletHandle,
            installed: &TabletCoverage,
            no_pending_sstables: bool,
        ) -> TabletEviction;
        fn evict_installed_tablet_rows(
            self: &EngineHandle,
            installed: &TabletCoverage,
            no_pending_sstables: bool,
        ) -> TabletEviction;
        fn status(self: &FrozenTabletHandle) -> Code;
        fn tablet_id(self: &FrozenTabletHandle) -> u64;
        fn lower_exclusive(self: &FrozenTabletHandle) -> u64;
        fn at_start(self: &FrozenTabletHandle) -> bool;
        fn is_empty(self: &FrozenTabletHandle) -> bool;
        fn replay_lsn(self: &FrozenTabletHandle) -> u64;
        fn replay_scn(self: &FrozenTabletHandle) -> u64;
        fn latest_version(self: &FrozenTabletHandle) -> u64;
        fn committed_snapshot(self: &FrozenTabletHandle, version: u64) -> Box<SnapshotHandle>;
        // i64::MIN denotes unknown presence at the beginning of the interval.
        fn logical_row_delta(self: &FrozenTabletHandle) -> i64;
        fn status(self: &EngineHandle) -> Code;
        fn take_dml_stats(self: &EngineHandle) -> TabletDmlStats;
        fn restore_dml_stats(self: &EngineHandle, stats: &[TabletDmlCounts]) -> Code;
        fn clone_engine(self: &EngineHandle) -> Box<EngineHandle>;
        fn close_admission(self: &EngineHandle) -> Code;
        fn check_transactions_drained(self: &EngineHandle) -> Code;
        fn retire(self: &EngineHandle);
        fn begin(
            self: &EngineHandle, repeatable_read: bool, read_only: bool, timeout_us: u64,
            client_id: u32, explicit_start: bool,
        ) -> Box<TransactionHandle>;
        fn tablet_write_blocker(self: &EngineHandle, tablet: u64, schema: bool, boundary: u64)
            -> TabletWriteBlocker;
        fn active_transactions(self: &EngineHandle) -> ActiveTransactions;
        fn oldest_readable_version(self: &EngineHandle) -> u64;
        fn read_current(self: &EngineHandle) -> Box<SnapshotHandle>;
        fn read_applied_wal(self: &EngineHandle) -> Box<SnapshotHandle>;
        fn pending_row_resolution_scn(self: &EngineHandle) -> CommitResult;
        fn update_idle_isolation(
            self: &EngineHandle, tx: &mut TransactionHandle, repeatable_read: bool,
        ) -> Code;
        fn txn_snapshot(self: &EngineHandle, tx: &TransactionHandle) -> Box<SnapshotHandle>;
        fn begin_statement(self: &EngineHandle, tx: &TransactionHandle) -> Box<StatementHandle>;
        type ParallelStatementHandle;
        type ParallelLaunchHandle;
        type WriteBranchHandle;
        fn enable_parallel(
            self: &EngineHandle, tx: &TransactionHandle, statement: &StatementHandle,
        ) -> Box<ParallelStatementHandle>;
        fn status(self: &ParallelStatementHandle) -> Code;
        fn join(self: &ParallelStatementHandle) -> Code;
        fn register_launch(self: &ParallelStatementHandle, writer: bool) -> Box<ParallelLaunchHandle>;
        fn finish_parallel_statement(handle: Box<ParallelStatementHandle>, rollback: bool, will_retry: bool)
            -> Box<LockReleaseHandle>;
        fn status(self: &ParallelLaunchHandle) -> Code;
        fn open_writer(self: &ParallelLaunchHandle, partitioned: bool) -> Box<WriteBranchHandle>;
        fn complete_parallel_launch(handle: Box<ParallelLaunchHandle>, succeeded: bool);
        fn status(self: &WriteBranchHandle) -> Code;
        fn complete_parallel_writer(handle: Box<WriteBranchHandle>, succeeded: bool);
        fn lock_parallel_keys(self: &mut WriteBranchHandle, target: WriteTarget,
            writes: &[Write], bytes: &[u8], wait_us: i64) -> Code;
        fn insert_parallel_batches(
            self: &mut WriteBranchHandle, probe: InsertProbe, writes: &[Write],
            bytes: &[u8], present: &[u8],
        ) -> InsertResult;
        fn write_parallel_batches(
            self: &mut WriteBranchHandle, target: WriteTarget, writes: &[Write], bytes: &[u8],
            count_affected: bool,
        ) -> StatementResult;
        fn begin_parallel_savepoint(self: &mut WriteBranchHandle) -> Code;
        fn finish_parallel_savepoint(self: &mut WriteBranchHandle, rollback: bool) -> Code;
        fn parallel_current_snapshot(self: &WriteBranchHandle) -> Box<SnapshotHandle>;
        fn statement_snapshot(
            self: &EngineHandle,
            statement: &StatementHandle,
        ) -> Box<SnapshotHandle>;
        fn renew_statement_snapshot(
            self: &EngineHandle, tx: &TransactionHandle, statement: &mut StatementHandle,
        ) -> Box<SnapshotHandle>;
        fn statement_current_snapshot(
            self: &EngineHandle, tx: &TransactionHandle, statement: &StatementHandle,
        ) -> Box<SnapshotHandle>;
        fn savepoint(self: &EngineHandle, tx: &TransactionHandle) -> Box<SavepointHandle>;
        type SavepointScopeHandle;
        fn begin_savepoint_scope(self: &EngineHandle, tx: &TransactionHandle) -> Box<SavepointScopeHandle>;
        fn status(self: &SavepointScopeHandle) -> Code;
        fn end_savepoint_scope(self: &EngineHandle, tx: &TransactionHandle, scope: &SavepointScopeHandle) -> Code;
        fn rollback_to(self: &EngineHandle, tx: &TransactionHandle, point: &SavepointHandle) -> Code;
        fn release_savepoint(self: &EngineHandle, tx: &TransactionHandle, point: &SavepointHandle) -> Code;
        fn status(self: &SavepointHandle) -> Code;
        fn end_statement(
            self: &EngineHandle,
            tx: &TransactionHandle,
            statement: &StatementHandle,
            rollback: bool,
        ) -> Code;
        fn refresh_retry_snapshot(self: &EngineHandle, tx: &TransactionHandle) -> Code;
        fn lock_schema(
            self: &EngineHandle,
            tx: &TransactionHandle,
            kind: SchemaResourceKind,
            object_id: u64,
            exclusive: bool,
            timeout_us: u64,
        ) -> Code;
        fn register_suspended_parent(
            self: &EngineHandle, child: &TransactionHandle, parent: u64,
        ) -> Code;
        fn watch_write_blocker(
            self: &EngineHandle,
            tx: &TransactionHandle,
            statement: &StatementHandle,
            target: WriteTarget,
            writes: &[Write],
            bytes: &[u8],
        ) -> Box<LockReleaseHandle>;
        fn watch_locking_read(
            self: &EngineHandle,
            tx: &TransactionHandle,
            statement: &StatementHandle,
            tablet: u64,
            lower_kind: BoundKind,
            lower: &[u8],
            upper_kind: BoundKind,
            upper: &[u8],
        ) -> Box<LockReleaseHandle>;
        fn status(self: &LockReleaseHandle) -> Code;
        fn holder(self: &LockReleaseHandle) -> u64;
        fn tablet(self: &LockReleaseHandle) -> u64;
        fn remaining_wait_us(self: &LockReleaseHandle) -> i64;
        fn is_ready(self: &LockReleaseHandle) -> bool;
        fn lock_statement_batch(
            self: &EngineHandle,
            tx: &TransactionHandle,
            statement: &StatementHandle,
            target: WriteTarget,
            writes: &[Write],
            bytes: &[u8],
        ) -> Code;
        fn write_statement_batches(
            self: &EngineHandle,
            tx: &TransactionHandle,
            statement: &StatementHandle,
            target: WriteTarget,
            writes: &[Write],
            bytes: &[u8],
            count_affected: bool,
        ) -> StatementResult;
        fn insert_statement_batches(
            self: &EngineHandle,
            tx: &TransactionHandle,
            statement: &StatementHandle,
            probe: InsertProbe,
            writes: &[Write],
            bytes: &[u8],
            present: &[u8],
        ) -> InsertResult;
        fn savepoint_named(self: &EngineHandle, tx: &TransactionHandle, name: &[u8], replace: bool) -> Code;
        fn has_pending_changes(self: &EngineHandle, tx: &TransactionHandle,
                               since: &[u8], has_changes: &mut bool) -> Code;
        fn rollback_to_named(self: &EngineHandle, tx: &TransactionHandle, name: &[u8]) -> Code;
        fn release_savepoint_named(
            self: &EngineHandle,
            tx: &TransactionHandle,
            name: &[u8],
        ) -> Code;
        fn stage_storage_effect(self: &EngineHandle, tx: &TransactionHandle,
            kind: StorageEffectKind, payload: &[u8]) -> Code;
        fn reserve_tablet_writes(self: &EngineHandle, tx: &TransactionHandle, tablets: &[u64]) -> Code;
        fn stage_write_reservation(self: &EngineHandle, tx: &TransactionHandle,
            owner: u64, tablets: &[u64]) -> Code;
        fn stage_write_schema(self: &EngineHandle, tx: &TransactionHandle,
            tablets: &[u64], version: u64) -> Code;
        fn stage_snapshot_hold(self: &EngineHandle, tx: &TransactionHandle,
            id: u64, retain: bool) -> Code;
        fn lock_objects(self: &EngineHandle, tx: &TransactionHandle, targets: &[ObjectLockTarget],
            owner_category: u8, owner_id: u64, match_held_owner: bool, durable: bool, acquire: bool,
            priority: u8, timeout_us: u64) -> Code;
        fn object_lock_activity(self: &EngineHandle) -> ObjectLockObservations;
        fn open_held_snapshot(self: &EngineHandle, id: u64) -> Box<SnapshotHandle>;
        fn stage_tablet_removal(self: &EngineHandle, tx: &TransactionHandle, tablets: &[u64]) -> Code;
        fn commit_with_storage(self: &EngineHandle, tx: &TransactionHandle) -> Box<StorageCommitHandle>;
        fn submit_row_commit(
            self: &EngineHandle, tx: &TransactionHandle, completion: UniquePtr<CommitNotification>,
        ) -> SubmitCommitResult;
        fn status(self: &StorageCommitHandle) -> Code;
        fn version(self: &StorageCommitHandle) -> u64;
        fn effect_count(self: &StorageCommitHandle) -> usize;
        fn effect_kind(self: &StorageCommitHandle, index: usize) -> StorageEffectKind;
        fn effect_payload(self: &StorageCommitHandle, index: usize) -> &[u8];
        fn effect_source_version(self: &StorageCommitHandle) -> CommitResult;
        fn freeze_effect_source(self: &StorageCommitHandle, tablet: u64, lower: u64, through: u64)
            -> Box<FrozenTabletHandle>;
        fn publish_storage_commit(commit: Box<StorageCommitHandle>) -> Code;
        fn abort(self: &EngineHandle, tx: &TransactionHandle) -> Code;
        fn outcome(self: &EngineHandle, tx: &TransactionHandle) -> TransactionResult;
        fn lookup_outcome(self: &EngineHandle, id: u64) -> TransactionResult;
        fn pending_row_outcome(self: &EngineHandle, id: u64, sequence: u64) -> TransactionResult;

        fn status(self: &TransactionHandle) -> Code;
        fn id(self: &TransactionHandle) -> u64;
        fn status(self: &SnapshotHandle) -> Code;
        fn version(self: &SnapshotHandle) -> u64;
        fn has_transaction_writes(self: &SnapshotHandle) -> bool;
        fn committed_at(self: &SnapshotHandle, version: u64) -> Box<SnapshotHandle>;
        fn can_read_physical_only(self: &SnapshotHandle, tablet: u64, from_exclusive: u64,
                                  through: u64, replay_lsn: u64) -> bool;
        fn pin_physical(
            self: &SnapshotHandle,
            tablet: u64,
            from_exclusive: u64,
            through: u64,
            replay_lsn: u64,
            projection: &[u32],
        ) -> Box<PhysicalReadHandle>;
        fn status(self: &PhysicalReadHandle) -> Code;
        fn check_no_resident_rows(self: &PhysicalReadHandle) -> Code;
        fn resolve_pending_row(self: &PhysicalReadHandle, id: u64, sequence: u64) -> TransactionResult;
        fn check_physical_scan(
            self: &PhysicalReadHandle, lower_kind: BoundKind, lower: &[u8],
            upper_kind: BoundKind, upper: &[u8],
        ) -> Code;
        fn count_uncovered_rows(
            self: &PhysicalReadHandle, lower_kind: BoundKind, lower: &[u8],
            upper_kind: BoundKind, upper: &[u8], version_budget: usize,
        ) -> BoundedRowCount;
        fn estimate_resident_rows(self: &PhysicalReadHandle, version_budget: usize) -> BoundedRowCount;
        fn count_uncovered_row_delta(self: &PhysicalReadHandle, version_budget: usize) -> RowCountDelta;
        fn read_point_changes(
            self: &PhysicalReadHandle,
            keys: &[ByteRange],
            bytes: &[u8],
        ) -> PointChanges;
        fn scan_changes(
            self: &PhysicalReadHandle,
            request: &ScanRequest,
            bytes: &[u8],
        ) -> ScanChanges;
        fn status(self: &StatementHandle) -> Code;
    }
}

#[cfg(feature = "cxx-bridge")]
pub(crate) fn before_wal_mark_applied() {
    ffi::before_wal_mark_applied();
}

use ffi::{
    BoundKind, ByteRange, Code, ResultState, ScanBound, ScanRequest,
    TransactionResult, Write, WriteKind,
};

fn apply_redo_batches(
    rows: &[Mutation<'_>],
    mut apply: impl FnMut(std::ops::Range<usize>) -> Result<()>,
) -> Result<()> {
    if rows.is_empty() {
        return Err(Error::InvalidBatch);
    }
    let mut start = 0;
    while start < rows.len() {
        // A single large row is fragmented by the native transaction writer.
        let count = crate::log::redo_prefix(&rows[start..]).max(1);
        let end = start + count;
        apply(start..end)?;
        start = end;
    }
    Ok(())
}

fn bridge_change(change: crate::PointChange) -> ffi::PointChange {
    let (own_write, version) = match change.version {
        VisibleVersion::OwnWrite => (true, 0),
        VisibleVersion::Committed { version } => (false, version),
    };
    ffi::PointChange {
        found: true,
        deleted: change.value.is_none(),
        own_write,
        version,
        is_delta: change.is_delta,
        base_version: change.base_version,
        base_sequence: change.base_sequence,
        value: change.value.unwrap_or_default(),
    }
}

/// Returns the field count, or -1 for a malformed row. An undersized output
/// reports the required count without writing fields.
fn describe_column_row(bytes: &[u8], max_columns: u32, output: &mut [ffi::EncodedColumn]) -> i32 {
    use crate::column_row::Fields;
    let Some(mut fields) = Fields::new(bytes) else { return -1 };
    let count = fields.remaining();
    if count > max_columns || count > i32::MAX as u32 {
        return -1;
    }
    if count as usize > output.len() {
        return count as i32;
    }
    let mut offset = 8;
    for column in &mut output[..count as usize] {
        let Some(Some((column_id, field))) = fields.next() else { return -1 };
        *column = ffi::EncodedColumn {
            column_id,
            offset: offset + 8,
            tag: u32::from_be_bytes(field[4..8].try_into().unwrap()),
        };
        offset += field.len();
    }
    if fields.next() == Some(None) { count as i32 } else { -1 }
}

// The callback is transferred as an exclusive owner and only invoked by
// the transaction publisher after it releases all engine locks.
unsafe impl Send for ffi::CommitNotification {}

impl From<&Error> for Code {
    fn from(value: &Error) -> Self {
        match value {
            Error::InvalidHandle => Self::InvalidHandle,
            Error::InvalidSavepoint => Self::InvalidSavepoint,
            Error::InvalidSavepointName => Self::InvalidSavepointName,
            Error::InvalidSnapshot => Self::InvalidSnapshot,
            Error::SnapshotNotYetReadable => Self::SnapshotNotYetReadable,
            Error::SnapshotExpired => Self::SnapshotExpired,
            Error::InvalidStatement => Self::InvalidStatement,
            Error::RollbackRequired => Self::RollbackRequired,
            Error::CommitUnknown => Self::CommitUnknown,
            Error::InvalidVersion => Self::InvalidVersion,
            Error::InvalidBatch => Self::InvalidBatch,
            Error::InvalidLog => Self::InvalidLog,
            Error::InvalidCheckpoint => Self::InvalidCheckpoint,
            Error::ReplayIncomplete => Self::ReplayIncomplete,
            Error::EffectsPending => Self::ApplyPending,
            Error::AdmissionClosed => Self::AdmissionClosed,
            Error::Conflict => Self::Conflict,
            Error::StaleWrite => Self::StaleWrite,
            Error::StaleSchema => Self::StaleSchema,
            Error::Deadlock => Self::Deadlock,
            Error::DuplicateKey { .. } => Self::DuplicateKey,
            Error::ReadOnly => Self::ReadOnly,
            Error::PhysicalMergeRequired => Self::PhysicalMergeRequired,
            Error::Finished => Self::Finished,
            Error::TimedOut => Self::TimedOut,
            Error::Fenced => Self::Fenced,
            Error::Exhausted => Self::Exhausted,
            Error::Wal(wal::Error::ApplyPending) => Self::ApplyPending,
            Error::Wal(wal::Error::LocalAppendDisabled) => Self::LocalAppendDisabled,
            Error::Wal(_) => Self::WalError,
        }
    }
}

fn status<T>(result: &Result<T>) -> Code {
    result.as_ref().map_or_else(Code::from, |_| Code::Ok)
}

struct CatalogCursorHandle(Result<ChangeStream>);

fn open_catalog_cursor(
    stream: &wal::Stream,
    start_lsn: u64,
) -> Box<CatalogCursorHandle> {
    Box::new(CatalogCursorHandle(ChangeStream::open_catalog(
        stream.clone(),
        start_lsn,
    )))
}

impl CatalogCursorHandle {
    fn status(&self) -> Code {
        status(&self.0)
    }

    fn poll(&mut self, replayed_through: u64) -> ffi::CatalogPoll {
        self.poll_inner(replayed_through).unwrap_or_else(|error| ffi::CatalogPoll {
            code: Code::from(&error),
            kind: ffi::CatalogPollKind::CaughtUp,
            end_lsn: 0,
            scn: 0,
            lsn: 0,
            schema_version: 0,
        })
    }

    fn poll_inner(&mut self, replayed_through: u64) -> Result<ffi::CatalogPoll> {
        use ffi::CatalogPollKind as Kind;
        let stream = self.0.as_mut().map_err(|error| *error)?;
        // The fetcher calls poll again only after handling the last delivery.
        if let Some(commit) = stream.current_commit() {
            stream.acknowledge_catalog(commit)?;
        }
        let (kind, lsn, schema_version) = match stream.poll(replayed_through, NonZeroUsize::new(256).unwrap())? {
            ChangePoll::Ready(commit) => (Kind::Schema, commit.lsn, stream.schema_version()?.get()),
            poll => {
                let checkpoint = stream.checkpoint()?;
                stream.confirm_checkpoint(checkpoint)?;
                let kind = if poll == ChangePoll::CaughtUp { Kind::CaughtUp } else { Kind::Yielded };
                (kind, 0, 0)
            }
        };
        let (end_lsn, scn) = stream.scanned_position();
        Ok(ffi::CatalogPoll { code: Code::Ok, kind, end_lsn, scn, lsn, schema_version })
    }
}

struct RowChangeCursorHandle {
    stream: Result<ChangeStream>,
    seed: ffi::RowCursorSeed,
}
struct ChangeRowReaderHandle {
    reader: Result<CommittedChanges>,
    net_rows: Option<Peekable<NetChanges>>,
}
impl RowChangeCursorHandle {
    fn status(&self) -> Code {
        status(&self.stream)
    }

    fn seed(&self) -> ffi::RowCursorSeed {
        ffi::RowCursorSeed {
            replay_lsn: self.seed.replay_lsn,
            delivered_through_lsn: self.seed.delivered_through_lsn,
            applied_scn: self.seed.applied_scn,
            catalog_version: self.seed.catalog_version,
        }
    }

    fn poll(&mut self, replayed_through: u64) -> ffi::RowPoll {
        use ffi::RowPollKind as Kind;
        let mut entry = ffi::RowPoll {
            code: Code::Ok,
            kind: Kind::CaughtUp,
            lsn: 0,
            end_lsn: 0,
            scn: 0,
            catalog_version: 0,
            tablets: Vec::new(),
        };
        let result = (|| {
            let stream = self.stream.as_mut().map_err(|error| *error)?;
            entry.kind = match stream.poll(replayed_through, NonZeroUsize::new(256).unwrap())? {
                ChangePoll::Ready(commit) => {
                    entry.tablets = stream.touched_tablets()?.map(|tablet| tablet.0).collect();
                    entry.lsn = commit.lsn;
                    Kind::Commit
                }
                ChangePoll::CaughtUp => Kind::CaughtUp,
                ChangePoll::Yielded => Kind::Yielded,
            };
            entry.catalog_version = stream.catalog_version().map_or(0, |version| version.get());
            (entry.end_lsn, entry.scn) = stream.scanned_position();
            Ok(())
        })();
        entry.code = status(&result);
        entry
    }

    fn pending_row_transactions(&self, sorted_tablets: &[u64]) -> usize {
        self.stream.as_ref().map_or(0, |stream| {
            stream.pending_row_transactions(|tablet| sorted_tablets.binary_search(&tablet.0).is_ok())
        })
    }

    fn skip(&mut self, lsn: u64) -> Code {
        let result = self.stream.as_mut().map_err(|error| *error).and_then(|stream| {
            let commit = current_commit_at(stream, lsn)?;
            stream.skip(commit)
        });
        status(&result)
    }

    fn scan_replay_floor(&self, durable_lsn: u64) -> ffi::ScanReplayFloor {
        let result = self.stream.as_ref().map_err(Error::from).and_then(|stream| {
            stream.recyclable_scan_checkpoint(crate::ChangeCheckpoint {
                replay_lsn: durable_lsn,
                ..crate::ChangeCheckpoint::default()
            })
        });
        let code = status(&result);
        match result.ok().flatten() {
            Some(position) => ffi::ScanReplayFloor {
                code, replay_lsn: position.replay_lsn,
                scanned_lsn: position.delivered_through_lsn, catalog_version: position.catalog_version,
            },
            None => ffi::ScanReplayFloor { code, replay_lsn: durable_lsn, scanned_lsn: 0, catalog_version: 0 },
        }
    }

    fn confirm_scan_floor(&mut self, replay_lsn: u64) -> Code {
        let result = self.stream.as_mut().map_err(|error| *error).and_then(|stream| {
            let checkpoint = stream.checkpoint()?;
            if checkpoint.replay_lsn != replay_lsn {
                return Err(Error::InvalidCheckpoint);
            }
            stream.confirm_checkpoint(checkpoint)
        });
        status(&result)
    }

    fn dispatch(&self, lsn: u64) -> Box<ChangeRowReaderHandle> {
        let result = self.stream.as_ref().map_err(Error::from).and_then(|stream| {
            stream.dispatch_commit(current_commit_at(stream, lsn)?)
        });
        Box::new(ChangeRowReaderHandle { reader: result, net_rows: None })
    }


}

fn current_commit_at(stream: &ChangeStream, lsn: u64) -> Result<ChangeCommit> {
    stream.current_commit().filter(|commit| commit.lsn == lsn).ok_or(Error::InvalidHandle)
}

impl ChangeRowReaderHandle {
    fn status(&self) -> Code {
        status(&self.reader)
    }

    fn commit_info(&self) -> ffi::ChangeCommitInfo {
        let result = self.reader.as_ref();
        let mut info = ffi::ChangeCommitInfo {
            code: status(&self.reader),
            tx_id: 0,
            commit_version: 0,
            first_lsn: 0,
        };
        if let Ok(changes) = result {
            let commit = changes.commit();
            info.tx_id = commit.transaction.0;
            info.commit_version = commit.version;
            info.first_lsn = changes.first_lsn();
        }
        info
    }

    fn prepare_net_changes(&mut self) -> Code {
        self.net_rows = None;
        match self.reader.as_ref().map_err(Error::from).and_then(CommittedChanges::net_changes)
        {
            Ok(rows) => {
                self.net_rows = Some(rows.peekable());
                Code::Ok
            }
            Err(error) => status::<()>(&Err(error)),
        }
    }

    fn next_batch(&mut self) -> ffi::OwnedChangeBatch {
        let result = if let Some(rows) = &mut self.net_rows {
            Ok(next_net_change_batch(rows))
        } else {
            Err(Error::InvalidHandle)
        };
        let mut output = ffi::OwnedChangeBatch {
            code: status(&result), tablet: 0, rows: Vec::new(), bytes: Vec::new(),
        };
        let Ok(Some(batch)) = result else { return output; };
        output.tablet = batch.tablet.0;
        output.rows.reserve(batch.rows.len());
        for row in batch.rows {
            use ffi::ChangeRowKind as Kind;
            let (kind, before) = match row.dml {
                Some(Dml::Insert) => (Kind::Insert, None),
                Some(Dml::Update { before } | Dml::UpdateColumns { before }) => (Kind::Update, Some(before)),
                Some(Dml::Delete { before }) => (Kind::DeleteWithBefore, Some(before)),
                None if matches!(row.data, RowData::Delete(_)) => (Kind::Delete, None),
                None => (Kind::Put, None),
            };
            output.rows.push(ffi::ChangeRow {
                kind,
                key: push_bytes(&mut output.bytes, &row.key),
                payload: push_bytes(&mut output.bytes, row.data.as_deref().payload().unwrap_or_default()),
                before: push_bytes(&mut output.bytes, before.as_deref().unwrap_or_default()),
                is_delta: matches!(row.data, RowData::Delta(_)),
            });
        }
        output
    }
}

fn next_net_change_batch(rows: &mut Peekable<NetChanges>) -> Option<ChangeBatch> {
    const MAX_ROWS: usize = 256;
    const MAX_BYTES: usize = 4 * 1024 * 1024;
    let tablet = rows.peek()?.0;
    let mut batch = ChangeBatch { tablet, rows: Vec::new() };
    let mut bytes = 0;
    while let Some((next_tablet, row)) = rows.peek() {
        if *next_tablet != tablet || batch.rows.len() >= MAX_ROWS {
            break;
        }
        let before = match row.dml.as_ref() {
            Some(Dml::Update { before } | Dml::UpdateColumns { before } | Dml::Delete { before }) => before.len(),
            _ => 0,
        };
        let row_bytes = row.key.len() + row.data.as_deref().payload().map_or(0, <[u8]>::len) + before;
        if !batch.rows.is_empty() && bytes + row_bytes > MAX_BYTES {
            break;
        }
        bytes += row_bytes;
        batch.rows.push(rows.next().expect("peeked row").1);
    }
    Some(batch)
}

fn bytes_at<'a>(bytes: &'a [u8], range: &ByteRange) -> Result<&'a [u8]> {
    let end = range
        .offset
        .checked_add(range.len)
        .ok_or(Error::InvalidBatch)?;
    bytes.get(range.offset..end).ok_or(Error::InvalidBatch)
}

fn scan_bound<'a>(bytes: &'a [u8], endpoint: &ScanBound) -> Result<Bound<&'a [u8]>> {
    if endpoint.kind == BoundKind::Unbounded {
        Ok(Bound::Unbounded)
    } else {
        key_bound(endpoint.kind, bytes_at(bytes, &endpoint.key)?)
    }
}

fn key_bound(kind: BoundKind, key: &[u8]) -> Result<Bound<&[u8]>> {
    match kind {
        BoundKind::Unbounded => Ok(Bound::Unbounded),
        BoundKind::Included => Ok(Bound::Included(key)),
        BoundKind::Excluded => Ok(Bound::Excluded(key)),
        _ => Err(Error::InvalidBatch),
    }
}

fn push_bytes(output: &mut Vec<u8>, input: &[u8]) -> ByteRange {
    let range = ByteRange {
        offset: output.len(),
        len: input.len(),
    };
    output.extend_from_slice(input);
    range
}

pub struct RecoveryHandle(Result<Recovery>);
struct CheckpointHandle(Result<crate::Checkpoint>);
pub struct EngineHandle(Result<Arc<Engine>>);

// SAFETY: These opaque handles use the names generated by this module's bridge.
unsafe impl cxx::ExternType for EngineHandle {
    type Id = cxx::type_id!("oceanbase::transaction::transaction_rs::EngineHandle");
    type Kind = cxx::kind::Opaque;
}

// SAFETY: The opaque IDs match the types declared by this module's bridge.
unsafe impl cxx::ExternType for RecoveryHandle {
    type Id = cxx::type_id!("oceanbase::transaction::transaction_rs::RecoveryHandle");
    type Kind = cxx::kind::Opaque;
}

unsafe impl cxx::ExternType for StorageCommitHandle {
    type Id = cxx::type_id!("oceanbase::transaction::transaction_rs::StorageCommitHandle");
    type Kind = cxx::kind::Opaque;
}

pub use ffi::Code as BridgeCode;
pub use ffi::{InsertResult as BridgeInsertResult, Write as BridgeWrite, WriteTarget as BridgeWriteTarget};
pub struct StorageCommitHandle(Result<CommitProgress>);

struct FrozenTabletExport {
    reader: Arc<Reader>,
    boundary: Option<crate::TabletFreezeBoundary>,
    tablet: TabletId,
    lower_exclusive: u64,
    through: u64,
    boundary_lsn: u64,
    latest_version: u64,
    row_count: usize,
    logical_row_delta: Option<i64>,
    rows: std::vec::IntoIter<FrozenTabletRow>,
    previous_key: Option<Arc<[u8]>>,
}

impl FrozenTabletExport {
    fn from_tablet(tablet: FrozenTablet, reader: Arc<Reader>) -> Self {
        let position = tablet.applied_position();
        let tablet_id = tablet.tablet_id();
        let lower_exclusive = tablet.lower_exclusive();
        let latest_version = tablet.latest_version();
        let logical_row_delta = tablet.logical_row_delta();
        let rows = tablet.rows;
        Self {
            reader,
            boundary: Some(tablet.boundary),
            tablet: tablet_id,
            lower_exclusive,
            through: position.prev_scn,
            boundary_lsn: position.curr_lsn,
            latest_version,
            row_count: rows.len(),
            logical_row_delta,
            rows,
            previous_key: None,
        }
    }
}

pub struct FrozenTabletHandle(Result<FrozenTabletExport>);
// SAFETY: This is the opaque handle exported by this module's CXX bridge.
unsafe impl cxx::ExternType for FrozenTabletHandle {
    type Id = cxx::type_id!("oceanbase::transaction::transaction_rs::FrozenTabletHandle");
    type Kind = cxx::kind::Opaque;
}

pub struct FrozenTabletPage<'a> {
    pub rows: &'a [FrozenTabletRow],
    pub previous_key: Option<&'a [u8]>,
    pub next_key: Option<&'a [u8]>,
    pub lower_exclusive: u64,
    pub through: u64,
}

pub struct TransactionHandle(Result<Transaction>);

// SAFETY: The opaque name is declared by the transaction CXX bridge.
unsafe impl cxx::ExternType for TransactionHandle {
    type Id = cxx::type_id!("oceanbase::transaction::transaction_rs::TransactionHandle");
    type Kind = cxx::kind::Opaque;
}

impl TransactionHandle {
    pub fn native(&self) -> Result<&Transaction> {
        self.0.as_ref().map_err(Error::from)
    }
}

struct LockReleaseHandle {
    release: Result<Option<LockRelease>>,
    parallel_wait: Option<(TabletId, Instant)>,
}

impl LockReleaseHandle {
    fn status(&self) -> Code {
        status(&self.release)
    }

    fn holder(&self) -> u64 {
        self.release.as_ref().ok().and_then(Option::as_ref).map_or(0, |watch| watch.holder().0)
    }

    fn tablet(&self) -> u64 {
        self.parallel_wait.map_or(0, |(tablet, _)| tablet.0)
    }

    fn remaining_wait_us(&self) -> i64 {
        self.parallel_wait.map_or(0, |(_, deadline)| {
            let remaining = deadline.saturating_duration_since(Instant::now());
            i64::try_from(remaining.as_micros()).unwrap_or(i64::MAX)
        })
    }

    fn is_ready(&self) -> bool {
        self.release.as_ref().ok().and_then(Option::as_ref).is_none_or(LockRelease::is_ready)
    }
}

pub struct SnapshotHandle(Result<Snapshot>);

// SAFETY: The handle is borrowed under its generated C++ name.
unsafe impl cxx::ExternType for SnapshotHandle {
    type Id = cxx::type_id!("oceanbase::transaction::transaction_rs::SnapshotHandle");
    type Kind = cxx::kind::Opaque;
}
struct PhysicalReadHandle(Result<crate::PhysicalReadLease>);
#[allow(dead_code)]
enum ScanPageOwner {
    Borrowed(crate::mvcc::BorrowedScanPage),
    Empty,
}
pub struct StatementHandle(Result<Statement>);

// SAFETY: The opaque name is declared by the transaction CXX bridge.
unsafe impl cxx::ExternType for StatementHandle {
    type Id = cxx::type_id!("oceanbase::transaction::transaction_rs::StatementHandle");
    type Kind = cxx::kind::Opaque;
}

impl StatementHandle {
    pub fn native(&self) -> Result<&Statement> {
        self.0.as_ref().map_err(Error::from)
    }
}
struct ParallelStatementHandle(Result<crate::ParallelStatement>);
struct ParallelLaunchHandle(Result<crate::ParallelLaunch>);
enum BridgeWriteBranch {
    Write(crate::WriteBranch),
    Partition(crate::PartitionWriteBranch),
}
pub struct WriteBranchHandle(Result<BridgeWriteBranch>);

unsafe impl cxx::ExternType for WriteBranchHandle {
    type Id = cxx::type_id!("oceanbase::transaction::transaction_rs::WriteBranchHandle");
    type Kind = cxx::kind::Opaque;
}
struct SavepointHandle(Result<Savepoint>);
struct SavepointScopeHandle(Result<crate::SavepointScope>);

impl SavepointScopeHandle {
    fn status(&self) -> Code {
        status(&self.0)
    }
}

fn open_imported_transaction_recovery(stream: &wal::Stream, image: &[u8]) -> Box<RecoveryHandle> {
    let image = (!image.is_empty()).then_some(image);
    Box::new(RecoveryHandle(Recovery::open_for_import(
        stream.clone(),
        image,
    )))
}

fn inspect_transaction_checkpoint(image: &[u8]) -> ffi::CheckpointPosition {
    match crate::Checkpoint::inspect_position(image) {
        Ok(position) => ffi::CheckpointPosition {
            code: Code::Ok,
            replay_lsn: position.curr_lsn,
            replay_scn: position.prev_scn,
        },
        Err(error) => ffi::CheckpointPosition {
            code: Code::from(&error),
            replay_lsn: 0,
            replay_scn: 0,
        },
    }
}

fn open_transaction_recovery(stream: &wal::Stream, image: &[u8]) -> Box<RecoveryHandle> {
    let image = (!image.is_empty()).then_some(image);
    Box::new(RecoveryHandle(Recovery::open(stream.clone(), image)))
}

#[allow(clippy::boxed_local)] // CXX transfers ownership in a rust::Box.
fn promote_transaction_recovery(recovery: Box<RecoveryHandle>, memory_budget: usize) -> Box<EngineHandle> {
    let engine = recovery.0.and_then(Recovery::promote).map(|engine| {
        engine.set_memory_budget(memory_budget);
        Arc::new(engine)
    });
    Box::new(EngineHandle(engine))
}

impl CheckpointHandle {
    fn status(&self) -> Code {
        status(&self.0)
    }

    fn replay_lsn(&self) -> u64 {
        self.0.as_ref().map_or(0, crate::Checkpoint::replay_lsn)
    }

    fn replay_scn(&self) -> u64 {
        self.0.as_ref().map_or(0, crate::Checkpoint::replay_scn)
    }

    fn bytes(&self) -> &[u8] {
        self.0.as_ref().map_or(&[], crate::Checkpoint::bytes)
    }
}

impl RecoveryHandle {
    pub fn effect_replay(&self, lsn: u64) -> Result<(&Recovery, &crate::ReplayEffectCommit)> {
        let recovery = self.0.as_ref().map_err(Error::from)?;
        let effect = recovery.pending_effect_commit().filter(|effect| effect.lsn == lsn)
            .ok_or(Error::InvalidHandle)?;
        Ok((recovery, effect))
    }

    fn status(&self) -> Code {
        status(&self.0)
    }

    fn required_physical_tablets(&self) -> Vec<u64> {
        self.0.as_ref().map_or_else(|_| Vec::new(), |recovery| {
            recovery.required_physical_tablets().into_iter().map(|tablet| tablet.0).collect()
        })
    }

    fn validate_physical_coverage(&mut self, installed: &[ffi::TabletCoverage]) -> Code {
        let installed: Vec<_> = installed.iter().map(crate::TabletPublication::from).collect();
        status(&self.0.as_mut().map_err(|error| *error)
            .and_then(|recovery| recovery.validate_physical_coverage(&installed)))
    }

    fn lookup_outcome(&self, id: u64) -> TransactionResult {
        transaction_result(
            self.0.as_ref().map_err(Error::from)
                .and_then(|recovery| recovery.outcome(TxId(id))),
        )
    }

    fn enable_history_retention(&mut self) {
        if let Ok(recovery) = &mut self.0 {
            recovery.enable_history_retention();
        }
    }

    fn pending_row_outcome(&self, id: u64, sequence: u64) -> TransactionResult {
        transaction_result(self.0.as_ref().map_err(Error::from)
            .and_then(|recovery| recovery.pending_row_outcome(TxId(id), sequence)).map(Some))
    }

    fn check_replay_start(&self, lsn: u64, scn: u64) -> Code {
        status(
            &self
                .0
                .as_ref()
                .map_err(|error| *error)
                .and_then(|recovery| recovery.check_replay_start(lsn, scn)),
        )
    }

    fn apply_record(&mut self, lsn: u64, scn: u64, payload: &[u8]) -> Code {
        status(&match &mut self.0 {
            Ok(recovery) => recovery.apply_record(lsn, scn, payload),
            Err(error) => Err(*error),
        })
    }

    fn pending_effect_at(&self, lsn: u64) -> Option<&crate::ReplayEffectCommit> {
        self.0.as_ref().ok()?.pending_effect_commit().filter(|commit| commit.lsn == lsn)
    }

    fn effect_count(&self, lsn: u64) -> usize {
        self.pending_effect_at(lsn).map_or(0, |commit| commit.effects.len())
    }

    fn effect_kind(&self, lsn: u64, index: usize) -> ffi::StorageEffectKind {
        self.pending_effect_at(lsn)
            .and_then(|commit| commit.effects.get(index))
            .map_or(ffi::StorageEffectKind::Invalid, |effect| effect.kind.into())
    }

    fn effect_payload(&self, lsn: u64, index: usize) -> &[u8] {
        self.pending_effect_at(lsn)
            .and_then(|commit| commit.effects.get(index))
            .map_or(&[], |effect| effect.payload.as_slice())
    }

    fn effect_source_version(&self, lsn: u64) -> ffi::CommitResult {
        let result = self.0.as_ref().map_err(Error::from)
            .and_then(|recovery| recovery.effect_source_version(lsn));
        ffi::CommitResult { code: status(&result), version: result.ok().flatten().unwrap_or(0) }
    }

    fn freeze_effect_source(
        &self,
        lsn: u64,
        tablet: u64,
        lower: u64,
        through: u64,
    ) -> Box<FrozenTabletHandle> {
        let tablet = TabletId(tablet);
        match &self.0 {
            Ok(recovery) => FrozenTabletHandle::effect_source(
                recovery.committed_source_rows(lsn, tablet, lower, through),
                tablet, lower, through, lsn, Arc::clone(recovery.reader()),
            ),
            Err(error) => Box::new(FrozenTabletHandle(Err(*error))),
        }
    }

    fn acknowledge_effect_commit(&mut self, lsn: u64) -> Code {
        status(&match &mut self.0 {
            Ok(recovery) => recovery.acknowledge_effect_commit(lsn),
            Err(error) => Err(*error),
        })
    }

    fn admit_replayed_read(&mut self, replayed_scn: u64) -> Box<SnapshotHandle> {
        Box::new(SnapshotHandle(
            self.0.as_mut().map_err(|error| *error)
                .and_then(|recovery| recovery.admit_read(replayed_scn)),
        ))
    }

    fn seal(&mut self, replayed_through: u64) -> Code {
        status(&match &mut self.0 {
            Ok(recovery) => recovery.seal(replayed_through),
            Err(error) => Err(*error),
        })
    }

    fn check_promotion(&self) -> Code {
        status(
            &self
                .0
                .as_ref()
                .map_err(|error| *error)
                .and_then(Recovery::check_promotion),
        )
    }
}

impl FrozenTabletHandle {
    fn effect_source(
        rows: Result<Vec<FrozenTabletRow>>,
        tablet: TabletId,
        lower_exclusive: u64,
        through: u64,
        boundary_lsn: u64,
        reader: Arc<Reader>,
    ) -> Box<Self> {
        Box::new(Self(rows.map(|rows| FrozenTabletExport {
            reader,
            boundary: None,
            tablet,
            lower_exclusive,
            through,
            boundary_lsn,
            latest_version: through,
            row_count: rows.len(),
            logical_row_delta: None,
            rows: rows.into_iter(),
            previous_key: None,
        })))
    }

    fn status(&self) -> Code {
        status(&self.0)
    }

    fn tablet_id(&self) -> u64 {
        self.0.as_ref().map_or(0, |tablet| tablet.tablet.0)
    }

    fn lower_exclusive(&self) -> u64 {
        self.0.as_ref().map_or(0, |tablet| tablet.lower_exclusive)
    }

    fn at_start(&self) -> bool {
        self.0.as_ref().is_ok_and(|tablet| tablet.rows.len() == tablet.row_count)
    }

    fn is_empty(&self) -> bool {
        self.0.as_ref().is_ok_and(|tablet| tablet.rows.len() == 0)
    }

    fn replay_lsn(&self) -> u64 {
        self.0
            .as_ref()
            .map_or(0, |tablet| tablet.boundary_lsn)
    }

    fn replay_scn(&self) -> u64 {
        self.0
            .as_ref()
            .map_or(0, |tablet| tablet.through)
    }

    fn logical_row_delta(&self) -> i64 {
        self.0.as_ref().ok().and_then(|tablet| tablet.logical_row_delta).unwrap_or(i64::MIN)
    }

    fn latest_version(&self) -> u64 {
        self.0.as_ref().map_or(0, |tablet| tablet.latest_version)
    }

    fn committed_snapshot(&self, version: u64) -> Box<SnapshotHandle> {
        Box::new(SnapshotHandle(self.0.as_ref().map_err(Error::from).and_then(|tablet| {
            if !(tablet.lower_exclusive < version && version <= tablet.latest_version) {
                return Err(Error::InvalidVersion);
            }
            tablet.reader.snapshot_at(version)
        })))
    }

    /// Consume one bounded page after the caller successfully processes its borrowed rows.
    /// A single oversized row still forms a page.
    pub fn visit_page<T>(
        &mut self,
        max_rows: usize,
        target_bytes: usize,
        visit: impl FnOnce(FrozenTabletPage<'_>) -> Result<T>,
    ) -> Result<T> {
        let tablet = self.0.as_mut().map_err(|error| Error::from(&*error))?;
        if max_rows == 0 || target_bytes == 0 {
            return Err(Error::InvalidBatch);
        }
        let mut bytes = 0usize;
        let mut count = 0;
        let rows = tablet.rows.as_slice();
        for row in rows.iter().take(max_rows) {
            let consumed = row.key.len().saturating_add(row.data.payload().len())
                .saturating_add(row.shadow.as_ref().map_or(0, |shadow| shadow.payload().len()));
            if count > 0 && consumed > target_bytes.saturating_sub(bytes) {
                break;
            }
            bytes = bytes.saturating_add(consumed);
            count += 1;
        }
        let output = visit(FrozenTabletPage {
            rows: &rows[..count],
            previous_key: tablet.previous_key.as_deref(),
            next_key: rows.get(count).map(|row| row.key.as_ref()),
            lower_exclusive: tablet.lower_exclusive,
            through: tablet.through,
        })?;
        if count > 0 {
            tablet.previous_key = Some(Arc::clone(&rows[count - 1].key));
            tablet.rows.nth(count - 1);
        }
        Ok(output)
    }

}

impl EngineHandle {
    fn status(&self) -> Code {
        status(&self.0)
    }

    fn take_dml_stats(&self) -> ffi::TabletDmlStats {
        match self.with_engine(Engine::take_dml_stats) {
            Ok(stats) => ffi::TabletDmlStats {
                code: Code::Ok,
                counts: stats.into_iter().map(|(tablet, counts)| ffi::TabletDmlCounts {
                    tablet: tablet.0, inserted: counts.inserted,
                    updated: counts.updated, deleted: counts.deleted,
                }).collect(),
            },
            Err(error) => ffi::TabletDmlStats { code: Code::from(&error), counts: Vec::new() },
        }
    }

    fn restore_dml_stats(&self, stats: &[ffi::TabletDmlCounts]) -> Code {
        status(&self.with_engine(|engine| engine.restore_dml_stats(stats.iter().map(|counts| {
            (TabletId(counts.tablet), crate::DmlCounts {
                inserted: counts.inserted, updated: counts.updated, deleted: counts.deleted,
            })
        }))))
    }

    fn clone_engine(&self) -> Box<EngineHandle> {
        Box::new(EngineHandle(self.0.clone()))
    }

    fn close_admission(&self) -> Code {
        status(&self.with_engine(Engine::close_admission))
    }

    fn check_transactions_drained(&self) -> Code {
        match self.with_engine(Engine::transactions_drained) {
            Ok(true) => Code::Ok,
            Ok(false) => Code::ApplyPending,
            Err(err) => Code::from(&err),
        }
    }

    fn retire(&self) {
        if let Ok(engine) = &self.0 {
            engine.retire();
        }
    }

    fn tablets_for_eviction(&self) -> Vec<u64> {
        self.0.as_ref().map(|engine| engine.tablets_for_eviction().into_iter().map(|id| id.0).collect())
            .unwrap_or_default()
    }

    fn retained_row_bytes(&self) -> usize {
        self.0.as_ref().map_or(0, |engine| engine.reader().retained_row_bytes())
    }

    fn unpublished_tablet_bytes(&self, tablet: u64, published_through: u64, limit: usize, sample: bool, idle: &mut bool) -> usize {
        let (bytes, inactive) = self.0.as_ref().map_or((0, false), |engine| {
            engine.measure_unpublished_bytes(TabletId(tablet), published_through, limit, sample)
        });
        *idle = inactive;
        bytes
    }

    fn checkpoint(&self, oldest_pending: u64) -> Box<CheckpointHandle> {
        Box::new(CheckpointHandle(self.with_engine(|engine| {
            engine.checkpoint_with_pending_rows((oldest_pending != u64::MAX).then_some(oldest_pending))
        })))
    }

    fn acknowledge_checkpoint(&self, checkpoint: &CheckpointHandle) -> Code {
        status(&self.with_engine(|engine| engine.acknowledge_checkpoint(checkpoint.0.as_ref()?)))
    }

    fn can_release_tablet(&self, tablet: u64) -> bool {
        self.with_engine(|engine| engine.can_release_tablet(TabletId(tablet))).unwrap_or(false)
    }

    fn freeze_tablet(&self, tablet: u64, lower_exclusive: u64, sparse_history: bool, include_pending: bool) -> Box<FrozenTabletHandle> {
        Box::new(FrozenTabletHandle(self.with_engine(|engine| {
            engine.freeze_tablet_at_applied_cutoff(TabletId(tablet), lower_exclusive, include_pending, sparse_history)
                .map(|frozen| FrozenTabletExport::from_tablet(frozen, Arc::clone(engine.reader())))
        })))
    }

    fn tablets_for_freeze(&self, minimum: u64) -> ffi::FreezeTablets {
        match self.with_engine(|engine| engine.tablets_for_freeze(minimum)) {
            Ok(tablets) => ffi::FreezeTablets {
                code: Code::Ok,
                tablets: tablets.into_iter().map(|tablet| tablet.0).collect(),
            },
            Err(error) => ffi::FreezeTablets {
                code: Code::from(&error),
                tablets: Vec::new(),
            },
        }
    }

    fn advance_history_floor(&self, floor: u64) -> Code {
        status(&self.with_engine(|engine| engine.advance_history_floor(floor)))
    }

    fn seal_freeze_boundary(&self, minimum: u64) -> Code {
        status(&self.with_engine(|engine| engine.seal_freeze_boundary(minimum)))
    }

    fn evict_published_tablet_rows(
        &self, frozen: &FrozenTabletHandle, installed: &ffi::TabletCoverage, no_pending_sstables: bool,
    ) -> ffi::TabletEviction {
        self.with_engine(|engine| {
            let frozen = frozen.0.as_ref()?;
            let boundary = frozen.boundary.as_ref().ok_or(Error::InvalidHandle)?;
            engine.evict_published_rows(boundary, installed.into(), EVICTION_BUDGET, no_pending_sstables)
        }).into()
    }

    fn evict_installed_tablet_rows(&self, installed: &ffi::TabletCoverage, no_pending_sstables: bool) -> ffi::TabletEviction {
        self.with_engine(|engine| {
            engine.evict_at_applied_position(installed.into(), EVICTION_BUDGET, None, no_pending_sstables)
        }).into()
    }

    fn begin(
        &self,
        repeatable_read: bool,
        read_only: bool,
        timeout_us: u64,
        client_id: u32,
        explicit_start: bool,
    ) -> Box<TransactionHandle> {
        Box::new(TransactionHandle(self.0.as_ref().map_err(Error::from).and_then(|engine| {
            engine.begin_for_client_until(
                isolation(repeatable_read), read_only, transaction_deadline(timeout_us)?, client_id, explicit_start,
            )
        })))
    }

    fn tablet_write_blocker(&self, tablet: u64, schema: bool, boundary: u64) -> ffi::TabletWriteBlocker {
        let result = self.with_engine(|engine| {
            let boundary = std::num::NonZeroU64::new(boundary).ok_or(Error::InvalidBatch)?;
            let barrier = if schema {
                TabletWriteBarrier::Schema(boundary)
            } else {
                TabletWriteBarrier::Version(boundary.get())
            };
            engine.tablet_write_blocker(TabletId(tablet), barrier)
        });
        match result {
            Ok(transaction) => ffi::TabletWriteBlocker {
                code: ffi::Code::Ok,
                transaction_id: transaction.map_or(0, |tx| tx.0),
            },
            Err(err) => ffi::TabletWriteBlocker {
                code: ffi::Code::from(&err),
                transaction_id: 0,
            },
        }
    }

    fn active_transactions(&self) -> ffi::ActiveTransactions {
        match self.with_engine(|engine| engine.active_transactions()) {
            Ok(transactions) => ffi::ActiveTransactions {
                code: Code::Ok,
                transactions: transactions.into_iter().map(|entry| ffi::TransactionActivity {
                    id: entry.id.0,
                    client_id: entry.client_id,
                    explicit_start: entry.explicit,
                    read_only: entry.read_only,
                    sequence: entry.sequence,
                    has_writes: entry.has_writes,
                    has_read_version: entry.read_version.is_some(),
                    read_version: entry.read_version.unwrap_or_default(),
                }).collect(),
            },
            Err(error) => ffi::ActiveTransactions {
                code: Code::from(&error),
                transactions: Vec::new(),
            },
        }
    }

    fn oldest_readable_version(&self) -> u64 {
        self.with_engine(|engine| engine.reader().oldest_readable_version()).unwrap_or(0)
    }

    fn open_row_change_cursor(
        &self, replay_lsn: u64, scanned_lsn: u64, catalog_version: u64,
    ) -> Box<RowChangeCursorHandle> {
        let mut seed = ffi::RowCursorSeed {
            replay_lsn, delivered_through_lsn: scanned_lsn, applied_scn: 0, catalog_version,
        };
        let stream = self.with_engine(|engine| {
            if replay_lsn != 0 {
                return engine.resume_change_stream(replay_lsn, scanned_lsn, catalog_version);
            }
            let (stream, position, applied_scn) = engine.seed_change_stream()?;
            seed = ffi::RowCursorSeed {
                replay_lsn: position.replay_lsn,
                delivered_through_lsn: position.delivered_through_lsn,
                applied_scn,
                catalog_version: position.catalog_version,
            };
            Ok(stream)
        });
        Box::new(RowChangeCursorHandle { stream, seed })
    }

    fn read_current(&self) -> Box<SnapshotHandle> {
        Box::new(SnapshotHandle(
            self.with_engine(|engine| engine.snapshot(None)),
        ))
    }

    fn read_applied_wal(&self) -> Box<SnapshotHandle> {
        Box::new(SnapshotHandle(
            self.with_engine(|engine| engine.snapshot_at_applied_wal()),
        ))
    }

    fn pending_row_resolution_scn(&self) -> ffi::CommitResult {
        match self.with_engine(Engine::pending_row_resolution_scn) {
            Ok(version) => ffi::CommitResult { code: Code::Ok, version },
            Err(error) => ffi::CommitResult { code: Code::from(&error), version: 0 },
        }
    }

    fn update_idle_isolation(&self, tx: &mut TransactionHandle, repeatable_read: bool) -> Code {
        let result = match tx.0.as_mut() {
            Ok(tx) => self.with_engine(|engine| {
                engine.update_idle_isolation(tx, isolation(repeatable_read))
            }),
            Err(error) => Err(Error::from(&*error)),
        };
        status(&result)
    }

    fn txn_snapshot(&self, tx: &TransactionHandle) -> Box<SnapshotHandle> {
        Box::new(SnapshotHandle(
            self.with_engine(|engine| engine.snapshot(Some(tx.0.as_ref()?))),
        ))
    }

    fn begin_statement(&self, tx: &TransactionHandle) -> Box<StatementHandle> {
        Box::new(StatementHandle(
            self.with_engine(|engine| engine.begin_statement(tx.0.as_ref()?)),
        ))
    }

    fn enable_parallel(
        &self, tx: &TransactionHandle, statement: &StatementHandle,
    ) -> Box<ParallelStatementHandle> {
        let result = (|| {
            self.0.as_ref()?.enable_parallel(tx.0.as_ref()?, statement.0.as_ref()?)
        })();
        Box::new(ParallelStatementHandle(result))
    }

    fn statement_snapshot(&self, statement: &StatementHandle) -> Box<SnapshotHandle> {
        Box::new(SnapshotHandle(self.with_engine(|engine| {
            engine.statement_snapshot(statement.0.as_ref()?)
        })))
    }

    fn renew_statement_snapshot(
        &self, tx: &TransactionHandle, statement: &mut StatementHandle,
    ) -> Box<SnapshotHandle> {
        Box::new(SnapshotHandle(self.with_engine(|engine| {
            engine.renew_statement_snapshot(tx.0.as_ref()?, statement.0.as_mut().map_err(|error| *error)?)
        })))
    }

    fn statement_current_snapshot(
        &self, tx: &TransactionHandle, statement: &StatementHandle,
    ) -> Box<SnapshotHandle> {
        Box::new(SnapshotHandle(self.with_engine(|engine| {
            engine.statement_current_snapshot(tx.0.as_ref()?, statement.0.as_ref()?)
        })))
    }

    fn savepoint(&self, tx: &TransactionHandle) -> Box<SavepointHandle> {
        Box::new(SavepointHandle(self.with_engine(|engine| engine.savepoint(tx.0.as_ref()?))))
    }

    fn rollback_to(&self, tx: &TransactionHandle, point: &SavepointHandle) -> Code {
        status(&self.with_engine(|engine| engine.rollback_to(tx.0.as_ref()?, point.0.as_ref()?)))
    }

    fn release_savepoint(&self, tx: &TransactionHandle, point: &SavepointHandle) -> Code {
        status(&self.with_engine(|engine| engine.release_savepoint(tx.0.as_ref()?, point.0.as_ref()?)))
    }

    fn end_statement(
        &self,
        tx: &TransactionHandle,
        statement: &StatementHandle,
        rollback: bool,
    ) -> Code {
        status(&self.with_engine(|engine| {
            engine.end_statement(tx.0.as_ref()?, statement.0.as_ref()?, rollback)
        }))
    }

    fn refresh_retry_snapshot(&self, tx: &TransactionHandle) -> Code {
        status(&self.with_engine(|engine| engine.refresh_retry_snapshot(tx.0.as_ref()?)))
    }

    fn lock_schema(
        &self,
        tx: &TransactionHandle,
        kind: ffi::SchemaResourceKind,
        object_id: u64,
        exclusive: bool,
        timeout_us: u64,
    ) -> Code {
        use ffi::SchemaResourceKind as Kind;
        let resource = match kind {
            Kind::Catalog => SchemaResource::Catalog,
            Kind::DatabaseName => SchemaResource::DatabaseName(object_id),
            Kind::ObjectName => SchemaResource::ObjectName(object_id),
            Kind::ObjectId => SchemaResource::ObjectId(object_id),
            _ => return Code::InvalidBatch,
        };
        let mode = if exclusive {
            SchemaLockMode::Exclusive
        } else {
            SchemaLockMode::Shared
        };
        status(&self.with_engine(|engine| {
            engine.wait_for_schema_lock(tx.0.as_ref()?, resource, mode, Duration::from_micros(timeout_us))
        }))
    }

    fn register_suspended_parent(&self, child: &TransactionHandle, parent: u64) -> Code {
        status(&self.with_engine(|engine| engine.register_suspended_parent(child.0.as_ref()?, TxId(parent))))
    }

    fn watch_write_blocker(
        &self,
        tx: &TransactionHandle,
        statement: &StatementHandle,
        target: ffi::WriteTarget,
        writes: &[Write],
        bytes: &[u8],
    ) -> Box<LockReleaseHandle> {
        let watch = self.with_engine(|engine| {
            let keys: Result<Vec<_>> = writes
                .iter()
                .map(|write| bytes_at(bytes, &write.key))
                .collect();
            let keys = keys?;
            let tx = tx.0.as_ref()?;
            match writes.first().map(|write| write.kind) {
                Some(WriteKind::Insert) => {
                    engine.watch_write_blocker(tx, TabletId(target.tablet), &keys)
                }
                Some(_) => engine.watch_statement_write_blocker(
                    tx, statement.0.as_ref()?, crate::WriteTarget::from(target), &keys,
                ),
                None => Err(Error::InvalidBatch),
            }
        });
        Box::new(LockReleaseHandle { release: watch, parallel_wait: None })
    }

    fn watch_locking_read(
        &self,
        tx: &TransactionHandle,
        statement: &StatementHandle,
        tablet: u64,
        lower_kind: BoundKind,
        lower: &[u8],
        upper_kind: BoundKind,
        upper: &[u8],
    ) -> Box<LockReleaseHandle> {
        let watch = self.with_engine(|engine| {
            engine.watch_locking_read(tx.0.as_ref()?, statement.0.as_ref()?, TabletId(tablet), ScanRange {
                lower: key_bound(lower_kind, lower)?,
                upper: key_bound(upper_kind, upper)?,
                reverse: false,
                limit: usize::MAX,
            })
        });
        Box::new(LockReleaseHandle { release: watch, parallel_wait: None })
    }

    fn lock_statement_batch(
        &self,
        tx: &TransactionHandle,
        statement: &StatementHandle,
        target: ffi::WriteTarget,
        writes: &[Write],
        bytes: &[u8],
    ) -> Code {
        status(&self.with_engine(|engine| {
            let keys: Result<Vec<_>> = writes
                .iter()
                .map(|write| bytes_at(bytes, &write.key))
                .collect();
            engine.lock_statement_batch(
                tx.0.as_ref()?,
                statement.0.as_ref()?,
                crate::WriteTarget::from(target),
                &keys?,
            )
        }))
    }

    fn write_statement_batches(
        &self,
        tx: &TransactionHandle,
        statement: &StatementHandle,
        target: ffi::WriteTarget,
        writes: &[Write],
        bytes: &[u8],
        count_affected: bool,
    ) -> ffi::StatementResult {
        let mut affected_rows = 0;
        let result = self.apply_batch(tx, writes, bytes, |engine, tx, rows| {
            let statement = statement.0.as_ref()?;
            let target: crate::WriteTarget = target.into();
            apply_redo_batches(rows, |range| {
                if count_affected {
                    affected_rows += engine.write_statement_batch_count(tx, statement, target, &rows[range])?;
                    Ok(())
                } else {
                    engine.write_statement_batch(tx, statement, target, &rows[range])
                }
            })
        });
        ffi::StatementResult { code: status(&result), affected_rows }
    }

    fn insert_statement_batches(
        &self,
        tx: &TransactionHandle,
        statement: &StatementHandle,
        probe: ffi::InsertProbe,
        writes: &[Write],
        bytes: &[u8],
        present: &[u8],
    ) -> ffi::InsertResult {
        insert_batches(probe, writes, bytes, present, |target, mutations, base| {
            self.with_engine(|engine| {
                engine.insert_statement_batch(
                    tx.0.as_ref()?, statement.0.as_ref()?, target, mutations, base,
                )
            })
        })
    }

    fn apply_batch(
        &self,
        tx: &TransactionHandle,
        writes: &[Write],
        bytes: &[u8],
        apply: impl FnOnce(&Engine, &Transaction, &[Mutation<'_>]) -> Result<()>,
    ) -> Result<()> {
        self.with_engine(|engine| apply(engine, tx.0.as_ref()?, &decode_writes(writes, bytes)?))
    }

    fn begin_savepoint_scope(&self, tx: &TransactionHandle) -> Box<SavepointScopeHandle> {
        Box::new(SavepointScopeHandle(
            self.with_engine(|engine| engine.begin_savepoint_scope(tx.0.as_ref()?)),
        ))
    }

    fn end_savepoint_scope(&self, tx: &TransactionHandle, scope: &SavepointScopeHandle) -> Code {
        status(&self.with_engine(|engine| engine.end_savepoint_scope(tx.0.as_ref()?, scope.0.as_ref()?)))
    }

    fn savepoint_named(&self, tx: &TransactionHandle, name: &[u8], replace: bool) -> Code {
        status(&self.with_engine(|engine| {
            let tx = tx.0.as_ref()?;
            if replace {
                engine.savepoint_named(tx, name)
            } else {
                engine.ensure_named_savepoint(tx, name)
            }
        }))
    }

    fn rollback_to_named(&self, tx: &TransactionHandle, name: &[u8]) -> Code {
        status(&self.with_engine(|engine| engine.rollback_to_named(tx.0.as_ref()?, name)))
    }

    fn has_pending_changes(&self, tx: &TransactionHandle, since: &[u8], has_changes: &mut bool) -> Code {
        status(&self.with_engine(|engine| {
            let since = (!since.is_empty()).then_some(since);
            *has_changes = engine.has_pending_changes(tx.0.as_ref()?, since)?;
            Ok(())
        }))
    }

    fn release_savepoint_named(&self, tx: &TransactionHandle, name: &[u8]) -> Code {
        status(&self.with_engine(|engine| engine.release_savepoint_named(tx.0.as_ref()?, name)))
    }

    fn stage_storage_effect(
        &self,
        tx: &TransactionHandle,
        kind: ffi::StorageEffectKind,
        payload: &[u8],
    ) -> Code {
        let kind = match kind {
            ffi::StorageEffectKind::CreateTablets => EffectKind::CreateTablets,
            ffi::StorageEffectKind::CreateForkTablets => EffectKind::CreateForkTablets,
            ffi::StorageEffectKind::CreateNativeTablets => EffectKind::CreateNativeTablets,
            ffi::StorageEffectKind::StageTabletBackfill => EffectKind::StageTabletBackfill,
            ffi::StorageEffectKind::FinishTabletBackfill => EffectKind::FinishTabletBackfill,
            ffi::StorageEffectKind::ReserveTabletSequence => EffectKind::ReserveTabletSequence,
            ffi::StorageEffectKind::TruncateIndex => EffectKind::TruncateIndex,
            ffi::StorageEffectKind::DdlSignal => EffectKind::DdlSignal,
            ffi::StorageEffectKind::CompleteTabletDdl => EffectKind::CompleteTabletDdl,
            ffi::StorageEffectKind::TabletBinding => EffectKind::TabletBinding,
            ffi::StorageEffectKind::ForkTabletMetadata => EffectKind::ForkTabletMetadata,
            _ => return Code::InvalidBatch,
        };
        status(&self.with_engine(|engine| {
            engine.stage_storage_effect(tx.0.as_ref()?, StorageEffect { kind, payload })
        }))
    }

    fn reserve_tablet_writes(&self, tx: &TransactionHandle, tablets: &[u64]) -> Code {
        let ids: Vec<_> = tablets.iter().copied().map(TabletId).collect();
        status(&self.with_engine(|engine| engine.reserve_tablet_writes(tx.0.as_ref()?, &ids)))
    }

    fn stage_write_reservation(&self, tx: &TransactionHandle, owner: u64, tablets: &[u64]) -> Code {
        status(&self.with_engine(|engine| {
            let owner = WriteReservationId(NonZeroU64::new(owner).ok_or(Error::InvalidHandle)?);
            let tx = tx.0.as_ref()?;
            if tablets.is_empty() {
                engine.stage_release_tablet_writes(tx, owner)
            } else {
                let tablets: Vec<_> = tablets.iter().copied().map(TabletId).collect();
                engine.stage_hold_tablet_writes(tx, owner, &tablets)
            }
        }))
    }

    fn stage_write_schema(&self, tx: &TransactionHandle, tablets: &[u64], version: u64) -> Code {
        let ids: Vec<_> = tablets.iter().copied().map(TabletId).collect();
        status(&self.with_engine(|engine| {
            let version = NonZeroU64::new(version).ok_or(Error::InvalidVersion)?;
            engine.stage_write_schema(tx.0.as_ref()?, &ids, version)
        }))
    }

    fn stage_snapshot_hold(&self, tx: &TransactionHandle, id: u64, retain: bool) -> Code {
        status(&self.with_engine(|engine| {
            let id = crate::SnapshotId(NonZeroU64::new(id).ok_or(Error::InvalidHandle)?);
            let tx = tx.0.as_ref()?;
            if retain {
                engine.stage_hold_snapshot(tx, id)
            } else {
                engine.stage_release_snapshot(tx, id)
            }
        }))
    }

    fn lock_objects(
        &self,
        tx: &TransactionHandle,
        targets: &[ffi::ObjectLockTarget],
        owner_category: u8,
        owner_id: u64,
        match_held_owner: bool,
        durable: bool,
        acquire: bool,
        priority: u8,
        timeout_us: u64,
    ) -> Code {
        status(&self.with_engine(|engine| {
            let targets: Result<Vec<_>> = targets.iter().map(|target| {
                let kind = ObjectLockKind::decode(target.kind.repr).ok_or(Error::InvalidBatch)?;
                let id = NonZeroU64::new(target.object_id).ok_or(Error::InvalidBatch)?;
                let mode = ObjectLockMode::decode(target.mode.repr).ok_or(Error::InvalidBatch)?;
                Ok((LockObject { kind, id }, mode))
            }).collect();
            let tx = tx.0.as_ref()?;
            let owner = ObjectLockOwner { category: owner_category, id: owner_id };
            let action = match (durable, acquire) {
                (true, true) => Some(ObjectLockAction::Acquire),
                (true, false) => Some(ObjectLockAction::Release),
                (false, true) => None,
                (false, false) => return Err(Error::InvalidBatch),
            };
            engine.wait_for_object_locks(tx, targets?, owner, match_held_owner, action,
                priority, Duration::from_micros(timeout_us))
        }))
    }

    fn object_lock_activity(&self) -> ffi::ObjectLockObservations {
        let result = self.with_engine(Engine::object_lock_activity);
        let code = status(&result);
        let locks = result.unwrap_or_default().into_iter().map(|lock| match lock {
            ObjectLockActivity::Durable(held) => ffi::ObjectLockObservation {
                kind: ffi::ObjectLockKind { repr: held.lock.object.kind as u8 },
                object_id: held.lock.object.id.get(),
                owner_category: held.lock.owner.category,
                owner_id: held.lock.owner.id,
                mode: ffi::ObjectLockMode { repr: held.lock.mode as u8 },
                transaction_id: held.transaction.0,
                version: held.version,
                timestamp_us: held.timestamp_us,
                durable: true,
            },
            ObjectLockActivity::Transaction { object, mode, transaction } => ffi::ObjectLockObservation {
                kind: ffi::ObjectLockKind { repr: object.kind as u8 },
                object_id: object.id.get(),
                owner_category: 0,
                owner_id: 0,
                mode: ffi::ObjectLockMode { repr: mode as u8 },
                transaction_id: transaction.0,
                version: 0,
                timestamp_us: 0,
                durable: false,
            },
        }).collect();
        ffi::ObjectLockObservations { code, locks }
    }

    fn open_held_snapshot(&self, id: u64) -> Box<SnapshotHandle> {
        Box::new(SnapshotHandle(self.with_engine(|engine| {
            let id = crate::SnapshotId(NonZeroU64::new(id).ok_or(Error::InvalidHandle)?);
            engine.open_held_snapshot(id)?.ok_or(Error::InvalidSnapshot)
        })))
    }

    fn stage_tablet_removal(&self, tx: &TransactionHandle, tablets: &[u64]) -> Code {
        if tablets.len() > wal::MAX_LOG_BODY_SIZE / size_of::<u64>() {
            return Code::InvalidBatch;
        }
        let ids: Vec<_> = tablets.iter().copied().map(TabletId).collect();
        status(&self.with_engine(|engine| engine.stage_tablet_removal(tx.0.as_ref()?, &ids)))
    }

    fn submit_row_commit(
        &self, tx: &TransactionHandle, mut completion: cxx::UniquePtr<ffi::CommitNotification>,
    ) -> ffi::SubmitCommitResult {
        if completion.is_null() {
            return ffi::SubmitCommitResult { code: Code::InvalidHandle, accepted: false };
        }
        let submitted = self.with_engine(|engine| {
            engine.submit_row_commit(tx.0.as_ref()?, move |result| {
                completion.pin_mut().complete(status(&result));
            })
        });
        ffi::SubmitCommitResult {
            code: status(&submitted),
            accepted: submitted.unwrap_or(false),
        }
    }

    fn commit_with_storage(&self, tx: &TransactionHandle) -> Box<StorageCommitHandle> {
        Box::new(StorageCommitHandle((|| {
            self.0.as_ref()?.commit_with_storage(tx.0.as_ref()?)
        })()))
    }

    fn abort(&self, tx: &TransactionHandle) -> Code {
        status(&self.with_engine(|engine| engine.abort(tx.0.as_ref()?)))
    }

    fn outcome(&self, tx: &TransactionHandle) -> TransactionResult {
        transaction_result(self.with_engine(|engine| {
            engine.transaction_outcome(tx.0.as_ref()?).map(Some)
        }))
    }

    fn lookup_outcome(&self, id: u64) -> TransactionResult {
        transaction_result(self.with_engine(|engine| engine.outcome(TxId(id))))
    }

    fn pending_row_outcome(&self, id: u64, sequence: u64) -> TransactionResult {
        transaction_result(self.with_engine(|engine| engine.reader().pending_row_outcome(TxId(id), sequence)).map(Some))
    }

    pub fn native(&self) -> Result<&Engine> {
        self.0.as_deref().map_err(Error::from)
    }

    pub fn shared_engine(&self) -> Result<&Arc<Engine>> {
        self.0.as_ref().map_err(Error::from)
    }

    fn with_engine<T>(&self, op: impl FnOnce(&Engine) -> Result<T>) -> Result<T> {
        op(self.0.as_ref()?)
    }
}

fn transaction_result(outcome: Result<Option<Outcome>>) -> TransactionResult {
    let (code, state, version) = match outcome {
        Ok(None) => (Code::Ok, ResultState::Unknown, 0),
        Ok(Some(Outcome::Active)) => (Code::Ok, ResultState::Active, 0),
        Ok(Some(Outcome::Committed { version })) => (Code::Ok, ResultState::Committed, version),
        Ok(Some(Outcome::Aborted)) => (Code::Ok, ResultState::Aborted, 0),
        Err(error) => (Code::from(&error), ResultState::Unknown, 0),
    };
    TransactionResult { code, state, version }
}

impl ParallelStatementHandle {
    fn status(&self) -> Code {
        status(&self.0)
    }

    fn join(&self) -> Code {
        status(&self.0.as_ref().map_err(Error::from).and_then(crate::ParallelStatement::join))
    }

    fn register_launch(&self, writer: bool) -> Box<ParallelLaunchHandle> {
        let result = self.0.as_ref().map_err(Error::from).and_then(|scope| scope.register_launch(writer));
        Box::new(ParallelLaunchHandle(result))
    }
}

fn finish_parallel_statement(
    handle: Box<ParallelStatementHandle>,
    rollback: bool,
    will_retry: bool,
) -> Box<LockReleaseHandle> {
    let mut parallel_wait = None;
    let outcome = handle.0.and_then(|scope| {
        if rollback && will_retry {
            scope.finish_and_watch(true)
        } else {
            scope.finish(rollback).map(|()| None)
        }
    });
    let release = outcome.map(|wait| {
        wait.map(|wait| {
            parallel_wait = Some((wait.tablet, wait.deadline));
            wait.release
        })
    });
    Box::new(LockReleaseHandle { release, parallel_wait })
}

impl ParallelLaunchHandle {
    fn status(&self) -> Code {
        status(&self.0)
    }

    fn open_writer(&self, partitioned: bool) -> Box<WriteBranchHandle> {
        let result = self.0.as_ref().map_err(Error::from).and_then(|launch| {
            if partitioned {
                launch.open_partition_writer().map(BridgeWriteBranch::Partition)
            } else {
                launch.open_writer().map(BridgeWriteBranch::Write)
            }
        });
        Box::new(WriteBranchHandle(result))
    }
}

fn complete_parallel_launch(handle: Box<ParallelLaunchHandle>, succeeded: bool) {
    if succeeded {
        if let Ok(launch) = handle.0 {
            launch.finish();
        }
    }
}

impl WriteBranchHandle {
    pub fn statement_snapshot(&self) -> Result<Snapshot> {
        match self.0.as_ref().map_err(Error::from)? {
            BridgeWriteBranch::Write(writer) => writer.statement_snapshot(),
            BridgeWriteBranch::Partition(writer) => writer.statement_snapshot(),
        }
    }

    pub fn insert_batch(
        &mut self,
        target: crate::WriteTarget,
        mutations: &[Mutation<'_>],
        base: crate::InsertBase<'_>,
    ) -> Result<()> {
        match self.0.as_mut().map_err(|error| *error)? {
            BridgeWriteBranch::Write(writer) => writer.insert_batch(target, mutations, base),
            BridgeWriteBranch::Partition(writer) => writer.insert_batch(target, mutations, base),
        }
    }

    fn status(&self) -> Code {
        status(&self.0)
    }

    fn lock_parallel_keys(
        &mut self,
        target: ffi::WriteTarget,
        writes: &[Write],
        bytes: &[u8],
        wait_us: i64,
    ) -> Code {
        let result = (|| {
            let keys = writes.iter().map(|write| bytes_at(bytes, &write.key)).collect::<Result<Vec<_>>>()?;
            let target = crate::WriteTarget::from(target);
            match self.0.as_mut().map_err(|error| *error)? {
                BridgeWriteBranch::Write(writer) if wait_us >= 0 => {
                    let deadline = Instant::now().checked_add(Duration::from_micros(wait_us as u64))
                        .ok_or(Error::InvalidBatch)?;
                    writer.lock_keys_until(target, &keys, deadline)
                }
                BridgeWriteBranch::Write(writer) => writer.lock_keys(target, &keys),
                BridgeWriteBranch::Partition(writer) => writer.lock_keys(target, &keys),
            }
        })();
        status(&result)
    }

    fn insert_parallel_batches(
        &mut self, probe: ffi::InsertProbe, writes: &[Write], bytes: &[u8], present: &[u8],
    ) -> ffi::InsertResult {
        insert_batches(probe, writes, bytes, present, |target, mutations, base| {
            self.insert_batch(target, mutations, base)
        })
    }

    fn write_parallel_batches(
        &mut self,
        target: ffi::WriteTarget,
        writes: &[Write],
        bytes: &[u8],
        count_affected: bool,
    ) -> ffi::StatementResult {
        let mut affected_rows = 0;
        let result = (|| {
            let writer = self.0.as_mut().map_err(|error| *error)?;
            let mutations = decode_writes(writes, bytes)?;
            let target = crate::WriteTarget::from(target);
            apply_redo_batches(&mutations, |range| match (&mut *writer, count_affected) {
                (BridgeWriteBranch::Write(writer), true) => {
                    affected_rows += writer.write_batch_count(target, &mutations[range])?;
                    Ok(())
                }
                (BridgeWriteBranch::Partition(writer), true) => {
                    affected_rows += writer.write_batch_count(target, &mutations[range])?;
                    Ok(())
                }
                (BridgeWriteBranch::Write(writer), false) => writer.write_batch(target, &mutations[range]),
                (BridgeWriteBranch::Partition(writer), false) => writer.write_batch(target, &mutations[range]),
            })
        })();
        ffi::StatementResult { code: status(&result), affected_rows }
    }

    fn begin_parallel_savepoint(&mut self) -> Code {
        status(&self.partition_writer().and_then(crate::PartitionWriteBranch::begin_savepoint))
    }

    fn finish_parallel_savepoint(&mut self, rollback: bool) -> Code {
        status(&self.partition_writer().and_then(|writer| writer.finish_savepoint(rollback)))
    }

    fn parallel_current_snapshot(&self) -> Box<SnapshotHandle> {
        let result = self.0.as_ref().map_err(Error::from).and_then(|writer| match writer {
            BridgeWriteBranch::Partition(writer) => writer.current_snapshot(),
            BridgeWriteBranch::Write(_) => Err(Error::InvalidStatement),
        });
        Box::new(SnapshotHandle(result))
    }

    fn partition_writer(&mut self) -> Result<&mut crate::PartitionWriteBranch> {
        match self.0.as_mut().map_err(|error| *error)? {
            BridgeWriteBranch::Partition(writer) => Ok(writer),
            BridgeWriteBranch::Write(_) => Err(Error::InvalidStatement),
        }
    }
}

fn complete_parallel_writer(handle: Box<WriteBranchHandle>, succeeded: bool) {
    if succeeded {
        match handle.0 {
            Ok(BridgeWriteBranch::Write(writer)) => writer.finish(),
            Ok(BridgeWriteBranch::Partition(writer)) => writer.finish(),
            Err(_) => {}
        }
    }
}

pub fn decode_insert_writes<'a>(writes: &[Write], bytes: &'a [u8]) -> Result<Vec<Mutation<'a>>> {
    if writes.is_empty() || writes.iter().any(|write| write.kind != WriteKind::Insert) {
        return Err(Error::InvalidBatch);
    }
    decode_writes(writes, bytes)
}

fn decode_writes<'a>(writes: &[Write], bytes: &'a [u8]) -> Result<Vec<Mutation<'a>>> {
    writes.iter()
        .map(|write| {
            let key = bytes_at(bytes, &write.key)?;
            let value = bytes_at(bytes, &write.value)?;
            match write.kind {
                WriteKind::Insert => Ok(Mutation::insert(key, value)),
                WriteKind::Update => {
                    Ok(Mutation::update(key, value, bytes_at(bytes, &write.before)?))
                }
                WriteKind::UpdateColumns => {
                    Ok(Mutation::update_columns(key, value, bytes_at(bytes, &write.before)?))
                }
                WriteKind::UpdatePatch => {
                    Ok(Mutation::patch_columns(key, value, bytes_at(bytes, &write.before)?))
                }
                WriteKind::Delete => Ok(Mutation::delete_row(
                    key, (!value.is_empty()).then_some(value), bytes_at(bytes, &write.before)?,
                )),
                _ => Err(Error::InvalidBatch),
            }
        })
        .collect()
}

fn insert_batches(
    probe: ffi::InsertProbe,
    writes: &[Write],
    bytes: &[u8],
    present: &[u8],
    insert: impl FnMut(crate::WriteTarget, &[Mutation<'_>], crate::InsertBase<'_>) -> Result<()>,
) -> ffi::InsertResult {
    let result: Result<ffi::InsertResult> = (|| {
        let mutations = decode_writes(writes, bytes)?;
        let rows: Result<Vec<_>> = present.iter().map(|&flag| match flag {
            0 => Ok(crate::BaseRow::Absent),
            1 => Ok(crate::BaseRow::Present),
            _ => Err(Error::InvalidBatch),
        }).collect();
        let rows = rows?;
        Ok(insert_decoded_batches(probe.target.into(), &mutations, crate::InsertBase {
            upper_version: probe.upper_version,
            physical_after: probe.physical_after,
            physical_through: probe.physical_through,
            rows: &rows,
        }, insert))
    })();
    result.unwrap_or_else(|error| ffi::InsertResult {
        code: (&error).into(), duplicate_row: 0, applied_rows: 0,
    })
}

pub fn insert_decoded_batches(
    target: crate::WriteTarget,
    mutations: &[Mutation<'_>],
    base: crate::InsertBase<'_>,
    mut insert: impl FnMut(crate::WriteTarget, &[Mutation<'_>], crate::InsertBase<'_>) -> Result<()>,
) -> ffi::InsertResult {
    let mut applied_rows = 0;
    let result = if mutations.len() != base.rows.len() {
        Err(Error::InvalidBatch)
    } else {
        apply_redo_batches(mutations, |range| {
            let start = range.start;
            let end = range.end;
            insert(target, &mutations[range.clone()], crate::InsertBase {
                rows: &base.rows[range], ..base
            }).map_err(|error| match error {
                Error::DuplicateKey { row } => Error::DuplicateKey { row: start + row },
                error => error,
            })?;
            applied_rows = end;
            Ok(())
        })
    };
    let duplicate_row = match result {
        Err(Error::DuplicateKey { row }) => row,
        _ => 0,
    };
    ffi::InsertResult { code: status(&result), duplicate_row, applied_rows }
}

impl StorageCommitHandle {
    pub fn effect_commit(&self) -> Result<&crate::EffectCommit> {
        match self.0.as_ref().map_err(Error::from)? {
            CommitProgress::Install(commit) => Ok(commit),
            CommitProgress::Published(_) => Err(Error::InvalidHandle),
        }
    }

    fn status(&self) -> Code {
        status(&self.0)
    }

    fn effect_source_version(&self) -> ffi::CommitResult {
        let result = self.0.as_ref().map_err(Error::from).and_then(|progress| match progress {
            CommitProgress::Install(commit) => Ok(commit.source_version()),
            CommitProgress::Published(_) => Err(Error::InvalidHandle),
        });
        ffi::CommitResult { code: status(&result), version: result.unwrap_or(0) }
    }

    fn freeze_effect_source(
        &self,
        tablet: u64,
        lower: u64,
        through: u64,
    ) -> Box<FrozenTabletHandle> {
        let tablet = TabletId(tablet);
        let result = self.0.as_ref().map_err(Error::from).and_then(|progress| match progress {
            CommitProgress::Install(commit) => Ok(commit),
            CommitProgress::Published(_) => Err(Error::InvalidHandle),
        });
        match result {
            Ok(commit) => FrozenTabletHandle::effect_source(
                commit.committed_source_rows(tablet, lower, through),
                tablet, lower, through, commit.lsn(), Arc::clone(commit.reader()),
            ),
            Err(error) => Box::new(FrozenTabletHandle(Err(error))),
        }
    }

    fn version(&self) -> u64 {
        match &self.0 {
            Ok(CommitProgress::Install(receipt)) => receipt.version(),
            Ok(CommitProgress::Published(version)) => *version,
            Err(_) => 0,
        }
    }

    fn effect_count(&self) -> usize {
        match &self.0 {
            Ok(CommitProgress::Install(receipt)) => receipt.effects().len(),
            _ => 0,
        }
    }

    fn effect(&self, index: usize) -> Option<&StorageEffect<Box<[u8]>>> {
        match &self.0 {
            Ok(CommitProgress::Install(receipt)) => receipt.effects().get(index),
            _ => None,
        }
    }

    fn effect_kind(&self, index: usize) -> ffi::StorageEffectKind {
        self.effect(index)
            .map_or(ffi::StorageEffectKind::Invalid, |effect| effect.kind.into())
    }

    fn effect_payload(&self, index: usize) -> &[u8] {
        self.effect(index).map_or(&[], |effect| effect.payload.as_ref())
    }
}

impl From<ffi::WriteTarget> for crate::WriteTarget {
    fn from(target: ffi::WriteTarget) -> Self {
        Self {
            tablet: TabletId(target.tablet),
            schema_version: NonZeroU64::new(target.schema_version),
        }
    }
}

impl From<EffectKind> for ffi::StorageEffectKind {
    fn from(kind: EffectKind) -> Self {
        match kind {
            EffectKind::CreateTablets => Self::CreateTablets,
            EffectKind::DdlSignal => Self::DdlSignal,
            EffectKind::DropTablets => Self::DropTablets,
            EffectKind::WriteSchema => Self::WriteSchema,
            EffectKind::SnapshotRetention => Self::SnapshotRetention,
            EffectKind::CompleteTabletDdl => Self::CompleteTabletDdl,
            EffectKind::WriteReservation => Self::WriteReservation,
            EffectKind::TabletBinding => Self::TabletBinding,
            EffectKind::ForkTabletMetadata => Self::ForkTabletMetadata,
            EffectKind::ObjectLocks => Self::ObjectLocks,
            EffectKind::CreateForkTablets => Self::CreateForkTablets,
            EffectKind::CreateNativeTablets => Self::CreateNativeTablets,
            EffectKind::StageTabletBackfill => Self::StageTabletBackfill,
            EffectKind::FinishTabletBackfill => Self::FinishTabletBackfill,
            EffectKind::ReserveTabletSequence => Self::ReserveTabletSequence,
            EffectKind::TruncateIndex => Self::TruncateIndex,
        }
    }
}

#[allow(clippy::boxed_local)] // CXX transfers receipt ownership.
fn publish_storage_commit(commit: Box<StorageCommitHandle>) -> Code {
    status(&commit.0.and_then(|result| match result {
        CommitProgress::Install(receipt) => receipt.publish(),
        CommitProgress::Published(version) => Ok(version),
    }))
}

fn transaction_deadline(timeout_us: u64) -> Result<Instant> {
    Instant::now()
        .checked_add(Duration::from_micros(timeout_us))
        .ok_or(Error::InvalidVersion)
}

fn isolation(repeatable_read: bool) -> Isolation {
    if repeatable_read {
        Isolation::RepeatableRead
    } else {
        Isolation::ReadCommitted
    }
}

impl TransactionHandle {
    fn status(&self) -> Code {
        status(&self.0)
    }

    fn id(&self) -> u64 {
        self.0.as_ref().map_or(0, |tx| tx.id().0)
    }
}

struct ReadTransactionHandle(Result<ReadTransaction>);

#[allow(clippy::boxed_local)]
fn begin_read_transaction(
    snapshot: Box<SnapshotHandle>,
    repeatable_read: bool,
    timeout_us: u64,
) -> Box<ReadTransactionHandle> {
    Box::new(ReadTransactionHandle(snapshot.0.and_then(|snapshot| {
        ReadTransaction::begin_until(
            snapshot.reader().clone(),
            isolation(repeatable_read),
            transaction_deadline(timeout_us)?,
        )
    })))
}

impl ReadTransactionHandle {
    fn status(&self) -> Code {
        status(&self.0.as_ref().map_err(Error::from).and_then(ReadTransaction::check_deadline))
    }

    fn requires_refresh(&self) -> bool {
        self.0.as_ref().is_ok_and(ReadTransaction::requires_refresh)
    }

    fn refresh(&mut self, snapshot: &SnapshotHandle) -> Code {
        status(&(|| self.0.as_mut().map_err(|err| *err)?.refresh(snapshot.0.as_ref()?))())
    }

    fn snapshot(&self) -> Box<SnapshotHandle> {
        Box::new(SnapshotHandle(self.0.as_ref().map_err(|err| *err).and_then(ReadTransaction::snapshot)))
    }

    fn savepoint(&mut self, name: &[u8], replace: bool) -> Code {
        status(&self.0.as_mut().map_err(|err| *err).and_then(|tx| {
            if replace { tx.savepoint(name) } else { tx.ensure_savepoint(name) }
        }))
    }

    fn rollback_to(&mut self, name: &[u8]) -> Code {
        status(&self.0.as_mut().map_err(|err| *err).and_then(|tx| tx.rollback_to(name)))
    }

    fn release_savepoint(&mut self, name: &[u8]) -> Code {
        status(&self.0.as_mut().map_err(|err| *err).and_then(|tx| tx.release_savepoint(name)))
    }
}

const EVICTION_BUDGET: NonZeroUsize = NonZeroUsize::new(256).unwrap();

impl From<&ffi::TabletCoverage> for crate::TabletPublication {
    fn from(coverage: &ffi::TabletCoverage) -> Self {
        Self {
            tablet: TabletId(coverage.tablet),
            from_exclusive: coverage.from_exclusive,
            through: coverage.through,
            replay_lsn: coverage.replay_lsn,
        }
    }
}

impl From<Result<(usize, bool)>> for ffi::TabletEviction {
    fn from(result: Result<(usize, bool)>) -> Self {
        match result {
            Ok((_, more)) => Self { code: Code::Ok, more },
            Err(error) => Self { code: Code::from(&error), more: false },
        }
    }
}

impl SnapshotHandle {
    pub fn native(&self) -> Result<&Snapshot> {
        self.0.as_ref().map_err(Error::from)
    }

    fn with_snapshot<T>(&self, visit: impl FnOnce(&Snapshot) -> Result<T>) -> Result<T> {
        visit(self.0.as_ref()?)
    }

    fn committed_at(&self, version: u64) -> Box<SnapshotHandle> {
        Box::new(Self(self.with_snapshot(|snapshot| snapshot.committed_at(version))))
    }

    fn can_read_physical_only(&self, tablet: u64, from_exclusive: u64, through: u64, replay_lsn: u64) -> bool {
        let tablet = TabletId(tablet);
        let coverage = if (from_exclusive, through, replay_lsn) == (0, 0, 0) {
            None
        } else if from_exclusive < through && replay_lsn != 0 {
            Some(crate::TabletPublication { tablet, from_exclusive, through, replay_lsn })
        } else {
            return false;
        };
        self.with_snapshot(|snapshot| snapshot.can_read_physical_only(tablet, coverage)).unwrap_or(false)
    }

    fn pin_physical(
        &self,
        tablet: u64,
        from_exclusive: u64,
        through: u64,
        replay_lsn: u64,
        projection: &[u32],
    ) -> Box<PhysicalReadHandle> {
        let tablet = TabletId(tablet);
        let coverage = (through != 0 || from_exclusive != 0 || replay_lsn != 0)
            .then_some(crate::TabletPublication { tablet, from_exclusive, through, replay_lsn });
        Box::new(PhysicalReadHandle(self.with_snapshot(|snapshot| {
            let mut lease = snapshot.pin_physical(tablet, coverage)?;
            lease.set_projection(projection);
            Ok(lease)
        })))
    }

    fn has_transaction_writes(&self) -> bool {
        self.0.as_ref().is_ok_and(Snapshot::has_transaction_writes)
    }

    fn version(&self) -> u64 {
        self.0.as_ref().map_or(0, Snapshot::version)
    }

    fn status(&self) -> Code {
        status(&self.0)
    }
}

fn bounded_row_count(result: Result<Option<usize>>) -> ffi::BoundedRowCount {
    match result {
        Ok(rows) => ffi::BoundedRowCount { code: Code::Ok, complete: rows.is_some(), rows: rows.unwrap_or(0) },
        Err(error) => ffi::BoundedRowCount { code: Code::from(&error), complete: false, rows: 0 },
    }
}

impl PhysicalReadHandle {
    fn resolve_pending_row(&self, id: u64, sequence: u64) -> TransactionResult {
        transaction_result(self.0.as_ref().map_err(Error::from).and_then(|lease| {
            lease.resolve_pending_row(TxId(id), sequence).map(|version| Some(match version {
                Some(crate::VisibleVersion::OwnWrite) => Outcome::Active,
                Some(crate::VisibleVersion::Committed { version }) => Outcome::Committed { version },
                None => Outcome::Aborted,
            }))
        }))
    }

    fn status(&self) -> Code {
        status(&self.0)
    }

    fn check_no_resident_rows(&self) -> Code {
        status(&self.0.as_ref().map_err(|error| *error).and_then(crate::PhysicalReadLease::check_no_resident_rows))
    }

    fn check_physical_scan(
        &self, lower_kind: BoundKind, lower: &[u8], upper_kind: BoundKind, upper: &[u8],
    ) -> Code {
        status(&self.0.as_ref().map_err(|error| *error).and_then(|lease| {
            lease.check_physical_scan_range(ScanRange {
                lower: key_bound(lower_kind, lower)?,
                upper: key_bound(upper_kind, upper)?,
                reverse: false,
                limit: 1,
            })
        }))
    }

    fn count_uncovered_rows(
        &self,
        lower_kind: BoundKind,
        lower: &[u8],
        upper_kind: BoundKind,
        upper: &[u8],
        version_budget: usize,
    ) -> ffi::BoundedRowCount {
        let result = self.0.as_ref().map_err(|error| *error).and_then(|lease| {
            let range = ScanRange {
                lower: key_bound(lower_kind, lower)?,
                upper: key_bound(upper_kind, upper)?,
                reverse: false,
                limit: 0,
            };
            lease.bounded_uncovered_rows(range, version_budget)
        });
        match result {
            Ok((rows, complete)) => ffi::BoundedRowCount { code: Code::Ok, complete, rows },
            Err(error) => bounded_row_count(Err(error)),
        }
    }

    fn estimate_resident_rows(&self, version_budget: usize) -> ffi::BoundedRowCount {
        bounded_row_count(self.0.as_ref().map_err(|error| *error)
            .and_then(|lease| lease.estimate_resident_rows(version_budget)))
    }

    fn count_uncovered_row_delta(&self, version_budget: usize) -> ffi::RowCountDelta {
        match self.0.as_ref().map_err(|error| *error)
            .and_then(|lease| lease.count_uncovered_row_delta(version_budget))
        {
            Ok(delta) => ffi::RowCountDelta { code: Code::Ok, delta },
            Err(error) => ffi::RowCountDelta { code: Code::from(&error), delta: 0 },
        }
    }

    fn read_point_changes(
        &self,
        keys: &[ByteRange],
        bytes: &[u8],
    ) -> ffi::PointChanges {
        match self.0.as_ref().map_err(|err| *err).and_then(|lease| {
            let keys: Result<Vec<_>> = keys.iter().map(|key| bytes_at(bytes, key)).collect();
            lease.read_changes(&keys?)
        }) {
            Ok(changes) => ffi::PointChanges {
                code: Code::Ok,
                rows: changes
                    .into_iter()
                    .map(|change| match change {
                        Some(change) => bridge_change(change),
                        None => ffi::PointChange {
                            found: false,
                            deleted: false,
                            own_write: false,
                            version: 0,
                            is_delta: false,
                            base_version: 0,
                            base_sequence: 0,
                            value: Vec::new(),
                        },
                    })
                    .collect(),
            },
            Err(error) => ffi::PointChanges {
                code: Code::from(&error),
                rows: Vec::new(),
            },
        }
    }

    fn scan_changes(
        &self,
        request: &ScanRequest,
        bytes: &[u8],
    ) -> ffi::ScanChanges {
        self.scan_borrowed_changes(request, bytes)
    }
}

impl PhysicalReadHandle {
    fn scan_borrowed_changes(&self, request: &ScanRequest, bytes: &[u8]) -> ffi::ScanChanges {
        match self.0.as_ref().map_err(|err| *err).and_then(|lease| {
            let range = ScanRange {
                lower: scan_bound(bytes, &request.lower)?,
                upper: scan_bound(bytes, &request.upper)?,
                reverse: request.reverse,
                limit: request.limit,
            };
            lease.scan_borrowed_page(range)
        }) {
            Ok(page) => {
                let rows = page.rows.iter().map(|row| {
                    let (own_write, version) = match row.version {
                        VisibleVersion::OwnWrite => (true, 0),
                        VisibleVersion::Committed { version } => (false, version),
                    };
                    let key = row.key();
                    let value = row.value();
                    ffi::ScanChange {
                        key: ffi::ScanSlice { address: key.as_ptr() as usize, len: key.len() },
                        value: value.map_or(ffi::ScanSlice { address: 0, len: 0 }, |value| {
                            ffi::ScanSlice { address: value.as_ptr() as usize, len: value.len() }
                        }),
                        deleted: value.is_none(),
                        own_write,
                        version,
                        is_delta: row.delta_base.is_some(),
                        base_version: row.delta_base.map_or(0, |base| base.version),
                        base_sequence: row.delta_base.map_or(0, |base| base.sequence),
                    }
                }).collect();
                ffi::ScanChanges {
                    code: Code::Ok,
                    rows,
                    owner: Box::new(ScanPageOwner::Borrowed(page)),
                }
            }
            Err(error) => ffi::ScanChanges {
                code: Code::from(&error),
                rows: Vec::new(),
                owner: Box::new(ScanPageOwner::Empty),
            },
        }
    }
}

impl SavepointHandle {
    fn status(&self) -> Code {
        status(&self.0)
    }
}

impl StatementHandle {
    fn status(&self) -> Code {
        status(&self.0)
    }
}
