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

//! Row access shared by SQL and KV. A statement can span several tablets.

use error::transaction::Failure as TxFailure;
use std::num::NonZeroU64;
use std::sync::Arc;
use std::time::{Duration, Instant};

use crate::{
    Mutation, StorageEngine, TabletError, TabletId, TabletRead, TransactionError, WriteTarget,
};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Isolation {
    ReadCommitted,
    RepeatableRead,
    Serializable,
}

impl Isolation {
    fn policy(self) -> transaction::Isolation {
        match self {
            Self::ReadCommitted => transaction::Isolation::ReadCommitted,
            Self::RepeatableRead => transaction::Isolation::RepeatableRead,
            Self::Serializable => transaction::Isolation::Serializable,
        }
    }
}

pub enum SnapshotImport {
    Installed,
    Missing,
    AlreadyStarted,
    DifferentDatabase,
    NotSerializable,
    ReadOnlySource,
}

/// Status visible to a caller inspecting an exposed transaction ID.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum TransactionStatus {
    InProgress,
    Committed,
    Aborted,
    Unknown,
    Future,
}

/// Visibility bounds and active transaction IDs at the statement snapshot.
pub struct TransactionIds {
    pub xmin: u64,
    pub xmax: u64,
    pub in_progress: Vec<u64>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum AdvisoryKey {
    Single(i64),
    Pair(i32, i32),
}

impl AdvisoryKey {
    fn internal(self) -> transaction::AdvisoryKey {
        match self {
            Self::Single(key) => transaction::AdvisoryKey::Single(key),
            Self::Pair(first, second) => transaction::AdvisoryKey::Pair(first, second),
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum AdvisoryScope {
    Session,
    Transaction,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum RowLockMode {
    KeyShare,
    Share,
    NoKeyUpdate,
    Update,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum LockWaitKind {
    Transaction,
    Relation,
    Object,
    Advisory,
}

/// A client transaction. Only Engine can modify its state or end it.
pub struct Transaction(pub(super) transaction::Transaction, pub(crate) crate::database::DatabaseTransaction);

impl Transaction {
    pub fn id_is_exposed(&self) -> bool {
        self.0.id_is_exposed()
    }

    pub fn exposed_id(&self) -> u64 {
        self.0.exposed_id().0
    }

    pub fn id(&self) -> u64 {
        self.0.id().0
    }

    pub fn is_read_only(&self) -> bool {
        self.0.is_read_only()
    }

    pub fn top_level_read_only(&self) -> bool {
        self.0.top_level_read_only()
    }

    pub fn deadline(&self) -> Option<Instant> {
        self.0.deadline()
    }

    pub fn isolation(&self) -> Isolation {
        match self.0.isolation() {
            transaction::Isolation::ReadCommitted => Isolation::ReadCommitted,
            transaction::Isolation::RepeatableRead => Isolation::RepeatableRead,
            transaction::Isolation::Serializable => Isolation::Serializable,
        }
    }

    pub fn statement_deadline(&self) -> Option<Instant> {
        self.0.statement_deadline()
    }

    pub fn set_cancellation(&mut self, cancelled: Arc<dyn Fn() -> bool + Send + Sync>) {
        self.0.set_cancellation(cancelled);
    }

    pub fn set_wait_limits(&mut self, statement: Option<Duration>, lock: Option<Duration>) {
        self.0.set_wait_limits(statement, lock);
    }

    pub fn wait_limit(&self, start: Instant) -> (Duration, TransactionError) {
        let (timeout, expired) = self.0.wait_limit(start);
        (timeout, TransactionError::classify(expired))
    }

    pub fn wait_interruptible(
        &self,
        timeout: Duration,
        wait: impl Fn(Duration) -> bool,
    ) -> Result<bool, TransactionError> {
        self.0
            .wait_interruptible(timeout, wait)
            .map_err(TransactionError::classify)
    }
}

pub use catalog_storage::{LockObject, ObjectLockKind, ObjectLockMode};

/// Release the relation locks with the lifetime of this guard.
pub struct StatementLocks {
    _guard: transaction::StatementLocks,
}

/// Pins the read view and rollback boundary for one statement.
pub struct Statement(pub(super) transaction::Statement);

impl Statement {
    pub fn register_temporary(&self, tablets: impl IntoIterator<Item = TabletId>) {
        self.0.register_temporary(tablets);
    }
}

/// Identifies the caller's changes up to a point in the transaction.
/// Unlike a snapshot, this marker does not retain committed history.
#[derive(Clone, Copy)]
pub struct WritePosition(transaction::WritePosition);

/// Wait for a conflicting writer without accessing the transaction wait graph.
#[derive(Clone, Debug)]
pub struct LockRelease(transaction::LockRelease);

impl LockRelease {
    pub fn wait(&self, timeout: Duration) -> bool {
        self.0.wait(timeout)
    }
}

/// Pin a read view without exposing the transaction reader or physical leases.
#[derive(Clone)]
pub struct Snapshot {
    pub(super) view: transaction::Snapshot,
    pub(super) tablets: Arc<crate::TabletStore>,
}

impl Snapshot {
    pub fn owns_current_tablet(&self, tablet: TabletId) -> Result<bool, TransactionError> {
        self.view.owns_current_tablet(tablet).map_err(TransactionError::classify)
    }

    pub fn transaction_status(&self, id: u64) -> Result<TransactionStatus, TransactionError> {
        use transaction::TransactionStatus as Status;
        let status = self.view.transaction_status(transaction::TxId(id)).map_err(TransactionError::classify)?;
        Ok(match status {
            Status::InProgress => TransactionStatus::InProgress,
            Status::Committed => TransactionStatus::Committed,
            Status::Aborted => TransactionStatus::Aborted,
            Status::Unknown => TransactionStatus::Unknown,
            Status::Future => TransactionStatus::Future,
        })
    }

    pub fn transaction_ids(&self) -> Result<TransactionIds, TransactionError> {
        let ids = self.view.transaction_ids().map_err(TransactionError::classify)?;
        Ok(TransactionIds { xmin: ids.xmin, xmax: ids.xmax, in_progress: ids.in_progress })
    }

    pub fn version(&self) -> u64 {
        self.view.version()
    }

    pub fn cache_generation(&self, slot: u16) -> Option<u64> {
        self.view.cache_generation(slot)
    }

    pub fn catalog_generation(&self) -> Option<u64> {
        self.view.catalog_generation()
    }

    /// Retaining this read must not pin history beyond the enclosing read.
    pub fn retain_shared_read(&self, enclosing: &Self) -> Option<Self> {
        Some(Self {
            view: self.view.retain_shared_read(&enclosing.view)?,
            tablets: self.tablets.clone(),
        })
    }

    /// Check a previous read against a fresh snapshot, including the tablet store.
    pub fn can_share_read_view(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.tablets, &other.tablets) && self.view.can_share_read_view(&other.view)
    }

    pub fn changed_by_owner(&self, tablet: TabletId, key: &[u8]) -> Result<bool, TransactionError> {
        self.view.changed_by_owner(tablet, key).map_err(TransactionError::classify)
    }

    pub fn written_by_owner(&self, tablet: TabletId, key: &[u8]) -> Result<bool, TransactionError> {
        self.view.written_by_owner(tablet, key).map_err(TransactionError::classify)
    }

    pub fn current_write_position(&self) -> Result<WritePosition, TransactionError> {
        self.view.current_write_position().map(WritePosition).map_err(TransactionError::classify)
    }

    pub fn changed_since(
        &self, tablet: TabletId, key: &[u8], position: WritePosition,
    ) -> Result<bool, TransactionError> {
        self.view.changed_since(tablet, key, position.0).map_err(TransactionError::classify)
    }

    pub fn deleted_since(
        &self, tablet: TabletId, key: &[u8], position: WritePosition,
    ) -> Result<bool, TransactionError> {
        self.view.deleted_since(tablet, key, position.0).map_err(TransactionError::classify)
    }

    pub fn has_transaction_writes(&self) -> bool {
        self.view.has_transaction_writes()
    }

    pub fn is_own_insert(&self, tablet: TabletId, key: &[u8]) -> Result<bool, TransactionError> {
        self.view.is_own_insert(tablet, key).map_err(TransactionError::classify)
    }

    pub fn try_statement_locks(
        &self,
        relations: Vec<NonZeroU64>,
    ) -> Result<Option<StatementLocks>, TransactionError> {
        self.view
            .try_statement_locks(relations)
            .map(|locks| locks.map(|guard| StatementLocks { _guard: guard }))
            .map_err(TransactionError::classify)
    }
}

/// The owner may have released the lock before the watch was registered.
#[derive(Debug, thiserror::Error)]
#[error("row lock conflict")]
pub struct RowConflict(pub Option<LockRelease>);

/// Distinguish a retryable lock watch from a terminal tablet failure.
#[derive(Debug)]
pub enum WriteError {
    Conflict(Option<LockRelease>),
    Tablet(TabletError),
}

/// Borrows a single statement without exposing the transaction or its lifecycle.
#[derive(Clone, Copy)]
pub struct StatementWrites<'a> {
    storage: &'a crate::DatabaseStore,
    tx: &'a Transaction,
    statement: &'a Statement,
}

impl StatementWrites<'_> {
    /// Reserve an arbiter or tuple key without staging a data mutation.
    /// The caller releases the statement snapshot before waiting and retrying.
    pub fn lock_key(&self, tablet: TabletId, key: &[u8]) -> error::Result<()> {
        let engine = &self.storage.engine;
        let keys = &[key];
        match engine.lock_statement_batch(&self.tx.0, &self.statement.0, tablet, keys) {
            Ok(()) => Ok(()),
            Err(transaction::Error::Outcome(TxFailure::Conflict)) => {
                let watch = engine.watch_statement_lock(
                    &self.tx.0, &self.statement.0, tablet.into(), key, transaction::RowLockMode::Update,
                )
                    .map_err(TransactionError::classify)?;
                Err(RowConflict(watch.map(LockRelease)).into())
            }
            Err(err) => Err(TransactionError::classify(err).into()),
        }
    }
}

impl storage_row::StatementWrite for StatementWrites<'_> {
    fn writer_xid(&self) -> u32 {
        self.tx.0.writer_id().0 as u32
    }

    fn write(
        &self,
        target: WriteTarget,
        mutation: Mutation<'_>,
    ) -> Result<(), storage_row::WriteFailure> {
        use storage_row::WriteFailure;

        self.storage
            .write_or_watch(self.tx, self.statement, target, mutation)
            .map_err(|error| match error {
                WriteError::Conflict(watch) => WriteFailure::Storage(RowConflict(watch).into()),
                WriteError::Tablet(TabletError::Transaction(TransactionError::Outcome(
                    TxFailure::DuplicateKey { .. },
                ))) => WriteFailure::DuplicateKey,
                WriteError::Tablet(error) => WriteFailure::Storage(error.into()),
            })
    }

    fn write_projection(
        &self, tablet: TabletId, unique: bool, mutation: Mutation<'_>,
    ) -> Result<(), storage_row::WriteFailure> {
        use storage_row::WriteFailure;
        let result = self.storage.write_projection(self.tx, self.statement, tablet, unique, mutation);
        match result {
            Ok(()) => Ok(()),
            Err(TabletError::Transaction(TransactionError::Outcome(TxFailure::DuplicateKey { .. }))) =>
                Err(WriteFailure::DuplicateKey),
            Err(TabletError::Transaction(TransactionError::Outcome(TxFailure::Conflict))) => {
                let release = self.storage.engine.watch_statement_write_blocker(
                    &self.tx.0, &self.statement.0, tablet, &[mutation.key()],
                ).map_err(|err| WriteFailure::Storage(TransactionError::classify(err).into()))?;
                Err(WriteFailure::Storage(RowConflict(release.map(LockRelease)).into()))
            }
            Err(error) => Err(WriteFailure::Storage(error.into())),
        }
    }

    fn defer_projection_error(&self, tablet: TabletId) -> error::Result<bool> {
        self.storage.defer_projection_error(self.tx, tablet)
    }

    fn check_index(
        &self, tablet: TabletId, conflict: &mut dyn FnMut(&[u8]) -> error::Result<bool>,
    ) -> Result<(), storage_row::WriteFailure> {
        use storage_row::{ScanRange, WriteFailure};
        let mut check = || -> error::Result<bool> {
            let id = NonZeroU64::new(tablet.0).ok_or(TabletError::UnregisteredTablet(tablet))?;
            self.storage.lock_object(self.tx, LockObject { kind: ObjectLockKind::Table, id },
                ObjectLockMode::Exclusive, false)?;
            // This snapshot includes earlier rows of the same statement and
            // transactions whose locks we waited for, even at repeatable read.
            let snapshot = self.storage.catalog_snapshot(self.tx)?;
            let read = self.storage.read(tablet, &snapshot, None)?;
            for key in read.scan_keys(ScanRange {
                lower: std::ops::Bound::Unbounded, upper: std::ops::Bound::Unbounded,
                reverse: false, limit: usize::MAX,
            })? {
                if conflict(&key?)? {
                    return Ok(true);
                }
            }
            Ok(false)
        };
        if check().map_err(WriteFailure::Storage)? {
            return Err(WriteFailure::DuplicateKey);
        }
        Ok(())
    }

    fn reserve_row_ids(&self, tablet: TabletId, count: NonZeroU64) -> error::Result<std::ops::Range<u64>> {
        if self.tx.is_read_only() {
            return Err(TransactionError::Outcome(TxFailure::ReadOnly).into());
        }
        self.storage.stream.check_local_append_enabled().map_err(crate::Error::wal)?;
        Ok(self.storage.reserve_hidden_ids(tablet, count, self.tx.deadline())?)
    }

    fn reserve_temporary_row_id(&self, tablet: TabletId) -> error::Result<u64> {
        let ids = self.storage.reserve_row_ids(
            self.tx,
            tablet,
            NonZeroU64::MIN,
            self.tx.deadline(),
        )?;
        Ok(ids.start)
    }
}

pub(crate) fn transaction_lock_mode(mode: ObjectLockMode) -> transaction::ObjectLockMode {
    match mode {
        ObjectLockMode::AccessShare => transaction::ObjectLockMode::AccessShare,
        ObjectLockMode::RowShare => transaction::ObjectLockMode::RowShare,
        ObjectLockMode::RowExclusive => transaction::ObjectLockMode::RowExclusive,
        ObjectLockMode::ShareUpdateExclusive => {
            transaction::ObjectLockMode::ShareUpdateExclusive
        }
        ObjectLockMode::Share => transaction::ObjectLockMode::Share,
        ObjectLockMode::ShareRowExclusive => transaction::ObjectLockMode::ShareRowExclusive,
        ObjectLockMode::Exclusive => transaction::ObjectLockMode::Exclusive,
        ObjectLockMode::AccessExclusive => transaction::ObjectLockMode::AccessExclusive,
    }
}

impl crate::DatabaseStore {
    pub fn statement_writes<'a>(
        &'a self,
        tx: &'a Transaction,
        statement: &'a Statement,
    ) -> StatementWrites<'a> {
        StatementWrites { storage: self, tx, statement }
    }

}

impl StorageEngine {
    pub fn begin(
        &self,
        isolation: Isolation,
        read_only: bool,
    ) -> Result<Transaction, TransactionError> {
        self.begin_client_transaction(isolation, read_only, None, 0, true)
    }

    pub fn begin_client_transaction(
        &self,
        isolation: Isolation,
        read_only: bool,
        deadline: Option<Instant>,
        client_id: u32,
        explicit: bool,
    ) -> Result<Transaction, TransactionError> {
        if !read_only {
            self.assist_before_write();
        }
        self.engine.begin_for_client(isolation.policy(), read_only, deadline, client_id, explicit)
            .map(|tx| Transaction(tx, Default::default()))
            .map_err(TransactionError::classify)
    }

    pub fn set_deadline(&self, tx: &mut Transaction, deadline: Option<Instant>) -> Result<(), TransactionError> {
        self.engine.set_deadline(&mut tx.0, deadline).map_err(TransactionError::classify)
    }

    pub fn try_set_mode(
        &self,
        tx: &mut Transaction,
        isolation: Isolation,
        read_only: bool,
    ) -> Result<bool, TransactionError> {
        self.engine.try_set_mode(&mut tx.0, isolation.policy(), read_only).map_err(TransactionError::classify)
    }

    /// Undo the operation on failure without ending the caller's transaction.
    pub fn with_savepoint<T, E: From<TransactionError>>(
        &self,
        tx: &Transaction,
        operation: impl FnOnce() -> Result<T, E>,
    ) -> Result<T, E> {
        let point = self
            .engine
            .savepoint(&tx.0)
            .map_err(TransactionError::classify)?;
        let result = operation();
        self.finish_savepoint(tx, &point, result.is_err())?;
        result
    }

    fn finish_savepoint(
        &self,
        tx: &Transaction,
        point: &transaction::Savepoint,
        failed: bool,
    ) -> Result<(), TransactionError> {
        if failed {
            match self.engine.rollback_to(&tx.0, point) {
                // Preserve the operation error when the whole transaction is already gone.
                Err(transaction::Error::Finished | transaction::Error::Outcome(TxFailure::Deadlock)) => {
                    return Ok(());
                }
                rollback => rollback.map_err(TransactionError::classify)?,
            }
        }
        self.engine
            .release_savepoint(&tx.0, point)
            .map_err(TransactionError::classify)
    }

    pub fn savepoint_named(&self, tx: &Transaction, name: &[u8]) -> Result<(), TransactionError> {
        self.engine
            .savepoint_named(&tx.0, name)
            .map_err(TransactionError::classify)
    }

    pub fn rollback_to_named(&self, tx: &Transaction, name: &[u8]) -> Result<(), TransactionError> {
        self.engine
            .rollback_to_named(&tx.0, name)
            .map_err(TransactionError::classify)
    }

    pub fn release_savepoint_named(
        &self,
        tx: &Transaction,
        name: &[u8],
    ) -> Result<(), TransactionError> {
        self.engine
            .release_savepoint_named(&tx.0, name)
            .map_err(TransactionError::classify)
    }

    pub fn abort(&self, tx: &Transaction) -> Result<(), TransactionError> {
        self.engine.abort(&tx.0).map_err(TransactionError::classify)
    }

    pub fn invalidate_on_commit(
        &self,
        tx: &Transaction,
        slots: &[u16],
    ) -> Result<(), TransactionError> {
        self.engine
            .invalidate_on_commit(&tx.0, slots)
            .map_err(TransactionError::classify)
    }

    pub fn catalog_snapshot(&self, tx: &Transaction) -> Result<Snapshot, TransactionError> {
        self.engine
            .catalog_snapshot(&tx.0)
            .map(|view| Snapshot { view, tablets: self.tablets.clone() })
            .map_err(TransactionError::classify)
    }

    pub fn advisory_lock(
        &self, tx: &Transaction, database: u32, key: crate::AdvisoryKey,
        scope: crate::AdvisoryScope, shared: bool, wait: bool,
    ) -> Result<bool, TransactionError> {
        let scope = match scope {
            AdvisoryScope::Session => transaction::AdvisoryScope::Session,
            AdvisoryScope::Transaction => transaction::AdvisoryScope::Transaction,
        };
        self.engine.advisory_lock(&tx.0, database, key.internal(), scope, shared, wait)
            .map_err(TransactionError::classify)
    }

    pub fn advisory_unlock(&self, client: u32, database: u32, key: crate::AdvisoryKey, shared: bool) -> bool {
        self.engine.advisory_unlock(client, database, key.internal(), shared)
    }

    pub fn advisory_unlock_all(&self, client: u32) {
        self.engine.advisory_unlock_all(client);
    }

    pub fn lock_waiting_clients(&self) -> std::collections::BTreeMap<u32, LockWaitKind> {
        self.engine.lock_waiting_clients().into_iter().map(|(client, kind)| {
            let kind = match kind {
                transaction::LockWaitKind::Transaction => LockWaitKind::Transaction,
                transaction::LockWaitKind::Relation => LockWaitKind::Relation,
                transaction::LockWaitKind::Object => LockWaitKind::Object,
                transaction::LockWaitKind::Advisory => LockWaitKind::Advisory,
            };
            (client, kind)
        }).collect()
    }

    pub fn blocking_clients(&self, client: u32) -> std::collections::BTreeSet<u32> {
        self.engine.blocking_clients(client)
    }

    pub fn lock_object(
        &self,
        tx: &Transaction,
        object: LockObject,
        mode: ObjectLockMode,
        nowait: bool,
    ) -> Result<(), TransactionError> {
        use transaction::ObjectLockOwner;
        let kind = match object.kind {
            ObjectLockKind::Table => transaction::ObjectLockKind::Table,
            ObjectLockKind::Namespace => transaction::ObjectLockKind::Namespace,
            ObjectLockKind::Type => transaction::ObjectLockKind::Type,
            ObjectLockKind::Procedure => transaction::ObjectLockKind::Procedure,
            ObjectLockKind::OperatorClass => transaction::ObjectLockKind::OperatorClass,
            ObjectLockKind::OperatorFamily => transaction::ObjectLockKind::OperatorFamily,
            ObjectLockKind::Publication => transaction::ObjectLockKind::Publication,
            ObjectLockKind::SchemaMember => transaction::ObjectLockKind::SchemaMember,
            ObjectLockKind::Role => transaction::ObjectLockKind::Role,
        };
        let object = transaction::LockObject {
            kind,
            id: object.id,
        };
        let mode = transaction_lock_mode(mode);
        let (timeout, expired) = if nowait {
            (
                Duration::ZERO,
                TransactionError::Outcome(TxFailure::Conflict),
            )
        } else {
            tx.wait_limit(Instant::now())
        };
        self.engine
            .wait_for_object_locks(
                &tx.0,
                vec![(object, mode)],
                ObjectLockOwner { category: 0, id: 0 },
                false,
                None,
                0,
                timeout,
            )
            .map_err(|error| {
                if error == transaction::Error::Outcome(TxFailure::Conflict) {
                    expired
                } else {
                    TransactionError::classify(error)
                }
            })
    }

    pub fn live_tablets(&self) -> Result<std::collections::BTreeSet<TabletId>, TransactionError> {
        self.engine
            .live_tablets()
            .map_err(TransactionError::classify)
    }

    #[inline]
    pub fn snapshot_catalog_generation(
        &self, tx: &Transaction, previous: &Snapshot,
    ) -> Result<Option<u64>, TransactionError> {
        self.engine.snapshot_catalog_generation(&tx.0, &previous.view).map_err(TransactionError::classify)
    }

    pub fn snapshot(&self, tx: Option<&Transaction>) -> Result<Snapshot, TransactionError> {
        self.engine
            .snapshot(tx.map(|tx| &tx.0))
            .map(|view| Snapshot { view, tablets: self.tablets.clone() })
            .map_err(TransactionError::classify)
    }

    pub fn export_snapshot(&self, tx: &Transaction, snapshot: &Snapshot, database: u32)
        -> Result<usize, TransactionError>
    {
        self.engine.export_snapshot(&tx.0, &snapshot.view, database).map_err(TransactionError::classify)
    }

    pub fn import_snapshot(&self, tx: &Transaction, database: u32, owner: u64, ordinal: usize)
        -> Result<SnapshotImport, TransactionError>
    {
        use transaction::SnapshotImport as Import;
        Ok(match self.engine.import_snapshot(&tx.0, database, transaction::TxId(owner), ordinal)
            .map_err(TransactionError::classify)? {
            Import::Installed => SnapshotImport::Installed,
            Import::Missing => SnapshotImport::Missing,
            Import::AlreadyStarted => SnapshotImport::AlreadyStarted,
            Import::DifferentDatabase => SnapshotImport::DifferentDatabase,
            Import::NotSerializable => SnapshotImport::NotSerializable,
            Import::ReadOnlySource => SnapshotImport::ReadOnlySource,
        })
    }

    pub fn allocate_object_id(&self) -> Result<std::num::NonZeroU64, TransactionError> {
        self.engine
            .allocate_object_id()
            .map_err(TransactionError::classify)
    }

    /// Validate a catalog reference against the current physical tablet view.
    pub fn validate_tablet(&self, tablet: TabletId) -> Result<(), TabletError> {
        self.tablets.pin(tablet).map(drop)
    }

    pub fn read(
        &self,
        tablet: TabletId,
        snapshot: &Snapshot,
        columns: Option<&[u32]>,
    ) -> Result<TabletRead, TabletError> {
        match columns {
            Some(ids) => self.tablets.pin_columns(tablet, &snapshot.view, ids),
            None => self.tablets.pin_read(tablet, &snapshot.view),
        }
    }

    pub fn begin_statement(&self, tx: &Transaction) -> Result<Statement, TransactionError> {
        self.engine
            .begin_statement(&tx.0)
            .map(Statement)
            .map_err(TransactionError::classify)
    }

    pub fn statement_snapshot(&self, statement: &Statement) -> Result<Snapshot, TransactionError> {
        self.engine
            .statement_snapshot(&statement.0)
            .map(|view| Snapshot { view, tablets: self.tablets.clone() })
            .map_err(TransactionError::classify)
    }

    /// An arbiter can report a tuple written since the statement began.
    /// Refresh only this transaction's writes, retaining the committed view.
    pub fn statement_current_snapshot(
        &self, tx: &Transaction, statement: &Statement,
    ) -> Result<Snapshot, TransactionError> {
        self.engine
            .statement_current_snapshot(&tx.0, &statement.0)
            .map(|view| Snapshot { view, tablets: self.tablets.clone() })
            .map_err(TransactionError::classify)
    }

    pub fn end_statement(
        &self,
        tx: &Transaction,
        statement: &Statement,
        rollback: bool,
    ) -> Result<(), TransactionError> {
        self.engine
            .end_statement(&tx.0, &statement.0, rollback)
            .map_err(TransactionError::classify)
    }

    pub fn refresh_retry_snapshot(&self, tx: &Transaction) -> Result<(), TransactionError> {
        self.engine
            .refresh_retry_snapshot(&tx.0)
            .map_err(TransactionError::classify)
    }

    /// Stage one mutation without subscribing to lock release.
    pub fn write_in_statement(
        &self,
        tx: &Transaction,
        statement: &Statement,
        target: WriteTarget,
        mutation: Mutation<'_>,
    ) -> Result<(), TabletError> {
        if mutation.is_insert() {
            self.tablets.insert_batch(&self.engine, &tx.0, &statement.0, target, &[mutation])
        } else {
            self.engine.write_statement_batch(&tx.0, &statement.0, target, &[mutation])
                .map_err(TabletError::transaction)
        }
    }

    /// Execute one mutation as a complete statement in an existing transaction.
    pub fn write(
        &self,
        tx: &Transaction,
        target: impl Into<WriteTarget>,
        mutation: Mutation<'_>,
    ) -> Result<(), TabletError> {
        let statement = self.begin_statement(tx).map_err(TabletError::Transaction)?;
        let result = self.write_in_statement(tx, &statement, target.into(), mutation);
        self.end_statement(tx, &statement, result.is_err())
            .map_err(TabletError::Transaction)?;
        result
    }

    /// A conflict leaves the batch untouched so the caller can wait in input order.
    pub fn try_lock_group(
        &self, tx: &Transaction, statement: &Statement, target: WriteTarget, keys: &[&[u8]],
    ) -> error::Result<bool> {
        match self.engine.lock_statement_batch(&tx.0, &statement.0, target, keys) {
            Ok(()) => Ok(true),
            Err(transaction::Error::Outcome(TxFailure::Conflict)) => Ok(false),
            Err(error) => Err(TransactionError::classify(error).into()),
        }
    }

    /// Reserve one existing key. Nonblocking callers never register a wait
    /// edge. A watcher must retry with a fresh statement after release.
    pub fn lock_row(
        &self,
        tx: &Transaction,
        statement: &Statement,
        target: WriteTarget,
        key: &[u8],
        mode: RowLockMode,
        wait: bool,
    ) -> error::Result<bool> {
        let mode = match mode {
            RowLockMode::KeyShare => transaction::RowLockMode::KeyShare,
            RowLockMode::Share => transaction::RowLockMode::Share,
            RowLockMode::NoKeyUpdate => transaction::RowLockMode::NoKeyUpdate,
            RowLockMode::Update => transaction::RowLockMode::Update,
        };
        let result = self.engine.lock_statement_row(&tx.0, &statement.0, target, key, mode);
        match result {
            Ok(()) => Ok(true),
            Err(transaction::Error::Outcome(TxFailure::Conflict)) => {
                if !wait { return Ok(false); }
                let release = self.engine
                    .watch_statement_lock(&tx.0, &statement.0, target, key, mode)
                    .map_err(TransactionError::classify)?;
                Err(RowConflict(release.map(LockRelease)).into())
            }
            Err(error) => Err(TransactionError::classify(error).into()),
        }
    }

    /// The caller owns the statement boundary and decides whether to retry.
    /// Register interest in a blocker while the exact key and statement are live.
    pub fn write_or_watch(
        &self,
        tx: &Transaction,
        statement: &Statement,
        target: WriteTarget,
        mutation: Mutation<'_>,
    ) -> Result<(), WriteError> {
        match self.write_in_statement(tx, statement, target, mutation) {
            Err(TabletError::Transaction(TransactionError::Outcome(TxFailure::Conflict))) => {
                let mode = transaction::RowLockMode::for_mutation(&mutation);
                let release = if mode == transaction::RowLockMode::Update {
                    self.engine.watch_statement_lock(&tx.0, &statement.0, target, mutation.key(), mode)
                } else {
                    self.engine.watch_statement_write_blocker(&tx.0, &statement.0, target, &[mutation.key()])
                }.map_err(|e| WriteError::Tablet(TabletError::transaction(e)))?;
                Err(WriteError::Conflict(release.map(LockRelease)))
            }
            result => result.map_err(WriteError::Tablet),
        }
    }
}

impl StorageEngine {
    /// Exact tablet counter for temporary heaps. A caller
    /// copying it to a new root must exclude concurrent allocators until commit.
    pub fn allocated_row_ids(
        &self,
        tx: &Transaction,
        tablet: TabletId,
    ) -> Result<u64, TabletError> {
        let bound = match self.tablets.tablet_id_bound(&self.engine, tablet) {
            Err(error @ TabletError::UnregisteredTablet(_)) => self.engine
                .pending_sequence_bound(&tx.0, tablet, crate::tablet::effects::RESERVE_TABLET_IDS)
                .map_err(TabletError::transaction)?
                .ok_or(error)?,
            result => result?,
        };
        Ok(bound - 1)
    }

    /// Exact tablet reservations for temporary heaps.
    /// Permanent hidden keys are assigned through StatementWrite.
    pub fn reserve_row_ids(
        &self,
        tx: &Transaction,
        tablet: TabletId,
        count: std::num::NonZeroU64,
        deadline: Option<Instant>,
    ) -> Result<std::ops::Range<u64>, TabletError> {
        match self
            .tablets
            .reserve_tablet_ids(&self.engine, tablet, count, deadline)
        {
            Err(error @ TabletError::UnregisteredTablet(_)) => self
                .engine
                .reserve_pending_sequence(
                    &tx.0,
                    tablet,
                    count,
                    crate::tablet::effects::RESERVE_TABLET_IDS,
                )
                .map_err(TabletError::transaction)?
                .ok_or(error),
            result => result,
        }
    }
}

/// Row scans expose the encoded data without the engine's visibility metadata.
pub struct ScannedRows(crate::TabletScan);

impl Iterator for ScannedRows {
    type Item = error::Result<storage_row::ScannedRow>;

    fn next(&mut self) -> Option<Self::Item> {
        self.0.next().map(|row| {
            let (key, row) = row?;
            Ok((key, row.value))
        })
    }
}

impl storage_row::RowScan for ScannedRows {
    fn next_with<T>(&mut self, mut visit: impl FnMut(&[u8], &[u8]) -> T) -> error::Result<Option<T>> {
        Ok(self.0.next_with(|key, _, value| visit(key, value))?)
    }
}

impl storage_row::RowRead for TabletRead {
    type Rows = ScannedRows;

    fn contains_key(&self, key: &[u8]) -> error::Result<bool> {
        Ok(self.get_many(&[key])?[0].is_some())
    }

    fn columns(&self) -> Option<&[u32]> {
        self.columns()
    }

    fn scan(&self, range: crate::ScanRange<'_>) -> error::Result<Self::Rows> {
        Ok(ScannedRows(self.scan(range)?))
    }
}
