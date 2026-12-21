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

mod effect_commit;
pub use effect_commit::{CommitProgress, EffectCommit, EffectCommitError};

mod reclamation;
use error::transaction::Failure as TxFailure;
use reclamation::{DeferredEviction, PendingPublication, PhysicalReadPins};

mod redo;
use redo::{RedoAppend, RedoSpill};
mod parallel;
mod statement;
mod serializable;
mod directory;
mod xid;
mod export;
pub use export::SnapshotImport;
pub use xid::{TransactionIds, TransactionStatus};
pub(crate) use directory::TransactionDirectory;
mod index_changes;
pub use index_changes::IndexChanges;
mod lock_waits;

use lock_waits::{LockWaits, WaitEnd};
pub use lock_waits::{AdvisoryKey, AdvisoryScope, LockRelease};

mod object_locks;
pub use object_locks::{
    HeldObjectLock, LockObject, ObjectLock, ObjectLockAction, ObjectLockKind, ObjectLockMode, ObjectLockOwner,
};
pub(crate) use object_locks::{OBJECT_LOCK_SIZE, ObjectLockUpdate};

pub use parallel::{ParallelLaunch, ParallelLockWait, ParallelStatement, PartitionWriteBranch, WriteBranch};
use parallel::{BranchRead, ParallelScope};

use std::{
    collections::{BTreeMap, BTreeSet, btree_map::Entry},
    num::{NonZeroU64, NonZeroUsize},
    ops::{Bound, Bound::{Excluded, Included, Unbounded}, Deref},
    sync::{
        Arc, Condvar, Mutex, MutexGuard, OnceLock, RwLock, RwLockWriteGuard, Weak,
        mpsc::{self, Receiver, SyncSender, TrySendError},
        atomic::{AtomicBool, AtomicU8, AtomicU64, AtomicUsize, Ordering},
    },
    thread,
    time::{Duration, Instant},
};

use wal::{DurableApply, Stream, TrackedAppend, TrackedAppendBatch};

use crate::{
    checkpoint::{Checkpoint, CheckpointRecords, CommittedTablet, FrozenCheckpoint, FrozenTablet, TabletPublication},
    log::{self, Event},
    mvcc::{
        BorrowedScanPage, Dml, FrozenTabletRow, Mutation, OwnedScanRow, PointChange,
        Rows, ScanBorrowTracker, ScanChange, ScanPage, ScanPageRow, ScanRange, TabletId,
        TabletRowsExport, VisibleVersion,
    },
    StorageEffect,
};

pub use storage_row::TxId;

fn empty_range(range: &ScanRange<'_>) -> Result<bool> {
    match (range.lower, range.upper) {
        (Bound::Included(lower) | Bound::Excluded(lower),
         Bound::Included(upper) | Bound::Excluded(upper)) if lower > upper => {
            Err(Error::InvalidBatch)
        }
        (Bound::Included(lower), Bound::Excluded(upper))
        | (Bound::Excluded(lower), Bound::Included(upper) | Bound::Excluded(upper)) => {
            Ok(lower == upper)
        }
        _ => Ok(false),
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Outcome {
    Active,
    Committed { version: u64 },
    Aborted,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Decision {
    Commit,
    Abort,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LockWaitKind {
    Transaction,
    Relation,
    Object,
    Advisory,
}

/// An active transaction's claim on an object, observed under the state lock.
#[derive(Clone, Copy, Debug)]
pub struct LockActivity {
    pub id: TxId,
    pub client_id: u32,
    pub object: LockObject,
    pub mode: ObjectLockMode,
    pub fast_path: bool,
    pub waiting_since: Option<std::time::SystemTime>,
}

pub struct AdvisoryActivity {
    pub database: u32,
    pub key: AdvisoryKey,
    pub client_id: u32,
    pub shared: bool,
    pub waiting_since: Option<std::time::SystemTime>,
}

pub struct LockOwner {
    pub id: TxId,
    pub client_id: u32,
    /// The blocking transaction and start of the current row conflict.
    pub waiting_for: Option<(TxId, std::time::SystemTime)>,
}

/// The live owners and their object locks are captured under one state
/// guard, including transactions that currently hold no relation lock.
#[derive(Default)]
pub struct LockSnapshot {
    pub owners: Vec<LockOwner>,
    pub objects: Vec<LockActivity>,
    pub advisory: Vec<AdvisoryActivity>,
}

/// An observation of one undecided transaction.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TransactionActivity {
    pub id: TxId,
    pub client_id: u32,
    pub explicit: bool,
    pub read_only: bool,
    pub sequence: u64,
    pub has_writes: bool,
    pub read_version: Option<u64>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Isolation {
    ReadCommitted,
    RepeatableRead,
    Serializable,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum SchemaResource {
    Catalog,
    DatabaseName(u64),
    ObjectName(u64),
    ObjectId(u64),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SchemaLockMode {
    Shared,
    Exclusive,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
pub enum Error {
    #[error("{0}")]
    Outcome(#[from] TxFailure),
    #[error("invalid transaction handle")]
    InvalidHandle,
    #[error("invalid savepoint name")]
    InvalidSavepointName,
    #[error("invalid snapshot")]
    InvalidSnapshot,
    #[error("snapshot is not readable yet")]
    SnapshotNotYetReadable,
    #[error("snapshot expired")]
    SnapshotExpired,
    #[error("invalid statement")]
    InvalidStatement,
    #[error("invalid version")]
    InvalidVersion,
    #[error("invalid write batch")]
    InvalidBatch,
    #[error("invalid transaction log")]
    InvalidLog,
    #[error("invalid transaction checkpoint")]
    InvalidCheckpoint,
    /// An applied, durable row still requires its resident image for recovery.
    #[error("checkpoint rows pending")]
    CheckpointRowsPending,
    #[error("replay incomplete")]
    ReplayIncomplete,
    #[error("transaction effects pending")]
    EffectsPending,
    #[error("transaction admission closed")]
    AdmissionClosed,
    #[error("physical merge required")]
    PhysicalMergeRequired,
    #[error("transaction finished")]
    Finished,
    #[error("transaction engine fenced")]
    Fenced,
    #[error("transaction resources exhausted")]
    Exhausted,
    #[error("transaction WAL failure: {0}")]
    Wal(#[source] wal::Error),
}

impl Error {
    /// A durable WAL record is still awaiting local application.
    pub fn is_apply_pending(&self) -> bool {
        matches!(self, Self::Wal(wal::Error::ApplyPending))
    }
}

impl From<&Error> for Error {
    fn from(error: &Error) -> Self {
        *error
    }
}

pub type Result<T> = std::result::Result<T, Error>;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BaseRow {
    Absent,
    Present,
}

/// Committed storage state for the keys of an insert batch, in input order.
#[derive(Clone, Copy, Debug)]
pub struct InsertBase<'a> {
    /// An upper bound on the versions covered by the physical lookup.
    pub upper_version: u64,
    /// Committed Rust versions in (after, through] already interpreted by storage.
    pub physical_after: u64,
    pub physical_through: u64,
    pub rows: &'a [BaseRow],
}

pub use storage_row::WriteTarget;

/// The boundary before which Tablet writers must have decided.
#[derive(Clone, Copy, Debug)]
pub enum TabletWriteBarrier {
    Schema(NonZeroU64),
    Version(u64),
}

enum WriteMode<'a> {
    Write,
    Insert(InsertBase<'a>),
}

enum TransactionOperation {
    // A transaction with no mutable resources may publish a local read-only decision.
    Unmodified(Option<(Weak<SnapshotReservation>, Arc<SnapshotAccess>)>),
    Idle,
    InstallingEffects,
    Committing,
    RollbackRequired,
    Parallel(Arc<ParallelScope>),
}

struct OperationHandle {
    state: Mutex<TransactionOperation>,
    visibility: Arc<TxVisibility>,
}

impl Drop for OperationHandle {
    fn drop(&mut self) {
        self.visibility.handle_live.store(false, Ordering::Release);
    }
}

impl TransactionOperation {
    fn release_read(&mut self) {
        if let Self::Unmodified(access) = self {
            *access = None;
        }
    }

    fn require_serial(&self) -> Result<()> {
        if matches!(self, Self::Parallel(_)) {
            Err(Error::InvalidStatement)
        } else {
            Ok(())
        }
    }
}

/// A transaction requires explicit commit or abort before its handle is released.
pub struct Transaction {
    owner: Arc<()>,
    id: TxId,
    isolation: Isolation,
    read_only: bool,
    // A subtransaction can tighten access until its named boundary ends.
    read_only_scope: AtomicU64,
    // Row headers identify the writing subtransaction. Visibility, locks
    // and the decision record remain owned by the top-level transaction.
    writer_id: AtomicU64,
    deadline: Option<Instant>,
    statement_deadline: Option<Instant>,
    lock_timeout: Option<std::time::Duration>,
    cancelled: Option<Arc<dyn Fn() -> bool + Send + Sync>>,
    operation: Arc<OperationHandle>,
}

impl Transaction {
    fn lock_operation(&self) -> Result<MutexGuard<'_, TransactionOperation>> {
        let operation = self.lock_for_rollback()?;
        match *operation {
            TransactionOperation::RollbackRequired => Err(Error::Outcome(TxFailure::RollbackRequired)),
            _ => Ok(operation),
        }
    }

    fn lock_for_rollback(&self) -> Result<MutexGuard<'_, TransactionOperation>> {
        let mut operation = self.operation.state.lock().unwrap();
        if matches!(*operation, TransactionOperation::Unmodified(_)) {
            *operation = TransactionOperation::Idle;
        }
        match *operation {
            TransactionOperation::InstallingEffects => Err(Error::EffectsPending),
            TransactionOperation::Committing => Err(Error::Finished),
            _ => Ok(operation),
        }
    }

    pub fn id(&self) -> TxId {
        self.id
    }

    pub fn isolation(&self) -> Isolation {
        self.isolation
    }

    pub fn deadline(&self) -> Option<Instant> {
        self.deadline
    }

    /// The frontend sets this once per command. Reentrant executors and
    /// lock waits must all consume the same statement time budget.
    pub fn statement_deadline(&self) -> Option<Instant> {
        self.statement_deadline
    }

    pub fn set_cancellation(&mut self, cancelled: Arc<dyn Fn() -> bool + Send + Sync>) {
        self.cancelled = Some(cancelled);
    }

    /// Poll the connection only while blocked. The callback may access the
    /// network and must run outside the transaction state guard.
    pub fn wait_interruptible(
        &self, timeout: std::time::Duration, wait: impl Fn(std::time::Duration) -> bool,
    ) -> Result<bool> {
        let Some(cancelled) = &self.cancelled else { return Ok(wait(timeout)); };
        let start = Instant::now();
        while start.elapsed() < timeout {
            if cancelled() { return Err(Error::Outcome(TxFailure::Cancelled)); }
            let remaining = timeout.saturating_sub(start.elapsed());
            if wait(remaining.min(std::time::Duration::from_millis(50))) {
                return Ok(true);
            }
        }
        Ok(false)
    }

    pub fn set_wait_limits(&mut self, statement: Option<std::time::Duration>, lock: Option<std::time::Duration>) {
        self.statement_deadline = statement.and_then(|limit| Instant::now().checked_add(limit));
        self.lock_timeout = lock;
    }

    /// Relation and unique-key waits share the statement and transaction
    /// deadline. The lock timeout starts at the first conflicting request.
    pub fn wait_limit(&self, start: Instant) -> (std::time::Duration, Error) {
        [
            (self.deadline, Error::Outcome(TxFailure::TimedOut)),
            (self.statement_deadline, Error::Outcome(TxFailure::StatementTimedOut)),
            (self.lock_timeout.and_then(|limit| start.checked_add(limit)), Error::Outcome(TxFailure::Conflict)),
        ].into_iter().filter_map(|(deadline, error)| {
            deadline.map(|at| (at.saturating_duration_since(start), error))
        }).min_by_key(|&(duration,_)| duration)
          .unwrap_or((std::time::Duration::from_secs(30), Error::Outcome(TxFailure::Conflict)))
    }

    pub fn is_read_only(&self) -> bool {
        self.read_only || self.read_only_scope.load(Ordering::Relaxed) != u64::MAX
    }

    pub fn top_level_read_only(&self) -> bool {
        self.read_only
    }

    fn leave_read_only_scope(&self, boundary: u64) {
        if self.read_only_scope.load(Ordering::Relaxed) >= boundary {
            self.read_only_scope.store(u64::MAX, Ordering::Relaxed);
        }
    }
}

const SNAPSHOT_SHARDS: usize = 16;
static NEXT_SNAPSHOT_SHARD: AtomicUsize = AtomicUsize::new(0);

thread_local! {
    static SNAPSHOT_SHARD: usize = NEXT_SNAPSHOT_SHARD.fetch_add(1, Ordering::Relaxed) % SNAPSHOT_SHARDS;
}

#[derive(Default)]
struct SnapshotReservations([SnapshotShard; SNAPSHOT_SHARDS]);

#[derive(Default)]
#[repr(align(64))]
struct SnapshotShard(Mutex<SnapshotPins>);

#[derive(Default)]
struct SnapshotPins {
    live: BTreeMap<u64, usize>,
    timed: BTreeMap<(u64, Instant), usize>,
}

impl SnapshotReservations {
    fn reserve(self: &Arc<Self>, version: u64) -> Arc<SnapshotReservation> {
        Arc::new(self.reserve_before(version, None).expect("unlimited reservation"))
    }

    fn reserve_before(
        self: &Arc<Self>,
        version: u64,
        deadline: Option<Instant>,
    ) -> Result<SnapshotReservation> {
        let shard = SNAPSHOT_SHARD.with(|shard| *shard);
        let mut pins = self.0[shard].0.lock().unwrap();
        if deadline.is_some_and(|deadline| Instant::now() >= deadline) {
            return Err(TxFailure::TimedOut.into());
        }
        *pins.live.entry(version).or_default() += 1;
        Ok(self.reservation(shard, version, None))
    }

    fn reserve_timed(self: &Arc<Self>, version: u64, deadline: Instant) -> SnapshotReservation {
        let shard = SNAPSHOT_SHARD.with(|shard| *shard);
        *self.0[shard].0.lock().unwrap().timed.entry((version, deadline)).or_default() += 1;
        self.reservation(shard, version, Some(deadline))
    }

    fn reservation(self: &Arc<Self>, shard: usize, version: u64, deadline: Option<Instant>) -> SnapshotReservation {
        SnapshotReservation {
            reservations: Arc::clone(self),
            shard,
            version,
            deadline,
            current: AtomicBool::new(false),
            xids: OnceLock::new(),
        }
    }

    fn oldest(&self) -> Option<u64> {
        // Reclamation must see one retention boundary across all shards.
        // Pin and release touch only one shard. This is the only multi-shard
        // operation, and it always takes the locks in array order.
        let mut shards = self.0.each_ref().map(|shard| shard.0.lock().unwrap());
        let now = Instant::now();
        shards.iter_mut().filter_map(|pins| {
            while pins.timed.first_key_value().is_some_and(|(&(_, deadline), _)| deadline <= now) {
                pins.timed.pop_first();
            }
            pins.live.first_key_value().map(|(&version, _)| version)
                .into_iter().chain(pins.timed.first_key_value().map(|(&(version, _), _)| version))
                .min()
        }).min()
    }
}

struct SnapshotReservation {
    xids: OnceLock<Arc<xid::Frontier>>,
    current: AtomicBool,
    reservations: Arc<SnapshotReservations>,
    shard: usize,
    version: u64,
    deadline: Option<Instant>,
}

impl Drop for SnapshotReservation {
    fn drop(&mut self) {
        fn release<K: Ord>(entry: Entry<'_, K, usize>) {
            if let Entry::Occupied(mut pin) = entry {
                *pin.get_mut() -= 1;
                if *pin.get() == 0 {
                    pin.remove();
                }
            }
        }

        let mut pins = self.reservations.0[self.shard].0.lock().unwrap();
        if let Some(deadline) = self.deadline {
            release(pins.timed.entry((self.version, deadline)));
        } else {
            release(pins.live.entry(self.version));
        }
    }
}

#[derive(Clone)]
struct SnapshotTransaction {
    serial: Option<Arc<serializable::Tracking>>,
    visibility: Arc<TxVisibility>,
    read: Arc<Mutex<TransactionReadState>>,
}

/// Repeated reads can share their immutable engine and transaction handles.
/// The statement's history reservation lives in Snapshot itself.
#[derive(Clone)]
struct SnapshotAccess {
    reader: Arc<Reader>,
    transaction: Option<SnapshotTransaction>,
}

#[derive(Clone)]
enum SnapshotHandles {
    Owned(SnapshotAccess),
    Shared(Arc<SnapshotAccess>),
}

impl Deref for SnapshotHandles {
    type Target = SnapshotAccess;

    fn deref(&self) -> &SnapshotAccess {
        match self {
            Self::Owned(access) => access,
            Self::Shared(access) => access,
        }
    }
}

#[derive(Clone)]
pub struct Snapshot {
    handles: SnapshotHandles,
    view: ReadView,
    statement: Option<u64>,
    branch: Option<Arc<BranchRead>>,
    // Captured with the read view, before commit or rollback can retire the workspace.
    private_catalog: bool,
    _reservation: Arc<SnapshotReservation>,
}

/// Point in an active transaction's own changes. Unlike a snapshot it
/// does not pin committed history or change a subsequent read view.
#[derive(Clone, Copy)]
pub struct WritePosition {
    owner: TxId,
    sequence: u64,
}

/// Stable owner of a durable committed read, such as a catalog task ID.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct SnapshotId(pub NonZeroU64);

/// The committed read point a transaction will retain.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SnapshotPoint {
    Commit,
    At(u64),
}

/// Stable owner of a write reservation that outlives its admitting transaction.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct WriteReservationId(pub NonZeroU64);

/// A single, non-writing statement never joins the wait graph. All locks
/// are granted together or the caller retries binding as a normal owner.
pub struct StatementLocks {
    reader: Arc<Reader>,
    shard: usize,
    relations: Vec<NonZeroU64>,
}

impl Drop for StatementLocks {
    fn drop(&mut self) {
        let state = self.reader.state.read().unwrap();
        let mut held = state.live.statement_readers[self.shard].lock().unwrap();
        for relation in &self.relations {
            let pos = held.iter().position(|id| id == relation).unwrap();
            held.swap_remove(pos);
        }
        drop(held);
        if !state.live.lock_waits.objects_idle() {
            drop(state);
            self.reader.state.write().unwrap().live.lock_waits.notify_object_lock_waiters();
        }
    }
}

impl Snapshot {
    /// Validate the catalog view and grant shared locks under the same
    /// state guard. Neither a DDL commit nor a conflicting grant can pass
    /// between these checks and the publication of the readers.
    pub fn try_statement_locks(&self, mut relations: Vec<NonZeroU64>) -> Result<Option<StatementLocks>> {
        if self.view.transaction.is_some() || self.branch.is_some() {
            return Err(Error::InvalidSnapshot);
        }
        let reader = self.reader();
        let state = reader.state.read().unwrap();
        state.accepting()?;
        if state.live.last_invalidation > self.version() || !state.held_object_locks.is_empty()
            || !state.live.object_lock_transactions.is_empty()
        {
            return Ok(None);
        }
        relations.sort_unstable();
        relations.dedup();
        for &id in &relations {
            let obj = LockObject { kind: ObjectLockKind::Table, id };
            let mode = ObjectLockMode::AccessShare;
            if state.live.lock_waits.has_conflicting_request(TxId(0), obj, mode)
                || state.check_live_object_locks(TxId(0), obj, mode).is_err()
            {
                return Ok(None);
            }
        }
        let shard = SNAPSHOT_SHARD.with(|shard| *shard);
        state.live.statement_readers[shard].lock().unwrap().extend_from_slice(&relations);
        Ok(Some(StatementLocks { reader: reader.clone(), shard, relations }))
    }

    pub fn version(&self) -> u64 {
        self.view.version
    }

    /// A creation effect can name an already published root. Only a genuinely
    /// new tablet has no physical rows outside the creating transaction.
    pub fn owns_unpublished_tablet(&self, tablet: TabletId) -> Result<bool> {
        self.owns_new_tablet(tablet, false)
    }

    /// A named savepoint starts a SQL subtransaction. Internal statement
    /// boundaries do not change ownership. Rolling back trims the effects,
    /// and releasing the savepoint transfers its creations to the parent.
    pub fn owns_current_tablet(&self, tablet: TabletId) -> Result<bool> {
        self.owns_new_tablet(tablet, true)
    }

    fn owns_new_tablet(&self, tablet: TabletId, current_scope: bool) -> Result<bool> {
        let Some(own) = self.view.transaction else { return Ok(false) };
        let state = self.handles.reader.state.read().unwrap();
        let creating = state.transactions.get(&own.tx).is_some_and(|entry| {
            let floor = if current_scope {
                entry.read_state().savepoints.as_deref().and_then(|points| {
                    points.boundaries.values().rev().find(|point| point.name.is_some())
                }).map_or(0, |point| point.effect_count)
            } else { 0 };
            entry.outcome() == Outcome::Active && entry.creates_tablet_since(tablet, floor)
        });
        Ok(creating
            && !state.live_tablets.contains(&tablet)
            && !state.retired_tablets.contains_key(&tablet)
            && !state.pages.contains_live(tablet)?)
    }

    /// A latest-only cache may serve this view only if the key hasn't
    /// changed since its snapshot. Never export private writes to that cache.
    pub fn cache_generation(&self, slot: u16) -> Option<u64> {
        self.visible_generation(|live| live.generations.get(&slot).copied().unwrap_or(0))
    }

    /// Whole plans can depend on several catalog keys, including overloads.
    /// Data-only commits leave the catalog generation unchanged.
    pub fn catalog_generation(&self) -> Option<u64> {
        self.visible_generation(|live| live.last_invalidation)
    }

    fn visible_generation(&self, generation: impl FnOnce(&LiveState) -> u64) -> Option<u64> {
        if self.private_catalog {
            return None;
        }
        let state = self.handles.reader.state.read().unwrap();
        let version = generation(&state.live);
        (version <= self.version()).then_some(version)
    }

    /// Has this transaction replaced the key since the input image was
    /// read? Other transactions are handled by the normal conflict path.
    pub fn changed_by_owner(&self, tablet: TabletId, key: &[u8]) -> Result<bool> {
        let Some(own) = self.view_for(tablet).transaction else { return Ok(false) };
        self.changed_since(tablet, key, WritePosition { owner: own.tx, sequence: own.sequence })
    }

    /// Is the current tuple a write of this transaction? Call before
    /// replacing it, when the input tuple is still the live version.
    pub fn written_by_owner(&self, tablet: TabletId, key: &[u8]) -> Result<bool> {
        let Some(own) = self.view_for(tablet).transaction else { return Ok(false) };
        self.changed_since(tablet, key, WritePosition { owner: own.tx, sequence: 0 })
    }

    /// Capture the current write boundary even when the statement is
    /// reading from an earlier snapshot of the same transaction.
    pub fn current_write_position(&self) -> Result<WritePosition> {
        let owner = self.view.transaction.ok_or(Error::Finished)?.tx;
        let reader = self.reader();
        let state = reader.state.read().unwrap();
        reader.validate_snapshot(&state, self)?;
        let entry = state.transactions.get(&owner).ok_or(Error::Finished)?;
        Ok(WritePosition { owner, sequence: entry.current_sequence() })
    }

    /// Refresh the committed horizon without advancing the current command's
    /// own-write boundary or modifying the transaction's pinned snapshot.
    pub fn latest_committed_view(&self) -> Result<Self> {
        let reader = self.reader();
        let state = reader.state.read().unwrap();
        reader.validate_snapshot(&state, self)?;
        let mut latest = self.clone();
        latest.view.version = state.latest_version;
        latest._reservation = reader.current_pin(&state);
        Ok(latest)
    }

    /// The committed chain ends at the first tuple changed by this writer.
    /// Its updates are in statement order, including any rolled-back ranges.
    pub fn own_heap_key(&self, tablet: TabletId, mut key: [u8; 8]) -> Result<[u8; 8]> {
        let Some(own) = self.view_for(tablet).transaction else { return Ok(key) };
        let reader = self.reader();
        let state = reader.state.read().unwrap();
        reader.validate_snapshot(&state, self)?;
        let entry = state.transactions.get(&own.tx).ok_or(Error::Finished)?;
        let Some(workspace) = entry.workspace.get() else { return Ok(key) };
        let writer = workspace.writer.lock().unwrap();
        for update in &writer.heap_updates {
            if update.tablet == tablet && update.old == key
                && update.sequence <= own.sequence && !entry.is_undone(update.sequence) {
                key = update.new;
            }
        }
        Ok(key)
    }

    pub fn changed_since(&self, tablet: TabletId, key: &[u8], position: WritePosition) -> Result<bool> {
        if self.view_for(tablet).transaction.is_none_or(|own| own.tx != position.owner) {
            return Err(Error::Finished);
        }
        let memory = {
            let reader = self.reader();
            let state = reader.state.read().unwrap();
            reader.validate_snapshot(&state, self)?;
            state.rows.tablets.clone()
        };
        Ok(memory.changed_by_owner(tablet, key, position.owner, position.sequence))
    }

    pub fn has_transaction_writes(&self) -> bool {
        self.branch.is_some() || self.view.transaction.is_some_and(|own| own.sequence != 0)
    }

    pub fn reader(&self) -> &Arc<Reader> {
        &self.handles.reader
    }

    /// Admit a committed read within this snapshot's retained history.
    pub fn committed_at(&self, version: u64) -> Result<Self> {
        let state = self.handles.reader.state.read().unwrap();
        self.handles.reader.validate_snapshot(&state, self)?;
        if version > self.version() {
            return Err(Error::SnapshotNotYetReadable);
        }
        if version < state.read_floor(&self.handles.reader.snapshots) {
            return Err(Error::SnapshotExpired);
        }
        Ok(self.handles.reader.make_snapshot(&state, ReadView { version, transaction: None }, None))
    }

    /// Stream committed row versions in (earlier, self]. Both snapshots
    /// must stay admitted so storage cannot reclaim the requested interval.
    pub fn committed_rows_since(&self, earlier: &Snapshot, tablet: TabletId) -> Result<crate::FrozenRows> {
        let reader = self.reader();
        let state = reader.state.read().unwrap();
        reader.validate_snapshot(&state, self)?;
        reader.validate_snapshot(&state, earlier)?;
        if self.view.transaction.is_some() || earlier.view.transaction.is_some()
            || earlier.version() > self.version()
        {
            return Err(Error::InvalidSnapshot);
        }
        let lower = earlier.version();
        let through = self.version();
        let export = if state.can_export_tablet(tablet, lower, through, false)? {
            state.rows.committed_export(tablet)
        } else {
            None
        };
        Ok(crate::FrozenRows::new(export, lower, through))
    }

    fn validate_view(&self) -> Result<Option<MutexGuard<'_, TransactionReadState>>> {
        if self.branch.as_ref().is_some_and(|branch| !branch.is_valid()) {
            return Err(Error::InvalidSnapshot);
        }
        let Some(own) = self.view.transaction else { return Ok(None) };
        let transaction = self.handles.transaction.as_ref().ok_or(Error::InvalidSnapshot)?;
        // Rollback invalidates (after, through]. Clock zero precedes every
        // savepoint, so only the transaction outcome can invalidate this view.
        if own.view_clock == 0 && self.statement.is_none() {
            return if transaction.visibility.outcome() == Outcome::Active {
                Ok(None)
            } else {
                Err(Error::InvalidSnapshot)
            };
        }
        let read = transaction.read.lock().unwrap();
        if transaction.visibility.outcome() != Outcome::Active
            || read.savepoints.as_deref().is_some_and(|points| {
                range_contains(&points.invalid_views, own.view_clock)
            })
        {
            return Err(Error::InvalidSnapshot);
        }
        if self.statement.is_some_and(|index| {
            read.savepoints.as_deref().is_none_or(|points| !points.boundaries.contains_key(&index))
        }) {
            return Err(Error::InvalidStatement);
        }
        Ok(Some(read))
    }

    fn serial(&self) -> Option<&serializable::Tracking> {
        self.handles.transaction.as_ref()?.serial.as_deref()
    }

    fn view_for(&self, tablet: TabletId) -> ReadView {
        let mut view = self.view;
        if let Some(branch) = &self.branch {
            if !branch.tablets.contains(&tablet) {
                view.transaction = branch.input;
            }
        }
        view
    }
}

/// A transaction overlay for the lifetime of one pinned physical table view.
pub struct PhysicalReadLease {
    snapshot: Snapshot,
    tablet: TabletId,
    coverage: Option<crate::TabletPublication>,
    projection: Vec<u32>,
    prefetched: Mutex<Option<PrefetchedScan>>,
}

pub(crate) struct ScanPageBorrow {
    _state: Arc<RwLock<State>>,
    tracker: Arc<ScanBorrowTracker>,
}

impl ScanPageBorrow {
    fn new(state: Arc<RwLock<State>>, tracker: Arc<ScanBorrowTracker>) -> Self {
        tracker.acquire();
        Self { _state: state, tracker }
    }
}

impl Drop for ScanPageBorrow {
    fn drop(&mut self) {
        self.tracker.release();
    }
}

pub(crate) const PREFETCH_PHYSICAL_SCAN: bool = true;

struct PrefetchedScan {
    lower: Bound<Vec<u8>>,
    upper: Bound<Vec<u8>>,
    reverse: bool,
    page: BorrowedScanPage,
}

impl PrefetchedScan {
    fn new(range: ScanRange<'_>, page: BorrowedScanPage) -> Self {
        fn owned(bound: Bound<&[u8]>) -> Bound<Vec<u8>> {
            match bound {
                Included(key) => Included(key.to_vec()),
                Excluded(key) => Excluded(key.to_vec()),
                Unbounded => Unbounded,
            }
        }
        Self { lower: owned(range.lower), upper: owned(range.upper), reverse: range.reverse, page }
    }

    fn matches(&self, range: &ScanRange<'_>) -> bool {
        fn matches(stored: &Bound<Vec<u8>>, current: Bound<&[u8]>) -> bool {
            match (stored, current) {
                (Included(stored), Included(current)) | (Excluded(stored), Excluded(current)) => {
                    stored.as_slice() == current
                }
                (Unbounded, Unbounded) => true,
                _ => false,
            }
        }
        self.reverse == range.reverse
            && matches(&self.lower, range.lower)
            && matches(&self.upper, range.upper)
            && range.limit <= 128
    }
}

impl PhysicalReadLease {
    /// Retain the same visibility and reservation, but never send borrowed
    /// prefetch buffers across threads. Each worker fills its own cache.
    pub fn worker_factory(&self) -> impl Fn() -> Result<Self> + Sync + use<> {
        let snapshot = self.snapshot.clone();
        let tablet = self.tablet;
        let coverage = self.coverage;
        let projection = self.projection.clone();
        move || {
            let mut lease = snapshot.pin_physical(tablet, coverage)?;
            lease.projection.clone_from(&projection);
            Ok(lease)
        }
    }

    /// Physical scans can be satisfied entirely from a persisted base.
    /// Record the requested bounds before looking for resident changes.
    pub fn observe_range(&self, range: &ScanRange<'_>) {
        if let Some(serial) = self.snapshot.serial() {
            serial.scan(self.tablet, range);
        }
    }

    /// Column IDs requested by the SQL reader. Reconstructed images need
    /// only supply the requested fields.
    pub fn set_projection(&mut self, ids: &[u32]) {
        self.projection.clear();
        self.projection.extend_from_slice(ids);
        self.projection.sort_unstable();
        self.projection.dedup();
        *self.prefetched.get_mut().unwrap() = None;
    }

    /// Resolve a physical pending row against this lease's SQL snapshot.
    /// The storage owner must hold the transaction outcomes required by the
    /// pinned table view. Missing state is an error, since it may hide a commit.
    pub fn resolve_pending_row(&self, transaction: TxId, sequence: u64) -> Result<Option<VisibleVersion>> {
        let reader = self.snapshot.reader();
        let state = reader.state.read().unwrap();
        reader.validate_snapshot(&state, &self.snapshot)?;
        let entry = state.transactions.get(&transaction).ok_or(Error::ReplayIncomplete)?;
        entry.check_physical_sequence(sequence)?;
        Ok(entry.visibility.visible_version(sequence, self.snapshot.view_for(self.tablet)))
    }

    /// Fast path for callers that can skip encoding a key when there are no
    /// resident versions at all. Resident versions require an exact check.
    pub fn check_no_resident_rows(&self) -> Result<()> {
        let reader = self.snapshot.reader();
        let state = reader.state.read().unwrap();
        reader.validate_snapshot(&state, &self.snapshot)?;
        if state.rows.contains_tablet(self.tablet) {
            return Err(Error::PhysicalMergeRequired);
        }
        Ok(())
    }

    pub fn check_physical_scan_range(&self, range: ScanRange<'_>) -> Result<()> {
        if !PREFETCH_PHYSICAL_SCAN {
            let range = ScanRange { limit: 1, ..range };
            let changes = self.snapshot.handles.reader.scan_rows(
                &self.snapshot, self.tablet, range, self.coverage, |_, _, _| Some(()),
            )?;
            return if changes.is_empty() { Ok(()) } else { Err(Error::PhysicalMergeRequired) };
        }
        let prefetched = PrefetchedScan::new(
            ScanRange { limit: 128, ..range },
            self.snapshot.handles.reader.scan_borrowed_page(
                &self.snapshot, self.tablet, ScanRange { limit: 128, ..range }, self.coverage, &self.projection,
            )?,
        );
        let merge_required = !prefetched.page.rows.is_empty();
        *self.prefetched.lock().unwrap() = merge_required.then_some(prefetched);
        if merge_required { Err(Error::PhysicalMergeRequired) } else { Ok(()) }
    }

    /// Return visible point changes in request order. Absence delegates the key
    /// to the pinned physical view.
    pub fn read_changes(&self, keys: &[&[u8]]) -> Result<Vec<Option<PointChange>>> {
        Ok(self.read_live_changes(keys)?.unwrap_or_else(|| (0..keys.len()).map(|_| None).collect()))
    }

    /// Return no batch if the tablet was retired at the pinned snapshot.
    /// Physical readers must not fall through to an older root in that case.
    pub fn read_live_changes(&self, keys: &[&[u8]]) -> Result<Option<Vec<Option<PointChange>>>> {
        self.snapshot.handles.reader.read_point_overlay(
            &self.snapshot, self.tablet, keys, self.coverage, &self.projection,
        )
    }

    /// Count visible live rows outside the pinned physical coverage.
    /// Returns the partial count and whether the scan completed within the version budget.
    pub fn bounded_uncovered_rows(
        &self,
        range: ScanRange<'_>,
        version_budget: usize,
    ) -> Result<(usize, bool)> {
        let reader = &self.snapshot.handles.reader;
        let state = reader.state.read().unwrap();
        reader.validate_snapshot(&state, &self.snapshot)?;
        if state.tablet_retired_at(self.tablet, self.snapshot.version()) {
            return Ok((0, true));
        }
        state.require_physical_coverage(self.tablet, self.coverage)?;
        if empty_range(&range)? {
            return Ok((0, true));
        }
        self.observe_range(&range);
        Ok(state.rows.count_visible_rows(
            self.tablet,
            self.snapshot.view_for(self.tablet),
            range,
            version_budget,
            |version| !self.coverage.is_some_and(|proof| proof.covers_version(version)),
        ))
    }

    /// Count a wholly resident tablet exactly when affordable, otherwise sample
    /// its keys under the same budget. The caller must have selected no physical rows.
    pub fn estimate_resident_rows(&self, version_budget: usize) -> Result<Option<usize>> {
        let reader = &self.snapshot.handles.reader;
        let state = reader.state.read().unwrap();
        reader.validate_snapshot(&state, &self.snapshot)?;
        if state.tablet_retired_at(self.tablet, self.snapshot.version()) {
            return Ok(Some(0));
        }
        state.require_physical_coverage(self.tablet, self.coverage)?;
        if let Some(serial) = self.snapshot.serial() {
            serial.table(self.tablet);
        }
        Ok(state.rows.estimate_live_rows(
            self.tablet,
            self.snapshot.view_for(self.tablet),
            version_budget,
            |version| !self.coverage.is_some_and(|proof| proof.covers_version(version)),
        ))
    }

    /// Count typed, visible mutations after the complete physical base pinned
    /// by the caller. The caller supplies the base's exact count.
    pub fn count_uncovered_row_delta(&self, version_budget: usize) -> Result<i64> {
        let reader = &self.snapshot.handles.reader;
        let state = reader.state.read().unwrap();
        reader.validate_snapshot(&state, &self.snapshot)?;
        let coverage = self.coverage.ok_or(Error::PhysicalMergeRequired)?;
        if coverage.through > self.snapshot.version()
            || state.tablet_retired_at(self.tablet, self.snapshot.version())
        {
            return Err(Error::PhysicalMergeRequired);
        }
        state.require_physical_coverage(self.tablet, Some(coverage))?;
        if let Some(serial) = self.snapshot.serial() {
            serial.table(self.tablet);
        }
        state.rows.count_uncovered_row_delta(
            self.tablet, self.snapshot.view_for(self.tablet), coverage, version_budget,
        )
    }

    /// Poll another page over the same pinned physical tables.
    pub fn scan_changes(&self, range: ScanRange<'_>) -> Result<Vec<ScanChange>> {
        self.scan_page(range).map(ScanPage::into_changes)
    }

    /// Page through overlay keys without copying their values. The flag distinguishes
    /// a present row from a tombstone that hides the key in physical storage.
    pub fn scan_key_changes(&self, range: ScanRange<'_>) -> Result<Vec<(Vec<u8>, bool)>> {
        let page = self.scan_borrowed_page(range)?;
        Ok(page.rows.iter().map(|row| (row.key().to_vec(), row.value().is_some())).collect())
    }

    /// Return ordered overlay mutations, retaining physical predecessor bounds.
    pub fn scan_point_changes(&self, range: ScanRange<'_>) -> Result<Vec<(Vec<u8>, PointChange)>> {
        self.project_point_changes(range, true)
    }

    /// Presence-only scans preserve version and delta metadata but omit value bytes.
    pub fn project_point_changes(&self, range: ScanRange<'_>, include_values: bool) -> Result<Vec<(Vec<u8>, PointChange)>> {
        let page = self.scan_borrowed_page(range)?;
        page.rows.iter().map(|row| {
            let value = row.value().map(|bytes| {
                if !include_values { Ok(Vec::new()) }
                else if self.projection.is_empty() { Ok(bytes.to_vec()) }
                else { crate::project_column_row(bytes, &self.projection) }
            }).transpose()?;
            let change = PointChange {
                value,
                is_delta: row.delta_base.is_some(),
                base_version: row.delta_base.map_or(0, |base| base.version),
                base_sequence: row.delta_base.map_or(0, |base| base.sequence),
                version: row.version,
            };
            Ok((row.key().to_vec(), change))
        }).collect()
    }

    pub(crate) fn scan_page(&self, range: ScanRange<'_>) -> Result<ScanPage> {
        self.snapshot.handles.reader.scan_page(&self.snapshot, self.tablet, range, self.coverage)
    }

    pub(crate) fn scan_borrowed_page(&self, range: ScanRange<'_>) -> Result<BorrowedScanPage> {
        if PREFETCH_PHYSICAL_SCAN {
            let mut prefetched = self.prefetched.lock().unwrap();
            if prefetched.as_ref().is_some_and(|page| page.matches(&range)) {
                let mut page = prefetched.take().unwrap().page;
                page.rows.truncate(range.limit);
                return Ok(page);
            }
        }
        self.snapshot.handles.reader.scan_borrowed_page(&self.snapshot, self.tablet, range, self.coverage, &self.projection)
    }
}

/// An explicit read-only transaction over published views of one storage instance.
pub struct ReadTransaction {
    reader: Arc<Reader>,
    snapshot: Option<Snapshot>,
    isolation: Isolation,
    deadline: Instant,
    savepoints: Vec<Box<[u8]>>,
}

impl ReadTransaction {
    /// Open a read-only transaction with a monotonic expiry on its retained view.
    /// Snapshots already handed out to readers stay reserved for their own lifetimes.
    pub fn begin_until(reader: Arc<Reader>, isolation: Isolation, deadline: Instant) -> Result<Self> {
        reader.state.read().unwrap().running()?;
        Ok(Self { reader, snapshot: None, isolation, deadline, savepoints: Vec::new() })
    }

    /// Check whether a new operation may start. Rollback can always drop the handle.
    pub(crate) fn check_deadline(&self) -> Result<()> {
        if Instant::now() >= self.deadline {
            Err(Error::Outcome(TxFailure::TimedOut))
        } else {
            Ok(())
        }
    }

    pub fn requires_refresh(&self) -> bool {
        self.snapshot.is_none() || self.isolation == Isolation::ReadCommitted
    }

    /// Supply a currently published snapshot from the same instance.
    pub fn refresh(&mut self, snapshot: &Snapshot) -> Result<()> {
        self.check_deadline()?;
        let reader = &self.reader;
        if snapshot.view.transaction.is_some() {
            return Err(Error::InvalidSnapshot);
        }
        let state = reader.state.read().unwrap();
        reader.validate_snapshot(&state, snapshot)?;
        drop(state);
        if self.requires_refresh()
            && self.snapshot.as_ref().is_none_or(|current| snapshot.version() > current.version())
        {
            let mut retained = snapshot.clone();
            retained._reservation = Arc::new(reader.snapshots.reserve_timed(snapshot.version(), self.deadline));
            self.snapshot = Some(retained);
        }
        Ok(())
    }

    pub fn snapshot(&self) -> Result<Snapshot> {
        self.check_deadline()?;
        let state = self.reader.state.read().unwrap();
        state.running()?;
        let mut snapshot = self.snapshot.clone().ok_or(Error::InvalidSnapshot)?;
        // Atomically check expiry and pin the handed-out statement view.
        // Concurrent reclamation can observe either reservation under the same mutex.
        snapshot._reservation = Arc::new(
            self.reader.snapshots.reserve_before(snapshot.version(), Some(self.deadline))?,
        );
        Ok(snapshot)
    }

    pub fn savepoint(&mut self, name: &[u8]) -> Result<()> {
        self.set_savepoint(name, true)
    }

    pub fn ensure_savepoint(&mut self, name: &[u8]) -> Result<()> {
        self.set_savepoint(name, false)
    }

    fn set_savepoint(&mut self, name: &[u8], replace: bool) -> Result<()> {
        self.check_deadline()?;
        validate_savepoint_name(name)?;
        if replace {
            self.savepoints.retain(|point| point.as_ref() != name);
        } else if self.savepoint_index(name).is_ok() {
            return Ok(());
        }
        self.savepoints.push(name.into());
        Ok(())
    }

    pub fn rollback_to(&mut self, name: &[u8]) -> Result<()> {
        self.check_deadline()?;
        let index = self.savepoint_index(name)?;
        self.savepoints.truncate(index + 1);
        Ok(())
    }

    pub fn release_savepoint(&mut self, name: &[u8]) -> Result<()> {
        self.check_deadline()?;
        let index = self.savepoint_index(name)?;
        self.savepoints.truncate(index);
        Ok(())
    }

    fn savepoint_index(&self, name: &[u8]) -> Result<usize> {
        self.savepoints.iter().position(|point| point.as_ref() == name)
            .ok_or(Error::Outcome(TxFailure::InvalidSavepoint))
    }
}

fn validate_savepoint_name(name: &[u8]) -> Result<()> {
    const MAX_NAME_BYTES: usize = 127;
    if name.is_empty() || name.len() > MAX_NAME_BYTES || name.contains(&0) {
        Err(Error::InvalidSavepointName)
    } else {
        Ok(())
    }
}

pub struct Savepoint {
    owner: Arc<()>,
    tx: TxId,
    index: u64,
}

/// Read view and implicit rollback boundary of one write statement.
pub struct Statement {
    snapshot: Snapshot,
    boundary: Savepoint,
    temporary: Mutex<BTreeSet<TabletId>>,
}

impl Statement {
    /// The SQL layer resolves the private heap and its indexes for this
    /// statement. Nested writes to other tablets retain read-only checks.
    pub fn register_temporary(&self, tablets: impl IntoIterator<Item = TabletId>) {
        self.temporary.lock().unwrap().extend(tablets);
    }

    fn check_write(&self, tx: &Transaction, tablet: TabletId) -> Result<()> {
        if tx.is_read_only() && !self.temporary.lock().unwrap().contains(&tablet) {
            return Err(TxFailure::ReadOnly.into());
        }
        Ok(())
    }
}

#[derive(Clone, Copy)]
pub(crate) struct ReadView {
    pub version: u64,
    pub transaction: Option<OwnWrites>,
}

#[derive(Clone, Copy)]
pub(crate) struct OwnWrites {
    pub tx: TxId,
    pub sequence: u64,
    view_clock: u64,
}

/// Temporarily hides the caller's named savepoints while nested SQL executes.
pub struct SavepointScope {
    owner: Arc<()>,
    tx: TxId,
    index: u64,
}

struct SavepointEntry {
    sequence: u64,
    row_lock_count: usize,
    effect_count: usize,
    object_lock_count: usize,
    advisory_lock_count: usize,
    name: Option<Box<[u8]>>,
}

#[derive(Default)]
struct Savepoints {
    boundaries: BTreeMap<u64, SavepointEntry>,
    // RELEASE restores the parent writer but the child's outcome still
    // follows the enclosing savepoint, even after its boundary disappears.
    children: BTreeMap<u64, TxId>,
    invalid_views: BTreeMap<u64, u64>,
    scopes: Vec<u64>,
    view_clock: u64,
}

impl Savepoints {
    fn restore_writer(&self, tx: &Transaction) {
        let writer = self.boundaries.iter().rev().find_map(|(index, point)| {
            point.name.as_ref().and_then(|_| self.children.get(index))
        }).unwrap_or(&tx.id);
        tx.writer_id.store(writer.0, Ordering::Release);
    }

    fn named_point(&self, name: &[u8]) -> Option<u64> {
        let start = self.scopes.last().copied().unwrap_or(0);
        self.boundaries
            .range(start..)
            .rev()
            .find_map(|(&index, point)| (point.name.as_deref() == Some(name)).then_some(index))
    }
}

pub(crate) struct TxEntry {
    pub(crate) visibility: Arc<TxVisibility>,
    pub part: u64,
    pub sequence: u64,
    // The SCN of the durable decision, including ABORT. A transaction that
    // finishes without a decision record has no end SCN.
    pub(crate) end_scn: Option<NonZeroU64>,
    workspace: OnceLock<Box<TransactionWorkspace>>,
}

/// Process-local visibility shared by the transaction table and all of its rows.
/// State serializes publication and undo updates. A writer holding a row latch
/// reads the published outcome atomically and checks undo through the undo lock.
pub(crate) struct TxVisibility {
    id: TxId,
    exposed: AtomicBool,
    handle_live: AtomicBool,
    state: AtomicU8,
    decision_scn: AtomicU64,
    buffered_rows: AtomicU64,
    pub(crate) resident_rows: AtomicUsize,
    pub(crate) physical_refs: AtomicUsize,
    undo: OnceLock<Box<RwLock<BTreeMap<u64, u64>>>>,
}

impl TxVisibility {
    pub(crate) fn new(id: TxId) -> Self {
        Self {
            id,
            state: AtomicU8::new(0),
            exposed: AtomicBool::new(false),
            handle_live: AtomicBool::new(false),
            decision_scn: AtomicU64::new(0),
            buffered_rows: AtomicU64::new(0),
            resident_rows: AtomicUsize::new(0),
            physical_refs: AtomicUsize::new(0),
            undo: OnceLock::new(),
        }
    }

    pub(crate) fn id(&self) -> TxId {
        self.id
    }

    const ACTIVE: u8 = 0;
    const ABORTED: u8 = 1;
    const COMMITTED: u8 = 2;

    pub(crate) fn outcome(&self) -> Outcome {
        match self.state.load(Ordering::Acquire) {
            Self::ACTIVE => Outcome::Active,
            Self::ABORTED => Outcome::Aborted,
            Self::COMMITTED => Outcome::Committed {
                version: self.decision_scn.load(Ordering::Relaxed),
            },
            _ => unreachable!(),
        }
    }

    fn outcome_at(&self, boundary: DecisionBoundary) -> Outcome {
        // Publication is one-way. Observe state before the SCN stored under
        // its release, including for aborts that occurred after this cut.
        let outcome = self.outcome();
        if outcome != Outcome::Active && self.decision_scn.load(Ordering::Relaxed) > boundary.0 {
            return Outcome::Active;
        }
        outcome
    }

    pub(crate) fn publish(&self, outcome: Outcome, end_scn: Option<NonZeroU64>) {
        let (state, scn) = match outcome {
            Outcome::Active => panic!("cannot republish an active transaction"),
            Outcome::Aborted => (Self::ABORTED, end_scn.map_or(0, NonZeroU64::get)),
            Outcome::Committed { version } => (Self::COMMITTED, version),
        };
        self.decision_scn.store(scn, Ordering::Relaxed);
        assert_eq!(self.state.swap(state, Ordering::Release), Self::ACTIVE);
    }

    pub(crate) fn undo(&self, after: u64, through: u64) {
        let mut undo = self.undo.get_or_init(Box::default).write().unwrap();
        insert_range(&mut undo, after, through);
    }

    pub(crate) fn is_undone(&self, sequence: u64) -> bool {
        self.undo.get().is_some_and(|undo| range_contains(&undo.read().unwrap(), sequence))
    }

    pub(crate) fn rolled_back(&self, sequence: u64) -> bool {
        self.outcome() == Outcome::Aborted || self.is_undone(sequence)
    }

    pub(crate) fn with_undo_ranges<T>(&self, read: impl FnOnce(&BTreeMap<u64, u64>) -> T) -> T {
        match self.undo.get() {
            Some(undo) => read(&undo.read().unwrap()),
            None => read(&BTreeMap::new()),
        }
    }
}

#[derive(Default)]
struct TransactionWorkspace {
    serial: Option<Arc<serializable::Tracking>>,
    // The first relation read before any savepoint can live with the owner.
    // Only an exclusive requester needs to inspect these slots.
    first_relation: AtomicU64,
    // Conservative invalidations survive a rolled-back statement, never an abort.
    invalidations: BTreeSet<u16>,
    client_id: u32,
    explicit: bool,
    read_only: bool,
    deadline: Option<Instant>,
    effects: Option<Arc<log::EffectBatch>>,
    snapshot_holds: Vec<(usize, Arc<SnapshotReservation>)>,
    suspended_on: Option<TxId>,
    // Statement boundaries and the repeatable-read reservation share one
    // owner. When both locks are needed, acquire the engine State guard first.
    read: Arc<Mutex<TransactionReadState>>,
    writer: Mutex<ActiveWriter>,
}

#[derive(Default)]
struct TransactionReadState {
    reservation: Option<Arc<SnapshotReservation>>,
    savepoints: Option<Box<Savepoints>>,
}

impl TransactionReadState {
    fn version(&self) -> Option<u64> {
        self.reservation.as_ref().map(|reservation| reservation.version)
    }

    fn view_clock(&self) -> u64 {
        self.savepoints.as_deref().map_or(0, |points| points.view_clock)
    }
}

impl TxEntry {
    pub(crate) fn new(id: TxId) -> Self {
        Self {
            visibility: Arc::new(TxVisibility::new(id)),
            part: 0,
            sequence: 0,
            end_scn: None,
            workspace: OnceLock::new(),
        }
    }

    fn pending_sequence_bound(&self, tablet: TabletId, kind: log::EffectKind) -> Result<Option<u64>> {
        if !self.creates_tablet(tablet) {
            return Ok(None);
        }
        let id = tablet.0.to_be_bytes();
        let mut bound = 1;
        for effect in self.workspace().effects.iter().flat_map(|batch| batch.iter()) {
            if effect.kind == kind && effect.payload.starts_with(&id) {
                let end = effect.payload[8..].try_into().map_err(|_| Error::InvalidBatch)?;
                bound = bound.max(u64::from_be_bytes(end));
            }
        }
        Ok(Some(bound))
    }

    fn creates_tablet(&self, tablet: TabletId) -> bool {
        self.creates_tablet_since(tablet, 0)
    }

    fn creates_tablet_since(&self, tablet: TabletId, floor: usize) -> bool {
        self.workspace().effects.as_ref().is_some_and(|effects| {
            effects.iter().skip(floor).any(|effect| effect.created_tablets()
                .is_some_and(|mut ids| ids.any(|id| id == tablet)))
        })
    }

    fn workspace(&self) -> &TransactionWorkspace {
        self.workspace.get_or_init(Box::default)
    }

    fn workspace_mut(&mut self) -> &mut TransactionWorkspace {
        self.workspace();
        self.workspace.get_mut().unwrap()
    }

    pub(crate) fn outcome(&self) -> Outcome {
        self.visibility.outcome()
    }

    fn check_physical_sequence(&self, sequence: u64) -> Result<()> {
        if sequence == 0 || sequence > self.checkpoint_sequence() {
            return Err(Error::InvalidVersion);
        }
        Ok(())
    }

    pub(crate) fn checkpoint_sequence(&self) -> u64 {
        self.sequence
    }

    pub(crate) fn current_sequence(&self) -> u64 {
        self.sequence + self.visibility.buffered_rows.load(Ordering::Acquire)
    }

    fn read_state(&self) -> MutexGuard<'_, TransactionReadState> {
        self.workspace().read.lock().unwrap()
    }

    fn view_clock(&self) -> u64 {
        self.read_state().view_clock()
    }

    pub fn is_undone(&self, sequence: u64) -> bool {
        self.visibility.is_undone(sequence)
    }

    pub fn undo(&mut self, after: u64, through: u64) {
        self.visibility.undo(after, through);
    }
}

pub(crate) fn range_contains(ranges: &BTreeMap<u64, u64>, value: u64) -> bool {
    ranges
        .range(..value)
        .next_back()
        .is_some_and(|(_, end)| value <= *end)
}

// Insert an interval (after, through], merging adjacent or overlapping intervals.
pub(crate) fn insert_range(ranges: &mut BTreeMap<u64, u64>, after: u64, mut through: u64) {
    let after = ranges
        .range(..=after)
        .next_back()
        .filter(|(_, end)| **end >= after)
        .map_or(after, |(start, _)| *start);
    while let Some((&start, &end)) = ranges.range(after..=through).next() {
        ranges.remove(&start);
        through = through.max(end);
    }
    ranges.insert(after, through);
}

type RowLockKey = (TabletId, Arc<[u8]>);
type RowLocks = BTreeMap<TabletId, BTreeMap<Arc<[u8]>, RowOwners>>;

/// PostgreSQL tuple lock strengths, from weakest to strongest.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum RowLockMode {
    KeyShare,
    Share,
    NoKeyUpdate,
    Update,
}

/// An upgrade retains the weaker mode until its own undo entry is
/// released. Acquisitions only append a strictly stronger mode, so undo
/// can remove the strongest remaining mode held by this transaction.
#[derive(Default)]
struct RowOwners {
    exclusive: Option<TxId>,
    no_key_update: Option<TxId>,
    shares: BTreeSet<TxId>,
    key_shares: BTreeSet<TxId>,
}

impl RowOwners {
    fn holders(&self) -> impl Iterator<Item = TxId> + '_ {
        self.exclusive.into_iter().chain(self.no_key_update)
            .chain(self.shares.iter().copied()).chain(self.key_shares.iter().copied())
    }

    fn blocker(&self, tx: TxId) -> Option<TxId> {
        self.holders().find(|&holder| holder != tx)
    }

    fn conflicting_owner(&self, tx: TxId, mode: RowLockMode) -> Option<TxId> {
        let other = |holder: &TxId| *holder != tx;
        match mode {
            RowLockMode::KeyShare => self.exclusive.filter(other),
            RowLockMode::Share => self.exclusive.or(self.no_key_update).filter(other),
            RowLockMode::NoKeyUpdate => self.exclusive.or(self.no_key_update).filter(other)
                .or_else(|| self.shares.iter().copied().find(other)),
            RowLockMode::Update => self.blocker(tx),
        }
    }

    fn acquire(&mut self, tx: TxId, mode: RowLockMode) -> bool {
        debug_assert!(self.conflicting_owner(tx, mode).is_none());
        if self.exclusive == Some(tx) { return false; }
        if mode == RowLockMode::Update {
            self.exclusive = Some(tx);
            return true;
        }
        if self.no_key_update == Some(tx) { return false; }
        match mode {
            RowLockMode::NoKeyUpdate => { self.no_key_update = Some(tx); true }
            RowLockMode::Share => self.shares.insert(tx),
            RowLockMode::KeyShare => !self.shares.contains(&tx) && self.key_shares.insert(tx),
            RowLockMode::Update => unreachable!(),
        }
    }

    fn release(&mut self, tx: TxId) {
        if self.exclusive == Some(tx) {
            self.exclusive = None;
        } else if self.no_key_update == Some(tx) {
            self.no_key_update = None;
        } else if !self.shares.remove(&tx) {
            let removed = self.key_shares.remove(&tx);
            debug_assert!(removed);
        }
    }
}

/// Counts of committed logical row mutations. Monitoring can aggregate them
/// without reading row images or extending WAL retention.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct DmlCounts {
    pub inserted: u64,
    pub updated: u64,
    pub deleted: u64,
}

impl DmlCounts {
    fn for_batch(rows: &[Mutation<'_>]) -> Self {
        let mut counts = Self::default();
        for row in rows {
            match row.dml() {
                Some(Dml::Insert) => counts.inserted += 1,
                Some(Dml::Update { .. } | Dml::UpdateColumns { .. }) => counts.updated += 1,
                Some(Dml::Delete { .. }) => counts.deleted += 1,
                None => {}
            }
        }
        counts
    }

    fn add(&mut self, other: Self) {
        self.inserted = self.inserted.saturating_add(other.inserted);
        self.updated = self.updated.saturating_add(other.updated);
        self.deleted = self.deleted.saturating_add(other.deleted);
    }
}

struct DmlDelta {
    tablet: TabletId,
    first: u64,
    counts: DmlCounts,
}

struct HeapUpdate {
    same_index_keys: bool,
    tablet: TabletId,
    sequence: u64,
    old: [u8; 8],
    new: [u8; 8],
}

#[derive(Default)]
struct ActiveWriter {
    tablets: BTreeMap<TabletId, ActiveTabletWrite>,
    first_lsn: Option<u64>,
    buffered_redo: Option<Arc<Mutex<log::RedoBuffer>>>,
    // Reserved parts count for encoding the next record, never for checkpointing.
    queued_parts: u64,
    redo_completion: Option<Receiver<()>>,
    dml_stats: Vec<DmlDelta>,
    heap_updates: Vec<HeapUpdate>,
}

const MAX_REDO_BUFFER_BUDGET: usize = 4 * 1024 * 1024;

#[derive(Clone, Copy, PartialEq, Eq)]
enum TabletAccess {
    Live,
    Creating,
}

#[derive(Clone, Copy)]
struct ActiveTabletWrite {
    access: TabletAccess,
    oldest_schema: Option<NonZeroU64>,
    first_version: Option<u64>,
}

struct TabletWriteReservation {
    owner: TxId,
    first_effect: Option<usize>,
}

#[derive(Default)]
pub(crate) struct State {
    pub rows: Rows,
    pub(crate) redo: crate::redo::DirtyTablets,
    pub discarded_versions: BTreeMap<TabletId, u64>,
    pub(crate) pages: Arc<crate::checkpoint::Pages>,
    pub physical_dependencies: BTreeMap<TabletId, crate::TabletPublication>,
    // Only the native storage owner registers every root except its bootstrap tablet.
    // Standalone transaction users supply their own tablet namespace.
    pub(crate) bootstrap_tablet: Option<TabletId>,
    pub(crate) live_tablets: BTreeSet<TabletId>,
    pub retired_tablets: BTreeMap<TabletId, u64>,
    pub write_schema_versions: BTreeMap<TabletId, NonZeroU64>,
    pub held_snapshots: BTreeMap<SnapshotId, u64>,
    pub(crate) checkpoint_read_floor: u64,
    pub(crate) retained_history_floor: Option<u64>,
    pub(crate) held_write_reservations: BTreeMap<TabletId, WriteReservationId>,
    pub(crate) held_object_locks: BTreeMap<ObjectLock, HeldObjectLock>,
    pub transactions: TransactionDirectory,
    pub latest_version: u64,
    pub catalog_version: u64,
    pub reserved_until: u64,
    live: LiveState,
}

// Rebuilt for each engine lifetime. The State lock also protects these fields
// so lock release and publication stay atomic for readers and waiters.
#[derive(Default)]
struct LiveState {
    serializable: Arc<Mutex<serializable::History>>,
    index_builds: BTreeMap<TabletId, Mutex<BTreeSet<Vec<u8>>>>,
    generations: BTreeMap<u16, u64>,
    last_invalidation: u64,
    statement_readers: [Mutex<Vec<NonZeroU64>>; SNAPSHOT_SHARDS],
    // Highest WAL SCN reflected in checkpointable state during this engine lifetime.
    // Receipt acknowledgement can lag the state change or arrive out of order.
    checkpoint_min_scn: u64,
    highest_completed: u64,
    exposed_outcomes: BTreeMap<TxId, Outcome>,
    exports: BTreeMap<TxId, Vec<export::Export>>,
    current_read_pins: [OnceLock<Arc<SnapshotReservation>>; SNAPSHOT_SHARDS],
    pending_publications: BTreeMap<TabletId, PendingPublication>,
    deferred_evictions: BTreeMap<TabletId, DeferredEviction>,
    selected_checkpoint_tablets: BTreeMap<TabletId, TabletPublication>,
    resident_only: BTreeSet<TabletId>,
    retirement_floors: BTreeSet<(u64,TabletId)>,
    selected_checkpoint_generation: u64,
    selected_read_floor: u64,
    row_locks: RowLocks,
    locks_by_transaction: BTreeMap<TxId, Vec<RowLockKey>>,
    schema_locks: BTreeMap<TxId, BTreeMap<SchemaResource, SchemaLockMode>>,
    buffered_redo_bytes: AtomicUsize,
    committed_dml_stats: BTreeMap<TabletId, DmlCounts>,
    // Advisory scan order only. Never use an old position as a lookup
    // key or as a row lock identity. A miss uses the current tuple.
    heap_positions: BTreeMap<(TabletId, [u8; 8]), [u8; 8]>,
    tablet_write_reservations: BTreeMap<TabletId, TabletWriteReservation>,
    object_lock_transactions: BTreeSet<TxId>,
    transient_object_locks: BTreeMap<TxId, Vec<(LockObject, ObjectLockMode)>>,
    last_id: AtomicU64,
    admission_closed: bool,
    undecided: AtomicUsize,
    fenced: bool,
    lock_waits: LockWaits,
}

impl State {
    // Record each durable change under the same write lock as its state update.
    // This is a lower bound for a consistent cut, not a contiguous replay position.
    fn include_wal_change(&mut self, scn: u64) {
        self.live.checkpoint_min_scn = self.live.checkpoint_min_scn.max(scn);
    }

    pub(crate) fn selected_tablets(&self) -> &BTreeMap<TabletId,TabletPublication> {
        &self.live.selected_checkpoint_tablets
    }

    fn last_part(&self, id: TxId) -> u64 {
        let writer = self.transactions[&id].workspace().writer.lock().unwrap();
        let buffered = writer.buffered_redo.as_ref();
        self.transactions[&id].part + writer.queued_parts + buffered.map_or(0, |redo| redo.lock().unwrap().records as u64)
    }

    fn buffered_records(&self, id: TxId) -> Vec<Vec<u8>> {
        self.transactions[&id].workspace().writer.lock().unwrap().buffered_redo.as_ref()
            .map(|redo| redo.lock().unwrap().iter().map(|(_, record)| record.to_vec()).collect()).unwrap_or_default()
    }

    // A single publication protocol for ordinary and metadata writes. Hold
    // the transaction state lock across row installation and visibility.
    fn publish_rows(&mut self, id: TxId, part: u64, apply: &DurableCommit,
        effects: &[StorageEffect<Box<[u8]>>]) -> Outcome {
        let (buffered, metadata) = apply.redo.split_at(apply.redo.len() - apply.metadata_records);
        if !buffered.is_empty() {
            self.confirm_buffered_redo(id, buffered);
        }
        if let Some(first) = metadata.first() {
            let tablet = storage_row::METADATA_TABLET;
            let start = first.position();
            let rows: Vec<_> = apply.metadata.iter().map(crate::metadata::MetadataRow::mutation).collect();
            let entry = self.transactions.get_mut(&id).unwrap();
            self.rows.install(tablet, entry.sequence + 1, &rows, &entry.visibility);
            entry.visibility.resident_rows.fetch_add(rows.len(), Ordering::Relaxed);
            entry.sequence += rows.len() as u64;
            self.redo.record(tablet, start.lsn, start.scn, metadata.last().unwrap().position().scn);
        }
        self.apply_decision(id, part, Decision::Commit, apply.decision.position().scn, effects)
    }

    fn confirm_buffered_redo(&mut self, id: TxId, applied: &[DurableApply]) {
        let entry = self.transactions.get_mut(&id).unwrap();
        let through = entry.current_sequence();
        let writer = entry.workspace_mut().writer.get_mut().unwrap();
        debug_assert_eq!(writer.queued_parts, 0);
        let buffer = writer.buffered_redo.take().unwrap();
        let redo = buffer.lock().unwrap();
        debug_assert_eq!(applied.len(), redo.records);
        self.live.buffered_redo_bytes.fetch_sub(redo.capacity(), Ordering::Relaxed);
        self.confirm_redo(id, through, redo.iter().map(|(tablet, _)| tablet), applied);
    }

    fn confirm_redo(&mut self, id: TxId, through: u64, tablets: impl Iterator<Item = TabletId>, applied: &[DurableApply]) {
        self.include_wal_change(applied.last().unwrap().position().scn);
        self.transactions.records.mark(id);
        let entry = self.transactions.get_mut(&id).unwrap();
        let writer = entry.workspace_mut().writer.get_mut().unwrap();
        writer.first_lsn.get_or_insert(applied[0].position().lsn);
        for (tablet, receipt) in tablets.zip(applied) {
            let head = receipt.position();
            self.redo.record(tablet, head.lsn, head.scn, head.scn);
            writer.tablets.get_mut(&tablet).unwrap().first_version.get_or_insert(head.scn);
        }
        entry.part += applied.len() as u64;
        // A later spill or the private tail may already contain more rows.
        entry.visibility.buffered_rows.fetch_sub(through - entry.sequence, Ordering::AcqRel);
        entry.sequence = through;
    }

    fn running(&self) -> Result<()> {
        if self.live.fenced {
            return Err(Error::Fenced);
        }
        Ok(())
    }

    fn accepting(&self) -> Result<()> {
        self.running()?;
        if self.live.admission_closed {
            return Err(Error::AdmissionClosed);
        }
        Ok(())
    }

    pub(crate) fn requires_registration(&self, tablet: TabletId) -> bool {
        self.bootstrap_tablet.is_some_and(|bootstrap| tablet != bootstrap)
    }

    fn check_write_target(&self, owner: TxId, tablet: TabletId) -> Result<TabletAccess> {
        if self.retired_tablets.contains_key(&tablet) {
            return Err(TxFailure::StaleWrite.into());
        }
        if !self.requires_registration(tablet) || self.live_tablets.contains(&tablet) {
            return Ok(TabletAccess::Live);
        }
        let entry = &self.transactions[&owner];
        // The active writer registration blocks DROP through the transaction decision.
        // A private creation, however, can be rolled back to a savepoint.
        if let Some(write) = entry.workspace().writer.lock().unwrap().tablets.get(&tablet) {
            if write.access == TabletAccess::Live {
                return Ok(TabletAccess::Live);
            }
        }
        if entry.creates_tablet(tablet) {
            return Ok(TabletAccess::Creating);
        }
        if self.pages.contains_live(tablet)? {
            return Ok(TabletAccess::Live);
        }
        Err(TxFailure::StaleWrite.into())
    }

    fn check_write_admission(&self, tx: &Transaction, target: WriteTarget) -> Result<TabletAccess> {
        let tablet = target.tablet;
        let access = self.check_write_target(tx.id, tablet)?;
        if self.held_write_reservations.contains_key(&tablet)
            || self.live.tablet_write_reservations.get(&tablet).is_some_and(|reservation| reservation.owner != tx.id)
            || self.tablet_object_lock_conflicts(tx.id, tablet, ObjectLockMode::RowExclusive)
        {
            return Err(TxFailure::Conflict.into());
        }
        if self.write_schema_versions.get(&tablet).is_some_and(|&minimum| target.schema_version < Some(minimum)) {
            return Err(TxFailure::StaleSchema.into());
        }
        Ok(access)
    }

    fn check_write_keys<'a>(
        &self,
        tx: &Transaction,
        target: WriteTarget,
        keys: impl Iterator<Item = &'a [u8]> + Clone,
        statement_version: Option<u64>,
    ) -> Result<()> {
        self.check_write_admission(tx, target)?;
        let tablet = target.tablet;
        let locks = self.live.row_locks.get(&tablet);
        if keys.clone().any(|key| {
            locks
                .and_then(|locks| locks.get(key))
                .and_then(|owners| owners.conflicting_owner(tx.id, RowLockMode::NoKeyUpdate))
                .is_some()
                || self
                    .rows
                    .latest_writer(tablet, key)
                    .is_some_and(|(writer, outcome)| {
                        writer != tx.id && !matches!(outcome, Outcome::Committed { .. })
                    })
        }) {
            return Err(TxFailure::Conflict.into());
        }

        let read_version = statement_version.or_else(|| {
            if tx.isolation != Isolation::ReadCommitted {
                self.transactions[&tx.id].read_state().version()
            } else {
                None
            }
        });
        self.check_key_versions(tablet, keys, read_version)
    }

    fn check_key_versions<'a>(
        &self, tablet: TabletId, mut keys: impl Iterator<Item = &'a [u8]>, read_version: Option<u64>,
    ) -> Result<()> {
        // Own writes cannot hide a commit that invalidates the statement's read.
        if let Some(version) = read_version.filter(|&version| version < self.latest_version) {
            let latest_committed = ReadView {
                version: self.latest_version,
                transaction: None,
            };
            if keys.any(|key| {
                matches!(
                    self.rows.with_visible(tablet, latest_committed, key, |_, version| version),
                    Some(VisibleVersion::Committed { version: committed })
                        if committed > version
                )
            }) {
                return Err(TxFailure::StaleWrite.into());
            }
        }
        Ok(())
    }

    fn check_tablet_write_reservable(
        &self,
        owner: TxId,
        tablet: TabletId,
        advancing_write_schema: bool,
    ) -> Result<()> {
        self.check_write_target(owner, tablet)?;
        let lock_mode = if advancing_write_schema {
            ObjectLockMode::RowExclusive
        } else {
            ObjectLockMode::Exclusive
        };
        // A DDL statement can backfill or retire a tablet written by earlier
        // commands of its own transaction. Other writers still block it.
        let reservation = self.live.tablet_write_reservations.get(&tablet);
        let blocks = |writer| writer != owner;
        if (!advancing_write_schema && self.held_write_reservations.contains_key(&tablet))
            || reservation.is_some_and(|r| r.owner != owner)
            || self.transactions.active_entries().any(|(&writer, e)|
                blocks(writer) && e.workspace().writer.lock().unwrap().tablets.contains_key(&tablet))
            || self.live.row_locks.get(&tablet).is_some_and(|locks| locks.values().flat_map(RowOwners::holders).any(blocks))
            || self.tablet_object_lock_conflicts(owner, tablet, lock_mode)
        {
            return Err(TxFailure::Conflict.into());
        }
        Ok(())
    }

    fn row_blocker(&self, tx: TxId, tablet: TabletId, key: &[u8], mode: RowLockMode) -> Option<TxId> {
        let held = self.live.row_locks.get(&tablet).and_then(|locks| locks.get(key))
            .and_then(|owners| owners.conflicting_owner(tx, mode));
        if held.is_some() || mode == RowLockMode::KeyShare { return held; }
        if let Some(reservation) = self.live.tablet_write_reservations.get(&tablet) {
            if reservation.owner != tx { return Some(reservation.owner); }
        }
        let (holder, outcome) = self.rows.latest_writer(tablet, key)?;
        (holder != tx && outcome == Outcome::Active).then_some(holder)
    }

    fn write_blocker(&self, tx: TxId, tablet: TabletId, keys: &[&[u8]]) -> Option<TxId> {
        if let Some(reservation) = self.live.tablet_write_reservations.get(&tablet) {
            return (reservation.owner != tx).then_some(reservation.owner);
        }
        let locks = self.live.row_locks.get(&tablet);
        keys.iter().find_map(|key| {
            locks
                .and_then(|locks| locks.get(*key))
                .and_then(|owners| owners.conflicting_owner(tx, RowLockMode::NoKeyUpdate))
                .or_else(|| {
                    let (holder, outcome) = self.rows.latest_writer(tablet, key)?;
                    (holder != tx && outcome == Outcome::Active).then_some(holder)
                })
        })
    }

    fn committed_tablet_rows(
        &self,
        tablet: TabletId,
        lower_exclusive: u64,
        through: u64,
    ) -> Result<TabletRowsExport> {
        self.freeze_tablet_rows(tablet, lower_exclusive, through, false, false)
    }

    fn freeze_tablet_rows(
        &self,
        tablet: TabletId,
        lower_exclusive: u64,
        through: u64,
        include_pending: bool,
        sparse_history: bool,
    ) -> Result<TabletRowsExport> {
        if !self.can_export_tablet(tablet, lower_exclusive, through, include_pending)? {
            return Ok(TabletRowsExport { rows: Vec::new(), logical_row_delta: Some(0) });
        }
        self.rows.freeze_tablet_rows(tablet, lower_exclusive, through,
            include_pending.then(|| crate::mvcc::FrozenWriters::capture(&self.transactions, through, self.latest_version)).as_ref(),
            self.published_writes(tablet),
            sparse_history,
            false,
        )
    }

    fn can_export_tablet(&self, tablet: TabletId, lower_exclusive: u64, through: u64, include_pending: bool) -> Result<bool> {
        self.running()?;
        if through > self.latest_version {
            return Err(Error::InvalidVersion);
        }
        if (!include_pending && lower_exclusive >= through) || self.tablet_retired_at(tablet, through) {
            return Ok(false);
        }
        if self.discarded_through(tablet)?.is_some_and(|discarded| lower_exclusive < discarded) {
            return Err(Error::PhysicalMergeRequired);
        }
        Ok(true)
    }

    fn fence(&mut self) {
        self.live.fenced = true;
        self.live.lock_waits.wake_all();
    }

    fn tablet_retired_at(&self, tablet: TabletId, version: u64) -> bool {
        self.retired_tablets.get(&tablet).is_some_and(|&retired| retired <= version)
    }

    pub(crate) fn durable_read_floor(&self) -> u64 {
        self.held_snapshots
            .values()
            .copied()
            .chain(self.retained_history_floor)
            .fold(self.latest_version, u64::min)
    }

    fn reclaim_rows(&mut self, snapshots: &SnapshotReservations, budget: usize) -> Vec<crate::mvcc::ResidentImage> {
        let live_floor = snapshots.oldest().unwrap_or(self.latest_version);
        let retired_floor = live_floor.min(self.durable_read_floor());
        self.rows.reclaim_obsolete(
            &self.retired_tablets, retired_floor, live_floor, self.bootstrap_tablet.is_some(), budget,
        )
    }

    fn read_floor(&self, snapshots: &SnapshotReservations) -> u64 {
        let durable = self.durable_read_floor();
        snapshots.oldest().map_or(durable, |live| live.min(durable))
    }

    fn pending_object_locks(&self) -> impl Iterator<Item = (TxId, ObjectLockUpdate<'_>)> {
        self.live.object_lock_transactions.iter().flat_map(|&owner| {
            self.transactions[&owner].workspace().effects.iter().flat_map(move |effects| {
                effects.iter().filter_map(StorageEffect::object_lock_update).map(move |update| (owner, update))
            })
        })
    }

    fn held_locks_for(&self, object: LockObject) -> impl Iterator<Item = &ObjectLock> {
        let first = ObjectLock {
            object,
            owner: ObjectLockOwner { category: 0, id: 0 },
            mode: ObjectLockMode::RowShare,
        };
        self.held_object_locks.range(first..).map(|(lock, _)| lock)
            .take_while(move |lock| lock.object == object)
    }

    fn tablet_object_lock_conflicts(&self, tx: TxId, tablet: TabletId, requested: ObjectLockMode) -> bool {
        if self.held_object_locks.is_empty() && self.live.transient_object_locks.is_empty()
            && self.live.object_lock_transactions.is_empty() && self.live.lock_waits.objects_idle()
        {
            return false;
        }
        let Some(id) = NonZeroU64::new(tablet.0) else {
            return false;
        };
        let tablet_id = tablet;
        let tablet = LockObject { kind: ObjectLockKind::Tablet, id };
        let conflicts = |mode: ObjectLockMode| !mode.compatible(requested);
        self.held_locks_for(tablet).any(|lock| conflicts(lock.mode))
            || self.live.transient_object_locks.iter().any(|(&owner, locks)| {
                owner != tx && locks.iter().any(|&(object, mode)| object == tablet && conflicts(mode))
            })
            || self.pending_object_locks().any(|(owner, update)| {
                owner != tx && update.action == ObjectLockAction::Acquire
                    && update.locks_for(tablet).any(|lock| conflicts(lock.mode))
            })
            || (self.live.lock_waits.has_conflicting_request(tx, tablet, requested)
                && !self.transactions.get(&tx).is_some_and(|e| e.workspace().writer.lock().unwrap().tablets.contains_key(&tablet_id))
                && !self.live.row_locks.get(&tablet_id).is_some_and(|locks| locks.values().any(|owners| owners.holders().any(|owner| owner == tx)))
                && !self.live.transient_object_locks.get(&tx).is_some_and(|locks| {
                    locks.iter().any(|&(object, mode)| object == tablet && mode.covers(requested))
                }))
    }

    fn first_readers(&self, object: LockObject) -> impl Iterator<Item = TxId> + '_ {
        self.transactions.active_entries().filter_map(move |(&owner, entry)| {
            let held = entry.workspace().first_relation.load(Ordering::Acquire);
            (held == object.id.get()).then_some(owner)
        })
    }

    fn check_live_object_locks(&self, tx: TxId, object: LockObject, mode: ObjectLockMode) -> Result<()> {
        if object.kind == ObjectLockKind::Table && mode == ObjectLockMode::AccessExclusive
            && (self.first_readers(object).any(|owner| owner != tx)
                || self.live.statement_readers.iter().any(|s| s.lock().unwrap().contains(&object.id)))
        {
            return Err(Error::Outcome(TxFailure::Conflict));
        }
        if object.kind == ObjectLockKind::Tablet {
            let tablet = TabletId(object.id.get());
            if self.held_write_reservations.contains_key(&tablet)
                || self.live.tablet_write_reservations.get(&tablet).is_some_and(|reservation| reservation.owner != tx)
                || (!mode.compatible(ObjectLockMode::RowExclusive)
                    && (self.transactions.active_entries().any(|(&owner, e)| owner != tx && e.workspace().writer.lock().unwrap().tablets.contains_key(&tablet))
                        || self.live.row_locks.get(&tablet).is_some_and(|locks| locks.values().any(|owners| owners.blocker(tx).is_some()))))
            {
                return Err(TxFailure::Conflict.into());
            }
        }
        if self.live.transient_object_locks.iter().any(|(&owner, locks)| {
            owner != tx && locks.iter().any(|&(held, current)| held == object && !mode.compatible(current))
        }) {
            return Err(TxFailure::Conflict.into());
        }
        Ok(())
    }

    fn check_object_lock_update(&self, tx: TxId, update: &ObjectLockUpdate<'_>) -> Result<()> {
        use ObjectLockAction::{Acquire, Release};
        for lock in update.locks() {
            if update.action == Acquire {
                self.check_live_object_locks(tx, lock.object, lock.mode)?;
                if self.held_locks_for(lock.object).any(|&held| lock.conflicts(held))
                    || update.locks_for(lock.object).any(|other| lock.conflicts(other))
                {
                    return Err(TxFailure::Conflict.into());
                }
            }
            for (owner, pending) in self.pending_object_locks() {
                if pending.locks_for(lock.object).any(|other| match (update.action, pending.action) {
                    (Acquire, Acquire) => lock.conflicts(other),
                    (Acquire, Release) | (Release, Acquire) | (Release, Release) => {
                        owner != tx && lock == other
                    }
                }) {
                    return Err(TxFailure::Conflict.into());
                }
            }
        }
        Ok(())
    }

    /// Install a durable decision after its physical effects (if any) are installed.
    /// The caller owns WAL ordering and, for an online transaction, its waiters.
    pub(crate) fn apply_decision<T: AsRef<[u8]>>(
        &mut self,
        tx: TxId,
        part: u64,
        decision: Decision,
        version: u64,
        effects: &[StorageEffect<T>],
    ) -> Outcome {
        let outcome = match decision {
            Decision::Commit => Outcome::Committed { version },
            Decision::Abort => Outcome::Aborted,
        };
        self.include_wal_change(version);
        // Row-only catalog commits do not pass through storage installation.
        // At this point their decision is durable but still unpublished.
        #[cfg(feature = "catalog-test")]
        let catalog_commit = decision == Decision::Commit
            && effects.iter().all(StorageEffect::installs_in_engine)
            && self.transactions.get(&tx).and_then(|e| e.workspace.get())
                .is_some_and(|ws| !ws.invalidations.is_empty());
        #[cfg(feature = "catalog-test")]
        if catalog_commit { crate::catalog_step("durable"); }
        // Publish alongside latest_version, before deciding the owner and
        // releasing any waiter. No cache survives recovery.
        if decision == Decision::Commit {
            if let Some(ws) = self.transactions.get(&tx).and_then(|e| e.workspace.get()) {
                if !ws.invalidations.is_empty() {
                    self.live.last_invalidation = version;
                }
                for slot in &ws.invalidations {
                    self.live.generations.insert(*slot, version);
                }
            }
        }
        self.finish_xid(tx, outcome);
        self.transactions.decide(tx, part, outcome, NonZeroU64::new(version));
        if decision != Decision::Commit {
            return outcome;
        }
        self.latest_version = version;
        if let Some(catalog_version) = effects.iter().filter_map(StorageEffect::schema_version).max() {
            self.catalog_version = self.catalog_version.max(catalog_version.get());
        }
        for effect in effects {
            if let Some(update) = effect.object_lock_update() {
                self.transactions.records.mark_locks();
                for lock in update.locks() {
                    match update.action {
                        ObjectLockAction::Acquire => {
                            self.held_object_locks.entry(lock).or_insert(HeldObjectLock {
                                lock, transaction: tx, version, timestamp_us: update.timestamp_us,
                            });
                        }
                        ObjectLockAction::Release => {
                            self.held_object_locks.remove(&lock);
                        }
                    }
                }
            }
            if let Some((owner, hold)) = effect.write_reservation() {
                if hold {
                    for tablet in effect.reserved_tablets().unwrap() {
                        if !self.retired_tablets.contains_key(&tablet) {
                            self.transactions.records.mark_topology(tablet);
                            self.held_write_reservations.insert(tablet, owner);
                        }
                    }
                } else {
                    self.held_write_reservations.retain(|&tablet, current| {
                        if *current == owner { self.transactions.records.mark_topology(tablet); }
                        *current != owner
                    });
                }
            }
            let retention = effect.snapshot_retention();
            if retention.is_some() { self.transactions.records.mark_snapshots(); }
            match retention {
                Some(log::SnapshotRetention::Hold(id)) => {
                    self.held_snapshots.entry(id).or_insert(version);
                }
                Some(log::SnapshotRetention::HoldAt(id, read_version)) => {
                    self.held_snapshots.entry(id).or_insert(read_version.get());
                }
                Some(log::SnapshotRetention::Release(id)) => {
                    self.held_snapshots.remove(&id);
                }
                None => {}
            }
            if let Some(tablets) = effect.created_tablets() {
                for tablet in tablets {
                    if !self.retired_tablets.contains_key(&tablet) && self.live_tablets.insert(tablet) {
                        self.transactions.records.mark_topology(tablet);
                    }
                }
            }
            if let Some(tablets) = effect.removed_tablets() {
                for tablet in tablets {
                    self.live_tablets.remove(&tablet);
                    self.live.deferred_evictions.remove(&tablet);
                    if let Entry::Vacant(slot) = self.retired_tablets.entry(tablet) {
                        slot.insert(version);
                        self.live.retirement_floors.insert((version, tablet));
                    }
                    self.transactions.records.mark_topology(tablet);
                    self.transactions.records.mark_storage(tablet);
                    self.held_write_reservations.remove(&tablet);
                    self.write_schema_versions.remove(&tablet);
                }
            } else if let (Some(schema_version), Some(tablets)) =
                (effect.write_schema_version(), effect.reserved_tablets())
            {
                for tablet in tablets.filter(|tablet| !self.retired_tablets.contains_key(tablet)) {
                    self.transactions.records.mark_topology(tablet);
                    self.write_schema_versions
                        .entry(tablet)
                        .and_modify(|minimum| *minimum = (*minimum).max(schema_version))
                        .or_insert(schema_version);
                }
            }
        }
        #[cfg(feature = "catalog-test")]
        if catalog_commit { crate::catalog_step("published"); }
        outcome
    }

    fn release_row_locks(&mut self, tx: TxId, retained: usize) -> bool {
        let Entry::Occupied(mut held) = self.live.locks_by_transaction.entry(tx) else {
            debug_assert_eq!(retained, 0);
            return false;
        };
        let released = retained < held.get().len();
        for (tablet, key) in held.get_mut().drain(retained..).rev() {
            Self::unlink_row_lock(&mut self.live.row_locks, tx, tablet, &key);
        }
        if held.get().is_empty() {
            held.remove();
        }
        released
    }

    fn release_branch_row_locks(&mut self, tx: TxId, discarded: &BTreeSet<RowLockKey>) {
        if discarded.is_empty() {
            return;
        }
        let held = self.live.locks_by_transaction.get_mut(&tx).unwrap();
        // A parallel acquisition may have upgraded a pre-existing share.
        let mut removals = discarded.clone();
        held.reverse();
        held.retain(|key| !removals.remove(key));
        held.reverse();
        if held.is_empty() {
            self.live.locks_by_transaction.remove(&tx);
        }
        for (tablet, key) in discarded {
            Self::unlink_row_lock(&mut self.live.row_locks, tx, *tablet, key);
        }
    }

    fn unlink_row_lock(row_locks: &mut RowLocks, tx: TxId, tablet: TabletId, key: &[u8]) {
        let Entry::Occupied(mut locks) = row_locks.entry(tablet) else {
            unreachable!("transaction owns a lock on this tablet");
        };
        let owners = locks.get_mut().get_mut(key).expect("transaction owns a lock on this row");
        owners.release(tx);
        if owners.holders().next().is_none() {
            locks.get_mut().remove(key);
        }
        if locks.get().is_empty() {
            locks.remove();
        }
    }
}

pub struct Reader {
    owner: Arc<()>,
    pub(crate) state: Arc<RwLock<State>>,
    snapshots: Arc<SnapshotReservations>,
    physical_read_pins: PhysicalReadPins,
    pages: Arc<crate::checkpoint::Pages>,
    fenced: AtomicBool,
}

/// A continuous, durable and locally applied WAL prefix. This bounds
/// transaction decisions, never the redo coverage of an individual tablet.
#[derive(Clone, Copy, Debug)]
pub struct DecisionBoundary(u64);

impl DecisionBoundary {
    pub fn scn(self) -> u64 { self.0 }
}

/// Keeps a transaction decision and its savepoint undo ranges until the last
/// immutable table that references the transaction is released.
pub struct PhysicalTxPin(Arc<TxVisibility>);

impl PhysicalTxPin {
    pub fn restore(id: TxId, last_sequence: u64, bytes: &[u8]) -> Result<Self> {
        let entry = crate::checkpoint::archived_transaction(id,bytes)?;
        entry.check_physical_sequence(last_sequence)?;
        entry.visibility.physical_refs.fetch_add(1,Ordering::Relaxed);
        Ok(Self(entry.visibility))
    }

    pub fn visible(&self, lease: &PhysicalReadLease, sequence: u64) -> Result<Option<VisibleVersion>> {
        let reader = lease.snapshot.reader();
        let state = reader.state.read().unwrap();
        reader.validate_snapshot(&state, &lease.snapshot)?;
        Ok(self.0.visible_version(sequence, lease.snapshot.view_for(lease.tablet)))
    }

    pub fn outcome_at(&self, boundary: DecisionBoundary) -> Outcome {
        self.0.outcome_at(boundary)
    }

    pub fn is_undone(&self, sequence: u64) -> bool { self.0.is_undone(sequence) }

    pub fn outcome(&self, sequence: u64) -> Outcome {
        let outcome = self.0.outcome();
        if self.0.is_undone(sequence) { Outcome::Aborted } else { outcome }
    }
}

impl Drop for PhysicalTxPin {
    fn drop(&mut self) {
        self.0.physical_refs.fetch_sub(1, Ordering::Release);
    }
}

impl Reader {
    pub fn pin_pending_transaction(&self, id: TxId, last_sequence: u64) -> Result<PhysicalTxPin> {
        let state = self.state.read().unwrap();
        let entry = state.transactions.get(&id).ok_or(Error::ReplayIncomplete)?;
        entry.check_physical_sequence(last_sequence)?;
        entry.visibility.physical_refs.fetch_add(1, Ordering::Relaxed);
        Ok(PhysicalTxPin(entry.visibility.clone()))
    }
}

impl Reader {
    /// Resolve a persisted write without a reader snapshot, for compaction.
    pub fn pending_row_outcome(&self, transaction: TxId, sequence: u64) -> Result<Outcome> {
        let state = self.state.read().unwrap();
        state.running()?;
        let entry = state.transactions.get(&transaction).ok_or(Error::ReplayIncomplete)?;
        entry.check_physical_sequence(sequence)?;
        let outcome = entry.outcome();
        Ok(if entry.is_undone(sequence) { Outcome::Aborted } else { outcome })
    }

    pub(crate) fn new(mut state: State) -> Arc<Self> {
        state.live.selected_read_floor = state.checkpoint_read_floor;
        state.live.selected_checkpoint_tablets = state.physical_dependencies.clone();
        state.live.retirement_floors = state.retired_tablets.iter()
            .map(|(&id, &version)| (version, id)).collect();
        let physical_read_pins = PhysicalReadPins::from_state(&state);
        let fenced = AtomicBool::new(state.live.fenced);
        Arc::new(Self {
            owner: Arc::new(()),
            pages: state.pages.clone(),
            state: Arc::new(RwLock::new(state)),
            snapshots: Arc::default(),
            physical_read_pins,
            fenced,
        })
    }

    pub(crate) fn fence(&self) {
        self.fenced.store(true, Ordering::Release);
        self.state.write().unwrap().fence();
    }

    pub(crate) fn snapshot_at(self: &Arc<Self>, version: u64) -> Result<Snapshot> {
        let state = self.state.read().unwrap();
        state.running()?;
        Ok(self.make_snapshot(&state, ReadView { version, transaction: None }, None))
    }

    pub(crate) fn effect_source_rows(
        &self,
        effect_version: u64,
        tablet: TabletId,
        lower_exclusive: u64,
        through: u64,
    ) -> Result<Vec<FrozenTabletRow>> {
        if through >= effect_version {
            return Err(Error::InvalidVersion);
        }
        // The ordered effect decision covers an applied WAL snapshot even
        // when it lies after the last published row version.
        let state = self.state.read().unwrap();
        state.committed_tablet_rows(tablet, lower_exclusive, through.min(state.latest_version))
            .map(|export| export.rows)
    }

    pub(crate) fn stream_effect_source_rows(
        &self,
        effect_version: u64,
        tablet: TabletId,
        lower: u64,
        through: u64,
    ) -> Result<crate::FrozenRows> {
        if lower > through || through >= effect_version {
            return Err(Error::InvalidVersion);
        }
        let state = self.state.read().unwrap();
        let through = through.min(state.latest_version);
        let export = if state.can_export_tablet(tablet, lower, through, false)? {
            state.rows.committed_export(tablet)
        } else {
            None
        };
        Ok(crate::FrozenRows::new(export, lower, through))
    }

    fn make_snapshot(self: &Arc<Self>, state: &State, view: ReadView, transaction: Option<&TxEntry>) -> Snapshot {
        let pin = if view.version == state.latest_version {
            self.current_pin(state)
        } else {
            self.snapshots.reserve(view.version)
        };
        self.pinned_snapshot(view, transaction, pin)
    }

    fn pinned_snapshot(
        self: &Arc<Self>, view: ReadView, transaction: Option<&TxEntry>, pin: Arc<SnapshotReservation>,
    ) -> Snapshot {
        debug_assert_eq!(view.version, pin.version);
        debug_assert_eq!(view.transaction.is_some(), transaction.is_some());
        Snapshot {
            handles: SnapshotHandles::Owned(SnapshotAccess {
                reader: Arc::clone(self),
                transaction: transaction.map(|entry| SnapshotTransaction {
                    serial: entry.workspace().serial.clone(),
                    visibility: Arc::clone(&entry.visibility),
                    read: Arc::clone(&entry.workspace().read),
                }),
            }),
            view,
            statement: None,
            branch: None,
            // Catalog writers register invalidations before changing records.
            // Ordinary row writes leave the catalog visible to this view unchanged.
            private_catalog: transaction.is_some_and(|entry| !entry.workspace().invalidations.is_empty()),
            _reservation: pin,
        }
    }
    fn check_owner(&self, owner: &Arc<()>) -> Result<()> {
        if !Arc::ptr_eq(&self.owner, owner) {
            return Err(Error::InvalidHandle);
        }
        Ok(())
    }

    /// The oldest version that an admitted Rust read can still use.
    ///
    /// Physical compaction must retain that version even when no SQL session
    /// has started executing a statement. Without readers, a newly admitted
    /// snapshot can still use the latest published version.
    pub fn oldest_readable_version(&self) -> Result<u64> {
        let state = self.state.read().unwrap();
        state.running()?;
        Ok(state.read_floor(&self.snapshots))
    }

    /// A read-only sample for pressure notifications from IO callbacks.
    /// Captures only the byte counter so callers never lock transaction state.
    pub fn resident_meter(&self) -> impl Fn() -> usize + Send + Sync + 'static {
        let bytes = self.state.read().unwrap().rows.retained_bytes.clone();
        move || bytes.load(Ordering::Relaxed)
    }

    /// Estimated bytes in resident MVCC keys, indexes, chains and row payloads.
    /// The count excludes allocator rounding, spare capacity and temporary exports.
    pub fn retained_row_bytes(&self) -> usize {
        self.state.read().unwrap().rows.retained_bytes()
    }

    pub fn read_batch(
        &self,
        snapshot: &Snapshot,
        tablet: TabletId,
        keys: &[&[u8]],
    ) -> Result<Vec<Option<Vec<u8>>>> {
        let state = self.state.read().unwrap();
        self.validate_snapshot(&state, snapshot)?;
        if state.tablet_retired_at(tablet, snapshot.version()) {
            return Ok(vec![None; keys.len()]);
        }
        state.require_physical_coverage(tablet, None)?;
        if let Some(serial) = snapshot.serial() {
            serial.points(tablet, keys);
        }
        let view = snapshot.view_for(tablet);
        state.rows.get_many(tablet, view, keys)
    }

    fn read_point_overlay(
        &self,
        snapshot: &Snapshot,
        tablet: TabletId,
        keys: &[&[u8]],
        coverage: Option<crate::TabletPublication>,
        projection: &[u32],
    ) -> Result<Option<Vec<Option<PointChange>>>> {
        let state = self.state.read().unwrap();
        self.validate_snapshot(&state, snapshot)?;
        if state.tablet_retired_at(tablet, snapshot.version()) {
            return Ok(None);
        }
        state.require_physical_coverage(tablet, coverage)?;
        if let Some(serial) = snapshot.serial() {
            serial.points(tablet, keys);
        }
        let view = snapshot.view_for(tablet);
        state.rows.point_changes(tablet, view, keys, coverage, projection).map(Some)
    }

    fn scan_page(
        &self,
        snapshot: &Snapshot,
        tablet: TabletId,
        range: ScanRange<'_>,
        coverage: Option<crate::TabletPublication>,
    ) -> Result<ScanPage> {
        let owned = self.scan_owned_page(snapshot, tablet, range, coverage)?;
        let mut bytes = Vec::new();
        let rows = owned.into_iter().map(|row| {
            ScanPageRow::append(&mut bytes, &row.key, row.value.as_deref(), row.version)
        }).collect();
        Ok(ScanPage { bytes, rows })
    }

    fn scan_owned_page(
        &self,
        snapshot: &Snapshot,
        tablet: TabletId,
        range: ScanRange<'_>,
        coverage: Option<crate::TabletPublication>,
    ) -> Result<Vec<OwnedScanRow>> {
        self.scan_with(snapshot, tablet, range, coverage, |key, value, version| {
            Some(OwnedScanRow {
                key: Arc::clone(key),
                value: value.map(Arc::clone),
                version,
            })
        })
    }

    fn scan_borrowed_page(
        &self,
        snapshot: &Snapshot,
        tablet: TabletId,
        range: ScanRange<'_>,
        coverage: Option<crate::TabletPublication>,
        projection: &[u32],
    ) -> Result<BorrowedScanPage> {
        let state = self.state.read().unwrap();
        self.validate_snapshot(&state, snapshot)?;
        if state.tablet_retired_at(tablet, snapshot.version()) {
            return Ok(BorrowedScanPage {
                rows: Vec::new(),
                _borrow: ScanPageBorrow::new(Arc::clone(&self.state), state.rows.scan_borrow_tracker()),
            });
        }
        state.require_physical_coverage(tablet, coverage)?;
        if empty_range(&range)? {
            return Ok(BorrowedScanPage {
                rows: Vec::new(),
                _borrow: ScanPageBorrow::new(Arc::clone(&self.state), state.rows.scan_borrow_tracker()),
            });
        }
        let borrow = ScanPageBorrow::new(Arc::clone(&self.state), state.rows.scan_borrow_tracker());
        if let Some(serial) = snapshot.serial() {
            serial.scan(tablet, &range);
        }
        let rows = state.rows.scan_borrowed(tablet, snapshot.view_for(tablet), range, projection, coverage)?;
        drop(state);
        Ok(BorrowedScanPage { rows, _borrow: borrow })
    }

    fn scan_rows<T>(
        &self,
        snapshot: &Snapshot,
        tablet: TabletId,
        range: ScanRange<'_>,
        coverage: Option<crate::TabletPublication>,
        mut project: impl FnMut(&[u8], Option<&[u8]>, VisibleVersion) -> Option<T>,
    ) -> Result<Vec<T>> {
        self.scan_with(snapshot, tablet, range, coverage, |key, value, version| {
            project(key, value.map(Arc::as_ref), version)
        })
    }

    fn scan_with<T>(
        &self,
        snapshot: &Snapshot,
        tablet: TabletId,
        range: ScanRange<'_>,
        coverage: Option<crate::TabletPublication>,
        project: impl FnMut(&Arc<[u8]>, Option<&Arc<[u8]>>, VisibleVersion) -> Option<T>,
    ) -> Result<Vec<T>> {
        let state = self.state.read().unwrap();
        self.validate_snapshot(&state, snapshot)?;
        if state.tablet_retired_at(tablet, snapshot.version()) {
            return Ok(Vec::new());
        }
        state.require_physical_coverage(tablet, coverage)?;
        if empty_range(&range)? {
            return Ok(Vec::new());
        }
        if let Some(serial) = snapshot.serial() {
            serial.scan(tablet, &range);
        }
        state.rows.scan(tablet, snapshot.view_for(tablet), range, coverage, project)
    }

    fn validate_snapshot(&self, state: &State, snapshot: &Snapshot) -> Result<()> {
        self.check_owner(&snapshot.handles.reader.owner)?;
        state.running()?;
        snapshot.validate_view()?;
        Ok(())
    }
}

#[derive(Default)]
struct DeadlineQueue {
    started: AtomicBool,
    state: Mutex<DeadlineState>,
    changed: Condvar,
}

#[derive(Default)]
struct DeadlineState {
    stopped: bool,
    pending: BTreeMap<(Instant, TxId), Arc<OperationHandle>>,
}

impl DeadlineQueue {
    fn start(self: &Arc<Self>, engine: Weak<Engine>) -> Result<()> {
        if self.started.load(Ordering::Acquire) { return Ok(()); }
        let _state = self.state.lock().unwrap();
        if !self.started.load(Ordering::Relaxed) {
            let queue = Arc::clone(self);
            thread::Builder::new()
                .name("txn-deadlines".into())
                .spawn(move || {
                    while let Some((id, operation)) = queue.next() {
                        let Some(engine) = engine.upgrade() else { break };
                        let mut operation = operation.state.lock().unwrap();
                        operation.release_read();
                        if !matches!(*operation, TransactionOperation::InstallingEffects | TransactionOperation::Committing) {
                            if let TransactionOperation::Parallel(scope) = &*operation {
                                scope.seal(true);
                            }
                            // Any WAL failure that could have accepted the abort fences the
                            // engine. Local append fencing is only legal after draining.
                            let _ = engine.expire_locked(id);
                        }
                    }
                })
                .map_err(|_| Error::Exhausted)?;
            self.started.store(true, Ordering::Release);
        }
        Ok(())
    }

    fn insert(&self, deadline: Instant, tx: &Transaction) {
        let mut state = self.state.lock().unwrap();
        let key = (deadline, tx.id);
        let earlier = state.pending.first_key_value().is_none_or(|(first, _)| key < *first);
        state.pending.insert(key, Arc::clone(&tx.operation));
        if earlier {
            self.changed.notify_one();
        }
    }

    fn remove(&self, deadline: Instant, id: TxId) {
        let mut state = self.state.lock().unwrap();
        let key = (deadline, id);
        // Keeping the earlier wakeup is safe when the next deadline moves later.
        state.pending.remove(&key);
    }

    fn stop(&self) {
        let mut state = self.state.lock().unwrap();
        state.stopped = true;
        state.pending.clear();
        self.changed.notify_one();
    }

    fn next(&self) -> Option<(TxId, Arc<OperationHandle>)> {
        let mut state = self.state.lock().unwrap();
        while !state.stopped {
            if let Some((&(deadline, _), _)) = state.pending.first_key_value() {
                let remaining = deadline.saturating_duration_since(Instant::now());
                if remaining.is_zero() {
                    let ((_, id), operation) = state.pending.pop_first().unwrap();
                    return Some((id, operation));
                }
                (state, _) = self.changed.wait_timeout(state, remaining).unwrap();
            } else {
                state = self.changed.wait(state).unwrap();
            }
        }
        None
    }
}

type CommitCallback = Box<dyn FnOnce(Result<Outcome>) + Send>;

type PendingCommits = BTreeMap<u64, PendingCommit>;

#[derive(Default)]
struct PendingCommit {
    rows: Option<RowPublication>,
    delivery: CommitDelivery,
}

enum CommitDelivery {
    Wait(Arc<CommitTurn>),
    Callback(CommitCallback),
}

impl Default for CommitDelivery {
    fn default() -> Self { Self::Wait(Arc::default()) }
}

impl CommitDelivery {
    fn waiter(&self) -> Result<Arc<CommitTurn>> {
        match self {
            Self::Wait(turn) => Ok(Arc::clone(turn)),
            Self::Callback(_) => Err(Error::Outcome(TxFailure::CommitUnknown)),
        }
    }
}

#[derive(Clone, Copy, Default)]
enum CommitStatus {
    #[default]
    Waiting,
    Head,
    Published(Outcome),
    Fenced,
}

#[derive(Default)]
struct CommitTurn {
    status: Mutex<CommitStatus>,
    changed: Condvar,
}

impl CommitTurn {
    fn wait(&self) -> CommitStatus {
        *self.changed.wait_while(self.status.lock().unwrap(), |status| {
            matches!(*status, CommitStatus::Waiting)
        }).unwrap()
    }

    fn wait_outcome(&self) -> Result<Outcome> {
        let status = self.changed.wait_while(self.status.lock().unwrap(), |status| {
            matches!(*status, CommitStatus::Waiting | CommitStatus::Head)
        }).unwrap();
        match *status {
            CommitStatus::Published(outcome) => Ok(outcome),
            CommitStatus::Fenced => Err(Error::Outcome(TxFailure::CommitUnknown)),
            _ => unreachable!("wait returns only after a decision"),
        }
    }

    fn signal(&self, status: CommitStatus) {
        *self.status.lock().unwrap() = status;
        self.changed.notify_one();
    }
}

struct RowPublication {
    id: TxId,
    part: u64,
    ticket: TrackedAppendBatch,
}

impl LiveState {
    /// Non-key updates allow other transactions to hold FOR KEY SHARE on
    /// the old tuple until publication. Move these locks under the commit
    /// latch, preserving each holder's acquisition order for savepoints.
    fn move_heap_locks<'a>(&mut self, updates: impl Iterator<Item = &'a HeapUpdate>) {
        let mut redirects = BTreeMap::new();
        let mut holders = BTreeSet::new();
        for update in updates {
            let Some(locks) = self.row_locks.get_mut(&update.tablet) else { continue };
            let Some((old, owners)) = locks.remove_entry(update.old.as_slice()) else { continue };
            debug_assert!(owners.exclusive.is_none() && owners.no_key_update.is_none() && owners.shares.is_empty());
            holders.extend(owners.key_shares.iter().copied());
            let new = Arc::<[u8]>::from(update.new);
            redirects.insert((update.tablet, old), new.clone());
            let previous = locks.insert(new, owners);
            debug_assert!(previous.is_none());
        }
        for holder in holders {
            for lock in self.locks_by_transaction.get_mut(&holder).unwrap() {
                while let Some(new) = redirects.get(lock) {
                    lock.1 = new.clone();
                }
            }
        }
    }
}

fn release_decision_resources(
    deadlines: &DeadlineQueue,
    state: &mut State,
    id: TxId,
    outcome: Outcome,
    wait_end: WaitEnd,
) -> Option<Box<TransactionWorkspace>> {
    state.live.undecided.fetch_sub(1, Ordering::Relaxed);
    state.release_row_locks(id, 0);
    if state.live.schema_locks.remove(&id).is_some() {
        state.live.lock_waits.notify_schema_lock_waiters();
    }
    state.live.exports.remove(&id);
    state.live.object_lock_transactions.remove(&id);
    state.live.transient_object_locks.remove(&id);
    let entry = state.transactions.get_mut(&id).unwrap();
    entry.sequence += entry.visibility.buffered_rows.swap(0, Ordering::AcqRel);
    let mut retired = entry.workspace.take();
    if let Some(workspace) = retired.as_mut() {
        if let Some(serial) = &workspace.serial {
            serial.finish(outcome);
        }
        if let Some(deadline) = workspace.deadline {
            deadlines.remove(deadline, id);
        }
        *workspace.read.lock().unwrap() = TransactionReadState::default();
        let writer = workspace.writer.get_mut().unwrap();
        if let Some(redo) = writer.buffered_redo.as_ref() {
            state.live.buffered_redo_bytes.fetch_sub(redo.lock().unwrap().capacity(), Ordering::Relaxed);
        }
        if matches!(outcome, Outcome::Committed { .. }) {
            for delta in &writer.dml_stats {
                if !entry.is_undone(delta.first) {
                    state.live.committed_dml_stats.entry(delta.tablet).or_default().add(delta.counts);
                }
            }
            for update in writer.heap_updates.iter().filter(|m| !entry.is_undone(m.sequence)) {
                let positions = &mut state.live.heap_positions;
                let root = positions.remove(&(update.tablet, update.old)).unwrap_or(update.old);
                if update.same_index_keys {
                    // Bound the lifetime cost of deleted or rewritten heaps.
                    if positions.len() >= 16384 { positions.pop_first(); }
                    positions.insert((update.tablet, update.new), root);
                }
            }
            if !writer.heap_updates.is_empty() && !state.live.row_locks.is_empty() {
                state.live.move_heap_locks(writer.heap_updates.iter().filter(|m| !entry.is_undone(m.sequence)));
            }
        }
    }
    state.live.tablet_write_reservations.retain(|_, reservation| reservation.owner != id);
    state.live.lock_waits.finish(id, wait_end);
    retired
}

const MAX_DEFERRED_COMMITS: usize = 4096;
type DeferredGroup = Vec<DeferredCommit>;

struct DeferredCommit {
    id: TxId,
    part: u64,
    records: Vec<Vec<u8>>,
    bytes: usize,
    notify: CommitCallback,
}

struct DeferredPermit(Arc<AtomicUsize>);

impl DeferredPermit {
    fn take(outstanding: &Arc<AtomicUsize>) -> Option<Self> {
        outstanding.try_update(Ordering::Relaxed, Ordering::Relaxed, |count| {
            (count < MAX_DEFERRED_COMMITS).then_some(count + 1)
        }).ok()?;
        Some(Self(Arc::clone(outstanding)))
    }
}

impl Drop for DeferredPermit {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::Relaxed);
    }
}

struct CommitPublisher {
    reader: Arc<Reader>,
    deadlines: Arc<DeadlineQueue>,
    pending: Mutex<PendingCommits>,
    ready: Condvar,
    stopped: AtomicBool,
    failed_callbacks: Mutex<Vec<CommitCallback>>,
}

impl CommitPublisher {
    fn stop(&self) {
        let _pending = self.pending.lock().unwrap();
        self.stopped.store(true, Ordering::Relaxed);
        self.ready.notify_one();
    }

    fn fence_pending(&self, pending: &mut PendingCommits) {
        self.reader.fence();
        self.deadlines.stop();
        self.stopped.store(true, Ordering::Relaxed);
        self.ready.notify_one();
        self.failed_callbacks.lock().unwrap().extend(std::mem::take(pending).into_values().filter_map(|entry| {
            match entry.delivery {
                CommitDelivery::Wait(turn) => { turn.signal(CommitStatus::Fenced); None }
                CommitDelivery::Callback(notify) => Some(notify),
            }
        }));
    }

    fn report_unknown(callbacks: Vec<CommitCallback>) {
        for callback in callbacks {
            callback(Err(Error::Outcome(TxFailure::CommitUnknown)));
        }
    }

    fn wake_head(&self, pending: &PendingCommits) {
        if let Some((_, next)) = pending.first_key_value() {
            if next.rows.is_some() {
                self.ready.notify_one();
            } else if let CommitDelivery::Wait(turn) = &next.delivery {
                turn.signal(CommitStatus::Head);
            }
        }
    }

    fn run(&self) {
        loop {
            let pending = self.ready.wait_while(self.pending.lock().unwrap(), |pending| {
                !self.stopped.load(Ordering::Relaxed)
                    && !pending.first_key_value().is_some_and(|(_, entry)| entry.rows.is_some())
            }).unwrap();
            if self.stopped.load(Ordering::Relaxed) {
                let callbacks = std::mem::take(&mut *self.failed_callbacks.lock().unwrap());
                drop(pending);
                Self::report_unknown(callbacks);
                return;
            }
            let lsn = *pending.first_key_value().unwrap().0;
            if self.publish_rows(lsn, pending).is_err() {
                let mut pending = self.pending.lock().unwrap();
                self.fence_pending(&mut pending);
            }
        }
    }

    fn reserve_deferred(
        &self,
        wal: &Stream,
        receiver: Receiver<DeferredCommit>,
        admission: &Mutex<()>,
        lifetime: &RwLock<()>,
    ) {
        let mut carry: Option<DeferredCommit> = None;
        while let Some(first) = carry.take().or_else(|| receiver.recv().ok()) {
            let mut count = first.records.len();
            let mut bytes = first.bytes;
            let mut group = DeferredGroup::with_capacity(32);
            group.push(first);
            while group.len() < 32 {
                let Ok(next) = receiver.try_recv() else { break };
                count += next.records.len();
                bytes += next.bytes;
                if count > wal::MAX_APPEND_BATCH_REQUESTS || bytes > wal::MAX_APPEND_BATCH_BYTES {
                    carry = Some(next);
                    break;
                }
                group.push(next);
            }
            self.reserve_group(wal, group, admission, lifetime);
        }
    }

    fn reserve_group(
        &self,
        wal: &Stream,
        group: DeferredGroup,
        admission: &Mutex<()>,
        lifetime: &RwLock<()>,
    ) {
        let (records, completions): (Vec<_>, Vec<_>) = group.into_iter().map(|request| {
            (request.records, (request.id, request.part, request.notify))
        }).unzip();
        let admission_guard = admission.lock().unwrap();
        let tickets = {
            let _lifetime = lifetime.read().unwrap();
            if self.reader.fenced.load(Ordering::Acquire) {
                Err(wal::Error::Closed)
            } else {
                wal.submit_grouped_for_apply(records)
            }
        };
        let mut pending = self.pending.lock().unwrap();
        if let Ok(tickets) = tickets {
            if !self.reader.fenced.load(Ordering::Acquire) {
                let wake = pending.is_empty();
                for ((id, part, notify), ticket) in completions.into_iter().zip(tickets) {
                    let lsn = ticket.position().lsn;
                    let rows = Some(RowPublication { id, part, ticket });
                    pending.insert(lsn, PendingCommit { rows, delivery: CommitDelivery::Callback(notify) });
                }
                if wake {
                    self.ready.notify_one();
                }
                return;
            }
        }
        self.fence_pending(&mut pending);
        drop(pending);
        drop(admission_guard);
        for (_, _, notify) in completions {
            notify(Err(Error::Outcome(TxFailure::CommitUnknown)));
        }
    }

    fn publish_rows<'a>(&'a self, lsn: u64, mut pending: MutexGuard<'a, PendingCommits>) -> Result<()> {
        const MAX_PUBLICATION_BATCH: usize = 32;
        // Keep the queue head registered until application is acknowledged
        // while producers keep admitting transactions in reservation order.
        let first = pending.get_mut(&lsn).unwrap().rows.take().unwrap();
        drop(pending);
        let mut ready = vec![self.await_rows(first)?];
        pending = self.pending.lock().unwrap();
        if pending.first_key_value().map(|(&head, _)| head) != Some(lsn) {
            return Err(TxFailure::CommitUnknown.into());
        }
        let mut following = Vec::new();
        for entry in pending.values_mut().skip(1).take(MAX_PUBLICATION_BATCH - 1) {
            if !entry.rows.as_ref().is_some_and(|rows| rows.ticket.is_complete()) {
                break;
            }
            following.push(entry.rows.take().unwrap());
        }
        drop(pending);
        for rows in following {
            ready.push(self.await_rows(rows)?);
        }

        let mut retired = Vec::with_capacity(ready.len());
        let mut state = self.reader.state.write().unwrap();
        state.running().map_err(|_| TxFailure::CommitUnknown)?;
        let mut receipts = Vec::new();
        let mut completed = Vec::with_capacity(ready.len());
        for (id, part, mut apply) in ready {
            let outcome = state.publish_rows(id, part, &apply, &[]);
            retired.extend(release_decision_resources(&self.deadlines, &mut state, id, outcome, WaitEnd::Cancelled));
            receipts.append(&mut apply.redo);
            receipts.push(apply.decision);
            completed.push((id, outcome));
        }
        drop(state);
        drop(retired);
        let decision = receipts.pop().expect("the publication head has a durable decision");
        let marked = decision.mark_applied_with(receipts);
        pending = self.pending.lock().unwrap();
        if marked.is_err() {
            return Err(TxFailure::CommitUnknown.into());
        }
        if pending.first_key_value().map(|(&head, _)| head) != Some(lsn) {
            return Err(TxFailure::CommitUnknown.into());
        }
        let mut callbacks = Vec::new();
        for (_, outcome) in completed {
            let (_, entry) = pending.pop_first().expect("published entries are at the head");
            match entry.delivery {
                CommitDelivery::Callback(notify) => callbacks.push((notify, outcome)),
                CommitDelivery::Wait(turn) => turn.signal(CommitStatus::Published(outcome)),
            }
        }
        self.wake_head(&pending);
        drop(pending);
        for (notify, outcome) in callbacks {
            notify(Ok(outcome));
        }
        Ok(())
    }

    fn await_rows(&self, rows: RowPublication) -> Result<(TxId, u64, DurableCommit)> {
        let (redo, decision) = rows.ticket.wait().map_err(|_| TxFailure::CommitUnknown)?;
        self.reader.wait_for_redo(rows.id).map_err(|_| TxFailure::CommitUnknown)?;
        Ok((rows.id, rows.part, DurableCommit { decision, redo, metadata: Vec::new(), metadata_records: 0 }))
    }
}

pub struct Engine {
    reader: Arc<Reader>,
    wal: Stream,
    append_lifetime: Arc<RwLock<()>>,
    redo_buffer_budget: AtomicUsize,
    resident_pressure: AtomicUsize,
    resident_bytes: Arc<AtomicUsize>,
    reserve_ids: Mutex<()>,
    checkpoint_generation: AtomicU64,
    deadlines: Arc<DeadlineQueue>,
    // Reservation and queue registration share one order, independent of publication.
    commit_admission: Arc<Mutex<()>>,
    publisher: Arc<CommitPublisher>,
    spills: SyncSender<RedoSpill>,
    deferred: SyncSender<DeferredCommit>,
    deferred_count: Arc<AtomicUsize>,
}

impl Drop for Engine {
    fn drop(&mut self) {
        if self.deferred_count.load(Ordering::Relaxed) != 0 {
            self.fence_unpublished_effects();
        }
        self.publisher.stop();
        self.deadlines.stop();
        self.reader.state.write().unwrap().live.lock_waits.wake_all();
    }
}

enum CheckpointMode {
    InlineRows,
    PhysicalRows,
    IncrementalRecords,
}

struct DurableCommit {
    metadata: Vec<crate::metadata::MetadataRow>,
    metadata_records: usize,
    decision: DurableApply,
    redo: Vec<DurableApply>,
}

impl Engine {
    /// Borrow the read handle shared with this engine's snapshots.
    pub fn reader(&self) -> &Arc<Reader> {
        &self.reader
    }

    /// Reclaim unreferenced outcomes and capture an image at the applied WAL cutoff.
    /// The caller must durably publish the complete image before recycling the WAL prefix.
    pub fn checkpoint(&self) -> Result<Checkpoint> {
        self.checkpoint_with_pending_rows(None)
    }

    /// Retain outcomes newer than the oldest boundary at which an installed
    /// pending row belonged to an active transaction. Include table versions
    /// held by readers. The storage owner serializes this boundary with installs.
    pub fn checkpoint_with_pending_rows(&self, oldest_pending: Option<u64>) -> Result<Checkpoint> {
        self.reclaim_outcomes(oldest_pending)?;
        Ok(self.capture_checkpoint(CheckpointMode::InlineRows, &BTreeMap::new())?.into_checkpoint())
    }

    /// Capture a complete row-free recovery image for storage that publishes
    /// checkpoint bytes alongside immutable tablet roots.
    pub fn checkpoint_with_publications(
        &self,
        installed: &BTreeMap<TabletId, TabletPublication>,
    ) -> Result<Checkpoint> {
        self.reclaim_outcomes(None)?;
        Ok(self.capture_checkpoint(CheckpointMode::PhysicalRows, installed)?.into_checkpoint())
    }

    /// Process one batch using the installed tables' physical transaction pins.
    /// Returns true while this pass has more decisions left to examine.
    pub fn reclaim_outcome_batch(&self) -> Result<bool> {
        let (more, retired, images) = {
            let mut state = self.reader.state.write().unwrap();
            state.running()?;
            // Releasing an old snapshot need not dirty the WAL or trigger a
            // checkpoint. Advance the same bounded row sweep on idle turns.
            let images = state.reclaim_rows(&self.reader.snapshots, 256);
            let (more, retired) = state.transactions.reclaim_batch();
            (more, retired, images)
        };
        drop((retired, images));
        Ok(more)
    }

    /// Includes outstanding deletions even after a failed publication.
    pub fn has_checkpoint_changes(&self) -> bool {
        let state = self.reader.state.read().unwrap();
        // The last reader can release a retired root without writing WAL.
        state.transactions.records.has_changes() || state.live.retirement_floors
            .range((Excluded((state.checkpoint_read_floor, TabletId(u64::MAX))), Unbounded)).next()
            .is_some_and(|&(retired, _)| retired <= state.read_floor(&self.reader.snapshots))
    }

    /// Capture transaction records for a storage owner that persists row images
    /// in tablets. Uncovered rows require WAL retention from `required_wal_lsn`.
    pub fn checkpoint_records(&self, oldest_pending: Option<u64>) -> Result<CheckpointRecords> {
        self.checkpoint_records_with_publications(oldest_pending, &BTreeMap::new())
    }

    /// The storage owner pins the durable roots through checkpoint selection.
    /// A reader may still keep a covered row in memory past physical installation.
    pub fn checkpoint_records_with_publications(&self, oldest_pending: Option<u64>,
        installed: &BTreeMap<TabletId, TabletPublication>) -> Result<CheckpointRecords> {
        self.reclaim_outcomes(oldest_pending)?;
        self.capture_checkpoint_records(installed)
    }

    /// Capture native records after storage has scheduled reclamation separately.
    /// The caller pins the durable roots through checkpoint selection.
    pub fn capture_checkpoint_records(&self, installed: &BTreeMap<TabletId, TabletPublication>) -> Result<CheckpointRecords> {
        let records = self.capture_checkpoint(CheckpointMode::IncrementalRecords, installed)?.into_records();
        if records.required_wal_lsn() < records.replay_lsn()
            && records.required_wal_lsn() < self.wal.recovery_bounds().map_err(Error::Wal)?.retained_lsn
        {
            return Err(Error::CheckpointRowsPending);
        }
        Ok(records)
    }

    /// Explicit checkpoints finish one complete sweep without disturbing the
    /// maintenance cursor. Storage without physical pins supplies its SCN floor.
    pub fn reclaim_outcomes(&self, oldest_pending: Option<u64>) -> Result<()> {
        let (through, closed) = {
            let mut state = self.reader.state.write().unwrap();
            state.running()?;
            state.transactions.prepare_outcome_sweep()
        };
        drop(closed);
        if let Some(through) = through {
            let mut from = TxId(0);
            loop {
                let (next, expired) = {
                    let mut state = self.reader.state.write().unwrap();
                    state.running()?;
                    state.transactions.collect_expired(from, through, oldest_pending)
                };
                drop(expired);
                let Some(next) = next else { break };
                from = next;
            }
        }
        Ok(())
    }

    fn capture_checkpoint(&self, mode: CheckpointMode, installed: &BTreeMap<TabletId, TabletPublication>) -> Result<FrozenCheckpoint> {
        const RECLAIM_VERSIONS_PER_CHECKPOINT: usize = 4_096;

        // Downgrade after marking the dirty-set cutoff. Readers can continue
        // while the checkpoint gathers metadata at that same state boundary.
        let frozen = {
            let mut state = self.reader.state.write().unwrap();
            state.running()?;
            let position = match mode {
                CheckpointMode::IncrementalRecords => {
                    // The pending suffix can be replayed only if none of it
                    // has already changed the state we are about to capture.
                    let prefix = self.wal.applied_boundary().map_err(Error::Wal)?;
                    if prefix.prev_scn < state.live.checkpoint_min_scn {
                        return Err(Error::Wal(wal::Error::ApplyPending));
                    }
                    prefix
                }
                _ => self.wal.applied_tail().map_err(Error::Wal)?,
            };
            let generation = self.checkpoint_generation.try_update(Ordering::Relaxed, Ordering::Relaxed,
                |generation| generation.checked_add(1)).map_err(|_| Error::Exhausted)? + 1;
            // A captured image can be published after a new hold is staged.
            // Only admit holds that every such image can recover.
            let previous_floor = state.checkpoint_read_floor;
            state.checkpoint_read_floor = state.checkpoint_read_floor
                .max(state.read_floor(&self.reader.snapshots));
            let cut = matches!(mode, CheckpointMode::IncrementalRecords).then(|| {
                let State { live, checkpoint_read_floor, transactions, redo, .. } = &mut *state;
                // Retirement may stop requiring a root long after DROP, when
                // a snapshot finally lets the recovery read floor pass it.
                let start = Excluded((previous_floor, TabletId(u64::MAX)));
                for &(version, tablet) in live.retirement_floors.range((start, Unbounded)) {
                    if version > *checkpoint_read_floor { break; }
                    transactions.records.mark_storage(tablet);
                }
                for (id, _) in redo.iter() {
                    transactions.records.mark_storage(id);
                }
                transactions.records.capture(generation)
            });
            let include_rows = matches!(mode, CheckpointMode::InlineRows);
            let state = RwLockWriteGuard::downgrade(state);
            FrozenCheckpoint::capture(Arc::clone(&self.reader.owner), generation, position, &state, include_rows, cut, installed)?
        };
        let reclaimed = {
            let mut state = self.reader.state.write().unwrap();
            state.running()?;
            state.reclaim_rows(&self.reader.snapshots, RECLAIM_VERSIONS_PER_CHECKPOINT)
        };
        drop(reclaimed);
        Ok(frozen)
    }

    pub fn acknowledge_checkpoint_records(&self, records: &CheckpointRecords) -> Result<()> {
        self.select_checkpoint(records.checkpoint(), Some(records))
    }

    /// Record the image durably selected by the storage owner. Capture,
    /// durable selection, acknowledgment and tablet deletion must be serialized
    /// by that owner.
    pub fn acknowledge_checkpoint(&self, checkpoint: &Checkpoint) -> Result<()> {
        self.select_checkpoint(checkpoint, None)
    }

    fn select_checkpoint(&self, checkpoint: &Checkpoint, records: Option<&CheckpointRecords>) -> Result<()> {
        self.reader.check_owner(&checkpoint.owner)?;
        let mut state = self.reader.state.write().unwrap();
        state.running()?;
        if checkpoint.generation < state.live.selected_checkpoint_generation {
            return Err(Error::InvalidCheckpoint);
        }
        if let Some(records) = records {
            state.transactions.records.acknowledge(records)?;
            let State { redo, rows, retired_tablets, checkpoint_read_floor, .. } = &mut *state;
            // An empty tablet has either evicted its rows under a durable
            // physical dependency or reclaimed its last invisible write.
            let roots = records.required_publications();
            redo.acknowledge(|tablet| {
                if !rows.contains_tablet(tablet)
                    || retired_tablets.get(&tablet).is_some_and(|&v| v <= *checkpoint_read_floor)
                {
                    return None;
                }
                Some(roots.binary_search_by_key(&tablet, |root| root.tablet)
                    .map_or((0, 0), |i| (roots[i].through, roots[i].replay_lsn)))
            });
        }
        state.live.selected_checkpoint_generation = checkpoint.generation;
        state.live.selected_read_floor = checkpoint.read_floor;
        if let Some(records) = records.filter(|_| state.pages.enabled()) {
            self.reader.install_pages(&mut state, records)?;
            return Ok(());
        }
        let selected = &mut state.live.selected_checkpoint_tablets;
        if let Some(delta) = records.filter(|r| r.is_delta()) {
            for &page in &delta.coverage_pages {
                selected.extract_if(crate::checkpoint::page_range(page), |_,_| true).for_each(drop);
            }
        } else {
            selected.clear();
        }
        selected.extend(checkpoint.required_publications().iter().map(|&root| (root.tablet,root)));
        Ok(())
    }

    /// A bounded pass over retirements covered by the selected checkpoint.
    /// Rebuilt from the durable retirement records on every restart.
    pub fn retirement_batch(
        &self, after: Option<(u64, TabletId)>, limit: usize,
    ) -> Result<Vec<(u64, TabletId)>> {
        let state = self.reader.state.read().unwrap();
        state.running()?;
        Ok(state.live.retirement_floors.range((after.map_or(Unbounded, Excluded), Unbounded))
            .take_while(|(version, _)| *version <= state.live.selected_read_floor)
            .take(limit).copied().collect())
    }

    /// Close the WAL interval through a storage cutoff. Later commits get
    /// higher versions even when an earlier record is still being applied.
    pub fn seal_freeze_boundary(&self, minimum: u64) -> Result<()> {
        {
            self.reader.state.read().unwrap().running()?;
        }
        if self.wal.progress().map_err(Error::Wal)?.end_scn < minimum {
            let record = self.encode_log(TxId(0), 0, Event::FreezeBoundary)?;
            let ticket = self.enqueue(record, minimum, |error| self.handle_append_error(error))?;
            let apply = self.check_append(ticket.wait())?;
            self.check_append(apply.mark_applied())?;
        }
        Ok(())
    }

    /// Publish the oldest configured historical read before allowing reclamation
    /// to discard older versions. Live and durable snapshot holds still apply.
    pub fn advance_history_floor(&self, floor: u64) -> Result<()> {
        {
            let state = self.reader.state.read().unwrap();
            state.running()?;
            if state.retained_history_floor.ok_or(Error::InvalidVersion)? >= floor {
                return Ok(());
            }
        }
        let record = self.encode_log(TxId(0), 0, Event::HistoryFloor(floor))?;
        let ticket = self.enqueue(record, floor, |error| self.handle_append_error(error))?;
        let apply = self.check_append(ticket.wait())?;
        {
            let mut state = self.reader.state.write().unwrap();
            state.running()?;
            state.include_wal_change(apply.position().scn);
            state.retained_history_floor = Some(state.retained_history_floor.unwrap_or(0).max(floor));
        }
        self.check_append(apply.mark_applied())?;
        Ok(())
    }

    /// Committed topology, excluding retired roots still pinned by readers.
    pub fn live_tablets(&self) -> Result<BTreeSet<TabletId>> {
        let state = self.reader.state.read().unwrap();
        state.running()?;
        let mut live = state.live_tablets.clone();
        state.pages.collect_live(&mut live)?;
        live.retain(|id| !state.retired_tablets.contains_key(id));
        Ok(live)
    }

    /// Enumerate Tablets with transaction-owned row history after the WAL has
    /// applied through the requested cutoff. Export each Tablet with its own
    /// durable physical lower bound.
    pub fn tablets_for_freeze(&self, minimum: u64) -> Result<Vec<TabletId>> {
        let state = self.reader.state.read().unwrap();
        state.running()?;
        if minimum != 0 && self.wal.applied_tail().map_err(Error::Wal)?.prev_scn < minimum {
            return Err(Error::Wal(wal::Error::ApplyPending));
        }
        Ok(state.rows.tablets().filter(|tablet| {
            !state.tablet_retired_at(*tablet, state.latest_version)
        }).collect())
    }

    /// Native checkpoint publication also owns rows of retired tablets while an
    /// earlier catalog or data snapshot can still open them.
    pub fn tablets_for_publication(&self) -> Result<Vec<TabletId>> {
        let state = self.reader.state.read().unwrap();
        state.running()?;
        let floor = state.read_floor(&self.reader.snapshots);
        Ok(state.rows.tablets().filter(|tablet| !state.tablet_retired_at(*tablet, floor)).collect())
    }

    /// Only outstanding redo can advance a tablet proof without eviction.
    pub fn tablets_requiring_coverage(&self) -> Result<Vec<TabletId>> {
        let state = self.reader.state.read().unwrap();
        state.running()?;
        Ok(state.redo.after_tablet(None).collect())
    }

    /// A bounded pass over durable writes. An idle WAL can still have
    /// unfinished flush work after the previous checkpoint.
    pub fn flush_candidates(
        &self, after: Option<TabletId>, end: Option<TabletId>, limit: usize,
    ) -> Result<(Vec<TabletId>, Option<TabletId>)> {
        let state = self.reader.state.read().unwrap();
        state.running()?;
        let floor = state.read_floor(&self.reader.snapshots);
        // New higher IDs must not keep this pass alive indefinitely.
        let end = end.or_else(|| state.redo.last_tablet());
        let ids = state.redo.after_tablet(after)
            .take_while(|&id| Some(id) <= end)
            .filter(|&id| state.rows.contains_tablet(id) && !state.tablet_retired_at(id, floor))
            .take(limit).collect();
        Ok((ids, end))
    }

    /// Estimate the resident bytes that a physical Tablet can publish, capped
    /// at the caller's remaining freeze budget. The storage owner supplies the
    /// installed cutoff. Private redo and already published versions do not count.
    pub fn unpublished_tablet_bytes(
        &self,
        tablet: TabletId,
        published_through: u64,
        limit: usize,
    ) -> usize {
        self.measure_unpublished_bytes(tablet, published_through, limit, false).0
    }

    pub(crate) fn measure_unpublished_bytes(
        &self, tablet: TabletId, published_through: u64, limit: usize, sample: bool,
    ) -> (usize, bool) {
        let state = self.reader.state.read().unwrap();
        if limit == 0 || state.live.fenced
            || state.tablet_retired_at(tablet, state.latest_version)
        {
            return (0, false);
        }
        state.rows.unpublished_tablet_bytes(tablet, published_through, limit, sample, &state.transactions)
    }

    /// Freeze the committed versions of one tablet in (lower_exclusive, latest_version].
    ///
    /// Fails if any selected deletion lacks a lossless storage rowkey. This
    /// export neither publishes storage data nor grants WAL retention authority.
    pub fn freeze_tablet(&self, tablet: TabletId, lower_exclusive: u64) -> Result<FrozenTablet> {
        self.freeze_tablet_at_applied_cutoff(tablet, lower_exclusive, false, false)
    }

    /// Pin committed history at the applied WAL cutoff for a streaming flush.
    pub fn freeze_committed_tablet(
        &self,
        tablet: TabletId,
        lower_exclusive: u64,
    ) -> Result<CommittedTablet> {
        let state = self.reader.state.read().unwrap();
        state.running()?;
        let position = self.applied_wal_boundary(lower_exclusive)?;
        self.committed_tablet_at_boundary(&state, tablet, lower_exclusive, state.latest_version, position)
    }

    fn committed_tablet_at_boundary(&self, state: &State, tablet: TabletId, lower_exclusive: u64, upper: u64, position: wal::BaseInfo) -> Result<CommittedTablet> {
        if lower_exclusive > position.prev_scn {
            return Err(Error::InvalidVersion);
        }
        let latest_version = upper.min(position.prev_scn);
        let export = if state.can_export_tablet(tablet, lower_exclusive, latest_version, false)? {
            state.rows.committed_export(tablet)
        } else {
            None
        };
        let mut frozen = CommittedTablet::new(
            Arc::clone(&self.reader.owner), tablet, position, lower_exclusive, latest_version, export,
        );
        frozen.boundary.omitted_retired_history = state.tablet_retired_at(tablet, latest_version);
        frozen.boundary.complete_prefix = state.latest_version <= position.prev_scn
            && !state.transactions.active_entries().any(|(_, entry)| entry.checkpoint_sequence() != 0);
        Ok(frozen)
    }

    /// Later applications can only publish decisions beyond this prefix.
    pub fn decision_boundary(&self) -> Result<DecisionBoundary> {
        self.reader.state.read().unwrap().running()?;
        Ok(DecisionBoundary(self.wal.applied_boundary().map_err(Error::Wal)?.prev_scn))
    }

    /// Read one applied WAL boundary for a future storage effect.
    pub fn applied_wal_position(&self, minimum: u64) -> Result<wal::BaseInfo> {
        self.reader.state.read().unwrap().running()?;
        self.applied_wal_boundary(minimum)
    }

    /// Wait for pending WAL applications when the applied prefix is too old.
    pub fn wait_for_applied_wal_position(&self, minimum: u64, deadline: Instant) -> Result<wal::BaseInfo> {
        loop {
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return Err(TxFailure::TimedOut.into());
            }
            match self.applied_wal_position(minimum) {
                Err(Error::Wal(wal::Error::ApplyPending)) => {
                    std::thread::sleep(remaining.min(Duration::from_millis(1)));
                }
                result => return result,
            }
        }
    }

    fn applied_wal_boundary(&self, minimum: u64) -> Result<wal::BaseInfo> {
        match self.wal.applied_tail() {
            Err(wal::Error::ApplyPending) => self.wal.applied_boundary().and_then(|position| {
                if position.prev_scn < minimum {
                    Err(wal::Error::ApplyPending)
                } else {
                    Ok(position)
                }
            }),
            result => result,
        }.map_err(Error::Wal)
    }

    /// Capture one applied prefix and a shared writer cut for a bounded
    /// group. No row chains are walked and no I/O is performed under State.
    /// A tablet with later confirmed redo remains active for a later turn.
    pub fn freeze_memtables(
        &self, inputs: &[(TabletId, u64)],
    ) -> Result<Vec<Option<crate::FrozenMemtable>>> {
        let mut state = self.reader.state.write().unwrap();
        state.running()?;
        // Sustained writes could otherwise make every sampling attempt miss
        // the gap between reservations. Drain only the currently busy tablets,
        // then take a fresh WAL and visibility cut for the whole group.
        let drains = state.rows.drain_writers(inputs);
        if !drains.is_empty() {
            drop(state);
            let deadline = Instant::now() + Duration::from_millis(5);
            for drain in &drains { drain.wait_until(deadline); }
            state = self.reader.state.write().unwrap();
            state.running()?;
        }
        let position = self.applied_wal_boundary(0)?;
        let writers = Arc::new(crate::mvcc::FrozenWriters::capture(
            &state.transactions, position.prev_scn, state.latest_version,
        ));
        inputs.iter().map(|&(tablet, lower)| {
            if lower > position.prev_scn || !state.redo.covered_by(tablet, position.prev_scn) {
                return Ok(None);
            }
            // Keep the retirement proof for the whole generation separate
            // from the committed versions allowed in this publication.
            let decided_through = state.retired_tablets.get(&tablet)
                .map_or(state.latest_version, |retired| retired - 1);
            let upper = decided_through.min(position.prev_scn);
            let eligible = state.can_export_tablet(tablet, lower, upper, !writers.is_empty())?;
            // A transaction with only private redo is absent from FrozenWriters.
            // Its rows must survive publication until a later confirmed cut.
            let decided = !state.transactions.active_entries().any(|(_, entry)| {
                entry.workspace.get().is_some_and(|workspace|
                    workspace.writer.lock().unwrap().tablets.contains_key(&tablet))
            });
            let mut export = match state.rows.freeze(tablet, decided.then_some(decided_through)) {
                Ok(cursor) => cursor.filter(|_| eligible),
                Err(Error::Wal(wal::Error::ApplyPending)) => return Ok(None),
                Err(e) => return Err(e),
            };
            let pending = export.as_mut().filter(|_| !writers.is_empty()).map(|cursor|
                cursor.include_pending(Arc::clone(&writers), state.published_writes(tablet)));
            Ok(Some(crate::FrozenMemtable {
                boundary: crate::TabletFreezeBoundary {
                    owner: Arc::clone(&self.reader.owner), tablet, position, lower_exclusive: lower,
                    omitted_retired_history: false, complete_prefix: true, pending,
                },
                rows: crate::FrozenRows::new(export, lower, upper),
            }))
        }).collect()
    }

    pub fn freeze_for_publication(
        &self, tablet: TabletId, lower: u64,
    ) -> Result<(crate::TabletFreezeBoundary, crate::FrozenRows)> {
        let frozen = self.freeze_memtables(&[(tablet, lower)])?.pop().flatten()
            .ok_or(Error::Wal(wal::Error::ApplyPending))?;
        Ok((frozen.boundary, frozen.rows))
    }

    /// Capture the committed interval and all currently active writes with redo
    /// at the applied boundary. Pending writes have stable identities across
    /// captures. Their contribution to the committed row count is deferred.
    pub fn freeze_tablet_with_pending(&self, tablet: TabletId, lower_exclusive: u64) -> Result<FrozenTablet> {
        self.freeze_tablet_at_applied_cutoff(tablet, lower_exclusive, true, false)
    }

    pub(crate) fn freeze_tablet_at_applied_cutoff(
        &self,
        tablet: TabletId,
        lower_exclusive: u64,
        include_pending: bool,
        sparse_history: bool,
    ) -> Result<FrozenTablet> {
        if !include_pending {
            return self.freeze_committed_tablet(tablet, lower_exclusive)?.collect(sparse_history);
        }
        let state = self.reader.state.read().unwrap();
        state.running()?;
        let position = self.wal.applied_tail().map_err(Error::Wal)?;
        let latest_version = state.latest_version.min(position.prev_scn);
        if lower_exclusive > position.prev_scn {
            return Err(Error::InvalidVersion);
        }
        let rows = state.freeze_tablet_rows(tablet, lower_exclusive, latest_version, true, sparse_history)?;
        let mut frozen = FrozenTablet::new(
            Arc::clone(&self.reader.owner),
            tablet,
            position,
            lower_exclusive,
            latest_version,
            rows,
        );
        frozen.boundary.omitted_retired_history = state.tablet_retired_at(tablet, latest_version);
        // This legacy export may omit sparse pending writes without their base.
        frozen.boundary.complete_prefix = !state.transactions.active_entries().any(|(_, entry)| entry.checkpoint_sequence() != 0);
        Ok(frozen)
    }

    /// Use the storage owner's background writeback watermark for foreground
    /// pacing. Standalone transaction runtimes have no background flusher.
    pub fn set_resident_pressure(&self, bytes: NonZeroUsize) {
        self.resident_pressure.store(bytes.get(), Ordering::Relaxed);
    }

    fn pace_write(&self, tablet: TabletId) -> Result<()> {
        const STOP_MULTIPLE: usize = 8;
        let watermark = self.resident_pressure.load(Ordering::Relaxed);
        let pressure = || {
            let bytes = self.resident_bytes.load(Ordering::Relaxed);
            if bytes < watermark || self.reader.state.read().unwrap().rows.tablets.frozen_count(tablet) < 2 {
                return 0;
            }
            bytes / watermark
        };
        let multiple = pressure();
        if multiple == 0 { return Ok(()); }
        // No transaction, row or publisher latch is held here. A snapshot
        // owned by this very client may prevent reclamation. Bound the wait
        // and reject before reserving a key rather than waiting indefinitely.
        thread::sleep(Duration::from_micros(1 << (6 + multiple.min(STOP_MULTIPLE) / 2)));
        if multiple >= STOP_MULTIPLE && pressure() >= STOP_MULTIPLE {
            return Err(Error::Exhausted);
        }
        Ok(())
    }

    /// Bound private redo within the instance's existing memory budget.
    pub fn set_memory_budget(&self, bytes: usize) {
        self.redo_buffer_budget.store((bytes / 256).min(MAX_REDO_BUFFER_BUDGET), Ordering::Relaxed);
    }

    pub(crate) fn start(wal: Stream, reader: Arc<Reader>) -> Result<Self> {
        let (deferred, receiver) = mpsc::sync_channel(1024);
        let (spills, spill_rx) = mpsc::sync_channel(128);
        let deadlines = Arc::new(DeadlineQueue::default());
        let resident_bytes = reader.state.read().unwrap().rows.retained_bytes.clone();
        let engine = Self {
            resident_bytes,
            publisher: Arc::new(CommitPublisher {
                reader: reader.clone(),
                deadlines: Arc::clone(&deadlines),
                pending: Mutex::new(PendingCommits::new()),
                ready: Condvar::new(),
                stopped: AtomicBool::new(false),
                failed_callbacks: Mutex::new(Vec::new()),
            }),
            reader,
            wal,
            append_lifetime: Arc::default(),
            redo_buffer_budget: AtomicUsize::new(MAX_REDO_BUFFER_BUDGET),
            resident_pressure: AtomicUsize::new(usize::MAX),
            reserve_ids: Mutex::new(()),
            checkpoint_generation: AtomicU64::new(0),
            deadlines,
            commit_admission: Arc::default(),
            spills,
            deferred,
            deferred_count: Arc::default(),
        };
        if let Err(error) = engine.finish_replay() {
            engine.reader.fence();
            return Err(error);
        }
        let publisher = Arc::clone(&engine.publisher);
        std::thread::Builder::new()
            .name("txn-publisher".into())
            .spawn(move || publisher.run())
            .map_err(|_| Error::Exhausted)?;
        let publisher = Arc::clone(&engine.publisher);
        std::thread::Builder::new()
            .name("txn-redo".into())
            .spawn(move || publisher.apply_spills(spill_rx))
            .map_err(|_| Error::Exhausted)?;
        let publisher = Arc::clone(&engine.publisher);
        let admission = Arc::clone(&engine.commit_admission);
        let lifetime = Arc::clone(&engine.append_lifetime);
        let wal = engine.wal.clone();
        std::thread::Builder::new()
            .name("txn-intake".into())
            .spawn(move || publisher.reserve_deferred(&wal, receiver, &admission, &lifetime))
            .map_err(|_| Error::Exhausted)?;
        Ok(engine)
    }

    /// Fix the repeatable-read version on the first read or data write.
    pub fn begin(&self, isolation: Isolation, read_only: bool) -> Result<Transaction> {
        self.begin_with_access(isolation, read_only, None, 0, true)
    }

    /// Admit a timed transaction and associate its activity with the caller's client ID.
    pub fn begin_for_client_until(
        self: &Arc<Self>,
        isolation: Isolation,
        read_only: bool,
        deadline: Instant,
        client_id: u32,
        explicit: bool,
    ) -> Result<Transaction> {
        self.deadlines.start(Arc::downgrade(self))?;
        self.begin_with_access(isolation, read_only, Some(deadline), client_id, explicit)
    }

    fn begin_with_access(
        &self,
        isolation: Isolation,
        read_only: bool,
        deadline: Option<Instant>,
        client_id: u32,
        explicit: bool,
    ) -> Result<Transaction> {
        loop {
            let state = self.reader.state.read().unwrap();
            state.accepting()?;
            self.wal.check_local_append_enabled().map_err(Error::Wal)?;
            if let Some(id) = Self::take_reserved_id(&state) {
                let id = TxId(id.get());
                let entry = TxEntry {
                    workspace: OnceLock::from(Box::new(TransactionWorkspace {
                        client_id, explicit, read_only, deadline,
                        serial: (isolation == Isolation::Serializable)
                            .then(|| serializable::Tracking::new(id, &state.live.serializable)),
                        ..TransactionWorkspace::default()
                    })),
                    ..TxEntry::new(id)
                };
                // Reuse an already published read frontier if it is still current
                // at the first statement. BEGIN must neither pin nor fix an RC view.
                let reading = if isolation == Isolation::ReadCommitted {
                    SNAPSHOT_SHARD.with(|shard| state.live.current_read_pins[*shard].get()).map(|pin| {
                        (Arc::downgrade(pin), Arc::new(SnapshotAccess {
                            reader: Arc::clone(&self.reader),
                            transaction: Some(SnapshotTransaction {
                                serial: None,
                                visibility: Arc::clone(&entry.visibility),
                                read: Arc::clone(&entry.workspace().read),
                            }),
                        }))
                    })
                } else {
                    None
                };
                let tx = self.handle(id, isolation, read_only, deadline, TransactionOperation::Unmodified(reading),
                    Arc::clone(&entry.visibility));
                state.transactions.admit(entry);
                state.live.undecided.fetch_add(1, Ordering::Relaxed);
                drop(state);
                if let Some(deadline) = deadline {
                    self.deadlines.insert(deadline, &tx);
                }
                return Ok(tx);
            }
            drop(state);
            self.reserve_ids()?;
        }
    }

    fn take_reserved_id(state: &State) -> Option<NonZeroU64> {
        let previous = state.live.last_id.try_update(Ordering::Relaxed, Ordering::Relaxed, |last| {
            (last < state.transactions.admission_limit()).then(|| last + 1)
        }).ok()?;
        NonZeroU64::new(previous + 1)
    }

    /// Consume a durably reserved ID without opening a transaction. Catalog
    /// objects can share the allocation range with transaction-derived IDs.
    pub fn allocate_object_id(&self) -> Result<NonZeroU64> {
        loop {
            let state = self.reader.state.read().unwrap();
            state.accepting()?;
            self.wal.check_local_append_enabled().map_err(Error::Wal)?;
            if let Some(id) = Self::take_reserved_id(&state) {
                return Ok(id);
            }
            drop(state);
            self.reserve_ids()?;
        }
    }

    /// Stop new admission. Previously admitted transactions can finish.
    pub fn close_admission(&self) -> Result<()> {
        let mut state = self.reader.state.write().unwrap();
        state.running()?;
        state.live.admission_closed = true;
        Ok(())
    }

    /// After closing admission, wait for both the transaction decisions and
    /// the application of their WAL records before fencing the shared stream.
    pub fn transactions_drained(&self) -> Result<bool> {
        let state = self.reader.state.read().unwrap();
        state.running()?;
        if !state.live.admission_closed || state.live.undecided.load(Ordering::Relaxed) != 0
            || state.live.statement_readers.iter().any(|s| !s.lock().unwrap().is_empty()) {
            return Ok(false);
        }
        drop(state);
        // An admission can be persisting an ID reservation without an ID yet.
        let Ok(_reservation) = self.reserve_ids.try_lock() else {
            return Ok(false);
        };
        let progress = self.wal.apply_progress().map_err(Error::Wal)?;
        Ok(!progress.has_pending)
    }

    /// Revoke retained handles after the instance has drained WAL writes and application.
    pub fn retire(&self) {
        // Commit submission takes the publication queue before the append lease.
        let mut pending = self.publisher.pending.lock().unwrap();
        let _enqueues = self.append_lifetime.write().unwrap();
        self.publisher.fence_pending(&mut pending);
    }

    fn reserve_ids(&self) -> Result<()> {
        // The durable high-water mark survives restart. Only one page of its
        // process-local admission slots is allocated at a time.
        const ADMISSION_PAGE: u64 = 1024;
        const DURABLE_ID_BLOCK: u64 = 64 * ADMISSION_PAGE;
        let _reserving = self.reserve_ids.lock().unwrap();
        let (last, reserved) = {
            let state = self.reader.state.read().unwrap();
            state.accepting()?;
            let last = state.live.last_id.load(Ordering::Relaxed);
            if last < state.transactions.admission_limit() { return Ok(()); }
            (last, state.reserved_until)
        };
        let through = if last == reserved { reserved.saturating_add(DURABLE_ID_BLOCK) } else { reserved };
        if through <= last { return Err(Error::Exhausted); }
        let admissions = directory::Admissions::new(last, through.min(last.saturating_add(ADMISSION_PAGE)));
        let apply = if through > reserved {
            Some(self.append(self.encode_log(TxId(0), 0, Event::ReserveIds(through))?)?)
        } else { None };
        let mut state = self.reader.state.write().unwrap();
        state.running()?;
        let retired = state.transactions.reserve_admissions(admissions);
        if let Some(receipt) = &apply { state.include_wal_change(receipt.position().scn); }
        state.reserved_until = through;
        drop(state);
        if let Some(apply) = apply { self.check_append(apply.mark_applied())?; }
        drop(_reserving);
        drop(retired);
        Ok(())
    }

    fn handle(
        &self,
        id: TxId,
        isolation: Isolation,
        read_only: bool,
        deadline: Option<Instant>,
        initial: TransactionOperation,
        visibility: Arc<TxVisibility>,
    ) -> Transaction {
        visibility.handle_live.store(true, Ordering::Release);
        Transaction {
            owner: Arc::clone(&self.reader.owner),
            id,
            isolation,
            read_only,
            read_only_scope: AtomicU64::new(u64::MAX),
            writer_id: AtomicU64::new(id.0),
            deadline,
            statement_deadline: None,
            lock_timeout: None,
            cancelled: None,
            operation: Arc::new(OperationHandle { state: Mutex::new(initial), visibility }),
        }
    }

    /// Open the committed view selected by a durable hold.
    ///
    /// The returned handle keeps its own reservation until dropped. Later
    /// releases of the durable hold only stop new opens.
    pub fn open_held_snapshot(&self, id: SnapshotId) -> Result<Option<Snapshot>> {
        let state = self.reader.state.read().unwrap();
        state.accepting()?;
        self.wal.check_local_append_enabled().map_err(Error::Wal)?;
        Ok(state.held_snapshots.get(&id).map(|&version| {
            self.reader.make_snapshot(&state, ReadView { version, transaction: None }, None)
        }))
    }

    /// Tightening access to read-only preserves the current snapshot and
    /// existing writes. Changing isolation or relaxing access requires a
    /// pristine transaction.
    /// Keep the client handle and activity metadata in sync under the operation lock.
    pub fn try_set_mode(&self, tx: &mut Transaction, isolation: Isolation, read_only: bool) -> Result<bool> {
        self.reader.check_owner(&tx.owner)?;
        let operation = self.lock_active_operation(tx)?;
        let mut state = self.reader.state.write().unwrap();
        state.running()?;
        let entry = &state.transactions[&tx.id];
        if entry.outcome() != Outcome::Active {
            return Err(Error::Finished);
        }
        let read = entry.read_state();
        let tightening = isolation == tx.isolation && read_only && !tx.is_read_only();
        if tightening {
            if let Some(boundary) = read.savepoints.as_ref().and_then(|points| {
                points.boundaries.iter().rev().find_map(|(&id, entry)| entry.name.as_ref().map(|_| id))
            }) {
                tx.read_only_scope.store(boundary, Ordering::Relaxed);
                return Ok(true);
            }
        }
        if !tightening && (entry.part != 0 || entry.current_sequence() != 0
            || read.reservation.is_some() || read.savepoints.is_some()
            || entry.workspace().effects.is_some()
            || state.live.locks_by_transaction.contains_key(&tx.id)
            || state.live.schema_locks.contains_key(&tx.id)
            || state.live.transient_object_locks.contains_key(&tx.id)
            || state.live.tablet_write_reservations.values().any(|reservation| reservation.owner == tx.id))
        {
            return Ok(false);
        }
        drop(read);
        let serial = state.live.serializable.clone();
        let workspace = state.transactions.get_mut(&tx.id).ok_or(Error::Finished)?.workspace_mut();
        workspace.read_only = read_only;
        if isolation != tx.isolation {
            workspace.serial = (isolation == Isolation::Serializable)
                .then(|| serializable::Tracking::new(tx.id, &serial));
        }
        drop(operation);
        tx.isolation = isolation;
        tx.read_only = read_only;
        Ok(true)
    }

    pub fn snapshot(&self, transaction: Option<&Transaction>) -> Result<Snapshot> {
        if let Some(tx) = transaction {
            self.reader.check_owner(&tx.owner)?;
            let mut operation = tx.operation.state.lock().unwrap();
            match &*operation {
                TransactionOperation::Idle | TransactionOperation::Unmodified(_) => {
                    self.check_deadline_locked(tx).inspect_err(|_| operation.release_read())?;
                }
                TransactionOperation::InstallingEffects => return Err(Error::EffectsPending),
                TransactionOperation::Committing => return Err(Error::Finished),
                TransactionOperation::RollbackRequired => return Err(TxFailure::RollbackRequired.into()),
                TransactionOperation::Parallel(_) => return Err(Error::InvalidStatement),
            }
            if let TransactionOperation::Unmodified(Some((reservation, access))) = &*operation {
                if access.transaction.as_ref().unwrap().visibility.outcome() != Outcome::Active {
                    return Err(Error::Finished);
                }
                if self.reader.fenced.load(Ordering::Acquire) { return Err(Error::Fenced); }
                if let Some(pin) = reservation.upgrade().filter(|pin| pin.current.load(Ordering::Acquire)) {
                    return Ok(Snapshot {
                        handles: SnapshotHandles::Shared(Arc::clone(access)),
                        view: ReadView { version: pin.version, transaction: Some(OwnWrites {
                            tx: tx.id, sequence: 0, view_clock: 0,
                        }) },
                        statement: None, branch: None, private_catalog: false, _reservation: pin,
                    });
                }
            }
            let state = self.reader.state.read().unwrap();
            state.running()?;
            self.pin_transaction_snapshot(&state, tx)?;
            let mut snapshot = self.snapshot_locked(&state, transaction)?;
            if matches!(*operation, TransactionOperation::Unmodified(_))
                && tx.isolation == Isolation::ReadCommitted &&
               snapshot.view.transaction.is_some_and(|own| own.sequence == 0 && own.view_clock == 0) {
                // The cache holds no history while the transaction is idle. Mutating
                // operations clear it before they can change the transaction view.
                let access = match snapshot.handles {
                    SnapshotHandles::Owned(access) => Arc::new(access),
                    SnapshotHandles::Shared(access) => access,
                };
                snapshot.handles = SnapshotHandles::Shared(Arc::clone(&access));
                *operation = TransactionOperation::Unmodified(Some((Arc::downgrade(&snapshot._reservation), access)));
            }
            Ok(snapshot)
        } else {
            let state = self.reader.state.read().unwrap();
            state.running()?;
            self.snapshot_locked(&state, None)
        }
    }

    /// Include the durable applied WAL interval after the last commit.
    ///
    /// This gives a stable upper bound for timestamp-based reads in that gap.
    /// An unresolved commit keeps the WAL frontier behind its version.
    pub fn snapshot_at_applied_wal(&self) -> Result<Snapshot> {
        let state = self.reader.state.read().unwrap();
        state.running()?;
        let applied = self.wal.apply_progress().map_err(Error::Wal)?.end_scn;
        let version = state.latest_version.max(applied);
        Ok(self.reader.make_snapshot(&state, ReadView { version, transaction: None }, None))
    }

    /// A storage rewrite may resolve decisions through this applied cutoff.
    pub fn pending_row_resolution_scn(&self) -> Result<u64> {
        self.reader.state.read().unwrap().running()?;
        Ok(self.wal.applied_tail().map_err(Error::Wal)?.prev_scn)
    }

    fn pin_transaction_snapshot(&self, state: &State, tx: &Transaction) -> Result<()> {
        if tx.isolation != Isolation::ReadCommitted {
            let entry = &state.transactions[&tx.id];
            if entry.outcome() != Outcome::Active {
                return Err(Error::Finished);
            }
            entry.read_state().reservation.get_or_insert_with(|| {
                if let Some(serial) = &entry.workspace().serial {
                    serial.pin();
                }
                self.reader.current_pin(state)
            });
        }
        Ok(())
    }

    /// Internal catalog lookups see the latest publication and the caller's
    /// complete commands. Explicit catalog scans keep the SQL snapshot.
    pub fn invalidate_on_commit(&self, tx: &Transaction, slots: &[u16]) -> Result<()> {
        self.reader.check_owner(&tx.owner)?;
        let mut state = self.reader.state.write().unwrap();
        let entry = state.transactions.get_mut(&tx.id).ok_or(Error::Finished)?;
        if entry.outcome() != Outcome::Active {
            return Err(Error::Finished);
        }
        entry.workspace_mut().invalidations.extend(slots);
        Ok(())
    }

    pub fn catalog_snapshot(&self, tx:&Transaction) -> Result<Snapshot> {
        self.reader.check_owner(&tx.owner)?;
        let state=self.reader.state.read().unwrap();
        let entry=state.transactions.get(&tx.id).ok_or(Error::Finished)?;
        if entry.outcome()!=Outcome::Active {return Err(Error::Finished);}
        let view=ReadView{version:state.latest_version,transaction:Some(OwnWrites{
            tx:tx.id,sequence:entry.current_sequence(),view_clock:entry.read_state().view_clock(),
        })};
        Ok(self.reader.make_snapshot(&state,view,Some(entry)))
    }

    fn snapshot_locked(
        &self,
        state: &State,
        transaction: Option<&Transaction>,
    ) -> Result<Snapshot> {
        let mut view = ReadView {
            version: state.latest_version,
            transaction: None,
        };
        let entry = transaction.map(|tx| &state.transactions[&tx.id]);
        let mut pinned = None;
        if let Some((tx, entry)) = transaction.zip(entry) {
            if entry.outcome() != Outcome::Active {
                return Err(Error::Finished);
            }
            let read = entry.read_state();
            if tx.isolation != Isolation::ReadCommitted {
                let pin = read.reservation.as_ref().ok_or(Error::InvalidSnapshot)?;
                view.version = pin.version;
                pinned = Some(Arc::clone(pin));
            }
            view.transaction = Some(OwnWrites {
                tx: tx.id,
                sequence: entry.current_sequence(),
                view_clock: read.view_clock(),
            });
        }
        let pin = pinned.unwrap_or_else(|| self.reader.current_pin(state));
        Ok(self.reader.pinned_snapshot(view, entry, pin))
    }

    fn validate_statement(&self, state: &State, tx: TxId, statement: &Statement) -> Result<()> {
        self.reader.check_owner(&statement.boundary.owner)?;
        if statement.boundary.tx != tx
            || !state.transactions[&tx]
                .read_state().savepoints
                .as_deref()
                .is_some_and(|points| points.boundaries.contains_key(&statement.boundary.index))
        {
            return Err(Error::InvalidStatement);
        }
        self.reader.validate_snapshot(state, &statement.snapshot)
    }

    /// Reserve a schema resource until the transaction is decided.
    ///
    /// Shared holders may coexist on a resource. The locks are transient and
    /// contention returns immediately.
    pub fn try_lock_schema(
        &self,
        tx: &Transaction,
        resource: SchemaResource,
        mode: SchemaLockMode,
    ) -> Result<()> {
        self.wait_for_schema_lock(tx, resource, mode, std::time::Duration::ZERO)
    }

    fn acquire_schema_lock(
        state: &mut State,
        tx: TxId,
        resource: SchemaResource,
        mode: SchemaLockMode,
    ) -> Result<()> {
        if state.live.schema_locks.iter().any(|(&owner, locks)| {
            owner != tx
                && locks.get(&resource).is_some_and(|&held| {
                    mode == SchemaLockMode::Exclusive || held == SchemaLockMode::Exclusive
                })
        }) {
            return Err(TxFailure::Conflict.into());
        }
        let held = state
            .live.schema_locks
            .entry(tx)
            .or_default()
            .entry(resource)
            .or_insert(mode);
        if mode == SchemaLockMode::Exclusive {
            *held = mode;
        }
        Ok(())
    }

    // Recheck a rejected batch and observe a live blocker, if one still exists.
    //
    // Callers start a fresh write attempt after a release. Rollback can release
    // some of the holder's locks. A newer committed version still invalidates
    // an earlier statement snapshot. Neither case grants the caller a lock.
    // Keep the watch while waiting and drop it before trying another batch.
    // A transaction waits on at most one row holder. A request that closes
    // a cycle aborts its own transaction before returning Deadlock.
    pub(crate) fn watch_write_blocker(
        &self,
        tx: &Transaction,
        tablet: TabletId,
        keys: &[&[u8]],
    ) -> Result<Option<LockRelease>> {
        self.watch_row_blocker(tx, |state| {
            state.running()?;
            if state.transactions[&tx.id].outcome() != Outcome::Active {
                return Err(Error::Finished);
            }
            Ok(state.write_blocker(tx.id, tablet, keys))
        })
    }

    /// Recheck a statement write after a conflict. If the holder has finished,
    /// validate the original snapshot before the caller retries the write.
    pub fn watch_statement_write_blocker(
        &self,
        tx: &Transaction,
        statement: &Statement,
        target: impl Into<WriteTarget>,
        keys: &[&[u8]],
    ) -> Result<Option<LockRelease>> {
        let target = target.into();
        self.watch_row_blocker(tx, |state| {
            state.running()?;
            if state.transactions[&tx.id].outcome() != Outcome::Active {
                return Err(Error::Finished);
            }
            self.validate_statement(state, tx.id, statement)?;
            let holder = state.write_blocker(tx.id, target.tablet, keys);
            if holder.is_none() {
                state.check_write_keys(
                    tx, target, keys.iter().copied(), Some(statement.snapshot.version()),
                )?;
            }
            Ok(holder)
        })
    }

    /// Validate keys a locking read could examine, including invisible writes and deletes.
    /// A watch exposes only the blocking transaction and acquires no row lock.
    pub fn watch_locking_read(
        &self,
        tx: &Transaction,
        statement: &Statement,
        tablet: TabletId,
        range: ScanRange<'_>,
    ) -> Result<Option<LockRelease>> {
        self.watch_row_blocker(tx, |state| {
            self.validate_statement(state, tx.id, statement)?;
            if empty_range(&range)? {
                return Ok(None);
            }
            if let Some(holder) = state.live.row_locks.get(&tablet).and_then(|locks| {
                locks.range::<[u8], _>((range.lower, range.upper))
                    .find_map(|(_, owners)| owners.blocker(tx.id))
            }) {
                return Ok(Some(holder));
            }
            state.rows.range_write_blocker(tablet, &range, tx.id, statement.snapshot.version())
        })
    }

    /// Recover the scan positions of recently updated index entries.
    /// Order among rows without ORDER BY is not durable across restarts.
    pub fn heap_scan_positions(&self, tablet: TabletId, keys: &mut [[u8; 8]]) {
        let state = self.reader.state.read().unwrap();
        for key in keys {
            if let Some(position) = state.live.heap_positions.get(&(tablet, *key)) {
                *key = *position;
            }
        }
    }

    /// The row store allocated a fresh locator and staged both base writes
    /// and their secondary indexes under a single statement savepoint.
    pub fn record_heap_update(
        &self, tx: &Transaction, statement: &Statement, tablet: TabletId, old: [u8; 8], new: [u8; 8],
        same_index_keys: bool,
    ) -> Result<()> {
        self.reader.check_owner(&tx.owner)?;
        let _operation = self.lock_write_operation(tx, None)?;
        let state = self.reader.state.read().unwrap();
        state.running()?;
        let entry = &state.transactions[&tx.id];
        if entry.outcome() != Outcome::Active {
            return Err(Error::Finished);
        }
        self.validate_statement(&state, tx.id, statement)?;
        let mut writer = entry.workspace().writer.lock().unwrap();
        // Index writes use separate tablets. Only the base table replaces
        // a logical update by two changes in its per-transaction counters.
        let mut changes = writer.dml_stats.iter_mut().rev().filter(|d| d.tablet == tablet);
        let (Some(insert), Some(delete)) = (changes.next(), changes.next()) else {
            return Err(Error::InvalidBatch);
        };
        if insert.counts.inserted != 1 || delete.counts.deleted != 1 || old >= new {
            return Err(Error::InvalidBatch);
        }
        insert.counts.inserted -= 1;
        insert.counts.updated += 1;
        delete.counts.deleted -= 1;
        let sequence = insert.first;
        writer.heap_updates.push(HeapUpdate { tablet, sequence, old, new, same_index_keys });
        Ok(())
    }

    /// A non-key update may coexist with a key share. Deletes and key
    /// changes reserve the old row exclusively before publishing a write.
    pub fn lock_statement_row(
        &self, tx: &Transaction, statement: &Statement, target: WriteTarget, key: &[u8], mode: RowLockMode,
    ) -> Result<()> {
        self.reader.check_owner(&tx.owner)?;
        statement.check_write(tx, target.tablet)?;
        if key.is_empty() { return Err(Error::InvalidBatch); }
        let _operation = self.lock_write_operation(tx, None)?;
        let mut state = self.reader.state.write().unwrap();
        state.running()?;
        if state.transactions[&tx.id].outcome() != Outcome::Active { return Err(Error::Finished); }
        self.validate_statement(&state, tx.id, statement)?;
        self.wal.check_local_append_enabled().map_err(Error::Wal)?;
        state.check_write_admission(tx, target)?;
        if state.row_blocker(tx.id, target.tablet, key, mode).is_some() {
            return Err(TxFailure::Conflict.into());
        }
        state.check_key_versions(target.tablet, std::iter::once(key), Some(statement.snapshot.version()))?;
        let live = &mut state.live;
        let key = Arc::<[u8]>::from(key);
        let owners = live.row_locks.entry(target.tablet).or_default().entry(key.clone()).or_default();
        if owners.acquire(tx.id, mode) {
            live.locks_by_transaction.entry(tx.id).or_default().push((target.tablet, key));
        }
        Ok(())
    }

    pub fn watch_statement_lock(
        &self, tx: &Transaction, statement: &Statement, target: WriteTarget, key: &[u8], mode: RowLockMode,
    ) -> Result<Option<LockRelease>> {
        self.watch_row_blocker(tx, |state| {
            state.running()?;
            self.validate_statement(state, tx.id, statement)?;
            Ok(state.row_blocker(tx.id, target.tablet, key, mode))
        })
    }

    /// Exclusively reserve keys selected at the statement snapshot.
    ///
    /// Reads ignore these reservations, which create neither row versions nor
    /// redo. Successful reservations survive statement end.
    /// Rollback releases only reservations acquired after its target. Commit
    /// and abort release all of them. The caller supplies keys from the
    /// statement read view, including keys in a separately stored base.
    pub fn lock_statement_batch(
        &self,
        tx: &Transaction,
        statement: &Statement,
        target: impl Into<WriteTarget>,
        keys: &[&[u8]],
    ) -> Result<()> {
        self.lock_statement_batch_inner(tx, statement, target.into(), keys, None, None)
    }

    fn lock_statement_batch_inner(
        &self,
        tx: &Transaction,
        statement: &Statement,
        target: WriteTarget,
        keys: &[&[u8]],
        parallel: Option<&Arc<ParallelScope>>,
        mut new_locks: Option<&mut BTreeSet<RowLockKey>>,
    ) -> Result<()> {
        self.reader.check_owner(&tx.owner)?;
        statement.check_write(tx, target.tablet)?;
        if keys.is_empty() || keys.iter().any(|key| key.is_empty()) {
            return Err(Error::InvalidBatch);
        }
        let _operation = self.lock_write_operation(tx, parallel)?;
        let mut state = self.reader.state.write().unwrap();
        state.running()?;
        if state.transactions[&tx.id].outcome() != Outcome::Active {
            return Err(Error::Finished);
        }
        self.validate_statement(&state, tx.id, statement)?;
        self.wal.check_local_append_enabled().map_err(Error::Wal)?;
        state.check_write_keys(
            tx,
            target,
            keys.iter().copied(),
            Some(statement.snapshot.version()),
        )?;

        if state.live.row_locks.get(&target.tablet).is_some_and(|locks| keys.iter()
            .any(|key| locks.get(*key).is_some_and(|owners| owners.blocker(tx.id).is_some()))) {
            return Err(TxFailure::Conflict.into());
        }
        let LiveState { row_locks, locks_by_transaction, .. } = &mut state.live;
        let locks = row_locks.entry(target.tablet).or_default();
        let held = locks_by_transaction.entry(tx.id).or_default();
        for &key in keys {
            if locks.get(key).and_then(|owners| owners.exclusive).is_none() {
                let key = Arc::from(key);
                locks.entry(Arc::clone(&key)).or_default().exclusive = Some(tx.id);
                if let Some(new_locks) = new_locks.as_deref_mut() {
                    new_locks.insert((target.tablet, Arc::clone(&key)));
                }
                held.push((target.tablet, key));
            }
        }
        Ok(())
    }

    /// Write replacements or deletions for keys selected at the statement snapshot.
    ///
    /// Callers must select the keys and evaluate the replacements against this
    /// statement's snapshot, merging any separately stored committed base.
    /// A newer committed version or a conflicting writer rejects the batch.
    /// All successful batches share the rollback boundary in `end_statement`.
    pub fn write_statement_batch(
        &self,
        tx: &Transaction,
        statement: &Statement,
        target: impl Into<WriteTarget>,
        mutations: &[Mutation<'_>],
    ) -> Result<()> {
        self.apply_batch(tx, target.into(), mutations, statement, WriteMode::Write, None, None).map(|_| ())
    }

    /// Insert under the same rollback boundary as the statement's other Tablet batches.
    ///
    /// Pin the physical base and determine presence for every supplied key in
    /// that same view. The base and transaction use the same version domain.
    /// A visible Rust deletion overrides the physical row if it is this
    /// transaction's own write or newer than the base. An ambiguous overlap
    /// fails the batch. Roll back the statement if any of its batches fail.
    pub fn insert_statement_batch(
        &self,
        tx: &Transaction,
        statement: &Statement,
        target: impl Into<WriteTarget>,
        mutations: &[Mutation<'_>],
        base: InsertBase<'_>,
    ) -> Result<()> {
        self.insert_batch_inner(tx, target.into(), mutations, base, statement, None).map(|_| ())
    }

    fn insert_batch_inner(
        &self,
        tx: &Transaction,
        target: WriteTarget,
        mutations: &[Mutation<'_>],
        base: InsertBase<'_>,
        statement: &Statement,
        parallel: Option<&Arc<ParallelScope>>,
    ) -> Result<log::UndoRange> {
        if base.rows.len() != mutations.len()
            || mutations.iter().any(|row| row.data().value().is_none())
        {
            return Err(Error::InvalidBatch);
        }
        self.apply_batch(tx, target, mutations, statement, WriteMode::Insert(base), parallel, None)
    }

    fn apply_batch(
        &self,
        tx: &Transaction,
        target: WriteTarget,
        mutations: &[Mutation<'_>],
        statement: &Statement,
        mode: WriteMode<'_>,
        parallel: Option<&Arc<ParallelScope>>,
        affected_rows: Option<&mut usize>,
    ) -> Result<log::UndoRange> {
        let tablet = target.tablet;
        self.reader.check_owner(&tx.owner)?;
        if tablet == storage_row::METADATA_TABLET && mutations.iter().any(|row| crate::metadata::reserved(tablet, row.key())) {
            return Err(Error::InvalidBatch);
        }
        statement.check_write(tx, tablet)?;
        self.pace_write(tablet)?;
        let _operation = self.lock_write_operation(tx, parallel)?;
        let (part, first, through, statement_version, buffered) = {
            let state = self.reader.state.read().unwrap();
            state.running()?;
            let entry = &state.transactions[&tx.id];
            if entry.outcome() != Outcome::Active {
                return Err(Error::Finished);
            }
            self.validate_statement(&state, tx.id, statement)?;
            let statement_version = matches!(mode, WriteMode::Write).then(|| statement.snapshot.version());
            let writer = entry.workspace().writer.lock().unwrap();
            let buffered = writer.buffered_redo.clone();
            let records = buffered.as_ref().map_or(0, |redo| redo.lock().unwrap().records as u64);
            let part = entry.part.checked_add(writer.queued_parts)
                .and_then(|p| p.checked_add(records)).and_then(|p| p.checked_add(1)).ok_or(Error::Exhausted)?;
            let sequence = entry.current_sequence();
            let first = sequence.checked_add(1).ok_or(Error::Exhausted)?;
            let through = sequence.checked_add(mutations.len() as u64).ok_or(Error::Exhausted)?;
            (part, first, through, statement_version, buffered)
        };
        let mut payload = self.encode_log(
            tx.id,
            part,
            Event::Redo {
                tablet,
                first,
                rows: mutations,
            },
        )?;
        let can_buffer = parallel.is_none() && log::RedoBuffer::fits_empty(&payload);
        // Parallel undo and multi-fragment records require a complete prefix.
        // WASI has no background worker. Zero budget forces synchronous writes.
        let async_redo = !cfg!(target_os = "wasi") && parallel.is_none()
            && self.redo_buffer_budget.load(Ordering::Relaxed) != 0
            && payload.len() <= self.wal.max_log_body_size();
        let reuse_buffer = match buffered {
            Some(redo) if can_buffer && {
                let state = self.reader.state.read().unwrap();
                let budget = self.redo_buffer_budget.load(Ordering::Relaxed);
                redo.lock().unwrap().reserve(&payload, &state.live.buffered_redo_bytes, budget)
            } => true,
            Some(_) if async_redo => {
                self.spill_buffered_redo(tx.id)?;
                false
            }
            _ => {
                if !async_redo {
                    self.flush_buffered_redo(tx.id)?;
                }
                false
            }
        };
        let records = if payload.len() <= self.wal.max_log_body_size() {
            1
        } else {
            payload.len().div_ceil(log::redo_chunk_size(self.wal.max_log_body_size()))
        };
        let last_part = part.checked_add((records - 1) as u64).ok_or(Error::Exhausted)?;
        let dml_counts = DmlCounts::for_batch(mutations);
        let write_pin;
        if can_buffer {
            self.check_append(self.wal.check_local_append_enabled())?;
        }
        loop {
            let state = loop {
                let state = self.reader.state.read().unwrap();
                if state.rows.contains_tablet(tablet) { break state; }
                drop(state);
                let mut state = self.reader.state.write().unwrap();
                state.running()?;
                state.check_write_target(tx.id, tablet)?;
                state.rows.ensure_tablet(tablet);
            };
            state.running()?;
            self.pin_transaction_snapshot(&state, tx)?;
            let access = state.check_write_admission(tx, target)?;
            if let Some(locks) = state.live.row_locks.get(&tablet) {
                if mutations.iter().any(|row| locks.get(row.key()).and_then(|owners| owners.conflicting_owner(tx.id, RowLockMode::NoKeyUpdate)).is_some()) {
                    return Err(TxFailure::Conflict.into());
                }
            }
            let entry = &state.transactions[&tx.id];
            let (reserved_version, view_clock) = {
                let read = entry.read_state();
                (read.version(), read.view_clock())
            };
            if let WriteMode::Insert(base) = mode {
                let base_limit = reserved_version.unwrap_or(state.latest_version);
                let discarded = state.discarded_through(tablet)?;
                if state.required_root(tablet)?.is_some_and(|required| {
                    // Publishing pending images can advance the root beyond the
                    // statement without discarding any committed row. The pinned
                    // snapshot protects newer versions in the resident chains,
                    // where stage still checks them for conflicts and duplicates.
                    let through = required.through.min(discarded.unwrap_or(statement.snapshot.version()));
                    through > required.from_exclusive && (base.physical_after > required.from_exclusive
                        || base.physical_through < through)
                }) {
                    return Err(Error::PhysicalMergeRequired);
                }
                if base.upper_version > base_limit || base.physical_through > base_limit
                    || base.physical_after > base.physical_through
                {
                    return Err(Error::PhysicalMergeRequired);
                }
            }
            let visibility = Arc::clone(&entry.visibility);
            let serial = entry.workspace().serial.clone();
            let read_version = statement_version.or(match tx.isolation {
                Isolation::RepeatableRead | Isolation::Serializable => reserved_version,
                Isolation::ReadCommitted => None,
            });
            let view = ReadView {
                version: state.latest_version,
                transaction: Some(OwnWrites { tx: tx.id, sequence: entry.current_sequence(), view_clock }),
            };

            let retained = mutations.iter().any(|row| matches!(row.dml(), Some(Dml::Update { .. } | Dml::UpdateColumns { .. })))
                .then(|| Arc::clone(&state.rows.retained_bytes));
            let chains = match state.rows.try_reserve_batch(tablet, mutations) {
                Ok(chains) => chains,
                Err(index) => {
                    drop(state);
                    index.wait_for_admission();
                    self.check_deadline_locked(tx)?;
                    continue;
                }
            };
            let pin = chains.pin;
            let mut guards = match chains.active.try_lock() {
                Ok(guards) => guards,
                Err(busy) => {
                    // A row latch can outlive State. Sleeping under State would block
                    // unrelated transactions that need to publish a commit.
                    drop(state);
                    drop(busy.lock().unwrap());
                    let mut state = self.reader.state.write().unwrap();
                    for row in mutations { state.rows.cancel_reservation(tablet, row); }
                    drop(pin);
                    state.rows.forget_empty_tablet(tablet);
                    drop(state);
                    self.check_deadline_locked(tx)?;
                    continue;
                }
            };
            // Registration and writer publication use the same state lock.
            // Even an aborted write is safe to revisit using the two snapshots.
            if let Some(changes) = state.live.index_builds.get(&tablet) {
                let mut keys = changes.lock().unwrap();
                for row in mutations {
                    if !keys.contains(row.key()) {
                        keys.insert(row.key().to_vec());
                    }
                }
            }
            let mut writer = entry.workspace().writer.lock().unwrap();
            let previous = writer.tablets.get(&tablet).copied();
            let write = writer.tablets.entry(tablet).or_insert(ActiveTabletWrite {
                access, oldest_schema: target.schema_version, first_version: None,
            });
            write.oldest_schema = write.oldest_schema.min(target.schema_version);
            // The operation guard excludes decisions for this transaction. Register
            // the tablet first so DDL observes the writer throughout staging.
            let budget = self.redo_buffer_budget.load(Ordering::Relaxed);
            let new_buffer = if can_buffer && !reuse_buffer {
                log::RedoBuffer::prepare_first(&mut payload, &state.live.buffered_redo_bytes, budget)
            } else {
                None
            };
            let allocated = new_buffer.as_ref().map_or(0, log::RedoBuffer::capacity);
            if let Some(buffer) = new_buffer {
                writer.buffered_redo = Some(Arc::new(Mutex::new(buffer)));
            }
            let buffered = writer.buffered_redo.clone();
            if buffered.is_some() && dml_counts != DmlCounts::default() {
                writer.dml_stats.push(DmlDelta { tablet, first, counts: dml_counts });
            }
            drop(writer);
            drop(state);

            let base = match mode { WriteMode::Insert(base) => Some(base), WriteMode::Write => None };
            let stage = guards.stage(&chains.frozen, first, mutations, view, read_version, base, affected_rows.is_some(), &visibility, retained.as_ref());
            drop(guards);
            drop(chains.active);
            drop(chains.frozen);
            if let (Some(redo), Ok(count)) = (&buffered, &stage) {
                if !self.reader.fenced.load(Ordering::Acquire) {
                    let mut redo = redo.lock().unwrap();
                    if allocated != 0 {
                        redo.publish_first();
                    } else {
                        redo.push(&payload);
                    }
                    drop(redo);
                    visibility.resident_rows.fetch_add(mutations.len(), Ordering::Relaxed);
                    visibility.buffered_rows.fetch_add(mutations.len() as u64, Ordering::Release);
                    if let Some(tracking) = serial {
                        tracking.write(tablet, first, mutations.iter().map(|row| row.key()));
                    }
                    if let Some(affected) = affected_rows { *affected = *count; }
                    return Ok(log::UndoRange { after: first - 1, through });
                }
            }
            let mut state = self.reader.state.write().unwrap();
            let installed = stage.is_ok();
            let stage = stage.and_then(|count| match if self.reader.fenced.load(Ordering::Acquire) { Err(Error::Fenced) } else { state.running() } {
                Ok(()) => Ok(count),
                Err(error) => {
                    state.rows.remove_staged(tablet, tx.id, first, mutations);
                    Err(error)
                }
            });
            match stage {
                Ok(count) => {
                    if let Some(affected) = affected_rows { *affected = count; }
                }
                Err(error) => {
                    if !installed {
                        for row in mutations { state.rows.cancel_reservation(tablet, row); }
                    }
                    drop(pin);
                    state.rows.forget_empty_tablet(tablet);
                    let writer = state.transactions.get_mut(&tx.id).unwrap().workspace_mut().writer.get_mut().unwrap();
                    if buffered.is_some() && dml_counts != DmlCounts::default() {
                        writer.dml_stats.pop();
                    }
                    if allocated != 0 {
                        writer.buffered_redo.take();

                    }
                    if let Some(old) = previous { writer.tablets.insert(tablet, old); } else { writer.tablets.remove(&tablet); }
                    state.live.buffered_redo_bytes.fetch_sub(allocated, Ordering::Relaxed);
                    if installed {
                        state.live.lock_waits.notify_release(tx.id);
                    } else {
                        // Batch validation installed no row versions. Losing a
                        // row wait edge here can hide a deadlock between writers
                        // that still hold rows from earlier statements.
                        state.live.lock_waits.notify_write_admission_waiters(tx.id);
                    }
                    return Err(error);
                }
            }
            write_pin = pin;
            drop(state);
            break;
        }
        let receipt = match self.append_redo(tx.id, tablet, part, first, payload, async_redo) {
            Err(error @ Error::Wal(wal::Error::LocalAppendDisabled)) => {
                let mut state = self.reader.state.write().unwrap();
                state.rows.remove_staged(tablet, tx.id, first, mutations);
                drop(write_pin);
                state.rows.forget_empty_tablet(tablet);
                state.live.lock_waits.notify_release(tx.id);
                return Err(error);
            }
            result => result?,
        };

        let mut state = self.reader.state.write().unwrap();
        let writer = state.transactions.get_mut(&tx.id).unwrap().workspace_mut().writer.get_mut().unwrap();
        if dml_counts != DmlCounts::default() {
            writer.dml_stats.push(DmlDelta { tablet, first, counts: dml_counts });
        }
        let (apply, earlier) = match receipt {
            RedoAppend::Durable(apply, earlier) => (apply, earlier),
            RedoAppend::Queued(ticket) => {
                let entry = &state.transactions[&tx.id];
                entry.visibility.resident_rows.fetch_add(mutations.len(), Ordering::Relaxed);
                entry.visibility.buffered_rows.fetch_add(mutations.len() as u64, Ordering::Release);
                let spill = RedoSpill::prepare(&mut state, tx.id, vec![tablet], ticket.into());
                drop(state);
                drop(write_pin);
                self.queue_spill(spill)?;
                return Ok(log::UndoRange { after: first - 1, through });
            }
        };
        let head = earlier.first().unwrap_or(&apply).position();
        if part == 1 {
            writer.first_lsn = Some(head.lsn);
        }
        writer.tablets.get_mut(&tablet).unwrap().first_version.get_or_insert(head.scn);
        state.include_wal_change(apply.position().scn);
        state.redo.record(tablet, head.lsn, head.scn, apply.position().scn);
        state.transactions.records.mark(tx.id);
        let entry = state.transactions.get_mut(&tx.id).unwrap();
        entry.sequence = through;
        entry.part = last_part;
        if let Some(serial) = &entry.workspace().serial {
            serial.write(tablet, first, mutations.iter().map(|row| row.key()));
        }
        entry.visibility.resident_rows.fetch_add(mutations.len(), Ordering::Relaxed);
        drop(state);
        self.check_append(apply.mark_applied())?;
        // Keep the applied frontier before the first fragment until the
        // entire row can appear in an engine checkpoint.
        for fragment in earlier.into_iter().rev() {
            self.check_append(fragment.mark_applied())?;
        }
        Ok(log::UndoRange { after: first - 1, through })
    }

    fn encode_log(&self, id: TxId, part: u64, event: Event<'_>) -> Result<Vec<u8>> {
        log::encode(self.wal.max_log_body_size(), id, part, event)
    }

    fn append_redo(
        &self, id: TxId, tablet: TabletId, first_part: u64, first: u64, payload: Vec<u8>, async_redo: bool,
    ) -> Result<RedoAppend> {
        if async_redo {
            return self.enqueue(payload, 0, |error| self.handle_append_error(error)).map(RedoAppend::Queued);
        }
        if payload.len() <= self.wal.max_log_body_size() {
            return self.append(payload).map(|record| RedoAppend::Durable(record, Vec::new()));
        }

        let mut earlier = Vec::new();
        let chunk_size = log::redo_chunk_size(self.wal.max_log_body_size());
        for (index, bytes) in payload.chunks(chunk_size).enumerate() {
            let chunk = log::RedoChunk {
                tablet, first, total: payload.len(), offset: index * chunk_size, bytes,
            };
            let record = self.encode_log(id, first_part + index as u64, Event::RedoChunk(chunk))
                .and_then(|record| self.append(record));
            match record {
                Ok(apply) if chunk.is_last() => return Ok(RedoAppend::Durable(apply, earlier)),
                Ok(apply) => earlier.push(apply),
                Err(error) if earlier.is_empty() => return Err(error),
                // A durable prefix cannot be retried with the same part numbers.
                // Recovery will resolve it without exposing a partial row.
                Err(_) => {
                    self.fence_unpublished_effects();
                    return Err(Error::Fenced);
                }
            }
        }
        unreachable!("large redo has a final fragment");
    }

    fn flush_buffered_redo(&self, id: TxId) -> Result<()> {
        self.reader.wait_for_redo(id)?;
        let records = {
            let state = self.reader.state.read().unwrap();
            state.running()?;
            state.buffered_records(id)
        };
        if records.is_empty() {
            return Ok(());
        }
        let ticket = self.submit_append(|wal| wal.submit_owned_batch_for_apply(records),
            |error| self.handle_append_error(error))?;
        let (mut preceding, last) = self.check_append(ticket.wait())?;
        preceding.push(last);
        self.reader.state.write().unwrap().confirm_buffered_redo(id, &preceding);
        let last = preceding.pop().expect("the append batch has a durable tail");
        self.check_append(last.mark_applied_with(preceding))
    }

    /// Drain in-process monitoring counters. These advisory counts are
    /// independent of checkpoints, and are cleared on engine restart.
    pub fn take_dml_stats(&self) -> Result<Vec<(TabletId, DmlCounts)>> {
        let mut state = self.reader.state.write().unwrap();
        state.running()?;
        Ok(std::mem::take(&mut state.live.committed_dml_stats).into_iter().collect())
    }

    /// Return a drained batch that the monitoring consumer could not accept.
    pub fn restore_dml_stats(&self, stats: impl IntoIterator<Item = (TabletId, DmlCounts)>) -> Result<()> {
        let mut state = self.reader.state.write().unwrap();
        state.running()?;
        for (tablet, counts) in stats {
            state.live.committed_dml_stats.entry(tablet).or_default().add(counts);
        }
        Ok(())
    }

    pub fn commit(&self, tx: &Transaction) -> Result<u64> {
        match self.decide(tx, Decision::Commit)? {
            Outcome::Committed { version } => Ok(version),
            _ => unreachable!(),
        }
    }

    /// Advancing an already logged reservation skips the independent commit.
    /// Still honor its admission, expiry and WAL fencing checks.
    pub fn check_reservation_write(&self, tx: &Transaction, tablet: TabletId) -> Result<()> {
        self.reader.check_owner(&tx.owner)?;
        let _operation = self.lock_active_operation(tx)?;
        let state = self.reader.state.read().unwrap();
        state.accepting()?;
        if state.transactions.get(&tx.id).is_none_or(|entry| entry.outcome() != Outcome::Active) {
            return Err(Error::Finished);
        }
        if state.tablet_retired_at(tablet, state.latest_version) {
            return Err(TxFailure::StaleWrite.into());
        }
        self.wal.check_local_append_enabled().map_err(Error::Wal)
    }

    /// Stage an operation for a storage-aware commit. A savepoint rollback
    /// discards operations staged after that savepoint, along with row writes.
    pub fn stage_storage_effect(
        &self,
        tx: &Transaction,
        effect: StorageEffect<&[u8]>,
    ) -> Result<()> {
        self.reader.check_owner(&tx.owner)?;
        if tx.is_read_only() {
            return Err(TxFailure::ReadOnly.into());
        }
        let _operation = self.lock_active_operation(tx)?;
        let mut state = self.reader.state.write().unwrap();
        self.stage_effect(&mut state, tx.id, effect)
    }

    /// Combine adjacent external records of the same size only when no
    /// rollback boundary can separate the new operation from the last one.
    pub fn stage_mergeable_effect<const N: usize>(
        &self,
        tx: &Transaction,
        statement: &Statement,
        tablet: TabletId,
        kind: log::EffectKind,
        payload: &[u8; N],
        merge: impl FnOnce(&[u8; N]) -> Option<[u8; N]>,
    ) -> Result<()> {
        self.reader.check_owner(&tx.owner)?;
        statement.check_write(tx, tablet)?;
        if !matches!(kind, log::EffectKind::External(_)) {
            return Err(Error::InvalidBatch);
        }
        let _operation = self.lock_active_operation(tx)?;
        let mut state = self.reader.state.write().unwrap();
        state.running()?;
        let entry = state.transactions.get_mut(&tx.id).ok_or(Error::Finished)?;
        if entry.outcome() != Outcome::Active {
            return Err(Error::Finished);
        }
        let floor = entry
            .read_state()
            .savepoints
            .as_ref()
            .and_then(|points| points.boundaries.last_key_value())
            .map_or(0, |(_, point)| point.effect_count);
        let previous = entry
            .workspace_mut()
            .effects
            .as_mut()
            .and_then(Arc::get_mut)
            .filter(|batch| batch.len() > floor)
            .and_then(|batch| batch.last_mut())
            .filter(|op| op.kind == kind);
        if let Some(previous) = previous {
            if let Ok(old) = previous.payload.as_ref().try_into() {
                if let Some(joined) = merge(old) {
                    previous.payload.copy_from_slice(&joined);
                    return Ok(());
                }
            }
        }
        self.stage_effect(&mut state, tx.id, StorageEffect { kind, payload })
    }

    fn stage_effect(&self, state: &mut State, id: TxId, effect: StorageEffect<&[u8]>) -> Result<()> {
        state.running()?;
        if effect.kind == log::EffectKind::ObjectLocks && !effect.kind.accepts(effect.payload) {
            return Err(Error::InvalidBatch);
        }
        let object_lock_update = effect.object_lock_update();
        if let Some(update) = &object_lock_update {
            state.check_object_lock_update(id, update)?;
        }
        if let Some(tablets) = effect.reserved_tablets() {
            for tablet in tablets {
                state.check_tablet_write_reservable(id, tablet, effect.kind == log::EffectKind::WriteSchema)?;
            }
        }
        let snapshot_hold = if let Some(log::SnapshotRetention::HoldAt(_, version)) = effect.snapshot_retention() {
            let version = version.get();
            if version < state.checkpoint_read_floor.max(state.read_floor(&self.reader.snapshots)) {
                return Err(Error::SnapshotExpired);
            }
            if version > state.latest_version
                && version > self.wal.applied_tail().map_err(Error::Wal)?.prev_scn
            {
                return Err(Error::SnapshotNotYetReadable);
            }
            Some(self.reader.snapshots.reserve(version))
        } else {
            None
        };
        let entry = state.transactions.get_mut(&id).unwrap();
        if entry.outcome() != Outcome::Active {
            return Err(Error::Finished);
        }
        if let Some((owner, true)) = effect.write_reservation() {
            if let Some(effects) = entry.workspace().effects.as_deref() {
                let tablets: BTreeSet<_> = effect.reserved_tablets().unwrap().collect();
                let overlaps = effects.iter().any(|pending| {
                    pending.write_reservation().is_some_and(|(current, hold)| hold && current != owner)
                        && pending.reserved_tablets().unwrap().any(|tablet| tablets.contains(&tablet))
                });
                if overlaps {
                    return Err(TxFailure::Conflict.into());
                }
            }
        }
        let effect_index = if let Some(effects) = &mut entry.workspace_mut().effects {
            let effects = Arc::get_mut(effects).unwrap();
            let index = effects.len();
            effects.push(self.wal.max_log_body_size(), effect)?;
            index
        } else {
            let mut effects = log::EffectBatch::default();
            effects.push(self.wal.max_log_body_size(), effect)?;
            entry.workspace_mut().effects = Some(Arc::new(effects));
            0
        };
        if let Some(reservation) = snapshot_hold {
            entry.workspace_mut().snapshot_holds.push((effect_index, reservation));
        }
        if let Some(tablets) = effect.reserved_tablets() {
            for tablet in tablets {
                state.live.tablet_write_reservations.entry(tablet).or_insert(TabletWriteReservation {
                    owner: id,
                    first_effect: Some(effect_index),
                });
            }
        }
        if object_lock_update.is_some() {
            state.live.object_lock_transactions.insert(id);
        }
        Ok(())
    }

    fn acquire_transient_locks(
        state: &mut State,
        id: TxId,
        locks: &[(LockObject, ObjectLockMode)],
        held_owner: Option<ObjectLockOwner>,
    ) -> Result<()> {
        state.running()?;
        if state.transactions[&id].outcome() != Outcome::Active {
            return Err(Error::Finished);
        }
        for &(object, mode) in locks {
            state.check_live_object_locks(id, object, mode)?;
            let conflicts = |lock: &ObjectLock| lock.object == object && !mode.compatible(lock.mode);
            if state.held_locks_for(object).any(|lock| Some(lock.owner) != held_owner && conflicts(lock))
                || state.pending_object_locks().any(|(owner, update)| {
                    owner != id && update.action == ObjectLockAction::Acquire
                        && update.locks_for(object).any(|lock| conflicts(&lock))
                })
            {
                return Err(TxFailure::Conflict.into());
            }
        }
        let current = state.live.transient_object_locks.entry(id).or_default();
        for &lock in locks {
            if !current.contains(&lock) {
                current.push(lock);
            }
        }
        Ok(())
    }

    pub fn held_object_locks(&self) -> Result<Vec<HeldObjectLock>> {
        let state = self.reader.state.read().unwrap();
        state.running()?;
        Ok(state.held_object_locks.values().copied().collect())
    }

    /// Stage an exclusive write reservation that becomes durable with commit.
    /// Partially staged sets are never visible to other transactions.
    pub fn stage_hold_tablet_writes(
        &self,
        tx: &Transaction,
        owner: WriteReservationId,
        tablets: &[TabletId],
    ) -> Result<()> {
        if tablets.is_empty() || tablets.len() >= self.wal.max_log_body_size() / size_of::<u64>() {
            return Err(Error::InvalidBatch);
        }
        let mut payload = owner.0.get().to_le_bytes().to_vec();
        for tablet in tablets {
            payload.extend_from_slice(&tablet.0.to_le_bytes());
        }
        self.stage_storage_effect(tx, StorageEffect {
            kind: log::EffectKind::WriteReservation,
            payload: &payload,
        })
    }

    /// Release all write reservations for this owner when the transaction commits.
    /// Repeating the release after a completed commit is harmless.
    pub fn stage_release_tablet_writes(&self, tx: &Transaction, owner: WriteReservationId) -> Result<()> {
        self.stage_storage_effect(tx, StorageEffect {
            kind: log::EffectKind::WriteReservation,
            payload: &owner.0.get().to_le_bytes(),
        })
    }

    /// Exclude row writes and lock requests on all supplied Tablets until the
    /// transaction is decided. The acquisition is atomic across the batch.
    /// Existing writers and row reservations conflict. Reads remain available.
    pub fn reserve_tablet_writes(&self, tx: &Transaction, tablets: &[TabletId]) -> Result<()> {
        self.reader.check_owner(&tx.owner)?;
        if tx.is_read_only() {
            return Err(TxFailure::ReadOnly.into());
        }
        let _operation = self.lock_active_operation(tx)?;
        let mut state = self.reader.state.write().unwrap();
        state.running()?;
        if state.transactions[&tx.id].outcome() != Outcome::Active {
            return Err(Error::Finished);
        }
        self.wal.check_local_append_enabled().map_err(Error::Wal)?;
        for &tablet in tablets {
            state.check_tablet_write_reservable(tx.id, tablet, false)?;
        }
        for &tablet in tablets {
            state.live.tablet_write_reservations.insert(tablet, TabletWriteReservation {
                owner: tx.id,
                first_effect: None,
            });
        }
        Ok(())
    }

    /// Only the creating transaction can see an unpublished tablet. Return
    /// its most recent matching effect, respecting statement/savepoint undo.
    pub fn pending_tablet_effect(
        &self, tx: &Transaction, tablet: TabletId, kind: log::EffectKind,
    ) -> Result<Option<Option<Vec<u8>>>> {
        self.reader.check_owner(&tx.owner)?;
        let _operation = self.lock_active_operation(tx)?;
        let state = self.reader.state.read().unwrap();
        let entry = &state.transactions[&tx.id];
        if !entry.creates_tablet(tablet) {
            return Ok(None);
        }
        let id = tablet.0.to_be_bytes();
        let latest = entry.workspace().effects.iter().flat_map(|batch| batch.iter())
            .filter(|effect| effect.kind == kind && effect.payload.starts_with(&id)).last();
        Ok(Some(latest.map(|effect| effect.payload[8..].to_vec())))
    }

    /// Inspect reservations on a root created by this transaction without
    /// consuming a value or staging another effect.
    pub fn pending_sequence_bound(
        &self, tx: &Transaction, tablet: TabletId, kind: log::EffectKind,
    ) -> Result<Option<u64>> {
        self.reader.check_owner(&tx.owner)?;
        let _operation = self.lock_active_operation(tx)?;
        let state = self.reader.state.read().unwrap();
        state.transactions[&tx.id].pending_sequence_bound(tablet, kind)
    }

    /// A new root has no durable sequence yet. Install its high water mark
    /// after the root in the same commit, including during WAL replay.
    pub fn reserve_pending_sequence(
        &self, tx: &Transaction, tablet: TabletId, count: NonZeroU64, kind: log::EffectKind,
    ) -> Result<Option<std::ops::Range<u64>>> {
        self.reader.check_owner(&tx.owner)?;
        let _operation = self.lock_active_operation(tx)?;
        let mut state = self.reader.state.write().unwrap();
        let entry = &state.transactions[&tx.id];
        let Some(start) = entry.pending_sequence_bound(tablet, kind)? else {
            return Ok(None);
        };
        let id = tablet.0.to_be_bytes();
        let end = start.checked_add(count.get()).ok_or(Error::InvalidBatch)?;
        let mut payload = [0; 16];
        payload[..8].copy_from_slice(&id);
        payload[8..].copy_from_slice(&end.to_be_bytes());
        self.stage_effect(&mut state, tx.id, StorageEffect {
            kind, payload: &payload,
        })?;
        Ok(Some(start..end))
    }

    /// Stage a native tablet root group for installation at the commit version.
    pub fn stage_tablet_creation(&self, tx: &Transaction, tablets: &[TabletId]) -> Result<()> {
        self.stage_tablet_group(tx, tablets, log::EffectKind::CreateTablets)
    }

    /// Stage the retirement of each Tablet at this transaction's commit version.
    /// The storage owner preserves data for snapshots older than that version.
    pub fn stage_tablet_removal(&self, tx: &Transaction, tablets: &[TabletId]) -> Result<()> {
        self.stage_tablet_group(tx, tablets, log::EffectKind::DropTablets)
    }

    fn stage_tablet_group(
        &self,
        tx: &Transaction,
        tablets: &[TabletId],
        kind: log::EffectKind,
    ) -> Result<()> {
        if tablets.len() > self.wal.max_log_body_size() / size_of::<u64>() {
            return Err(Error::InvalidBatch);
        }
        let payload: Vec<_> = tablets.iter().flat_map(|tablet| tablet.0.to_le_bytes()).collect();
        self.stage_storage_effect(tx, StorageEffect {
            kind,
            payload: &payload,
        })
    }

    /// Require the new table schema for writes after publishing this transaction.
    /// The same reservation as Tablet retirement excludes concurrent writers.
    pub fn stage_write_schema(
        &self,
        tx: &Transaction,
        tablets: &[TabletId],
        schema_version: NonZeroU64,
    ) -> Result<()> {
        if tablets.len() >= self.wal.max_log_body_size() / size_of::<u64>() {
            return Err(Error::InvalidBatch);
        }
        let mut payload = Vec::with_capacity((tablets.len() + 1) * size_of::<u64>());
        payload.extend_from_slice(&schema_version.get().to_be_bytes());
        payload.extend(tablets.iter().flat_map(|tablet| tablet.0.to_le_bytes()));
        self.stage_storage_effect(tx, StorageEffect {
            kind: log::EffectKind::WriteSchema,
            payload: &payload,
        })
    }

    /// Retain a committed view when this transaction is published.
    ///
    /// Stage the hold together with its owner's durable state. A live hold
    /// for this ID keeps its original version when a caller retries. IDs must
    /// identify distinct lifetimes and are not reused after release.
    pub fn stage_hold_snapshot(&self, tx: &Transaction, id: SnapshotId, point: SnapshotPoint) -> Result<()> {
        let retention = match point {
            SnapshotPoint::Commit => log::SnapshotRetention::Hold(id),
            SnapshotPoint::At(version) => {
                let version = NonZeroU64::new(version).ok_or(Error::InvalidVersion)?;
                log::SnapshotRetention::HoldAt(id, version)
            }
        };
        self.stage_storage_effect(tx, retention.encode(&mut [0; 17]))
    }

    /// Release a durable hold when the transaction is published.
    pub fn stage_release_snapshot(&self, tx: &Transaction, id: SnapshotId) -> Result<()> {
        self.stage_storage_effect(tx, log::SnapshotRetention::Release(id).encode(&mut [0; 17]))
    }

    /// Commit row writes and staged effects as one WAL decision. If installation
    /// is required, the caller installs the receipt's effects before publishing.
    /// Abandoning the receipt fences the engine and leaves the WAL for recovery.
    pub fn commit_with_storage(self: &Arc<Self>, tx: &Transaction) -> Result<CommitProgress> {
        self.reader.check_owner(&tx.owner)?;
        {
            let mut operation = tx.operation.state.lock().unwrap();
            if tx.isolation != Isolation::Serializable && matches!(*operation, TransactionOperation::Unmodified(_)) {
                self.check_deadline_locked(tx).inspect_err(|_| operation.release_read())?;
                let state = self.reader.state.read().unwrap();
                state.running()?;
                let entry = &state.transactions[&tx.id];
                if entry.outcome() == Outcome::Active && entry.workspace().suspended_on.is_none()
                    && !entry.visibility.exposed.load(Ordering::Acquire)
                    && !state.live.lock_waits.needs_finish(tx.id)
                {
                    if let Err(error) = self.wal.check_local_append_enabled() {
                        drop(state);
                        return Err(self.handle_append_error(error));
                    }
                    let version = state.latest_version;
                    *entry.read_state() = TransactionReadState::default();
                    entry.visibility.publish(Outcome::Committed { version }, None);
                    state.live.undecided.fetch_sub(1, Ordering::Relaxed);
                    drop(state);
                    if let Some(deadline) = tx.deadline {
                        self.deadlines.remove(deadline, tx.id);
                    }
                    operation.release_read();
                    return Ok(CommitProgress::Published(version));
                }
            }
        }
        let mut operation = tx.lock_operation()?;
        operation.require_serial()?;
        self.check_deadline_locked(tx)?;
        let staged = {
            let state = self.reader.state.read().unwrap();
            state.running()?;
            let entry = &state.transactions[&tx.id];
            entry.workspace().effects.as_ref().map(|effects| {
                (state.last_part(tx.id), entry.current_sequence(), Arc::clone(effects))
            })
        };
        let Some((prior_part, sequence, effects)) = staged else {
            return match self.decide_locked(tx.id, Decision::Commit, WaitEnd::Cancelled)? {
                Outcome::Committed { version } => Ok(CommitProgress::Published(version)),
                _ => unreachable!(),
            };
        };
        let (part, apply) = self.enqueue_metadata(tx.id, prior_part, sequence, &effects)?;
        let (pending, state) = self.wait_for_commit(apply.decision.position().lsn)?;
        drop(state);
        drop(pending);
        if effects.iter().all(StorageEffect::installs_in_engine) {
            return match self.publish_commit(tx.id, part, apply, effects.as_slice())? {
                Outcome::Committed { version } => Ok(CommitProgress::Published(version)),
                _ => unreachable!(),
            };
        }
        *operation = TransactionOperation::InstallingEffects;
        Ok(CommitProgress::Install(EffectCommit::new(self, tx, part, apply, effects)))
    }

    pub fn abort(&self, tx: &Transaction) -> Result<()> {
        self.decide(tx, Decision::Abort).map(|_| ())
    }

    /// Find an undecided writer that still crosses a Tablet's DDL boundary.
    pub fn tablet_write_blocker(&self, tablet: TabletId, barrier: TabletWriteBarrier) -> Result<Option<TxId>> {
        let state = self.reader.state.read().unwrap();
        state.running()?;
        let blocker = state.transactions.active_entries().find_map(|(&tx, entry)| {
            let writer = entry.workspace().writer.lock().unwrap();
            let write = writer.tablets.get(&tablet)?;
            let crosses = match barrier {
                TabletWriteBarrier::Schema(version) => write.oldest_schema < Some(version),
                TabletWriteBarrier::Version(version) => write.first_version.is_none_or(|first| first < version),
            };
            crosses.then_some(tx)
        });
        Ok(blocker)
    }

    /// Read activity without holding the transaction state while the caller consumes it.
    pub fn active_transactions(&self) -> Result<Vec<TransactionActivity>> {
        let state = self.reader.state.read().unwrap();
        state.running()?;
        if state.live.undecided.load(Ordering::Relaxed) == 0 {
            return Ok(Vec::new());
        }
        let mut activity = Vec::with_capacity(state.live.undecided.load(Ordering::Relaxed));
        for (&id, entry) in state.transactions.active_entries() {
            activity.push(TransactionActivity {
                id,
                client_id: entry.workspace().client_id,
                explicit: entry.workspace().explicit,
                read_only: entry.workspace().read_only,
                sequence: entry.current_sequence(),
                has_writes: entry.visibility.resident_rows.load(Ordering::Acquire) > 0 || entry.workspace().effects.is_some(),
                read_version: entry.read_state().version(),
            });
        }
        Ok(activity)
    }

    pub fn outcome(&self, id: TxId) -> Result<Option<Outcome>> {
        let state = self.reader.state.read().unwrap();
        state.running()?;
        Ok(state.transactions.get(&id).map(|entry| entry.outcome()))
    }

    /// Read the outcome while a handle keeps it retained.
    pub fn transaction_outcome(&self, tx: &Transaction) -> Result<Outcome> {
        self.reader.check_owner(&tx.owner)?;
        self.outcome(tx.id)?.ok_or(Error::InvalidHandle)
    }

    fn lock_write_operation<'a>(
        &self,
        tx: &'a Transaction,
        parallel: Option<&Arc<ParallelScope>>,
    ) -> Result<MutexGuard<'a, TransactionOperation>> {
        if let Some(scope) = parallel {
            let operation = tx.lock_operation()?;
            match &*operation {
                TransactionOperation::Parallel(active) if Arc::ptr_eq(active, scope) => {
                    scope.check_write()?;
                    self.check_deadline_locked(tx)?;
                }
                _ => return Err(Error::InvalidStatement),
            }
            Ok(operation)
        } else {
            self.lock_active_operation(tx)
        }
    }

    fn lock_active_operation<'a>(
        &self,
        tx: &'a Transaction,
    ) -> Result<MutexGuard<'a, TransactionOperation>> {
        let operation = tx.lock_operation()?;
        operation.require_serial()?;
        self.check_deadline_locked(tx)?;
        Ok(operation)
    }

    // Called under the transaction operation lock.
    fn check_deadline_locked(&self, tx: &Transaction) -> Result<()> {
        if tx.deadline.is_some_and(|deadline| Instant::now() >= deadline)
            && self.expire_locked(tx.id)? == Outcome::Aborted
        {
            return Err(TxFailure::TimedOut.into());
        }
        Ok(())
    }

    fn expire_locked(&self, id: TxId) -> Result<Outcome> {
        let outcome = self.outcome(id)?.ok_or(Error::InvalidHandle)?;
        if outcome == Outcome::Active {
            self.decide_locked(id, Decision::Abort, WaitEnd::Expired)
        } else {
            Ok(outcome)
        }
    }

    fn decide(&self, tx: &Transaction, decision: Decision) -> Result<Outcome> {
        self.reader.check_owner(&tx.owner)?;
        let committing = decision == Decision::Commit;
        let mut operation = if committing { tx.lock_operation()? } else { tx.lock_for_rollback()? };
        if committing {
            operation.require_serial()?;
            self.check_deadline_locked(tx)?;
        } else if let TransactionOperation::Parallel(scope) = &*operation {
            scope.seal(true);
        }
        let outcome = self.decide_locked(tx.id, decision, WaitEnd::Cancelled);
        if !committing {
            if outcome.is_ok() {
                *operation = TransactionOperation::Idle;
            } else if self.reader.state.read().unwrap().transactions[&tx.id].outcome() == Outcome::Active {
                // A failed abort must remain retryable without admitting a later commit.
                *operation = TransactionOperation::RollbackRequired;
            }
        }
        outcome
    }

    fn decide_locked(&self, id: TxId, decision: Decision, wait_end: WaitEnd) -> Result<Outcome> {
        let part = {
            let mut state = self.reader.state.write().unwrap();
            state.running()?;
            let entry = &state.transactions[&id];
            if entry.workspace().effects.is_some() && decision == Decision::Commit {
                return Err(Error::EffectsPending);
            }
            match (decision, entry.outcome()) {
                (Decision::Commit, Outcome::Committed { .. })
                | (Decision::Abort, Outcome::Aborted) => return Ok(entry.outcome()),
                (Decision::Commit, Outcome::Active) if state.last_part(id) == 0 => {
                    // No WAL record or staged effect depends on this decision.
                    // Keep the live handle idempotent without advancing either frontier.
                    if let Err(error) = self.wal.check_local_append_enabled() {
                        drop(state);
                        return Err(self.handle_append_error(error));
                    }
                    if let Some(serial) = &entry.workspace().serial {
                        serial.admit()?;
                    }
                    let outcome = Outcome::Committed { version: state.latest_version };
                    if entry.visibility.exposed.load(Ordering::Acquire) {
                        state.finish_xid(id, outcome);
                    }
                    state.transactions.decide(id, 0, outcome, None);
                    let retired = release_decision_resources(&self.deadlines, &mut state, id, outcome, wait_end);
                    drop(state);
                    drop(retired);
                    return Ok(outcome);
                }
                (_, Outcome::Active) => state.last_part(id),
                _ => return Err(Error::Finished),
            }
        };

        let next_part = part.checked_add(1).ok_or(Error::Exhausted)?;
        if decision == Decision::Commit {
            return self.commit_durable(id, next_part);
        }
        self.flush_buffered_redo(id)?;
        let apply = self.append(self.encode_log(id, next_part, Event::Decision(decision))?)?;
        let position = apply.position();
        let mut state = self.reader.state.write().unwrap();
        let outcome = state.apply_decision::<&[u8]>(id, next_part, decision, position.scn, &[]);
        let retired = release_decision_resources(&self.deadlines, &mut state, id, outcome, wait_end);
        drop(state);
        drop(retired);
        self.check_append(apply.mark_applied())?;
        tracing::debug!(tx_id = id.0, scn = position.scn, lsn = position.lsn, "transaction aborted");
        Ok(outcome)
    }

    /// Submit a row-only decision. A successful admission transfers the
    /// callback and leaves commit publication with the engine.
    pub fn submit_row_commit(
        &self,
        tx: &Transaction,
        notify: impl FnOnce(Result<Outcome>) + Send + 'static,
    ) -> Result<bool> {
        self.reader.check_owner(&tx.owner)?;
        // Serializable admission can fail. Retain ownership until the
        // ordinary commit path checks predicates before submitting to WAL.
        if tx.isolation == Isolation::Serializable
            || matches!(*tx.operation.state.lock().unwrap(), TransactionOperation::Unmodified(_))
        {
            return Ok(false);
        }
        let mut operation = self.lock_active_operation(tx)?;
        let id = tx.id;
        let (part, mut records) = {
            let state = self.reader.state.read().unwrap();
            state.running()?;
            let entry = &state.transactions[&id];
            let part = state.last_part(id);
            if entry.outcome() != Outcome::Active || entry.workspace().effects.is_some() || part == 0 {
                return Ok(false);
            }
            (part.checked_add(1).ok_or(Error::Exhausted)?, state.buffered_records(id))
        };
        records.push(self.encode_log(id, part, Event::Decision(Decision::Commit))?);
        let bytes = records.iter().map(Vec::len).sum();
        if records.len() > wal::MAX_APPEND_BATCH_REQUESTS || bytes > wal::MAX_APPEND_BATCH_BYTES {
            return Ok(false);
        }
        let Some(permit) = DeferredPermit::take(&self.deferred_count) else { return Ok(false) };
        let notify = Box::new(move |result| {
            drop(permit);
            notify(result)
        });
        match self.deferred.try_send(DeferredCommit { id, part, records, bytes, notify }) {
            Ok(()) => {
                *operation = TransactionOperation::Committing;
                Ok(true)
            }
            Err(TrySendError::Full(_)) => Ok(false),
            Err(TrySendError::Disconnected(_)) => Err(Error::Fenced),
        }
    }

    fn commit_durable(&self, id: TxId, part: u64) -> Result<Outcome> {
        let records = self.reader.state.read().unwrap().buffered_records(id);
        let turn = self.reserve_commit(id, part, records, |ticket| {
            let rows = Some(RowPublication { id, part, ticket });
            let turn = Arc::new(CommitTurn::default());
            (PendingCommit { rows, delivery: CommitDelivery::Wait(Arc::clone(&turn)) }, turn)
        })?;
        turn.wait_outcome()
    }

    fn enqueue_metadata(&self, id: TxId, prior_part: u64, sequence: u64,
        effects: &log::EffectBatch) -> Result<(u64, DurableCommit)> {
        let metadata = crate::metadata::project(effects);
        let mut records = log::metadata_redo(self.wal.max_log_body_size(), id, prior_part, sequence, &metadata)?;
        let metadata_records = records.len();
        let part = prior_part.checked_add(metadata_records as u64 + 1).ok_or(Error::Exhausted)?;
        let bytes = records.iter().map(Vec::len).sum::<usize>() + log::DECISION_BYTES;
        let mut buffered = self.reader.state.read().unwrap().buffered_records(id);
        if buffered.len() + records.len() + 1 > wal::MAX_APPEND_BATCH_REQUESTS
            || bytes + buffered.iter().map(Vec::len).sum::<usize>() > wal::MAX_APPEND_BATCH_BYTES
        {
            self.flush_buffered_redo(id)?;
            buffered.clear();
        }
        // A large projection can exceed the WAL queue's batch limit. Keep
        // every receipt pinned through the decision, including on WASI.
        let mut prefix = Vec::new();
        if bytes > wal::MAX_APPEND_BATCH_BYTES || records.len() >= wal::MAX_APPEND_BATCH_REQUESTS {
            for record in records.drain(..) {
                match self.append(record) {
                    Ok(receipt) => prefix.push(receipt),
                    Err(e) if prefix.is_empty() => return Err(e),
                    Err(_) => {
                        self.fence_unpublished_effects();
                        return Err(Error::Fenced);
                    }
                }
            }
        }
        buffered.extend(records);
        let ticket = self.reserve_commit(id, part, buffered, |ticket| (PendingCommit::default(), ticket))
            .inspect_err(|_| {
                // Never retry part numbers after a durable, uncommitted prefix.
                if !prefix.is_empty() { self.fence_unpublished_effects(); }
            })?;
        let (mut redo, decision) = self.check_append(ticket.wait()).map_err(|_| TxFailure::CommitUnknown)?;
        self.reader.wait_for_redo(id).map_err(|_| TxFailure::CommitUnknown)?;
        prefix.append(&mut redo);
        Ok((part, DurableCommit { decision, redo: prefix, metadata, metadata_records }))
    }

    fn reserve_commit<T>(
        &self,
        id: TxId,
        part: u64,
        mut records: Vec<Vec<u8>>,
        register: impl FnOnce(TrackedAppendBatch) -> (PendingCommit, T),
    ) -> Result<T> {
        let serial = self.reader.state.read().unwrap().transactions[&id].workspace().serial.clone();
        let payload = self.encode_log(id, part, Event::Decision(Decision::Commit))?;
        let result = {
            let _admission = self.commit_admission.lock().unwrap();
            if let Some(serial) = serial {
                serial.admit()?;
            }
            let on_error = |error| self.handle_append_error(error);
            let ticket = if records.is_empty() {
                self.enqueue(payload, 0, on_error)?.into()
            } else {
                records.push(payload);
                self.submit_append(|wal| wal.submit_owned_batch_for_apply(records), on_error)?
            };
            let mut pending = self.publisher.pending.lock().unwrap();
            // Retirement may fence the engine after a durable reservation was accepted.
            if self.reader.fenced.load(Ordering::Acquire) {
                return Err(TxFailure::CommitUnknown.into());
            }
            let lsn = ticket.position().lsn;
            let (entry, result) = register(ticket);
            let wake = pending.is_empty() && entry.rows.is_some();
            pending.insert(lsn, entry);
            if wake {
                self.publisher.ready.notify_one();
            }
            result
        };
        Ok(result)
    }

    fn wait_for_commit(
        &self,
        lsn: u64,
    ) -> Result<(MutexGuard<'_, PendingCommits>, RwLockWriteGuard<'_, State>)> {
        let mut pending = self.publisher.pending.lock().unwrap();
        if pending.first_key_value().map(|(&head, _)| head) != Some(lsn) {
            let turn = pending.get(&lsn).ok_or(Error::Outcome(TxFailure::CommitUnknown))?.delivery.waiter()?;
            drop(pending);
            if !matches!(turn.wait(), CommitStatus::Head) {
                return Err(TxFailure::CommitUnknown.into());
            }
            pending = self.publisher.pending.lock().unwrap();
            if pending.first_key_value().map(|(&head, _)| head) != Some(lsn) {
                return Err(TxFailure::CommitUnknown.into());
            }
        }
        let state = self.reader.state.write().unwrap();
        state.running().map_err(|_| TxFailure::CommitUnknown)?;
        Ok((pending, state))
    }

    fn publish_commit(
        &self,
        id: TxId,
        part: u64,
        apply: DurableCommit,
        effects: &[StorageEffect<Box<[u8]>>],
    ) -> Result<Outcome> {
        let receipt = apply.decision.position();
        let (mut pending, mut state) = self.wait_for_commit(receipt.lsn)?;
        let outcome = state.publish_rows(id, part, &apply, effects);
        let retired = release_decision_resources(&self.deadlines, &mut state, id, outcome, WaitEnd::Cancelled);
        drop(state);
        drop(retired);
        if apply.decision.mark_applied_with(apply.redo).is_err() {
            self.publisher.fence_pending(&mut pending);
            return Err(TxFailure::CommitUnknown.into());
        }
        pending.pop_first();
        self.publisher.wake_head(&pending);
        drop(pending);
        tracing::debug!(tx_id = id.0, scn = receipt.scn, lsn = receipt.lsn, "transaction committed");
        Ok(outcome)
    }

    fn append(&self, payload: Vec<u8>) -> Result<DurableApply> {
        let ticket = self.enqueue(payload, 0, |error| self.handle_append_error(error))?;
        self.check_append(ticket.wait())
    }

    fn enqueue(
        &self,
        payload: Vec<u8>,
        reference_scn: u64,
        on_wal_error: impl FnOnce(wal::Error) -> Error,
    ) -> Result<TrackedAppend> {
        self.submit_append(|wal| wal.submit_owned_for_apply(payload, reference_scn), on_wal_error)
    }

    fn submit_append<T>(
        &self,
        submit: impl FnOnce(&Stream) -> std::result::Result<T, wal::Error>,
        on_wal_error: impl FnOnce(wal::Error) -> Error,
    ) -> Result<T> {
        // A retired engine cannot submit to a WAL reopened by a new owner.
        let submission = {
            let _lifetime = self.append_lifetime.read().unwrap();
            self.reader.state.read().unwrap().running()?;
            submit(&self.wal)
        };
        submission.map_err(on_wal_error)
    }

    fn check_append<T>(&self, result: std::result::Result<T, wal::Error>) -> Result<T> {
        result.map_err(|error| self.handle_append_error(error))
    }

    fn handle_append_error(&self, error: wal::Error) -> Error {
        if error != wal::Error::LocalAppendDisabled {
            self.fence_unpublished_effects();
        }
        Error::Wal(error)
    }

    fn fence_unpublished_effects(&self) {
        let mut pending = self.publisher.pending.lock().unwrap();
        self.publisher.fence_pending(&mut pending);
    }

    fn finish_replay(&self) -> Result<()> {
        let pending = {
            let mut state = self.reader.state.write().unwrap();
            let pending: Vec<_> = state
                .transactions
                .active_entries()
                .map(|(&id, entry)| (id, Arc::clone(&entry.visibility)))
                .collect();
            // A promoted engine must skip the unused suffix of the last durable ID reservation.
            state.live.highest_completed = state.reserved_until;
            state.live.last_id.store(state.reserved_until, Ordering::Relaxed);
            state.live.undecided.store(pending.len(), Ordering::Relaxed);
            pending
        };
        for (id, visibility) in pending {
            let tx = self.handle(id, Isolation::ReadCommitted, false, None, TransactionOperation::Idle, visibility);
            self.abort(&tx)?;
        }
        Ok(())
    }
}
