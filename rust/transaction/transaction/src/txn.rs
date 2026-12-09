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

mod reclamation;
use reclamation::{DeferredEviction, PendingPublication, PhysicalReadPins};

mod parallel;
mod directory;
pub(crate) use directory::TransactionDirectory;
mod lock_waits;

use lock_waits::{LockWaits, WaitEnd};
pub use lock_waits::LockRelease;

mod object_locks;
pub use object_locks::{
    HeldObjectLock, LockObject, ObjectLock, ObjectLockAction, ObjectLockKind, ObjectLockMode, ObjectLockOwner,
};
pub(crate) use object_locks::{OBJECT_LOCK_SIZE, ObjectLockUpdate};

#[cfg(feature = "cxx-bridge")]
pub(crate) enum ObjectLockActivity {
    Durable(HeldObjectLock),
    Transaction { object: LockObject, mode: ObjectLockMode, transaction: TxId },
}

pub use parallel::{ParallelLaunch, ParallelLockWait, ParallelStatement, PartitionWriteBranch, WriteBranch};
use parallel::{BranchRead, ParallelScope};

use std::{
    collections::{BTreeMap, BTreeSet, btree_map::Entry},
    num::NonZeroU64,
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

#[cfg(any(test, feature = "cxx-bridge"))]
use crate::change_stream::{ChangeCheckpoint, ChangeStream};

use crate::{
    checkpoint::{Checkpoint, CommittedTablet, FrozenCheckpoint, FrozenTablet},
    log::{self, Event},
    mvcc::{
        BorrowedScanPage, Dml, FrozenTabletRow, Mutation, OwnedScanRow, PointChange,
        Rows, ScanBorrowTracker, ScanChange, ScanPage, ScanPageRow, ScanRange, TabletId,
        TabletRowsExport, VisibleVersion,
    },
    StorageEffect,
};

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct TxId(pub u64);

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

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Error {
    InvalidHandle,
    InvalidSavepoint,
    InvalidSavepointName,
    InvalidSnapshot,
    SnapshotNotYetReadable,
    SnapshotExpired,
    InvalidStatement,
    RollbackRequired,
    /// A submitted commit could not be confirmed before this engine stopped publishing.
    CommitUnknown,
    InvalidVersion,
    InvalidBatch,
    InvalidLog,
    InvalidCheckpoint,
    ReplayIncomplete,
    EffectsPending,
    AdmissionClosed,
    Conflict,
    Deadlock,
    StaleWrite,
    StaleSchema,
    /// Zero-based position of the conflicting row in the input insert batch.
    DuplicateKey { row: usize },
    ReadOnly,
    PhysicalMergeRequired,
    Finished,
    TimedOut,
    Fenced,
    Exhausted,
    Wal(wal::Error),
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

/// The Tablet and table schema used to plan a write or a row lock.
#[derive(Clone, Copy, Debug)]
pub struct WriteTarget {
    pub tablet: TabletId,
    pub schema_version: Option<NonZeroU64>,
}

/// The boundary before which Tablet writers must have decided.
#[derive(Clone, Copy, Debug)]
pub enum TabletWriteBarrier {
    Schema(NonZeroU64),
    Version(u64),
}

impl From<TabletId> for WriteTarget {
    fn from(tablet: TabletId) -> Self {
        Self { tablet, schema_version: None }
    }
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
    DeadlockVictim,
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
    deadline: Option<Instant>,
    operation: Arc<OperationHandle>,
}

impl Transaction {
    fn lock_operation(&self) -> Result<MutexGuard<'_, TransactionOperation>> {
        let operation = self.lock_for_rollback()?;
        match *operation {
            TransactionOperation::DeadlockVictim => Err(Error::Deadlock),
            TransactionOperation::RollbackRequired => Err(Error::RollbackRequired),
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

    pub fn is_read_only(&self) -> bool {
        self.read_only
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
            return Err(Error::TimedOut);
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
    _reservation: Arc<SnapshotReservation>,
}

/// Stable owner of a durable committed read, such as a catalog task ID.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct SnapshotId(pub NonZeroU64);

/// Stable owner of a write reservation that outlives its admitting transaction.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct WriteReservationId(pub NonZeroU64);

impl Snapshot {
    pub fn version(&self) -> u64 {
        self.view.version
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
    pub fn committed_rows_since(&self, earlier: &Snapshot, tablet: TabletId) -> Result<crate::CommittedRows> {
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
        Ok(crate::CommittedRows::new(export, lower, through))
    }

    /// Check whether the pinned physical tables cover every row visible to this read.
    pub(crate) fn can_read_physical_only(&self, tablet: TabletId, coverage: Option<crate::TabletPublication>) -> Result<bool> {
        let check = || {
            let state = self.handles.reader.state.read().unwrap();
            self.handles.reader.validate_snapshot(&state, self)?;
            state.require_physical_coverage(tablet, coverage)?;
            Ok(self.version() <= state.latest_version && !state.rows.contains_tablet(tablet))
        };
        if self.statement.is_some() || self.branch.is_some()
            || self.view.transaction.is_some_and(|own| own.sequence != 0)
            || !self._reservation.current.load(Ordering::Acquire)
        {
            return check();
        }
        // Once a tablet is empty at this published version, only a later
        // commit can add a visible row for a reader without writes. Continue
        // to validate the caller and its exact pinned physical coverage.
        struct Certificates {
            domain: Weak<Reader>,
            tablets: [Option<(TabletId, u64, Option<crate::TabletPublication>)>; 64],
        }
        thread_local! {
            static CERTIFICATES: std::cell::RefCell<Certificates> = const {
                std::cell::RefCell::new(Certificates { domain: Weak::new(), tablets: [None; 64] })
            };
        }
        CERTIFICATES.with_borrow_mut(|cache| {
            if cache.domain.as_ptr() != Arc::as_ptr(&self.handles.reader) {
                cache.domain = Arc::downgrade(&self.handles.reader);
                cache.tablets.fill(None);
            }
            let key = (tablet, self.version(), coverage);
            let index = tablet.0 as usize % cache.tablets.len();
            if cache.tablets[index] == Some(key) {
                if self.handles.reader.fenced.load(Ordering::Acquire) { return Err(Error::Fenced); }
                self.validate_view()?;
                return Ok(true);
            }
            let empty = check()?;
            if empty { cache.tablets[index] = Some(key); }
            Ok(empty)
        })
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
        Ok(entry.visibility.visible_version(transaction, sequence, self.snapshot.view_for(self.tablet)))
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
        if range.is_empty()? {
            return Ok((0, true));
        }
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
        state.rows.count_uncovered_row_delta(
            self.tablet, self.snapshot.view_for(self.tablet), coverage, version_budget,
        )
    }

    /// Poll another page over the same pinned physical tables.
    pub fn scan_changes(&self, range: ScanRange<'_>) -> Result<Vec<ScanChange>> {
        self.scan_page(range).map(ScanPage::into_changes)
    }

    /// Return ordered overlay mutations, retaining physical predecessor bounds.
    pub fn scan_point_changes(&self, range: ScanRange<'_>) -> Result<Vec<(Vec<u8>, PointChange)>> {
        let page = self.scan_borrowed_page(range)?;
        Ok(page.rows.iter().map(|row| {
            let change = PointChange {
                value: row.value().map(<[u8]>::to_vec),
                is_delta: row.delta_base.is_some(),
                base_version: row.delta_base.map_or(0, |base| base.version),
                base_sequence: row.delta_base.map_or(0, |base| base.sequence),
                version: row.version,
            };
            (row.key().to_vec(), change)
        }).collect())
    }

    pub(crate) fn scan_page(&self, range: ScanRange<'_>) -> Result<ScanPage> {
        self.snapshot.handles.reader.scan_page(&self.snapshot, self.tablet, range, self.coverage)
    }

    pub(crate) fn scan_owned_page(&self, range: ScanRange<'_>) -> Result<Vec<OwnedScanRow>> {
        self.snapshot.handles.reader.scan_owned_page(&self.snapshot, self.tablet, range, self.coverage)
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
            Err(Error::TimedOut)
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
            .ok_or(Error::InvalidSavepoint)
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
    name: Option<Box<[u8]>>,
}

#[derive(Default)]
struct Savepoints {
    boundaries: BTreeMap<u64, SavepointEntry>,
    invalid_views: BTreeMap<u64, u64>,
    scopes: Vec<u64>,
    view_clock: u64,
}

impl Savepoints {
    fn named_point(&self, name: &[u8]) -> Option<u64> {
        let start = self.scopes.last().copied().unwrap_or(0);
        self.boundaries
            .range(start..)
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
    handle_live: AtomicBool,
    state: AtomicU8,
    commit_version: AtomicU64,
    buffered_rows: AtomicU64,
    pub(crate) resident_rows: AtomicUsize,
    undo: OnceLock<Box<RwLock<BTreeMap<u64, u64>>>>,
}

impl Default for TxVisibility {
    fn default() -> Self {
        Self {
            state: AtomicU8::new(0),
            handle_live: AtomicBool::new(false),
            commit_version: AtomicU64::new(0),
            buffered_rows: AtomicU64::new(0),
            resident_rows: AtomicUsize::new(0),
            undo: OnceLock::new(),
        }
    }
}

impl TxVisibility {
    const ACTIVE: u8 = 0;
    const ABORTED: u8 = 1;
    const COMMITTED: u8 = 2;

    pub(crate) fn outcome(&self) -> Outcome {
        match self.state.load(Ordering::Acquire) {
            Self::ACTIVE => Outcome::Active,
            Self::ABORTED => Outcome::Aborted,
            Self::COMMITTED => Outcome::Committed {
                version: self.commit_version.load(Ordering::Relaxed),
            },
            _ => unreachable!(),
        }
    }

    pub(crate) fn publish(&self, outcome: Outcome) {
        let state = match outcome {
            Outcome::Active => panic!("cannot republish an active transaction"),
            Outcome::Aborted => Self::ABORTED,
            Outcome::Committed { version } => {
                self.commit_version.store(version, Ordering::Relaxed);
                Self::COMMITTED
            }
        };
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
    client_id: u32,
    explicit: bool,
    read_only: bool,
    deadline: Option<Instant>,
    effects: Option<Arc<log::EffectBatch>>,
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

impl Default for TxEntry {
    fn default() -> Self {
        Self {
            visibility: Arc::new(TxVisibility::default()),
            part: 0,
            sequence: 0,
            end_scn: None,
            workspace: OnceLock::new(),
        }
    }
}

impl TxEntry {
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
type RowLocks = BTreeMap<TabletId, BTreeMap<Arc<[u8]>, TxId>>;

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
            match row.dml {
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

#[derive(Default)]
struct ActiveWriter {
    tablets: BTreeMap<TabletId, ActiveTabletWrite>,
    first_lsn: Option<u64>,
    buffered_redo: Option<Arc<Mutex<log::RedoBuffer>>>,
    dml_stats: Vec<DmlDelta>,
}

const MAX_REDO_BUFFER_BUDGET: usize = 4 * 1024 * 1024;

#[derive(Clone, Copy)]
struct ActiveTabletWrite {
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
    pub discarded_versions: BTreeMap<TabletId, u64>,
    pub physical_dependencies: BTreeMap<TabletId, crate::TabletPublication>,
    pub retired_tablets: BTreeMap<TabletId, u64>,
    pub write_schema_versions: BTreeMap<TabletId, NonZeroU64>,
    pub held_snapshots: BTreeMap<SnapshotId, u64>,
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
    current_read_pins: [OnceLock<Arc<SnapshotReservation>>; SNAPSHOT_SHARDS],
    pending_publications: BTreeMap<TabletId, PendingPublication>,
    deferred_evictions: BTreeMap<TabletId, DeferredEviction>,
    selected_checkpoint_tablets: Vec<TabletId>,
    selected_checkpoint_generation: u64,
    row_locks: RowLocks,
    locks_by_transaction: BTreeMap<TxId, Vec<RowLockKey>>,
    schema_locks: BTreeMap<TxId, BTreeMap<SchemaResource, SchemaLockMode>>,
    buffered_redo_bytes: AtomicUsize,
    committed_dml_stats: BTreeMap<TabletId, DmlCounts>,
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
    fn last_part(&self, id: TxId) -> u64 {
        let writer = self.transactions[&id].workspace().writer.lock().unwrap();
        let buffered = writer.buffered_redo.as_ref();
        self.transactions[&id].part + buffered.map_or(0, |redo| redo.lock().unwrap().records as u64)
    }

    fn buffered_records(&self, id: TxId) -> Vec<Vec<u8>> {
        self.transactions[&id].workspace().writer.lock().unwrap().buffered_redo.as_ref()
            .map(|redo| redo.lock().unwrap().iter().map(|(_, record)| record.to_vec()).collect()).unwrap_or_default()
    }

    fn confirm_buffered_redo(&mut self, id: TxId, applied: &[DurableApply]) {
        let writer = self.transactions.get_mut(&id).unwrap().workspace_mut().writer.get_mut().unwrap();
        let buffer = writer.buffered_redo.take().unwrap();
        let redo = buffer.lock().unwrap();
        debug_assert_eq!(applied.len(), redo.records);
        self.live.buffered_redo_bytes.fetch_sub(redo.capacity(), Ordering::Relaxed);
        writer.first_lsn.get_or_insert(applied[0].position().lsn);
        for ((tablet, _), receipt) in redo.iter().zip(applied) {
            writer.tablets.get_mut(&tablet).unwrap().first_version.get_or_insert(receipt.position().scn);
        }
        let entry = self.transactions.get_mut(&id).unwrap();
        entry.part += redo.records as u64;
        entry.sequence += entry.visibility.buffered_rows.swap(0, Ordering::AcqRel);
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

    fn check_write_admission(&self, tx: &Transaction, target: WriteTarget) -> Result<()> {
        let tablet = target.tablet;
        if self.retired_tablets.contains_key(&tablet) {
            return Err(Error::StaleWrite);
        }
        if self.held_write_reservations.contains_key(&tablet)
            || self.live.tablet_write_reservations.contains_key(&tablet)
            || self.tablet_object_lock_conflicts(tx.id, tablet, ObjectLockMode::RowExclusive)
        {
            return Err(Error::Conflict);
        }
        if self.write_schema_versions.get(&tablet).is_some_and(|&minimum| target.schema_version < Some(minimum)) {
            return Err(Error::StaleSchema);
        }
        Ok(())
    }

    fn check_write_keys<'a>(
        &self,
        tx: &Transaction,
        target: WriteTarget,
        mut keys: impl Iterator<Item = &'a [u8]> + Clone,
        statement_version: Option<u64>,
    ) -> Result<()> {
        self.check_write_admission(tx, target)?;
        let tablet = target.tablet;
        let locks = self.live.row_locks.get(&tablet);
        if keys.clone().any(|key| {
            locks
                .and_then(|locks| locks.get(key))
                .is_some_and(|&owner| owner != tx.id)
                || self
                    .rows
                    .latest_writer(tablet, key)
                    .is_some_and(|(writer, outcome)| {
                        writer != tx.id && !matches!(outcome, Outcome::Committed { .. })
                    })
        }) {
            return Err(Error::Conflict);
        }

        let read_version = statement_version.or_else(|| {
            if tx.isolation == Isolation::RepeatableRead {
                self.transactions[&tx.id].read_state().version()
            } else {
                None
            }
        });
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
                return Err(Error::StaleWrite);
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
        if self.retired_tablets.contains_key(&tablet) {
            return Err(Error::StaleWrite);
        }
        let lock_mode = if advancing_write_schema {
            ObjectLockMode::RowExclusive
        } else {
            ObjectLockMode::Exclusive
        };
        // A schema floor can advance while a durable reservation already excludes DML.
        if (!advancing_write_schema && self.held_write_reservations.contains_key(&tablet))
            || self.live.tablet_write_reservations.get(&tablet).is_some_and(|reservation| reservation.owner != owner)
            || self.transactions.active_entries().any(|(_, e)| e.workspace().writer.lock().unwrap().tablets.contains_key(&tablet))
            || self.live.row_locks.get(&tablet).is_some_and(|locks| !locks.is_empty())
            || self.tablet_object_lock_conflicts(owner, tablet, lock_mode)
        {
            return Err(Error::Conflict);
        }
        Ok(())
    }

    fn write_blocker(&self, tx: TxId, tablet: TabletId, keys: &[&[u8]]) -> Option<TxId> {
        if let Some(reservation) = self.live.tablet_write_reservations.get(&tablet) {
            return (reservation.owner != tx).then_some(reservation.owner);
        }
        let locks = self.live.row_locks.get(&tablet);
        keys.iter().find_map(|key| {
            locks
                .and_then(|locks| locks.get(*key).copied())
                .filter(|&holder| holder != tx)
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
            include_pending.then_some(&self.transactions),
            self.published_writes(tablet),
            sparse_history,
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
        if self.discarded_versions.get(&tablet).is_some_and(|&discarded| lower_exclusive < discarded) {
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
                && !self.live.row_locks.get(&tablet_id).is_some_and(|locks| locks.values().any(|&owner| owner == tx))
                && !self.live.transient_object_locks.get(&tx).is_some_and(|locks| {
                    locks.iter().any(|&(object, mode)| object == tablet && mode.covers(requested))
                }))
    }

    fn check_live_object_locks(&self, tx: TxId, object: LockObject, mode: ObjectLockMode) -> Result<()> {
        if object.kind == ObjectLockKind::Tablet {
            let tablet = TabletId(object.id.get());
            if self.held_write_reservations.contains_key(&tablet)
                || self.live.tablet_write_reservations.get(&tablet).is_some_and(|reservation| reservation.owner != tx)
                || (!mode.compatible(ObjectLockMode::RowExclusive)
                    && (self.transactions.active_entries().any(|(&owner, e)| owner != tx && e.workspace().writer.lock().unwrap().tablets.contains_key(&tablet))
                        || self.live.row_locks.get(&tablet).is_some_and(|locks| locks.values().any(|&owner| owner != tx))))
            {
                return Err(Error::Conflict);
            }
        }
        if self.live.transient_object_locks.iter().any(|(&owner, locks)| {
            owner != tx && locks.iter().any(|&(held, current)| held == object && !mode.compatible(current))
        }) {
            return Err(Error::Conflict);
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
                    return Err(Error::Conflict);
                }
            }
            for (owner, pending) in self.pending_object_locks() {
                if pending.locks_for(lock.object).any(|other| match (update.action, pending.action) {
                    (Acquire, Acquire) => lock.conflicts(other),
                    (Acquire, Release) | (Release, Acquire) | (Release, Release) => {
                        owner != tx && lock == other
                    }
                }) {
                    return Err(Error::Conflict);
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
        self.transactions.decide(tx, part, outcome, NonZeroU64::new(version));
        if decision != Decision::Commit {
            return outcome;
        }
        if self.latest_version != version {
            for slot in &mut self.live.current_read_pins {
                if let Some(pin) = slot.take() {
                    pin.current.store(false, Ordering::Release);
                }
            }
        }
        self.latest_version = version;
        if let Some(catalog_version) = effects.iter().filter_map(StorageEffect::schema_version).max() {
            self.catalog_version = self.catalog_version.max(catalog_version.get());
        }
        for effect in effects {
            if let Some(update) = effect.object_lock_update() {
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
                            self.held_write_reservations.insert(tablet, owner);
                        }
                    }
                } else {
                    self.held_write_reservations.retain(|_, current| *current != owner);
                }
            }
            match effect.snapshot_retention() {
                Some(log::SnapshotRetention::Hold(id)) => {
                    self.held_snapshots.entry(id).or_insert(version);
                }
                Some(log::SnapshotRetention::Release(id)) => {
                    self.held_snapshots.remove(&id);
                }
                None => {}
            }
            if let Some(tablets) = effect.removed_tablets() {
                for tablet in tablets {
                    self.live.deferred_evictions.remove(&tablet);
                    self.retired_tablets.entry(tablet).or_insert(version);
                    self.held_write_reservations.remove(&tablet);
                    self.write_schema_versions.remove(&tablet);
                }
            } else if let (Some(schema_version), Some(tablets)) =
                (effect.write_schema_version(), effect.reserved_tablets())
            {
                for tablet in tablets.filter(|tablet| !self.retired_tablets.contains_key(tablet)) {
                    self.write_schema_versions
                        .entry(tablet)
                        .and_modify(|minimum| *minimum = (*minimum).max(schema_version))
                        .or_insert(schema_version);
                }
            }
        }
        outcome
    }

    fn release_row_locks(&mut self, tx: TxId, retained: usize) -> bool {
        let Entry::Occupied(mut held) = self.live.locks_by_transaction.entry(tx) else {
            debug_assert_eq!(retained, 0);
            return false;
        };
        let released = retained < held.get().len();
        for (tablet, key) in held.get_mut().drain(retained..) {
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
        held.retain(|key| !discarded.contains(key));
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
        let owner = locks.get_mut().remove(key);
        debug_assert_eq!(owner, Some(tx));
        if locks.get().is_empty() {
            locks.remove();
        }
    }
}

#[cfg(test)]
type CommitHook = Arc<dyn Fn(TxId) + Send + Sync>;
#[cfg(test)]
type AppendHook = Arc<dyn Fn() + Send + Sync>;

pub struct Reader {
    owner: Arc<()>,
    pub(crate) state: Arc<RwLock<State>>,
    snapshots: Arc<SnapshotReservations>,
    physical_read_pins: PhysicalReadPins,
    fenced: AtomicBool,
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
        state.live.selected_checkpoint_tablets = state.physical_dependencies.keys().copied().collect();
        let physical_read_pins = PhysicalReadPins::from_state(&state);
        let fenced = AtomicBool::new(state.live.fenced);
        Arc::new(Self {
            owner: Arc::new(()),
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
    ) -> Result<crate::CommittedRows> {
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
        Ok(crate::CommittedRows::new(export, lower, through))
    }

    fn make_snapshot(self: &Arc<Self>, state: &State, view: ReadView, transaction: Option<&TxEntry>) -> Snapshot {
        debug_assert_eq!(view.transaction.is_some(), transaction.is_some());
        Snapshot {
            handles: SnapshotHandles::Owned(SnapshotAccess {
                reader: Arc::clone(self),
                transaction: transaction.map(|entry| SnapshotTransaction {
                    visibility: Arc::clone(&entry.visibility),
                    read: Arc::clone(&entry.workspace().read),
                }),
            }),
            view,
            statement: None,
            branch: None,
            _reservation: if view.version == state.latest_version {
                // The current frontier is already retained. Publication drops this
                // owner while outstanding statements retain their own references.
                let shard = SNAPSHOT_SHARD.with(|shard| *shard);
                Arc::clone(state.live.current_read_pins[shard]
                    .get_or_init(|| {
                        let pin = self.snapshots.reserve(view.version);
                        pin.current.store(true, Ordering::Relaxed);
                        pin
                    }))
            } else {
                self.snapshots.reserve(view.version)
            },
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
        let view = snapshot.view_for(tablet);
        keys.iter().map(|key| state.rows.get(tablet, view, key)).collect()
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
        let view = snapshot.view_for(tablet);
        keys.iter().map(|key| state.rows.point_change(tablet, view, key, coverage, projection))
            .collect::<Result<_>>().map(Some)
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
        if range.is_empty()? {
            return Ok(BorrowedScanPage {
                rows: Vec::new(),
                _borrow: ScanPageBorrow::new(Arc::clone(&self.state), state.rows.scan_borrow_tracker()),
            });
        }
        let borrow = ScanPageBorrow::new(Arc::clone(&self.state), state.rows.scan_borrow_tracker());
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
        if range.is_empty()? {
            return Ok(Vec::new());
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
            Self::Callback(_) => Err(Error::CommitUnknown),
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
            CommitStatus::Fenced => Err(Error::CommitUnknown),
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
    receipt: RowCommitReceipt,
}

enum RowCommitReceipt {
    Queued(TrackedAppendBatch),
    #[cfg(test)]
    Observed(DurableCommit),
}

impl RowCommitReceipt {
    fn is_complete(&self) -> bool {
        match self {
            Self::Queued(ticket) => ticket.is_complete(),
            #[cfg(test)]
            Self::Observed(_) => true,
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
    state.live.object_lock_transactions.remove(&id);
    state.live.transient_object_locks.remove(&id);
    let entry = state.transactions.get_mut(&id).unwrap();
    entry.sequence += entry.visibility.buffered_rows.swap(0, Ordering::AcqRel);
    let mut retired = entry.workspace.take();
    if let Some(workspace) = retired.as_mut() {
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
        outstanding.fetch_update(Ordering::Relaxed, Ordering::Relaxed, |count| {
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
    #[cfg(test)]
    before_mark_applied: Arc<Mutex<Option<CommitHook>>>,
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
            callback(Err(Error::CommitUnknown));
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
                    let rows = Some(RowPublication { id, part, receipt: RowCommitReceipt::Queued(ticket) });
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
            notify(Err(Error::CommitUnknown));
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
            return Err(Error::CommitUnknown);
        }
        let mut following = Vec::new();
        for entry in pending.values_mut().skip(1).take(MAX_PUBLICATION_BATCH - 1) {
            if !entry.rows.as_ref().is_some_and(|rows| rows.receipt.is_complete()) {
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
        state.running().map_err(|_| Error::CommitUnknown)?;
        let mut receipts = Vec::new();
        let mut completed = Vec::with_capacity(ready.len());
        for (id, part, mut apply) in ready {
            let position = apply.decision.position();
            let outcome = state.apply_decision::<&[u8]>(id, part, Decision::Commit, position.scn, &[]);
            retired.extend(release_decision_resources(&self.deadlines, &mut state, id, outcome, WaitEnd::Cancelled));
            receipts.append(&mut apply.redo);
            receipts.push(apply.decision);
            completed.push((id, outcome));
        }
        drop(state);
        drop(retired);
        #[cfg(feature = "cxx-bridge")]
        crate::bridge::before_wal_mark_applied();
        #[cfg(test)]
        if let Some(callback) = self.before_mark_applied.lock().unwrap().clone() {
            for &(id, _) in &completed {
                callback(id);
            }
        }
        let decision = receipts.pop().expect("the publication head has a durable decision");
        let marked = decision.mark_applied_with(receipts);
        pending = self.pending.lock().unwrap();
        if marked.is_err() {
            return Err(Error::CommitUnknown);
        }
        if pending.first_key_value().map(|(&head, _)| head) != Some(lsn) {
            return Err(Error::CommitUnknown);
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
        let apply = match rows.receipt {
            RowCommitReceipt::Queued(ticket) => {
                let (redo, decision) = ticket.wait().map_err(|_| Error::CommitUnknown)?;
                #[cfg(test)]
                crate::tests::crash_after_durable_commit();
                DurableCommit { decision, redo }
            }
            #[cfg(test)]
            RowCommitReceipt::Observed(apply) => apply,
        };
        Ok((rows.id, rows.part, apply))
    }
}

pub struct Engine {
    reader: Arc<Reader>,
    wal: Stream,
    append_lifetime: Arc<RwLock<()>>,
    redo_buffer_budget: AtomicUsize,
    reserve_ids: Mutex<()>,
    checkpoint_generation: AtomicU64,
    deadlines: Arc<DeadlineQueue>,
    // Reservation and queue registration share one order, independent of publication.
    commit_admission: Arc<Mutex<()>>,
    publisher: Arc<CommitPublisher>,
    deferred: SyncSender<DeferredCommit>,
    deferred_count: Arc<AtomicUsize>,
    #[cfg(test)]
    pub(crate) before_publish: Mutex<Option<CommitHook>>,
    #[cfg(test)]
    pub(crate) before_row_install: Mutex<Option<CommitHook>>,
    #[cfg(test)]
    pub(crate) before_row_wait: Mutex<Option<CommitHook>>,
    #[cfg(test)]
    pub(crate) before_mark_applied: Arc<Mutex<Option<CommitHook>>>,
    #[cfg(test)]
    pub(crate) before_enqueue: Mutex<Option<AppendHook>>,
}

impl Drop for Engine {
    fn drop(&mut self) {
        if self.deferred_count.load(Ordering::Relaxed) != 0 {
            self.fence_unpublished_effects();
        }
        self.publisher.stop();
        self.deadlines.stop();
        self.state.write().unwrap().live.lock_waits.wake_all();
    }
}

/// Result of a storage-aware commit.
#[must_use]
pub enum CommitProgress {
    Published(u64),
    Install(EffectCommit),
}

/// Failure while processing the effects of a durable WAL record.
#[derive(Debug)]
pub enum EffectCommitError<E> {
    Install(E),
    Transaction(Error),
}

/// Durable commit awaiting installation of its storage effects.
#[must_use]
pub struct EffectCommit {
    engine: Arc<Engine>,
    transaction: TxId,
    part: u64,
    operation: Arc<OperationHandle>,
    apply: Option<DurableCommit>,
    effects: Arc<log::EffectBatch>,
}

struct DurableCommit {
    decision: DurableApply,
    redo: Vec<DurableApply>,
}

impl EffectCommit {
    #[cfg(feature = "cxx-bridge")]
    pub(crate) fn reader(&self) -> &Arc<Reader> {
        self.engine.reader()
    }

    pub fn version(&self) -> u64 {
        self.apply.as_ref().unwrap().decision.position().scn
    }

    pub fn lsn(&self) -> u64 {
        self.apply.as_ref().unwrap().decision.position().lsn
    }

    /// The last published row version before this durable decision.
    pub fn source_version(&self) -> u64 {
        self.engine.reader.state.read().unwrap().latest_version
    }

    /// A committed source view predating this effect's durable decision.
    pub fn source_snapshot(&self, version: u64) -> Result<Snapshot> {
        if version == 0 || version >= self.version() {
            return Err(Error::InvalidVersion);
        }
        self.engine.reader.snapshot_at(version)
    }

    pub fn effects(&self) -> &[StorageEffect<Box<[u8]>>] {
        self.effects.as_slice()
    }

    /// Export the source versions required by this effect before publishing it.
    /// The storage caller supplies the lower boundary of its durable history.
    pub fn committed_source_rows(
        &self,
        tablet: TabletId,
        lower_exclusive: u64,
        through: u64,
    ) -> Result<Vec<FrozenTabletRow>> {
        self.engine.reader.effect_source_rows(self.version(), tablet, lower_exclusive, through)
    }

    pub fn stream_source_rows(
        &self, tablet: TabletId, lower: u64, through: u64,
    ) -> Result<crate::CommittedRows> {
        self.engine.reader.stream_effect_source_rows(self.version(), tablet, lower, through)
    }

    /// Install the physical effects before making the commit visible. An
    /// installation error leaves the durable decision for recovery.
    pub fn install<E>(
        self,
        install: impl FnOnce(&Self) -> std::result::Result<(), E>,
    ) -> std::result::Result<u64, EffectCommitError<E>> {
        install(&self).map_err(EffectCommitError::Install)?;
        self.publish().map_err(EffectCommitError::Transaction)
    }

    /// Acknowledge that the effects are installed durably at `version()`.
    pub fn publish(mut self) -> Result<u64> {
        let apply = self.apply.take().unwrap();
        let result = self.engine.publish_commit(self.transaction, self.part, apply, self.effects.as_slice());
        if result.is_err() {
            self.engine.fence_unpublished_effects();
        } else {
            *self.operation.state.lock().unwrap() = TransactionOperation::Idle;
        }
        match result? {
            Outcome::Committed { version } => Ok(version),
            _ => unreachable!(),
        }
    }
}

impl Drop for EffectCommit {
    fn drop(&mut self) {
        if self.apply.is_some() {
            self.engine.fence_unpublished_effects();
        }
    }
}

impl Deref for Engine {
    type Target = Reader;

    fn deref(&self) -> &Reader {
        &self.reader
    }
}

impl Engine {
    #[cfg(feature = "cxx-bridge")]
    pub(crate) fn reader(&self) -> &Arc<Reader> {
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
        const RECLAIM_VERSIONS_PER_CHECKPOINT: usize = 4_096;

        let (through, closed) = {
            let mut state = self.state.write().unwrap();
            state.running()?;
            state.transactions.prepare_outcome_sweep()
        };
        drop(closed);
        if let Some(through) = through {
            let mut from = TxId(0);
            loop {
                let (next, expired) = {
                    let mut state = self.state.write().unwrap();
                    state.running()?;
                    state.transactions.collect_expired(from, through, oldest_pending)
                };
                drop(expired);
                let Some(next) = next else { break };
                from = next;
            }
        }
        let frozen = {
            let state = self.state.read().unwrap();
            state.running()?;
            let position = self.wal.applied_tail().map_err(Error::Wal)?;
            let generation = self.checkpoint_generation.try_update(Ordering::Relaxed, Ordering::Relaxed,
                |generation| generation.checked_add(1)).map_err(|_| Error::Exhausted)? + 1;
            FrozenCheckpoint::capture(Arc::clone(&self.owner), generation, position, &state)
        };
        let image = frozen.into_checkpoint();
        let reclaimed = {
            let mut state = self.state.write().unwrap();
            state.running()?;
            let floor = state.read_floor(&self.snapshots);
            let State { rows, transactions, retired_tablets, .. } = &mut *state;
            rows.reclaim_invisible(transactions, retired_tablets, floor, RECLAIM_VERSIONS_PER_CHECKPOINT)
        };
        drop(reclaimed);
        Ok(image)
    }

    /// Record the image durably selected by the storage owner. Capture,
    /// durable selection, acknowledgment and tablet deletion must be serialized
    /// by that owner.
    pub fn acknowledge_checkpoint(&self, checkpoint: &Checkpoint) -> Result<()> {
        self.check_owner(&checkpoint.owner)?;
        let mut state = self.state.write().unwrap();
        state.running()?;
        if checkpoint.generation < state.live.selected_checkpoint_generation {
            return Err(Error::InvalidCheckpoint);
        }
        state.live.selected_checkpoint_generation = checkpoint.generation;
        state.live.selected_checkpoint_tablets.clear();
        state.live.selected_checkpoint_tablets.extend(
            checkpoint.required_publications().iter().map(|publication| publication.tablet),
        );
        Ok(())
    }

    /// Enumerate durable tablet retirements and their commit SCNs in ID order.
    pub fn next_retired_tablet(&self, after: Option<TabletId>) -> Result<Option<(TabletId, u64)>> {
        use std::ops::Bound::{Excluded, Unbounded};

        let state = self.state.read().unwrap();
        state.running()?;
        let after = after.map_or(Unbounded, Excluded);
        Ok(state.retired_tablets.range((after, Unbounded)).next().map(|(&tablet, &version)| (tablet, version)))
    }

    /// Decide whether physical GC can remove a tablet's row coverage after
    /// storage has checked that the tablet is deleted.
    pub fn can_release_tablet(&self, tablet: TabletId) -> Result<bool> {
        let state = self.state.read().unwrap();
        state.running()?;
        if state.live.selected_checkpoint_tablets.binary_search(&tablet).is_ok() {
            return Ok(false);
        }
        if let Some(&retired) = state.retired_tablets.get(&tablet) {
            return Ok(retired <= state.read_floor(&self.snapshots));
        }
        Ok(!state.physical_dependencies.contains_key(&tablet))
    }

    /// Close the WAL interval through a storage cutoff. Later commits get
    /// higher versions even when an earlier record is still being applied.
    pub fn seal_freeze_boundary(&self, minimum: u64) -> Result<()> {
        {
            self.state.read().unwrap().running()?;
        }
        if self.wal.progress().map_err(Error::Wal)?.end_scn < minimum {
            let record = log::encode(TxId(0), 0, Event::FreezeBoundary)?;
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
            let state = self.state.read().unwrap();
            state.running()?;
            if state.retained_history_floor.ok_or(Error::InvalidVersion)? >= floor {
                return Ok(());
            }
        }
        let record = log::encode(TxId(0), 0, Event::HistoryFloor(floor))?;
        let ticket = self.enqueue(record, floor, |error| self.handle_append_error(error))?;
        let apply = self.check_append(ticket.wait())?;
        {
            let mut state = self.state.write().unwrap();
            state.running()?;
            state.retained_history_floor = Some(state.retained_history_floor.unwrap_or(0).max(floor));
        }
        self.check_append(apply.mark_applied())?;
        Ok(())
    }

    /// Enumerate Tablets with transaction-owned row history after the WAL has
    /// applied through the requested cutoff. Export each Tablet with its own
    /// durable physical lower bound.
    pub fn tablets_for_freeze(&self, minimum: u64) -> Result<Vec<TabletId>> {
        let state = self.state.read().unwrap();
        state.running()?;
        if minimum != 0 && self.wal.applied_tail().map_err(Error::Wal)?.prev_scn < minimum {
            return Err(Error::Wal(wal::Error::ApplyPending));
        }
        Ok(state.rows.tablets().filter(|tablet| {
            !state.tablet_retired_at(*tablet, state.latest_version)
        }).collect())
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
        let state = self.state.read().unwrap();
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
        let state = self.state.read().unwrap();
        state.running()?;
        let position = self.applied_wal_boundary(lower_exclusive)?;
        if lower_exclusive > position.prev_scn {
            return Err(Error::InvalidVersion);
        }
        let latest_version = state.latest_version.min(position.prev_scn);
        let export = if state.can_export_tablet(tablet, lower_exclusive, latest_version, false)? {
            state.rows.committed_export(tablet)
        } else {
            None
        };
        Ok(CommittedTablet::new(
            Arc::clone(&self.owner), tablet, position, lower_exclusive, latest_version, export,
        ))
    }

    /// Read one applied WAL boundary for a future storage effect.
    pub fn applied_wal_position(&self, minimum: u64) -> Result<wal::BaseInfo> {
        self.state.read().unwrap().running()?;
        self.applied_wal_boundary(minimum)
    }

    /// Wait for pending WAL applications when the safe fallback is too old.
    pub fn wait_for_applied_wal_position(&self, minimum: u64, deadline: Instant) -> Result<wal::BaseInfo> {
        loop {
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return Err(Error::TimedOut);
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
            Err(wal::Error::ApplyPending) => self.wal.applied_segment_boundary().and_then(|position| {
                // A pending append can make the safe segment boundary older than
                // the tablet root that was published at a previously applied tail.
                if position.prev_scn < minimum {
                    Err(wal::Error::ApplyPending)
                } else {
                    Ok(position)
                }
            }),
            result => result,
        }.map_err(Error::Wal)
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
        let state = self.state.read().unwrap();
        state.running()?;
        let position = self.wal.applied_tail().map_err(Error::Wal)?;
        let latest_version = state.latest_version.min(position.prev_scn);
        if lower_exclusive > position.prev_scn {
            return Err(Error::InvalidVersion);
        }
        let rows = state.freeze_tablet_rows(tablet, lower_exclusive, latest_version, true, sparse_history)?;
        Ok(FrozenTablet::new(
            Arc::clone(&self.owner),
            tablet,
            position,
            lower_exclusive,
            latest_version,
            rows,
        ))
    }

    /// Bound private redo within the instance's existing memory budget.
    pub fn set_memory_budget(&self, bytes: usize) {
        self.redo_buffer_budget.store((bytes / 256).min(MAX_REDO_BUFFER_BUDGET), Ordering::Relaxed);
    }

    pub(crate) fn start(wal: Stream, reader: Arc<Reader>) -> Result<Self> {
        let (deferred, receiver) = mpsc::sync_channel(1024);
        let deadlines = Arc::new(DeadlineQueue::default());
        #[cfg(test)]
        let before_mark_applied = Arc::new(Mutex::new(None));
        let engine = Self {
            publisher: Arc::new(CommitPublisher {
                reader: reader.clone(),
                deadlines: Arc::clone(&deadlines),
                pending: Mutex::new(PendingCommits::new()),
                ready: Condvar::new(),
                stopped: AtomicBool::new(false),
                failed_callbacks: Mutex::new(Vec::new()),
                #[cfg(test)]
                before_mark_applied: Arc::clone(&before_mark_applied),
            }),
            reader,
            wal,
            append_lifetime: Arc::default(),
            redo_buffer_budget: AtomicUsize::new(MAX_REDO_BUFFER_BUDGET),
            reserve_ids: Mutex::new(()),
            checkpoint_generation: AtomicU64::new(0),
            deadlines,
            commit_admission: Arc::default(),
            deferred,
            deferred_count: Arc::default(),
            #[cfg(test)]
            before_publish: Mutex::new(None),
            #[cfg(test)]
            before_row_install: Mutex::new(None),
            #[cfg(test)]
            before_row_wait: Mutex::new(None),
            #[cfg(test)]
            before_mark_applied,
            #[cfg(test)]
            before_enqueue: Mutex::new(None),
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
            let state = self.state.read().unwrap();
            state.accepting()?;
            self.wal.check_local_append_enabled().map_err(Error::Wal)?;
            if let Some(id) = Self::take_reserved_id(&state) {
                let id = TxId(id.get());
                let entry = TxEntry {
                    workspace: OnceLock::from(Box::new(TransactionWorkspace {
                        client_id, explicit, read_only, deadline,
                        ..TransactionWorkspace::default()
                    })),
                    ..TxEntry::default()
                };
                // Reuse an already published read frontier if it is still current
                // at the first statement. BEGIN must neither pin nor fix an RC view.
                let reading = if isolation == Isolation::ReadCommitted {
                    SNAPSHOT_SHARD.with(|shard| state.live.current_read_pins[*shard].get()).map(|pin| {
                        (Arc::downgrade(pin), Arc::new(SnapshotAccess {
                            reader: Arc::clone(&self.reader),
                            transaction: Some(SnapshotTransaction {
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
                state.transactions.admit(id, entry);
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
            let state = self.state.read().unwrap();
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
        let mut state = self.state.write().unwrap();
        state.running()?;
        state.live.admission_closed = true;
        Ok(())
    }

    /// After closing admission, wait for both the transaction decisions and
    /// the application of their WAL records before fencing the shared stream.
    pub fn transactions_drained(&self) -> Result<bool> {
        let state = self.state.read().unwrap();
        state.running()?;
        if !state.live.admission_closed || state.live.undecided.load(Ordering::Relaxed) != 0 {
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
            let state = self.state.read().unwrap();
            state.accepting()?;
            let last = state.live.last_id.load(Ordering::Relaxed);
            if last < state.transactions.admission_limit() { return Ok(()); }
            (last, state.reserved_until)
        };
        let through = if last == reserved { reserved.saturating_add(DURABLE_ID_BLOCK) } else { reserved };
        if through <= last { return Err(Error::Exhausted); }
        let admissions = directory::Admissions::new(last, through.min(last.saturating_add(ADMISSION_PAGE)));
        let apply = if through > reserved {
            Some(self.append(log::encode(TxId(0), 0, Event::ReserveIds(through))?)?)
        } else { None };
        let mut state = self.state.write().unwrap();
        state.running()?;
        let retired = state.transactions.reserve_admissions(admissions);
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
            owner: Arc::clone(&self.owner),
            id,
            isolation,
            read_only,
            deadline,
            operation: Arc::new(OperationHandle { state: Mutex::new(initial), visibility }),
        }
    }

    /// Open the committed view selected by a durable hold.
    ///
    /// The returned handle keeps its own reservation until dropped. Later
    /// releases of the durable hold only stop new opens.
    pub fn open_held_snapshot(&self, id: SnapshotId) -> Result<Option<Snapshot>> {
        let state = self.state.read().unwrap();
        state.accepting()?;
        self.wal.check_local_append_enabled().map_err(Error::Wal)?;
        Ok(state.held_snapshots.get(&id).map(|&version| {
            self.reader.make_snapshot(&state, ReadView { version, transaction: None }, None)
        }))
    }

    #[cfg(any(test, feature = "cxx-bridge"))]
    pub(crate) fn seed_change_stream(&self) -> Result<(ChangeStream, ChangeCheckpoint, u64)> {
        let state = self.state.read().unwrap();
        state.accepting()?;
        let boundary = self.wal.applied_tail().map_err(Error::Wal)?;
        if state.latest_version > boundary.prev_scn {
            return Err(Error::ReplayIncomplete);
        }
        let checkpoint = ChangeCheckpoint {
            replay_lsn: state.transactions.active_entries()
                .filter_map(|(_, e)| e.workspace().writer.lock().unwrap().first_lsn)
                .min()
                .unwrap_or(boundary.curr_lsn),
            delivered_through_lsn: boundary.curr_lsn,
            catalog_version: state.catalog_version,
        };
        Ok((ChangeStream::open(self.wal.clone(), checkpoint)?, checkpoint, boundary.prev_scn))
    }

    #[cfg(feature = "cxx-bridge")]
    pub(crate) fn resume_change_stream(
        &self,
        replay_lsn: u64,
        delivered_through_lsn: u64,
        catalog_version: u64,
    ) -> Result<ChangeStream> {
        self.state.read().unwrap().accepting()?;
        ChangeStream::open(self.wal.clone(), ChangeCheckpoint {
            replay_lsn,
            delivered_through_lsn,
            catalog_version,
        })
    }

    /// Apply a new default isolation to a transaction that has only taken read snapshots.
    /// Statement and explicit savepoint admission fix the isolation for the rest of the transaction.
    pub fn update_idle_isolation(&self, tx: &mut Transaction, isolation: Isolation) -> Result<()> {
        self.check_owner(&tx.owner)?;
        if tx.isolation == isolation {
            return Ok(());
        }
        let operation = self.lock_active_operation(tx)?;
        let state = self.state.read().unwrap();
        state.running()?;
        let entry = &state.transactions[&tx.id];
            if entry.outcome() != Outcome::Active {
            return Err(Error::Finished);
        }
        let mut read = entry.read_state();
        if entry.part == 0
            && read.savepoints.is_none()
            && entry.workspace().effects.is_none()
            && !state.live.locks_by_transaction.contains_key(&tx.id)
            && !state.live.schema_locks.contains_key(&tx.id)
            && !state.live.transient_object_locks.contains_key(&tx.id)
            && !state.live.tablet_write_reservations.values().any(|reservation| reservation.owner == tx.id)
        {
            read.reservation = None;
            drop(operation);
            tx.isolation = isolation;
        }
        Ok(())
    }

    pub fn snapshot(&self, transaction: Option<&Transaction>) -> Result<Snapshot> {
        if let Some(tx) = transaction {
            self.check_owner(&tx.owner)?;
            let mut operation = tx.operation.state.lock().unwrap();
            match &*operation {
                TransactionOperation::Idle | TransactionOperation::Unmodified(_) => {
                    self.check_deadline_locked(tx).inspect_err(|_| operation.release_read())?;
                }
                TransactionOperation::InstallingEffects => return Err(Error::EffectsPending),
                TransactionOperation::Committing => return Err(Error::Finished),
                TransactionOperation::DeadlockVictim => return Err(Error::Deadlock),
                TransactionOperation::RollbackRequired => return Err(Error::RollbackRequired),
                TransactionOperation::Parallel(_) => return Err(Error::InvalidStatement),
            }
            if let TransactionOperation::Unmodified(Some((reservation, access))) = &*operation {
                if access.transaction.as_ref().unwrap().visibility.outcome() != Outcome::Active {
                    return Err(Error::Finished);
                }
                if self.fenced.load(Ordering::Acquire) { return Err(Error::Fenced); }
                if let Some(pin) = reservation.upgrade().filter(|pin| pin.current.load(Ordering::Acquire)) {
                    return Ok(Snapshot {
                        handles: SnapshotHandles::Shared(Arc::clone(access)),
                        view: ReadView { version: pin.version, transaction: Some(OwnWrites {
                            tx: tx.id, sequence: 0, view_clock: 0,
                        }) },
                        statement: None, branch: None, _reservation: pin,
                    });
                }
            }
            let state = self.state.read().unwrap();
            state.running()?;
            self.pin_repeatable_read(&state, tx)?;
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
            let state = self.state.read().unwrap();
            state.running()?;
            self.snapshot_locked(&state, None)
        }
    }

    /// Include the durable applied WAL interval after the last commit.
    ///
    /// This gives a stable upper bound for timestamp-based reads in that gap.
    /// An unresolved commit keeps the WAL frontier behind its version.
    pub fn snapshot_at_applied_wal(&self) -> Result<Snapshot> {
        let state = self.state.read().unwrap();
        state.running()?;
        let applied = self.wal.apply_progress().map_err(Error::Wal)?.end_scn;
        let version = state.latest_version.max(applied);
        Ok(self.reader.make_snapshot(&state, ReadView { version, transaction: None }, None))
    }

    /// A storage rewrite may resolve decisions through this applied cutoff.
    pub fn pending_row_resolution_scn(&self) -> Result<u64> {
        self.state.read().unwrap().running()?;
        Ok(self.wal.applied_tail().map_err(Error::Wal)?.prev_scn)
    }

    fn pin_repeatable_read(&self, state: &State, tx: &Transaction) -> Result<()> {
        if tx.isolation == Isolation::RepeatableRead {
            let entry = &state.transactions[&tx.id];
            if entry.outcome() != Outcome::Active {
                return Err(Error::Finished);
            }
            let version = state.latest_version;
            entry.read_state().reservation.get_or_insert_with(|| self.snapshots.reserve(version));
        }
        Ok(())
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
        if let Some((tx, entry)) = transaction.zip(entry) {
            if entry.outcome() != Outcome::Active {
                return Err(Error::Finished);
            }
            let read = entry.read_state();
            if tx.isolation == Isolation::RepeatableRead {
                view.version = read.version().ok_or(Error::InvalidSnapshot)?;
            }
            view.transaction = Some(OwnWrites {
                tx: tx.id,
                sequence: entry.current_sequence(),
                view_clock: read.view_clock(),
            });
        }
        Ok(self.reader.make_snapshot(state, view, entry))
    }

    fn validate_statement(&self, state: &State, tx: TxId, statement: &Statement) -> Result<()> {
        self.check_owner(&statement.boundary.owner)?;
        if statement.boundary.tx != tx
            || !state.transactions[&tx]
                .read_state().savepoints
                .as_deref()
                .is_some_and(|points| points.boundaries.contains_key(&statement.boundary.index))
        {
            return Err(Error::InvalidStatement);
        }
        self.validate_snapshot(state, &statement.snapshot)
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
            return Err(Error::Conflict);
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
    // One transaction may wait on one holder at a time. Closing a cycle
    // durably aborts its youngest transaction, which observes `Error::Deadlock`.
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
            if range.is_empty()? {
                return Ok(None);
            }
            if let Some(holder) = state.live.row_locks.get(&tablet).and_then(|locks| {
                locks.range::<[u8], _>((range.lower, range.upper))
                    .map(|(_, &holder)| holder)
                    .find(|&holder| holder != tx.id)
            }) {
                return Ok(Some(holder));
            }
            state.rows.range_write_blocker(tablet, &range, tx.id, statement.snapshot.version())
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
        self.check_owner(&tx.owner)?;
        if tx.read_only {
            return Err(Error::ReadOnly);
        }
        if keys.is_empty() || keys.iter().any(|key| key.is_empty()) {
            return Err(Error::InvalidBatch);
        }
        let _operation = self.lock_write_operation(tx, parallel)?;
        let mut state = self.state.write().unwrap();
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

        let LiveState { row_locks, locks_by_transaction, .. } = &mut state.live;
        let locks = row_locks.entry(target.tablet).or_default();
        let held = locks_by_transaction.entry(tx.id).or_default();
        for &key in keys {
            if !locks.contains_key(key) {
                let key = Arc::from(key);
                locks.insert(Arc::clone(&key), tx.id);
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

    pub(crate) fn write_statement_batch_count(
        &self,
        tx: &Transaction,
        statement: &Statement,
        target: impl Into<WriteTarget>,
        mutations: &[Mutation<'_>],
    ) -> Result<usize> {
        let mut affected_rows = 0;
        self.apply_batch(
            tx, target.into(), mutations, statement, WriteMode::Write, None, Some(&mut affected_rows),
        )?;
        Ok(affected_rows)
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
            || mutations.iter().any(|row| row.data.value().is_none())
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
        self.check_owner(&tx.owner)?;
        if tx.read_only {
            return Err(Error::ReadOnly);
        }
        let _operation = self.lock_write_operation(tx, parallel)?;
        let (part, first, through, statement_version, buffered) = {
            let state = self.state.read().unwrap();
            state.running()?;
            let entry = &state.transactions[&tx.id];
            if entry.outcome() != Outcome::Active {
                return Err(Error::Finished);
            }
            self.validate_statement(&state, tx.id, statement)?;
            let statement_version = matches!(mode, WriteMode::Write).then(|| statement.snapshot.version());
            let buffered = entry.workspace().writer.lock().unwrap().buffered_redo.clone();
            let records = buffered.as_ref().map_or(0, |redo| redo.lock().unwrap().records as u64);
            let part = entry.part.checked_add(records).and_then(|part| part.checked_add(1)).ok_or(Error::Exhausted)?;
            let sequence = entry.current_sequence();
            let first = sequence.checked_add(1).ok_or(Error::Exhausted)?;
            let through = sequence.checked_add(mutations.len() as u64).ok_or(Error::Exhausted)?;
            (part, first, through, statement_version, buffered)
        };
        let mut payload = log::encode(
            tx.id,
            part,
            Event::Redo {
                tablet,
                first,
                rows: mutations,
            },
        )?;
        let can_buffer = parallel.is_none() && log::RedoBuffer::fits_empty(&payload);
        let reuse_buffer = match buffered {
            Some(redo) if can_buffer && {
                let state = self.state.read().unwrap();
                let budget = self.redo_buffer_budget.load(Ordering::Relaxed);
                redo.lock().unwrap().reserve(&payload, &state.live.buffered_redo_bytes, budget)
            } => true,
            Some(_) => {
                self.flush_buffered_redo(tx.id)?;
                false
            }
            None => false,
        };
        let records = if payload.len() <= wal::MAX_LOG_BODY_SIZE {
            1
        } else {
            payload.len().div_ceil(log::REDO_CHUNK_SIZE)
        };
        let last_part = part.checked_add((records - 1) as u64).ok_or(Error::Exhausted)?;
        let dml_counts = DmlCounts::for_batch(mutations);
        if can_buffer {
            self.check_append(self.wal.check_local_append_enabled())?;
        }
        loop {
            let state = loop {
                let state = self.state.read().unwrap();
                if state.rows.contains_tablet(tablet) { break state; }
                drop(state);
                let mut state = self.state.write().unwrap();
                state.running()?;
                state.rows.ensure_tablet(tablet);
            };
            state.running()?;
            self.pin_repeatable_read(&state, tx)?;
            state.check_write_admission(tx, target)?;
            if let Some(locks) = state.live.row_locks.get(&tablet) {
                if mutations.iter().any(|row| locks.get(row.key).is_some_and(|owner| *owner != tx.id)) {
                    return Err(Error::Conflict);
                }
            }
            let entry = &state.transactions[&tx.id];
            let (reserved_version, view_clock) = {
                let read = entry.read_state();
                (read.version(), read.view_clock())
            };
            if let WriteMode::Insert(base) = mode {
                let base_limit = reserved_version.unwrap_or(state.latest_version);
                if state.physical_dependencies.get(&tablet).is_some_and(|required| {
                    let through = required.through.min(state.discarded_versions.get(&tablet)
                        .copied().unwrap_or(base_limit));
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
            let read_version = statement_version.or(match tx.isolation {
                Isolation::RepeatableRead => reserved_version,
                Isolation::ReadCommitted => None,
            });
            let view = ReadView {
                version: state.latest_version,
                transaction: Some(OwnWrites { tx: tx.id, sequence: entry.current_sequence(), view_clock }),
            };

            let retained = mutations.iter().any(|row| matches!(row.dml, Some(Dml::Update { .. } | Dml::UpdateColumns { .. })))
                .then(|| Arc::clone(&state.rows.retained_bytes));
            let chains = match state.rows.try_reserve_batch(tablet, mutations) {
                Ok(chains) => chains,
                Err(index) => {
                    drop(state);
                    drop(index.write().unwrap());
                    self.check_deadline_locked(tx)?;
                    continue;
                }
            };
            let mut guards = match chains.try_lock() {
                Ok(guards) => guards,
                Err(busy) => {
                    // A row latch can outlive State. Sleeping under State would block
                    // unrelated transactions that need to publish a commit.
                    drop(state);
                    #[cfg(test)]
                    {
                        let hook = self.before_row_wait.lock().unwrap().clone();
                        if let Some(hook) = hook { hook(tx.id); }
                    }
                    drop(busy.lock().unwrap());
                    let mut state = self.state.write().unwrap();
                    for row in mutations { state.rows.cancel_reservation(tablet, row); }
                    drop(state);
                    self.check_deadline_locked(tx)?;
                    continue;
                }
            };
            let mut writer = entry.workspace().writer.lock().unwrap();
            let previous = writer.tablets.get(&tablet).copied();
            let write = writer.tablets.entry(tablet).or_insert(ActiveTabletWrite {
                oldest_schema: target.schema_version, first_version: None,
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

            #[cfg(test)]
            {
                let hook = self.before_row_install.lock().unwrap().clone();
                if let Some(hook) = hook { hook(tx.id); }
            }
            let base = match mode { WriteMode::Insert(base) => Some(base), WriteMode::Write => None };
            let stage = guards.stage(tx.id, first, mutations, view, read_version, base, affected_rows.is_some(), &visibility, retained.as_ref());
            drop(guards);
            drop(chains);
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
                    if let Some(affected) = affected_rows { *affected = *count; }
                    return Ok(log::UndoRange { after: first - 1, through });
                }
            }
            let mut state = self.state.write().unwrap();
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
                    let writer = state.transactions.get_mut(&tx.id).unwrap().workspace_mut().writer.get_mut().unwrap();
                    if buffered.is_some() && dml_counts != DmlCounts::default() {
                        writer.dml_stats.pop();
                    }
                    if allocated != 0 {
                        writer.buffered_redo.take();

                    }
                    if let Some(old) = previous { writer.tablets.insert(tablet, old); } else { writer.tablets.remove(&tablet); }
                    state.live.buffered_redo_bytes.fetch_sub(allocated, Ordering::Relaxed);
                    state.live.lock_waits.notify_release(tx.id);
                    return Err(error);
                }
            }
            drop(state);
            break;
        }
        let (apply, earlier) = match self.append_redo(tx.id, tablet, part, first, payload) {
            Err(error @ Error::Wal(wal::Error::LocalAppendDisabled)) => {
                let mut state = self.state.write().unwrap();
                state.rows.remove_staged(tablet, tx.id, first, mutations);
                state.live.lock_waits.notify_release(tx.id);
                return Err(error);
            }
            result => result?,
        };

        let mut state = self.state.write().unwrap();
        let writer = state.transactions.get_mut(&tx.id).unwrap().workspace_mut().writer.get_mut().unwrap();
        if dml_counts != DmlCounts::default() {
            writer.dml_stats.push(DmlDelta { tablet, first, counts: dml_counts });
        }
        let head = earlier.first().unwrap_or(&apply).position();
        if part == 1 {
            writer.first_lsn = Some(head.lsn);
        }
        writer.tablets.get_mut(&tablet).unwrap().first_version.get_or_insert(head.scn);
        let entry = state.transactions.get_mut(&tx.id).unwrap();
        entry.sequence = through;
        entry.part = last_part;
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

    fn append_redo(
        &self, id: TxId, tablet: TabletId, first_part: u64, first: u64, payload: Vec<u8>,
    ) -> Result<(DurableApply, Vec<DurableApply>)> {
        if payload.len() <= wal::MAX_LOG_BODY_SIZE {
            return self.append(payload).map(|record| (record, Vec::new()));
        }

        let mut earlier = Vec::new();
        for (index, bytes) in payload.chunks(log::REDO_CHUNK_SIZE).enumerate() {
            let chunk = log::RedoChunk {
                tablet, first, total: payload.len(), offset: index * log::REDO_CHUNK_SIZE, bytes,
            };
            let record = log::encode(id, first_part + index as u64, Event::RedoChunk(chunk))
                .and_then(|record| self.append(record));
            match record {
                Ok(apply) if chunk.is_last() => return Ok((apply, earlier)),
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
        let records = {
            let state = self.state.read().unwrap();
            state.running()?;
            state.buffered_records(id)
        };
        if records.is_empty() {
            return Ok(());
        }
        #[cfg(test)]
        self.pause_before_enqueue();
        let ticket = self.submit_append(|wal| wal.submit_owned_batch_for_apply(records),
            |error| self.handle_append_error(error))?;
        let (mut preceding, last) = self.check_append(ticket.wait())?;
        preceding.push(last);
        self.state.write().unwrap().confirm_buffered_redo(id, &preceding);
        let last = preceding.pop().expect("the append batch has a durable tail");
        self.check_append(last.mark_applied_with(preceding))
    }

    pub fn begin_statement(&self, tx: &Transaction) -> Result<Statement> {
        self.check_owner(&tx.owner)?;
        let _operation = self.lock_active_operation(tx)?;
        let state = self.state.read().unwrap();
        state.running()?;
        self.pin_repeatable_read(&state, tx)?;
        let mut snapshot = self.snapshot_locked(&state, Some(tx))?;
        let boundary = self.create_savepoint(&state, tx, None)?;
        snapshot.statement = Some(boundary.index);
        Ok(Statement { snapshot, boundary })
    }

    pub fn statement_snapshot(&self, statement: &Statement) -> Result<Snapshot> {
        let snapshot = &statement.snapshot;
        self.check_owner(&snapshot.handles.reader.owner)?;
        snapshot.validate_view()?;
        if self.fenced.load(Ordering::Acquire) { return Err(Error::Fenced); }
        Ok(snapshot.clone())
    }

    /// Refresh the transaction's own writes without advancing the statement's committed snapshot.
    pub fn statement_current_snapshot(
        &self,
        tx: &Transaction,
        statement: &Statement,
    ) -> Result<Snapshot> {
        self.check_owner(&tx.owner)?;
        let _operation = self.lock_active_operation(tx)?;
        self.current_statement_snapshot(tx, statement)
    }

    /// Renew a serial statement's snapshot while preserving its rollback boundary.
    pub fn renew_statement_snapshot(&self, tx: &Transaction, statement: &mut Statement) -> Result<Snapshot> {
        self.check_owner(&tx.owner)?;
        let _operation = self.lock_active_operation(tx)?;
        let state = self.state.read().unwrap();
        self.validate_statement(&state, tx.id, statement)?;
        let mut snapshot = self.snapshot_locked(&state, Some(tx))?;
        snapshot.statement = Some(statement.boundary.index);
        statement.snapshot = snapshot.clone();
        Ok(snapshot)
    }

    fn current_statement_snapshot(&self, tx: &Transaction, statement: &Statement) -> Result<Snapshot> {
        let state = self.state.read().unwrap();
        self.validate_statement(&state, tx.id, statement)?;
        let entry = &state.transactions[&tx.id];
        let mut snapshot = statement.snapshot.clone();
        snapshot.view.transaction = Some(OwnWrites {
            tx: tx.id,
            sequence: entry.current_sequence(),
            view_clock: entry.view_clock(),
        });
        Ok(snapshot)
    }

    pub fn end_statement(
        &self,
        tx: &Transaction,
        statement: &Statement,
        rollback: bool,
    ) -> Result<()> {
        self.check_owner(&tx.owner)?;
        let operation = if rollback { tx.lock_for_rollback()? } else { tx.lock_operation()? };
        operation.require_serial()?;
        self.end_statement_locked(tx, statement, rollback)
    }

    fn end_statement_locked(
        &self,
        tx: &Transaction,
        statement: &Statement,
        rollback: bool,
    ) -> Result<()> {
        self.check_owner(&statement.boundary.owner)?;
        let boundary = &statement.boundary;
        if boundary.tx != tx.id {
            return Err(Error::InvalidStatement);
        }
        if rollback {
            self.rollback_to_locked(tx, boundary.index, true)
        } else {
            let transaction = statement.snapshot.handles.transaction.as_ref().ok_or(Error::InvalidStatement)?;
            let mut read = transaction.read.lock().unwrap();
            if self.fenced.load(Ordering::Acquire) { return Err(Error::Fenced); }
            if transaction.visibility.outcome() != Outcome::Active {
                return Err(Error::Finished);
            }
            if read.savepoints
                .as_deref_mut()
                .and_then(|points| points.boundaries.remove(&boundary.index))
                .is_none()
            {
                return Err(Error::InvalidStatement);
            }
            Ok(())
        }
    }

    /// Let a single-statement transaction retry with a fresh snapshot after undo.
    /// The transaction ID and any registered wait edge survive the retry.
    pub fn refresh_retry_snapshot(&self, tx: &Transaction) -> Result<()> {
        self.check_owner(&tx.owner)?;
        let _operation = self.lock_active_operation(tx)?;
        let state = self.state.read().unwrap();
        state.running()?;
        let entry = &state.transactions[&tx.id];
        if entry.outcome() != Outcome::Active {
            return Err(Error::Finished);
        }
        let live_rows = entry.current_sequence() != 0 && entry.visibility.with_undo_ranges(|undo| undo.get(&0) != Some(&entry.current_sequence()));
        let mut read = entry.read_state();
        if live_rows
            || entry.workspace().effects.is_some()
            || read.savepoints.as_ref().is_some_and(|points| !points.boundaries.is_empty())
            || state.live.locks_by_transaction.contains_key(&tx.id)
            || state.live.schema_locks.contains_key(&tx.id)
            || state.live.transient_object_locks.contains_key(&tx.id)
            || state.live.tablet_write_reservations.values().any(|reservation| reservation.owner == tx.id)
        {
            return Err(Error::InvalidStatement);
        }
        read.reservation = None;
        Ok(())
    }

    pub fn savepoint(&self, tx: &Transaction) -> Result<Savepoint> {
        self.check_owner(&tx.owner)?;
        let _operation = self.lock_active_operation(tx)?;
        let state = self.state.read().unwrap();
        state.running()?;
        self.create_savepoint(&state, tx, None)
    }

    /// Discard an anonymous savepoint while retaining the writes made after it.
    pub fn release_savepoint(&self, tx: &Transaction, point: &Savepoint) -> Result<()> {
        self.check_owner(&tx.owner)?;
        self.check_owner(&point.owner)?;
        if point.tx != tx.id {
            return Err(Error::InvalidSavepoint);
        }
        let operation = tx.lock_operation()?;
        operation.require_serial()?;
        let state = self.state.read().unwrap();
        state.running()?;
        let entry = &state.transactions[&tx.id];
        if entry.outcome() != Outcome::Active {
            return Err(Error::Finished);
        }
        entry
            .read_state().savepoints
            .as_deref_mut()
            .and_then(|points| points.boundaries.remove(&point.index))
            .ok_or(Error::InvalidSavepoint)?;
        Ok(())
    }

    /// Open a lexical scope for named savepoints within the same transaction.
    pub fn begin_savepoint_scope(&self, tx: &Transaction) -> Result<SavepointScope> {
        self.check_owner(&tx.owner)?;
        let _operation = self.lock_active_operation(tx)?;
        let state = self.state.read().unwrap();
        state.running()?;
        let entry = &state.transactions[&tx.id];
        if entry.outcome() != Outcome::Active {
            return Err(Error::Finished);
        }
        let mut read = entry.read_state();
        let points = read.savepoints.get_or_insert_with(Default::default);
        let index = points.view_clock.checked_add(1).ok_or(Error::Exhausted)?;
        points.view_clock = index;
        points.scopes.push(index);
        Ok(SavepointScope { owner: Arc::clone(&self.owner), tx: tx.id, index })
    }

    /// Release inner names, keeping their writes and restoring the caller's names.
    pub fn end_savepoint_scope(&self, tx: &Transaction, scope: &SavepointScope) -> Result<()> {
        self.check_owner(&tx.owner)?;
        self.check_owner(&scope.owner)?;
        if scope.tx != tx.id {
            return Err(Error::InvalidSavepoint);
        }
        let _operation = self.lock_active_operation(tx)?;
        let state = self.state.read().unwrap();
        state.running()?;
        let entry = &state.transactions[&tx.id];
        if entry.outcome() != Outcome::Active {
            return Err(Error::Finished);
        }
        let mut read = entry.read_state();
        let points = read.savepoints.as_deref_mut().ok_or(Error::InvalidSavepoint)?;
        if points.scopes.last().copied() != Some(scope.index) {
            return Err(Error::InvalidSavepoint);
        }
        points.scopes.pop();
        points.boundaries.retain(|id, point| *id < scope.index || point.name.is_none());
        Ok(())
    }

    pub fn savepoint_named(&self, tx: &Transaction, name: &[u8]) -> Result<()> {
        self.set_named_savepoint(tx, name, true)
    }

    pub fn ensure_named_savepoint(&self, tx: &Transaction, name: &[u8]) -> Result<()> {
        self.set_named_savepoint(tx, name, false)
    }

    /// Report surviving row writes or storage effects since a named savepoint,
    /// or since the start of the transaction when no savepoint is supplied.
    pub fn has_pending_changes(&self, tx: &Transaction, since: Option<&[u8]>) -> Result<bool> {
        self.check_owner(&tx.owner)?;
        let _operation = self.lock_active_operation(tx)?;
        let state = self.state.read().unwrap();
        state.running()?;
        let entry = &state.transactions[&tx.id];
        if entry.outcome() != Outcome::Active {
            return Err(Error::Finished);
        }
        let (sequence, effect_count) = match since {
            Some(name) => {
                let read = entry.read_state();
                let points = read.savepoints.as_deref().ok_or(Error::InvalidSavepoint)?;
                let index = points.named_point(name).ok_or(Error::InvalidSavepoint)?;
                let point = &points.boundaries[&index];
                (point.sequence, point.effect_count)
            }
            None => (0, 0),
        };
        let all_rows_undone = entry.visibility.with_undo_ranges(|undo| {
            undo.range(..entry.current_sequence()).next_back()
                .is_some_and(|(&after, &through)| after <= sequence && through >= entry.current_sequence())
        });
        Ok((sequence < entry.current_sequence() && !all_rows_undone)
            || entry.workspace().effects.as_deref().is_some_and(|effects| effects.len() > effect_count))
    }

    fn set_named_savepoint(&self, tx: &Transaction, name: &[u8], replace: bool) -> Result<()> {
        validate_savepoint_name(name)?;
        self.check_owner(&tx.owner)?;
        let _operation = self.lock_active_operation(tx)?;
        let state = self.state.read().unwrap();
        state.running()?;
        if !replace
            && state.transactions[&tx.id].read_state().savepoints.as_deref()
                .is_some_and(|points| points.named_point(name).is_some())
        {
            return Ok(());
        }
        self.create_savepoint(&state, tx, Some(name)).map(|_| ())
    }

    pub fn rollback_to_named(&self, tx: &Transaction, name: &[u8]) -> Result<()> {
        self.check_owner(&tx.owner)?;
        let _operation = self.lock_active_operation(tx)?;
        let index = {
            let state = self.state.read().unwrap();
            state.running()?;
            let entry = &state.transactions[&tx.id];
            if entry.outcome() != Outcome::Active {
                return Err(Error::Finished);
            }
            let read = entry.read_state();
            read
                .savepoints
                .as_deref()
                .and_then(|points| points.named_point(name))
                .ok_or(Error::InvalidSavepoint)?
        };
        self.rollback_to_locked(tx, index, false)
    }

    pub fn release_savepoint_named(&self, tx: &Transaction, name: &[u8]) -> Result<()> {
        self.check_owner(&tx.owner)?;
        let _operation = self.lock_active_operation(tx)?;
        let state = self.state.read().unwrap();
        state.running()?;
        let entry = &state.transactions[&tx.id];
        if entry.outcome() != Outcome::Active {
            return Err(Error::Finished);
        }
        let mut read = entry.read_state();
        let points = read
            .savepoints
            .as_deref_mut()
            .ok_or(Error::InvalidSavepoint)?;
        let index = points.named_point(name).ok_or(Error::InvalidSavepoint)?;
        points
            .boundaries
            .retain(|id, point| *id < index || point.name.is_none());
        Ok(())
    }

    fn create_savepoint(
        &self,
        state: &State,
        tx: &Transaction,
        name: Option<&[u8]>,
    ) -> Result<Savepoint> {
        let entry = &state.transactions[&tx.id];
        if entry.outcome() != Outcome::Active {
            return Err(Error::Finished);
        }
        let mut read = entry.read_state();
        let points = read.savepoints.get_or_insert_with(Default::default);
        let index = points.view_clock.checked_add(1).ok_or(Error::Exhausted)?;
        if let Some(previous) = name.and_then(|name| points.named_point(name)) {
            points.boundaries.remove(&previous);
        }
        points.view_clock = index;
        points.boundaries.insert(
            index,
            SavepointEntry {
                sequence: entry.current_sequence(),
                row_lock_count: state.live.locks_by_transaction.get(&tx.id).map_or(0, Vec::len),
                object_lock_count: state.live.transient_object_locks.get(&tx.id).map_or(0, Vec::len),
                effect_count: entry.workspace().effects.as_deref().map_or(0, log::EffectBatch::len),
                name: name.map(Box::from),
            },
        );
        Ok(Savepoint {
            owner: Arc::clone(&self.owner),
            tx: tx.id,
            index,
        })
    }

    pub fn rollback_to(&self, tx: &Transaction, point: &Savepoint) -> Result<()> {
        self.check_owner(&tx.owner)?;
        self.check_owner(&point.owner)?;
        if point.tx != tx.id {
            return Err(Error::InvalidSavepoint);
        }
        let _operation = self.lock_active_operation(tx)?;
        self.rollback_to_locked(tx, point.index, false)
    }

    fn rollback_to_locked(&self, tx: &Transaction, index: u64, release: bool) -> Result<()> {
        let (part, after, through, row_lock_count, object_lock_count, effect_count, next_view_clock) = {
            let state = self.state.read().unwrap();
            state.running()?;
            let entry = &state.transactions[&tx.id];
            if entry.outcome() != Outcome::Active {
                return Err(Error::Finished);
            }
            let read = entry.read_state();
            let point = read
                .savepoints
                .as_deref()
                .and_then(|points| points.boundaries.get(&index))
                .ok_or(if release {
                    Error::InvalidStatement
                } else {
                    Error::InvalidSavepoint
                })?;
            let next_view_clock = read.view_clock().checked_add(1).ok_or(Error::Exhausted)?;
            (
                state.last_part(tx.id),
                point.sequence,
                entry.current_sequence(),
                point.row_lock_count,
                point.object_lock_count,
                point.effect_count,
                next_view_clock,
            )
        };
        let (part, apply) = if after == through {
            // A rollback with no row changes leaves the current durable part.
            (None, None)
        } else {
            self.flush_buffered_redo(tx.id)?;
            let part = part.checked_add(1).ok_or(Error::Exhausted)?;
            let apply = self.append(log::encode(tx.id, part, Event::Undo { after, through })?)?;
            (Some(part), Some(apply))
        };
        let mut state = self.state.write().unwrap();
        let entry = state.transactions.get_mut(&tx.id).unwrap();
        if after < through {
            entry.undo(after, through);
        }
        if let Some(part) = part {
            entry.part = part;
        }
        let discarded_effects = entry.workspace().effects.as_ref().is_some_and(|effects| effects.len() > effect_count);
        if effect_count == 0 {
            entry.workspace_mut().effects = None;
        } else {
            Arc::get_mut(entry.workspace_mut().effects.as_mut().unwrap()).unwrap().truncate(effect_count);
        }
        // Views issued after the target inherit at least its clock. Views
        // issued after this rollback use a new clock outside the invalid range.
        let mut read = entry.read_state();
        let points = read.savepoints.as_deref_mut().unwrap();
        insert_range(&mut points.invalid_views, index - 1, points.view_clock);
        points.view_clock = next_view_clock;
        points.scopes.retain(|&scope| scope < index);
        points
            .boundaries
            .retain(|id, _| *id < index || (!release && *id == index));
        drop(read);
        if discarded_effects {
            state.live.tablet_write_reservations.retain(|_, reservation| {
                reservation.owner != tx.id
                    || reservation.first_effect.is_none_or(|first| first < effect_count)
            });
        }
        let released_object_locks = if let Some(locks) = state.live.transient_object_locks.get_mut(&tx.id) {
            let released = locks.len() > object_lock_count;
            locks.truncate(object_lock_count);
            if locks.is_empty() {
                state.live.transient_object_locks.remove(&tx.id);
            }
            released
        } else {
            false
        };
        let released_locks = state.release_row_locks(tx.id, row_lock_count);
        if after < through || released_locks || released_object_locks || discarded_effects {
            state.live.lock_waits.notify_release(tx.id);
        }
        drop(state);
        match apply {
            Some(apply) => self.check_append(apply.mark_applied()),
            None => Ok(()),
        }
    }

    /// Drain in-process monitoring counters. These advisory counts are
    /// independent of checkpoints, and are cleared on engine restart.
    pub fn take_dml_stats(&self) -> Result<Vec<(TabletId, DmlCounts)>> {
        let mut state = self.state.write().unwrap();
        state.running()?;
        Ok(std::mem::take(&mut state.live.committed_dml_stats).into_iter().collect())
    }

    /// Return a drained batch that the monitoring consumer could not accept.
    pub fn restore_dml_stats(&self, stats: impl IntoIterator<Item = (TabletId, DmlCounts)>) -> Result<()> {
        let mut state = self.state.write().unwrap();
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

    /// Stage an operation for a storage-aware commit. A savepoint rollback
    /// discards operations staged after that savepoint, along with row writes.
    pub fn stage_storage_effect(
        &self,
        tx: &Transaction,
        effect: StorageEffect<&[u8]>,
    ) -> Result<()> {
        self.check_owner(&tx.owner)?;
        if tx.read_only {
            return Err(Error::ReadOnly);
        }
        let _operation = self.lock_active_operation(tx)?;
        let mut state = self.state.write().unwrap();
        Self::stage_effect(&mut state, tx.id, effect)
    }

    fn stage_effect(state: &mut State, id: TxId, effect: StorageEffect<&[u8]>) -> Result<()> {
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
                    return Err(Error::Conflict);
                }
            }
        }
        let effect_index = if let Some(effects) = &mut entry.workspace_mut().effects {
            let effects = Arc::get_mut(effects).unwrap();
            let index = effects.len();
            effects.push(effect)?;
            index
        } else {
            let mut effects = log::EffectBatch::default();
            effects.push(effect)?;
            entry.workspace_mut().effects = Some(Arc::new(effects));
            0
        };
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
                return Err(Error::Conflict);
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
        let state = self.state.read().unwrap();
        state.running()?;
        Ok(state.held_object_locks.values().copied().collect())
    }

    #[cfg(feature = "cxx-bridge")]
    pub(crate) fn object_lock_activity(&self) -> Result<Vec<ObjectLockActivity>> {
        let state = self.state.read().unwrap();
        state.running()?;
        Ok(state.held_object_locks.values().copied().map(ObjectLockActivity::Durable).chain(
            state.live.transient_object_locks.iter().flat_map(|(&transaction, locks)| {
                locks.iter().map(move |&(object, mode)| {
                    ObjectLockActivity::Transaction { object, mode, transaction }
                })
            }),
        ).collect())
    }

    /// Stage an exclusive write reservation that becomes durable with commit.
    /// Partially staged sets are never visible to other transactions.
    pub fn stage_hold_tablet_writes(
        &self,
        tx: &Transaction,
        owner: WriteReservationId,
        tablets: &[TabletId],
    ) -> Result<()> {
        if tablets.is_empty() || tablets.len() >= wal::MAX_LOG_BODY_SIZE / size_of::<u64>() {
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
        self.check_owner(&tx.owner)?;
        if tx.read_only {
            return Err(Error::ReadOnly);
        }
        let _operation = self.lock_active_operation(tx)?;
        let mut state = self.state.write().unwrap();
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

    /// Stage a native tablet root group for installation at the commit version.
    pub fn stage_native_tablet_creation(&self, tx: &Transaction, tablets: &[TabletId]) -> Result<()> {
        self.stage_tablet_group(tx, tablets, log::EffectKind::CreateNativeTablets)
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
        if tablets.len() > wal::MAX_LOG_BODY_SIZE / size_of::<u64>() {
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
        if tablets.len() >= wal::MAX_LOG_BODY_SIZE / size_of::<u64>() {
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

    /// Retain the committed view of this operation's WAL decision.
    ///
    /// Stage the hold together with its owner's durable state. A live hold
    /// for this ID keeps its original version when a caller retries. IDs must
    /// identify distinct lifetimes and are not reused after release.
    pub fn stage_hold_snapshot(&self, tx: &Transaction, id: SnapshotId) -> Result<()> {
        let effect = log::SnapshotRetention::Hold(id).encode();
        self.stage_storage_effect(tx, StorageEffect { kind: effect.kind, payload: &effect.payload })
    }

    /// Release a durable hold when the transaction is published.
    pub fn stage_release_snapshot(&self, tx: &Transaction, id: SnapshotId) -> Result<()> {
        let effect = log::SnapshotRetention::Release(id).encode();
        self.stage_storage_effect(tx, StorageEffect { kind: effect.kind, payload: &effect.payload })
    }

    /// Commit row writes and staged effects as one WAL decision. If installation
    /// is required, the caller installs the receipt's effects before publishing.
    /// Abandoning the receipt fences the engine and leaves the WAL for recovery.
    pub fn commit_with_storage(self: &Arc<Self>, tx: &Transaction) -> Result<CommitProgress> {
        self.check_owner(&tx.owner)?;
        {
            let mut operation = tx.operation.state.lock().unwrap();
            if matches!(*operation, TransactionOperation::Unmodified(_)) {
                self.check_deadline_locked(tx).inspect_err(|_| operation.release_read())?;
                let state = self.state.read().unwrap();
                state.running()?;
                let entry = &state.transactions[&tx.id];
                if entry.outcome() == Outcome::Active && entry.workspace().suspended_on.is_none()
                    && !state.live.lock_waits.needs_finish(tx.id)
                {
                    if let Err(error) = self.wal.check_local_append_enabled() {
                        drop(state);
                        return Err(self.handle_append_error(error));
                    }
                    let version = state.latest_version;
                    *entry.read_state() = TransactionReadState::default();
                    entry.visibility.publish(Outcome::Committed { version });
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
        let staged_commit = {
            let state = self.state.read().unwrap();
            state.running()?;
            let entry = &state.transactions[&tx.id];
            match &entry.workspace().effects {
                Some(effects) => {
                    let part = state.last_part(tx.id).checked_add(1).ok_or(Error::Exhausted)?;
                    let payload = log::encode(tx.id, part, Event::CommitEffects(effects))?;
                    Some((part, payload))
                }
                None => None,
            }
        };
        let Some((part, payload)) = staged_commit else {
            return match self.decide_locked(tx.id, Decision::Commit, WaitEnd::Cancelled)? {
                Outcome::Committed { version } => Ok(CommitProgress::Published(version)),
                _ => unreachable!(),
            };
        };
        self.flush_buffered_redo(tx.id)?;
        let apply = self.enqueue_commit(tx.id, payload)?;
        let (pending, state) = self.wait_for_commit(apply.decision.position().lsn)?;
        let effects = Arc::clone(state.transactions[&tx.id].workspace().effects.as_ref().unwrap());
        drop(state);
        drop(pending);
        if effects.iter().all(StorageEffect::installs_in_engine) {
            return match self.publish_commit(tx.id, part, apply, effects.as_slice())? {
                Outcome::Committed { version } => Ok(CommitProgress::Published(version)),
                _ => unreachable!(),
            };
        }
        *operation = TransactionOperation::InstallingEffects;
        Ok(CommitProgress::Install(EffectCommit {
            engine: Arc::clone(self),
            transaction: tx.id,
            part,
            operation: Arc::clone(&tx.operation),
            apply: Some(apply),
            effects,
        }))
    }

    pub fn abort(&self, tx: &Transaction) -> Result<()> {
        self.decide(tx, Decision::Abort).map(|_| ())
    }

    /// Find an undecided writer that still crosses a Tablet's DDL boundary.
    pub fn tablet_write_blocker(&self, tablet: TabletId, barrier: TabletWriteBarrier) -> Result<Option<TxId>> {
        let state = self.state.read().unwrap();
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
        let state = self.state.read().unwrap();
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
        let state = self.state.read().unwrap();
        state.running()?;
        Ok(state.transactions.get(&id).map(|entry| entry.outcome()))
    }

    /// Read the outcome while a handle keeps it retained.
    pub fn transaction_outcome(&self, tx: &Transaction) -> Result<Outcome> {
        self.check_owner(&tx.owner)?;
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
            return Err(Error::TimedOut);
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
        self.check_owner(&tx.owner)?;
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
            } else if self.state.read().unwrap().transactions[&tx.id].outcome() == Outcome::Active {
                // A failed abort must remain retryable without admitting a later commit.
                *operation = TransactionOperation::RollbackRequired;
            }
        }
        outcome
    }

    fn decide_locked(&self, id: TxId, decision: Decision, wait_end: WaitEnd) -> Result<Outcome> {
        let part = {
            let mut state = self.state.write().unwrap();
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
                    let outcome = Outcome::Committed { version: state.latest_version };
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
        let apply = self.append(log::encode(id, next_part, Event::Decision(decision))?)?;
        let position = apply.position();
        let mut state = self.state.write().unwrap();
        let outcome = state.apply_decision::<&[u8]>(id, next_part, decision, position.scn, &[]);
        let retired = release_decision_resources(&self.deadlines, &mut state, id, outcome, wait_end);
        drop(state);
        drop(retired);
        self.check_append(apply.mark_applied())?;
        Ok(outcome)
    }

    /// Submit a row-only decision. A successful admission transfers the
    /// callback and leaves commit publication with the engine.
    pub fn submit_row_commit(
        &self,
        tx: &Transaction,
        notify: impl FnOnce(Result<Outcome>) + Send + 'static,
    ) -> Result<bool> {
        self.check_owner(&tx.owner)?;
        if matches!(*tx.operation.state.lock().unwrap(), TransactionOperation::Unmodified(_)) {
            return Ok(false);
        }
        let mut operation = self.lock_active_operation(tx)?;
        let id = tx.id;
        let (part, mut records) = {
            let state = self.state.read().unwrap();
            state.running()?;
            let entry = &state.transactions[&id];
            let part = state.last_part(id);
            if entry.outcome() != Outcome::Active || entry.workspace().effects.is_some() || part == 0 {
                return Ok(false);
            }
            (part.checked_add(1).ok_or(Error::Exhausted)?, state.buffered_records(id))
        };
        records.push(log::encode(id, part, Event::Decision(Decision::Commit))?);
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
        let payload = log::encode(id, part, Event::Decision(Decision::Commit))?;
        #[cfg(test)]
        let observe = self.before_publish.lock().unwrap().is_some();
        #[cfg(test)]
        if observe {
            let ticket = self.reserve_commit(id, payload, |ticket| {
                (PendingCommit::default(), ticket)
            })?;
            let lsn = ticket.position().lsn;
            let receipt = RowCommitReceipt::Observed(self.wait_commit(id, ticket)?);
            let mut pending = self.publisher.pending.lock().unwrap();
            let entry = pending.get_mut(&lsn).ok_or(Error::CommitUnknown)?;
            entry.rows = Some(RowPublication { id, part, receipt });
            let turn = entry.delivery.waiter()?;
            self.publisher.wake_head(&pending);
            drop(pending);
            return turn.wait_outcome();
        }
        let turn = self.reserve_commit(id, payload, |ticket| {
            let rows = Some(RowPublication { id, part, receipt: RowCommitReceipt::Queued(ticket) });
            let turn = Arc::new(CommitTurn::default());
            (PendingCommit { rows, delivery: CommitDelivery::Wait(Arc::clone(&turn)) }, turn)
        })?;
        turn.wait_outcome()
    }

    fn enqueue_commit(&self, id: TxId, payload: Vec<u8>) -> Result<DurableCommit> {
        let ticket = self.reserve_commit(id, payload, |ticket| (PendingCommit::default(), ticket))?;
        self.wait_commit(id, ticket)
    }

    fn reserve_commit<T>(
        &self,
        id: TxId,
        payload: Vec<u8>,
        register: impl FnOnce(TrackedAppendBatch) -> (PendingCommit, T),
    ) -> Result<T> {
        #[cfg(test)]
        self.pause_before_enqueue();
        let mut records = self.state.read().unwrap().buffered_records(id);
        let result = {
            let _admission = self.commit_admission.lock().unwrap();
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
                return Err(Error::CommitUnknown);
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

    fn wait_commit(&self, id: TxId, ticket: TrackedAppendBatch) -> Result<DurableCommit> {
        let (redo, decision) = self.check_append(ticket.wait()).map_err(|_| Error::CommitUnknown)?;

        #[cfg(not(test))]
        let _ = id;
        #[cfg(test)]
        {
            let callback = self.before_publish.lock().unwrap().clone();
            if let Some(callback) = callback {
                callback(id);
            }
            crate::tests::crash_after_durable_commit();
        }
        Ok(DurableCommit { decision, redo })
    }

    fn wait_for_commit(
        &self,
        lsn: u64,
    ) -> Result<(MutexGuard<'_, PendingCommits>, RwLockWriteGuard<'_, State>)> {
        let mut pending = self.publisher.pending.lock().unwrap();
        if pending.first_key_value().map(|(&head, _)| head) != Some(lsn) {
            let turn = pending.get(&lsn).ok_or(Error::CommitUnknown)?.delivery.waiter()?;
            drop(pending);
            if !matches!(turn.wait(), CommitStatus::Head) {
                return Err(Error::CommitUnknown);
            }
            pending = self.publisher.pending.lock().unwrap();
            if pending.first_key_value().map(|(&head, _)| head) != Some(lsn) {
                return Err(Error::CommitUnknown);
            }
        }
        let state = self.state.write().unwrap();
        state.running().map_err(|_| Error::CommitUnknown)?;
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
        let outcome = state.apply_decision(id, part, Decision::Commit, receipt.scn, effects);
        let retired = release_decision_resources(&self.deadlines, &mut state, id, outcome, WaitEnd::Cancelled);
        drop(state);
        drop(retired);
        #[cfg(feature = "cxx-bridge")]
        crate::bridge::before_wal_mark_applied();
        #[cfg(test)]
        if let Some(callback) = self.before_mark_applied.lock().unwrap().clone() {
            callback(id);
        }
        if apply.decision.mark_applied_with(apply.redo).is_err() {
            self.publisher.fence_pending(&mut pending);
            return Err(Error::CommitUnknown);
        }
        pending.pop_first();
        self.publisher.wake_head(&pending);
        Ok(outcome)
    }

    #[cfg(test)]
    fn pause_before_enqueue(&self) {
        let callback = self.before_enqueue.lock().unwrap().clone();
        if let Some(callback) = callback {
            callback();
        }
    }

    fn append(&self, payload: Vec<u8>) -> Result<DurableApply> {
        #[cfg(test)]
        self.pause_before_enqueue();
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
            self.state.read().unwrap().running()?;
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
            let mut state = self.state.write().unwrap();
            let pending: Vec<_> = state
                .transactions
                .active_entries()
                .map(|(&id, entry)| (id, Arc::clone(&entry.visibility)))
                .collect();
            // A promoted engine must skip the unused suffix of the last durable ID reservation.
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
