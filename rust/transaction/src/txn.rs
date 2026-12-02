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

mod parallel;

mod object_locks;
pub use object_locks::{
    HeldObjectLock, LockObject, ObjectLock, ObjectLockAction, ObjectLockKind, ObjectLockMode, ObjectLockOwner,
};
pub(crate) use object_locks::{OBJECT_LOCK_SIZE, ObjectLockUpdate};

pub use parallel::{ParallelLaunch, ParallelLockWait, ParallelStatement, PartitionWriteBranch, WriteBranch};
use parallel::{BranchRead, ParallelScope};

use std::{
    collections::{BTreeMap, BTreeSet, VecDeque, btree_map::Entry},
    num::{NonZeroU64, NonZeroUsize},
    ops::{Bound, Deref, Range},
    sync::{
        Arc, Condvar, Mutex, MutexGuard, RwLock, RwLockWriteGuard, Weak,
        atomic::{AtomicU64, AtomicU8, AtomicUsize, Ordering},
    },
    thread,
    time::{Duration, Instant},
};

use wal::{DurableApply, Stream, TrackedAppend};

use crate::{
    change_stream::{ChangeBootstrap, ChangeCheckpoint, ChangeCheckpointKey, ChangeStream},
    checkpoint::{Checkpoint, FrozenCheckpoint, FrozenTablet},
    log::{self, Event},
    mvcc::{
        Dml, FrozenTabletRow, Mutation, PointChange, Rows, ScanChange, ScanRange, ScanRow, TabletId, TabletRowsExport, VersionRef,
        Visibility, VisibleVersion, resolve_version,
    },
    recovery::Recovery,
    StorageEffect,
};

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct TxId(pub u64);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Outcome {
    Active,
    IntentDurable,
    Committed { version: u64 },
    Aborted,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Decision {
    Intent,
    Commit,
    Abort,
}

impl Decision {
    pub(crate) fn can_follow(self, previous: Outcome) -> bool {
        previous == Outcome::Active || (self == Self::Commit && previous == Outcome::IntentDurable)
    }
}

impl Outcome {
    fn is_undecided(self) -> bool {
        matches!(self, Self::Active | Self::IntentDurable)
    }
}

/// An observation of one undecided transaction.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TransactionActivity {
    pub id: TxId,
    pub client_id: u32,
    pub explicit: bool,
    pub read_only: bool,
    pub outcome: Outcome,
    pub sequence: u64,
    pub has_writes: bool,
    pub read_version: Option<u64>,
}

/// Progress from a bounded pass over transaction outcomes.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct OutcomeReclamation {
    pub removed: usize,
    /// Inclusive start of the next batch in this pass.
    pub next: Option<TxId>,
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
    Upsert,
    Statement(&'a Statement),
    Insert {
        base: Option<InsertBase<'a>>,
        statement: Option<&'a Statement>,
    },
}

enum TransactionOperation {
    Idle,
    InstallingEffects,
    RollbackRequired,
    DeadlockVictim,
    Parallel(Arc<ParallelScope>),
}

impl TransactionOperation {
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
    operation: Arc<Mutex<TransactionOperation>>,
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
        let operation = self.operation.lock().unwrap();
        if matches!(*operation, TransactionOperation::InstallingEffects) {
            Err(Error::EffectsPending)
        } else {
            Ok(operation)
        }
    }

    pub fn id(&self) -> TxId {
        self.id
    }

    pub fn is_read_only(&self) -> bool {
        self.read_only
    }
}

#[derive(Default)]
struct SnapshotReservations(Mutex<SnapshotPins>);

#[derive(Default)]
struct SnapshotPins {
    live: BTreeMap<u64, usize>,
    timed: BTreeMap<(u64, Instant), usize>,
}

impl SnapshotReservations {
    fn reserve(self: &Arc<Self>, version: u64) -> SnapshotReservation {
        self.reserve_before(version, None).unwrap()
    }

    fn reserve_before(
        self: &Arc<Self>,
        version: u64,
        deadline: Option<Instant>,
    ) -> Result<SnapshotReservation> {
        let mut pins = self.0.lock().unwrap();
        if deadline.is_some_and(|deadline| Instant::now() >= deadline) {
            return Err(Error::TimedOut);
        }
        *pins.live.entry(version).or_default() += 1;
        Ok(self.reservation(version, None))
    }

    fn reserve_timed(self: &Arc<Self>, version: u64, deadline: Instant) -> SnapshotReservation {
        *self.0.lock().unwrap().timed.entry((version, deadline)).or_default() += 1;
        self.reservation(version, Some(deadline))
    }

    fn reservation(self: &Arc<Self>, version: u64, deadline: Option<Instant>) -> SnapshotReservation {
        SnapshotReservation {
            reservations: Arc::clone(self),
            version,
            deadline,
        }
    }

    fn oldest(&self) -> Option<u64> {
        let mut pins = self.0.lock().unwrap();
        let live = pins.live.first_key_value().map(|(&version, _)| version);
        if !pins.timed.is_empty() {
            let now = Instant::now();
            while let Some((&(version, deadline), _)) = pins.timed.first_key_value() {
                if deadline > now {
                    return Some(live.map_or(version, |live| live.min(version)));
                }
                pins.timed.pop_first();
            }
        }
        live
    }
}

struct SnapshotReservation {
    reservations: Arc<SnapshotReservations>,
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

        let mut pins = self.reservations.0.lock().unwrap();
        if let Some(deadline) = self.deadline {
            release(pins.timed.entry((self.version, deadline)));
        } else {
            release(pins.live.entry(self.version));
        }
    }
}

#[derive(Clone)]
pub struct Snapshot {
    reader: Reader,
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

    pub fn reader(&self) -> &Reader {
        &self.reader
    }

    /// Admit a committed read within this snapshot's retained history.
    pub fn committed_at(&self, version: u64) -> Result<Self> {
        let state = self.reader.state.read().unwrap();
        self.reader.validate_snapshot(&state, self)?;
        if version > self.version() {
            return Err(Error::SnapshotNotYetReadable);
        }
        if version < state.read_floor(&self.reader.snapshots) {
            return Err(Error::SnapshotExpired);
        }
        Ok(self.reader.make_snapshot(ReadView { version, transaction: None }))
    }

    /// Bind a live read to the exact pinned physical tables that back it.
    /// Use `None` when the loaded tables have no certified transaction coverage.
    pub fn pin_physical(
        &self,
        tablet: TabletId,
        coverage: Option<crate::TabletPublication>,
    ) -> Result<PhysicalReadLease> {
        let mut state = self.reader.state.write().unwrap();
        self.reader.validate_snapshot(&state, self)?;
        if coverage.is_some_and(|proof| proof.tablet != tablet
            || proof.from_exclusive >= proof.through || proof.replay_lsn == 0)
        {
            return Err(Error::InvalidVersion);
        }
        state.require_physical_coverage(tablet, coverage)?;
        *state.physical_read_pins.entry(tablet).or_default().entry(coverage).or_default() += 1;
        Ok(PhysicalReadLease { snapshot: self.clone(), tablet, coverage })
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
}

impl PhysicalReadLease {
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

    /// Verify that this pinned physical view needs no transaction overlay.
    pub fn check_physical_scan(&self) -> Result<()> {
        self.check_physical_scan_range(ScanRange {
            lower: Bound::Unbounded, upper: Bound::Unbounded, reverse: false, limit: 1,
        })
    }

    pub fn check_physical_scan_range(&self, range: ScanRange<'_>) -> Result<()> {
        let range = ScanRange { limit: 1, ..range };
        let changes = self.snapshot.reader.scan_rows(
            &self.snapshot, self.tablet, range, self.coverage, |_, _, version| {
                (!self.coverage.is_some_and(|proof| proof.covers_version(version))).then_some(())
            },
        )?;
        if changes.is_empty() { Ok(()) } else { Err(Error::PhysicalMergeRequired) }
    }

    /// Return visible point changes in request order. Absence delegates the key
    /// to the pinned physical view.
    pub fn read_changes(&self, keys: &[&[u8]]) -> Result<Vec<Option<PointChange>>> {
        self.snapshot.reader.read_point_overlay(&self.snapshot, self.tablet, keys, self.coverage)
    }

    /// Count visible live rows outside the pinned physical coverage without
    /// visiting more row versions than the supplied budget.
    pub fn count_uncovered_rows(
        &self,
        range: ScanRange<'_>,
        version_budget: usize,
    ) -> Result<Option<usize>> {
        let (rows, complete) = self.bounded_uncovered_rows(range, version_budget)?;
        Ok(complete.then_some(rows))
    }

    pub(crate) fn bounded_uncovered_rows(
        &self,
        range: ScanRange<'_>,
        version_budget: usize,
    ) -> Result<(usize, bool)> {
        let reader = &self.snapshot.reader;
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
            &state.transactions,
            version_budget,
            |version| !self.coverage.is_some_and(|proof| proof.covers_version(version)),
        ))
    }

    /// Estimate a wholly resident tablet after the bounded exact count runs
    /// out of budget. The caller must have selected no physical rows.
    pub fn estimate_resident_rows(&self, version_budget: usize) -> Result<Option<usize>> {
        let reader = &self.snapshot.reader;
        let state = reader.state.read().unwrap();
        reader.validate_snapshot(&state, &self.snapshot)?;
        if state.tablet_retired_at(self.tablet, self.snapshot.version()) {
            return Ok(Some(0));
        }
        state.require_physical_coverage(self.tablet, self.coverage)?;
        Ok(state.rows.estimate_live_rows(
            self.tablet,
            self.snapshot.view_for(self.tablet),
            &state.transactions,
            version_budget,
            |version| !self.coverage.is_some_and(|proof| proof.covers_version(version)),
        ))
    }

    /// Poll another page over the same pinned physical tables.
    pub fn scan_changes(&self, range: ScanRange<'_>) -> Result<Vec<ScanChange>> {
        self.snapshot.reader.scan_overlay(&self.snapshot, self.tablet, range, self.coverage)
    }
}

impl Drop for PhysicalReadLease {
    fn drop(&mut self) {
        let mut state = self.snapshot.reader.state.write().unwrap();
        let pins = state.physical_read_pins.get_mut(&self.tablet).unwrap();
        let Entry::Occupied(mut pin) = pins.entry(self.coverage) else {
            unreachable!("a physical read lease owns a pin");
        };
        *pin.get_mut() -= 1;
        if *pin.get() == 0 {
            pin.remove();
        }
        if pins.is_empty() {
            state.physical_read_pins.remove(&self.tablet);
        }
    }
}

/// An explicit read-only transaction over published views of one storage instance.
pub struct ReadTransaction {
    reader: Reader,
    snapshot: Option<Snapshot>,
    isolation: Isolation,
    deadline: Option<Instant>,
    savepoints: Vec<Box<[u8]>>,
}

impl ReadTransaction {
    pub fn new(snapshot: Snapshot, isolation: Isolation) -> Result<Self> {
        if snapshot.view.transaction.is_some() {
            return Err(Error::InvalidSnapshot);
        }
        let reader = snapshot.reader.clone();
        reader.state.read().unwrap().running()?;
        Ok(Self { reader, snapshot: Some(snapshot), isolation, deadline: None, savepoints: Vec::new() })
    }

    /// Use the first supplied published view as this transaction's snapshot.
    pub fn begin_at_first_read(reader: Reader, isolation: Isolation) -> Result<Self> {
        Self::begin(reader, isolation, None)
    }

    /// Open a read-only transaction with a monotonic expiry on its retained view.
    /// Snapshots already handed out to readers stay reserved for their own lifetimes.
    pub fn begin_until(reader: Reader, isolation: Isolation, deadline: Instant) -> Result<Self> {
        Self::begin(reader, isolation, Some(deadline))
    }

    fn begin(reader: Reader, isolation: Isolation, deadline: Option<Instant>) -> Result<Self> {
        reader.state.read().unwrap().running()?;
        Ok(Self { reader, snapshot: None, isolation, deadline, savepoints: Vec::new() })
    }

    /// Check whether a new operation may start. Rollback can always drop the handle.
    pub fn check_deadline(&self) -> Result<()> {
        if self.deadline.is_some_and(|deadline| Instant::now() >= deadline) {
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
            if let Some(deadline) = self.deadline {
                retained._reservation = Arc::new(reader.snapshots.reserve_timed(snapshot.version(), deadline));
            }
            self.snapshot = Some(retained);
        }
        Ok(())
    }

    pub fn snapshot(&self) -> Result<Snapshot> {
        self.check_deadline()?;
        let state = self.reader.state.read().unwrap();
        state.running()?;
        let mut snapshot = self.snapshot.clone().ok_or(Error::InvalidSnapshot)?;
        if self.deadline.is_some() {
            // Atomically check expiry and pin the handed-out statement view.
            // Concurrent reclamation can observe either reservation under the same mutex.
            snapshot._reservation = Arc::new(
                self.reader.snapshots.reserve_before(snapshot.version(), self.deadline)?,
            );
        }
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
    client_id: u32,
    explicit: bool,
    read_only: bool,
    pub outcome: Outcome,
    pub part: u64,
    pub sequence: u64,
    buffered_rows: u64,
    pub(crate) row_count: usize,
    handle: Weak<Mutex<TransactionOperation>>,
    deadline: Option<Instant>,
    pub(crate) undo: BTreeMap<u64, u64>,
    savepoints: Option<Box<Savepoints>>,
    effects: Option<Arc<log::EffectBatch>>,
    suspended_on: Option<TxId>,
}

impl Default for TxEntry {
    fn default() -> Self {
        Self {
            client_id: 0,
            explicit: false,
            read_only: false,
            outcome: Outcome::Active,
            part: 0,
            sequence: 0,
            buffered_rows: 0,
            row_count: 0,
            handle: Weak::new(),
            deadline: None,
            undo: BTreeMap::new(),
            savepoints: None,
            effects: None,
            suspended_on: None,
        }
    }
}

impl TxEntry {
    fn last_part(&self) -> u64 {
        self.part + u64::from(self.buffered_rows != 0)
    }

    pub(crate) fn checkpoint_sequence(&self) -> u64 {
        self.sequence - self.buffered_rows
    }

    fn view_clock(&self) -> u64 {
        self.savepoints
            .as_deref()
            .map_or(0, |points| points.view_clock)
    }

    pub fn is_undone(&self, sequence: u64) -> bool {
        range_contains(&self.undo, sequence)
    }

    pub(crate) fn rolled_back(&self, sequence: u64) -> bool {
        self.outcome == Outcome::Aborted || self.is_undone(sequence)
    }

    pub fn undo(&mut self, after: u64, through: u64) {
        insert_range(&mut self.undo, after, through);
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
                Some(Dml::Update { .. }) => counts.updated += 1,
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
    buffered_redo: Option<BufferedRedo>,
    dml_stats: Vec<DmlDelta>,
}

const MAX_BUFFERED_REDO_BYTES: usize = 16 * 1024;
const MAX_REDO_BUFFER_BUDGET: usize = 4 * 1024 * 1024;

struct BufferedRedo {
    tablet: TabletId,
    payload: Vec<u8>,
}

struct ActiveTabletWrite {
    oldest_schema: Option<NonZeroU64>,
    first_version: Option<u64>,
}

struct TabletWriteReservation {
    owner: TxId,
    first_effect: Option<usize>,
}

/// Observe a live writer's next release. Recheck the write after a release.
#[derive(Clone)]
pub struct LockRelease(Arc<WaitEdge>);

#[derive(Clone, Copy)]
enum WaitEnd {
    Waiting,
    Cancelled,
    Expired,
}

struct WaitEdge {
    holder: TxId,
    waiter_operation: Arc<Mutex<TransactionOperation>>,
    signal: Arc<ReleaseSignal>,
    end: AtomicU8,
}

impl WaitEdge {
    fn is_ready(&self) -> bool {
        self.ended() || self.signal.is_ready()
    }

    fn ended(&self) -> bool {
        self.end.load(Ordering::Acquire) != WaitEnd::Waiting as u8
    }

    fn end(&self, reason: WaitEnd) {
        let _released = self.signal.released.lock().unwrap();
        self.end.store(reason as u8, Ordering::Release);
        self.signal.ready.notify_all();
    }
}

impl LockRelease {
    pub fn holder(&self) -> TxId {
        self.0.holder
    }

    pub fn is_ready(&self) -> bool {
        self.0.is_ready()
    }

    #[cfg(feature = "cxx-bridge")]
    pub(crate) fn sql_wait_ready(&self) -> bool {
        // SQL already parked this statement with its own lock deadline.
        // Expiring its transaction rolls back writes without shortening that wait.
        self.0.end.load(Ordering::Acquire) == WaitEnd::Cancelled as u8
            || self.0.signal.is_ready()
    }

    /// Returns true if the holder released locks, the waiter ended, or the engine stopped.
    pub fn wait_timeout(&self, timeout: Duration) -> bool {
        let released = self.0.signal.released.lock().unwrap();
        let (released, _) = self
            .0
            .signal
            .ready
            .wait_timeout_while(released, timeout, |released| {
                !*released && !self.0.ended()
            })
            .unwrap();
        *released || self.0.ended()
    }
}

#[derive(Default)]
struct ReleaseSignal {
    released: Mutex<bool>,
    ready: Condvar,
}

impl ReleaseSignal {
    fn is_ready(&self) -> bool {
        *self.released.lock().unwrap()
    }

    fn notify(&self) {
        *self.released.lock().unwrap() = true;
        self.ready.notify_all();
    }
}

#[derive(Default)]
pub(crate) struct State {
    pub rows: Rows,
    pub discarded_versions: BTreeMap<TabletId, u64>,
    pub physical_dependencies: BTreeMap<TabletId, crate::TabletPublication>,
    selected_checkpoint_tablets: Vec<TabletId>,
    selected_checkpoint_generation: u64,
    physical_read_pins: BTreeMap<TabletId, BTreeMap<Option<crate::TabletPublication>, usize>>,
    pub retired_tablets: BTreeMap<TabletId, u64>,
    pub write_schema_versions: BTreeMap<TabletId, NonZeroU64>,
    pub held_snapshots: BTreeMap<SnapshotId, u64>,
    pub(crate) retained_history_floor: Option<u64>,
    row_locks: RowLocks,
    locks_by_transaction: BTreeMap<TxId, Vec<RowLockKey>>,
    schema_locks: BTreeMap<TxId, BTreeMap<SchemaResource, SchemaLockMode>>,
    active_writers: BTreeMap<TxId, ActiveWriter>,
    buffered_redo_bytes: usize,
    committed_dml_stats: BTreeMap<TabletId, DmlCounts>,
    tablet_write_reservations: BTreeMap<TabletId, TabletWriteReservation>,
    pub(crate) held_write_reservations: BTreeMap<TabletId, WriteReservationId>,
    object_lock_transactions: BTreeSet<TxId>,
    transient_object_locks: BTreeMap<TxId, Vec<(LockObject, ObjectLockMode)>>,
    pub(crate) held_object_locks: BTreeMap<ObjectLock, HeldObjectLock>,
    object_lock_waiters: BTreeMap<(u8, u64), (TxId, Vec<(LockObject, ObjectLockMode)>)>,
    object_lock_ticket: u64,
    object_locks_changed: Arc<ReleaseSignal>,
    release_watches: BTreeMap<TxId, Weak<ReleaseSignal>>,
    waits: BTreeMap<TxId, Weak<WaitEdge>>,
    repeatable_reads: BTreeMap<TxId, SnapshotReservation>,
    pub transactions: BTreeMap<TxId, TxEntry>,
    pub latest_version: u64,
    pub catalog_version: u64,
    pub last_id: u64,
    pub reserved_until: u64,
    admission_closed: bool,
    undecided: usize,
    pub(crate) fenced: bool,
}

impl State {
    fn confirm_buffered_redo(&mut self, id: TxId, position: wal::AppendResult) {
        let writer = self.active_writers.get_mut(&id).unwrap();
        let redo = writer.buffered_redo.take().unwrap();
        self.buffered_redo_bytes -= redo.payload.capacity();
        writer.first_lsn.get_or_insert(position.lsn);
        writer.tablets.get_mut(&redo.tablet).unwrap().first_version.get_or_insert(position.scn);
        let entry = self.transactions.get_mut(&id).unwrap();
        entry.part += 1;
        entry.buffered_rows = 0;
    }

    fn running(&self) -> Result<()> {
        if self.fenced {
            return Err(Error::Fenced);
        }
        Ok(())
    }

    fn accepting(&self) -> Result<()> {
        self.running()?;
        if self.admission_closed {
            return Err(Error::AdmissionClosed);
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
        let tablet = target.tablet;
        if self.retired_tablets.contains_key(&tablet) {
            return Err(Error::StaleWrite);
        }
        if self.held_write_reservations.contains_key(&tablet)
            || self.tablet_write_reservations.contains_key(&tablet)
            || self.tablet_object_lock_conflicts(tx.id, tablet, ObjectLockMode::RowExclusive)
        {
            return Err(Error::Conflict);
        }
        if self.write_schema_versions.get(&tablet).is_some_and(|&minimum| target.schema_version < Some(minimum)) {
            return Err(Error::StaleSchema);
        }
        let locks = self.row_locks.get(&tablet);
        if keys.clone().any(|key| {
            locks
                .and_then(|locks| locks.get(key))
                .is_some_and(|&owner| owner != tx.id)
                || self
                    .rows
                    .latest_writer(tablet, key, &self.transactions)
                    .is_some_and(|(writer, outcome)| {
                        writer != tx.id && !matches!(outcome, Outcome::Committed { .. })
                    })
        }) {
            return Err(Error::Conflict);
        }

        let read_version = statement_version.or_else(|| {
            if tx.isolation == Isolation::RepeatableRead {
                self.repeatable_reads.get(&tx.id).map(|reservation| reservation.version)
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
                    self.rows.visible_version(tablet, latest_committed, key, &self.transactions),
                    Some((_, VisibleVersion::Committed { version: committed }))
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
            || self.tablet_write_reservations.get(&tablet).is_some_and(|reservation| reservation.owner != owner)
            || self.active_writers.values().any(|writer| writer.tablets.contains_key(&tablet))
            || self.row_locks.get(&tablet).is_some_and(|locks| !locks.is_empty())
            || self.tablet_object_lock_conflicts(owner, tablet, lock_mode)
        {
            return Err(Error::Conflict);
        }
        Ok(())
    }

    fn write_blocker(&self, tx: TxId, tablet: TabletId, keys: &[&[u8]]) -> Option<TxId> {
        if let Some(reservation) = self.tablet_write_reservations.get(&tablet) {
            return (reservation.owner != tx).then_some(reservation.owner);
        }
        let locks = self.row_locks.get(&tablet);
        keys.iter().find_map(|key| {
            locks
                .and_then(|locks| locks.get(*key).copied())
                .filter(|&holder| holder != tx)
                .or_else(|| {
                    let (holder, outcome) = self.rows.latest_writer(tablet, key, &self.transactions)?;
                    (holder != tx && outcome.is_undecided()).then_some(holder)
                })
        })
    }

    fn require_physical_coverage(
        &self,
        tablet: TabletId,
        coverage: Option<crate::TabletPublication>,
    ) -> Result<()> {
        if let Some(required) = self.physical_dependencies.get(&tablet) {
            if !coverage.is_some_and(|proof| proof.covers(*required)) {
                return Err(Error::PhysicalMergeRequired);
            }
        }
        Ok(())
    }

    fn committed_tablet_rows(
        &self,
        tablet: TabletId,
        lower_exclusive: u64,
        through: u64,
    ) -> Result<TabletRowsExport> {
        self.running()?;
        if through > self.latest_version {
            return Err(Error::InvalidVersion);
        }
        if lower_exclusive >= through || self.tablet_retired_at(tablet, through) {
            return Ok(TabletRowsExport { rows: Vec::new(), logical_row_delta: Some(0) });
        }
        if self.discarded_versions.get(&tablet).is_some_and(|&discarded| lower_exclusive < discarded) {
            return Err(Error::PhysicalMergeRequired);
        }
        self.rows.committed_tablet_rows(tablet, lower_exclusive, through, &self.transactions)
    }

    fn waiting_edge(&self, tx: TxId) -> Option<Arc<WaitEdge>> {
        self.waits
            .get(&tx)
            .and_then(Weak::upgrade)
            .filter(|edge| !edge.is_ready())
    }

    fn suspended_child(&self, parent: TxId) -> Option<TxId> {
        let child = self.transactions.get(&parent)?.suspended_on?;
        self.transactions.get(&child)?.outcome.is_undecided().then_some(child)
    }

    fn deadlock_victim(
        &self,
        waiter: TxId,
        mut holder: TxId,
    ) -> Option<(TxId, Option<Arc<WaitEdge>>)> {
        let mut victim = (waiter, None);
        // Registered edges are acyclic. Transaction IDs follow admission order.
        while holder != waiter {
            if let Some(child) = self.suspended_child(holder) {
                // The parent runs no statement while the child is active.
                // A SQL worker can only unwind a transaction with a real wait.
                holder = child;
                continue;
            }
            let edge = self.waiting_edge(holder)?;
            if holder > victim.0 {
                victim = (holder, Some(Arc::clone(&edge)));
            }
            holder = edge.holder;
        }
        Some(victim)
    }

    fn notify_release(&mut self, holder: TxId) {
        if let Some(signal) = self.release_watches.remove(&holder).and_then(|weak| weak.upgrade()) {
            signal.notify();
        }
        self.notify_object_lock_waiters();
    }

    fn notify_all_releases(&mut self) {
        self.waits.clear();
        for watch in std::mem::take(&mut self.release_watches).into_values() {
            if let Some(signal) = watch.upgrade() {
                signal.notify();
            }
        }
        self.notify_object_lock_waiters();
    }

    fn notify_object_lock_waiters(&mut self) {
        if !self.object_lock_waiters.is_empty() {
            std::mem::take(&mut self.object_locks_changed).notify();
        }
    }

    fn fence(&mut self) {
        self.fenced = true;
        self.notify_all_releases();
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
        self.object_lock_transactions.iter().flat_map(|&owner| {
            self.transactions[&owner].effects.iter().flat_map(move |effects| {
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
        if self.held_object_locks.is_empty() && self.transient_object_locks.is_empty()
            && self.object_lock_transactions.is_empty() && self.object_lock_waiters.is_empty()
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
            || self.transient_object_locks.iter().any(|(&owner, locks)| {
                owner != tx && locks.iter().any(|&(object, mode)| object == tablet && conflicts(mode))
            })
            || self.pending_object_locks().any(|(owner, update)| {
                owner != tx && update.action == ObjectLockAction::Acquire
                    && update.locks_for(tablet).any(|lock| conflicts(lock.mode))
            })
            || (self.object_lock_waiters.values().any(|(owner, locks)| {
                    *owner != tx && locks.iter().any(|&(object, mode)| object == tablet && conflicts(mode))
                })
                && !self.active_writers.get(&tx).is_some_and(|writer| writer.tablets.contains_key(&tablet_id))
                && !self.row_locks.get(&tablet_id).is_some_and(|locks| locks.values().any(|&owner| owner == tx))
                && !self.transient_object_locks.get(&tx).is_some_and(|locks| {
                    locks.iter().any(|&(object, mode)| object == tablet && mode.covers(requested))
                }))
    }

    fn check_live_object_locks(&self, tx: TxId, object: LockObject, mode: ObjectLockMode) -> Result<()> {
        if object.kind == ObjectLockKind::Tablet {
            let tablet = TabletId(object.id.get());
            if self.held_write_reservations.contains_key(&tablet)
                || self.tablet_write_reservations.get(&tablet).is_some_and(|reservation| reservation.owner != tx)
                || (!mode.compatible(ObjectLockMode::RowExclusive)
                    && (self.active_writers.iter().any(|(&owner, writer)| owner != tx && writer.tablets.contains_key(&tablet))
                        || self.row_locks.get(&tablet).is_some_and(|locks| locks.values().any(|&owner| owner != tx))))
            {
                return Err(Error::Conflict);
            }
        }
        if self.transient_object_locks.iter().any(|(&owner, locks)| {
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
            Decision::Intent => Outcome::IntentDurable,
            Decision::Commit => Outcome::Committed { version },
            Decision::Abort => Outcome::Aborted,
        };
        let entry = self.transactions.entry(tx).or_default();
        entry.part = part;
        entry.outcome = outcome;
        if decision != Decision::Commit {
            return outcome;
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
        let Entry::Occupied(mut held) = self.locks_by_transaction.entry(tx) else {
            debug_assert_eq!(retained, 0);
            return false;
        };
        let released = retained < held.get().len();
        for (tablet, key) in held.get_mut().drain(retained..) {
            Self::unlink_row_lock(&mut self.row_locks, tx, tablet, &key);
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
        let held = self.locks_by_transaction.get_mut(&tx).unwrap();
        held.retain(|key| !discarded.contains(key));
        if held.is_empty() {
            self.locks_by_transaction.remove(&tx);
        }
        for (tablet, key) in discarded {
            Self::unlink_row_lock(&mut self.row_locks, tx, *tablet, key);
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

#[derive(Clone)]
pub struct Reader {
    owner: Arc<()>,
    pub(crate) state: Arc<RwLock<State>>,
    snapshots: Arc<SnapshotReservations>,
}

impl Reader {
    pub(crate) fn new(mut state: State) -> Self {
        state.selected_checkpoint_tablets = state.physical_dependencies.keys().copied().collect();
        Self {
            owner: Arc::new(()),
            state: Arc::new(RwLock::new(state)),
            snapshots: Arc::default(),
        }
    }

    pub(crate) fn fence(&self) {
        self.state.write().unwrap().fence();
    }

    pub(crate) fn snapshot_at(&self, version: u64) -> Result<Snapshot> {
        let state = self.state.read().unwrap();
        state.running()?;
        Ok(self.make_snapshot(ReadView { version, transaction: None }))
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

    fn make_snapshot(&self, view: ReadView) -> Snapshot {
        Snapshot {
            reader: self.clone(),
            view,
            statement: None,
            branch: None,
            _reservation: Arc::new(self.snapshots.reserve(view.version)),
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

    /// Bytes in resident MVCC keys, version entries and row payloads.
    /// The count excludes allocation overhead, spare capacity and temporary exports.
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
        Ok(keys
            .iter()
            .map(|key| {
                state
                    .rows
                    .get(tablet, view, key, &state.transactions)
            })
            .collect())
    }

    /// Return changes in request order. A missing entry leaves the physical row
    /// available, while a visible change with no value deletes that row.
    pub fn read_changes(
        &self,
        snapshot: &Snapshot,
        tablet: TabletId,
        keys: &[&[u8]],
    ) -> Result<Vec<Option<PointChange>>> {
        self.read_point_overlay(snapshot, tablet, keys, None)
    }

    fn read_point_overlay(
        &self,
        snapshot: &Snapshot,
        tablet: TabletId,
        keys: &[&[u8]],
        coverage: Option<crate::TabletPublication>,
    ) -> Result<Vec<Option<PointChange>>> {
        let state = self.state.read().unwrap();
        self.validate_snapshot(&state, snapshot)?;
        if state.tablet_retired_at(tablet, snapshot.version()) {
            return Ok(keys.iter().map(|_| None).collect());
        }
        state.require_physical_coverage(tablet, coverage)?;
        let view = snapshot.view_for(tablet);
        Ok(keys
            .iter()
            .map(|key| {
                let (value, version) =
                    state
                        .rows
                        .visible_version(tablet, view, key, &state.transactions)?;
                if coverage.is_some_and(|proof| proof.covers_version(version)) {
                    return None;
                }
                Some(PointChange {
                    value: value.map(<[u8]>::to_vec),
                    version,
                })
            })
            .collect())
    }

    /// Resolve records emitted by physical storage using the same view as
    /// Memtable lookups. A missing transaction result is an error.
    pub fn resolve_versions(
        &self,
        snapshot: &Snapshot,
        rows: &[VersionRef],
    ) -> Result<Vec<Visibility>> {
        let state = self.state.read().unwrap();
        self.validate_snapshot(&state, snapshot)?;
        if snapshot.branch.is_some() {
            return Err(Error::InvalidSnapshot);
        }
        rows.iter()
            .map(|&row| {
                let entry = state
                    .transactions
                    .get(&row.transaction)
                    .ok_or(Error::InvalidVersion)?;
                if row.sequence == 0 || row.sequence > entry.sequence {
                    return Err(Error::InvalidVersion);
                }
                Ok(resolve_version(snapshot.view, entry, row))
            })
            .collect()
    }

    pub fn scan(
        &self,
        snapshot: &Snapshot,
        tablet: TabletId,
        range: ScanRange<'_>,
    ) -> Result<Vec<ScanRow>> {
        self.scan_rows(snapshot, tablet, range, None, |key, value, _| {
            let value = value?.to_vec();
            Some(ScanRow {
                key: key.to_vec(),
                value,
            })
        })
    }

    /// Return ordered visible versions for a physical merge, including deletions.
    /// Each deletion counts toward the page limit. Resume with an exclusive
    /// bound at the last returned key, using the same snapshot.
    pub fn scan_changes(
        &self,
        snapshot: &Snapshot,
        tablet: TabletId,
        range: ScanRange<'_>,
    ) -> Result<Vec<ScanChange>> {
        self.scan_overlay(snapshot, tablet, range, None)
    }

    fn scan_overlay(
        &self,
        snapshot: &Snapshot,
        tablet: TabletId,
        range: ScanRange<'_>,
        coverage: Option<crate::TabletPublication>,
    ) -> Result<Vec<ScanChange>> {
        self.scan_rows(snapshot, tablet, range, coverage, |key, value, version| {
            if coverage.is_some_and(|proof| proof.covers_version(version)) {
                return None;
            }
            Some(ScanChange {
                key: key.to_vec(),
                value: value.map(<[u8]>::to_vec),
                version,
            })
        })
    }

    fn scan_rows<T>(
        &self,
        snapshot: &Snapshot,
        tablet: TabletId,
        range: ScanRange<'_>,
        coverage: Option<crate::TabletPublication>,
        project: impl FnMut(&[u8], Option<&[u8]>, VisibleVersion) -> Option<T>,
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
        Ok(state
            .rows
            .scan(tablet, snapshot.view_for(tablet), range, &state.transactions, project))
    }

    fn validate_snapshot(&self, state: &State, snapshot: &Snapshot) -> Result<()> {
        self.check_owner(&snapshot.reader.owner)?;
        state.running()?;
        if snapshot.branch.as_ref().is_some_and(|branch| !branch.is_valid()) {
            return Err(Error::InvalidSnapshot);
        }
        if let Some(own) = snapshot.view.transaction {
            let entry = state.transactions.get(&own.tx).ok_or(Error::InvalidSnapshot)?;
            if entry.outcome != Outcome::Active
                || entry
                    .savepoints
                    .as_deref()
                    .is_some_and(|points| range_contains(&points.invalid_views, own.view_clock))
            {
                return Err(Error::InvalidSnapshot);
            }
            if snapshot.statement.is_some_and(|index| {
                entry
                    .savepoints
                    .as_deref()
                    .is_none_or(|points| !points.boundaries.contains_key(&index))
            }) {
                return Err(Error::InvalidStatement);
            }
        }
        Ok(())
    }
}

#[derive(Default)]
struct DeadlineQueue {
    state: Mutex<DeadlineState>,
    changed: Condvar,
}

#[derive(Default)]
struct DeadlineState {
    started: bool,
    stopped: bool,
    pending: BTreeMap<(Instant, TxId), Arc<Mutex<TransactionOperation>>>,
}

impl DeadlineQueue {
    fn start(self: &Arc<Self>, engine: Weak<Engine>) -> Result<()> {
        let mut state = self.state.lock().unwrap();
        if !state.started {
            let queue = Arc::clone(self);
            thread::Builder::new()
                .name("txn-deadlines".into())
                .spawn(move || {
                    while let Some((id, operation)) = queue.next() {
                        let Some(engine) = engine.upgrade() else { break };
                        let operation = operation.lock().unwrap();
                        if !matches!(*operation, TransactionOperation::InstallingEffects) {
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
            state.started = true;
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
        let first = state.pending.first_key_value().is_some_and(|(first, _)| key == *first);
        state.pending.remove(&key);
        if first {
            self.changed.notify_one();
        }
    }

    fn stop(&self) {
        let mut state = self.state.lock().unwrap();
        state.stopped = true;
        state.pending.clear();
        self.changed.notify_one();
    }

    fn next(&self) -> Option<(TxId, Arc<Mutex<TransactionOperation>>)> {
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

pub struct Engine {
    reader: Reader,
    wal: Stream,
    append_lifetime: RwLock<()>,
    redo_buffer_budget: AtomicUsize,
    reserve_ids: Mutex<()>,
    outcome_reclaim_cursor: Mutex<TxId>,
    checkpoint_generation: AtomicU64,
    deadlines: Arc<DeadlineQueue>,
    // Reserve in WAL order, then advance snapshot visibility in that same order.
    pending_commits: Mutex<VecDeque<u64>>,
    published: Condvar,
    #[cfg(test)]
    pub(crate) before_publish: Mutex<Option<CommitHook>>,
    #[cfg(test)]
    pub(crate) before_mark_applied: Mutex<Option<CommitHook>>,
    #[cfg(test)]
    pub(crate) before_enqueue: Mutex<Option<AppendHook>>,
}

impl Drop for Engine {
    fn drop(&mut self) {
        self.deadlines.stop();
        self.state.write().unwrap().notify_all_releases();
    }
}

/// Result of a storage-aware commit.
#[must_use]
pub enum CommitProgress {
    Published(u64),
    Install(EffectCommit),
}

/// Durable commit awaiting installation of its storage effects.
#[must_use]
pub struct EffectCommit {
    engine: Arc<Engine>,
    transaction: TxId,
    part: u64,
    operation: Arc<Mutex<TransactionOperation>>,
    apply: Option<DurableApply>,
    effects: Arc<log::EffectBatch>,
}

impl EffectCommit {
    pub fn version(&self) -> u64 {
        self.apply.as_ref().unwrap().position().scn
    }

    pub fn lsn(&self) -> u64 {
        self.apply.as_ref().unwrap().position().lsn
    }

    /// The last published row version before this durable decision.
    pub fn source_version(&self) -> u64 {
        self.engine.reader.state.read().unwrap().latest_version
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

    /// Acknowledge that the effects are installed durably at `version()`.
    pub fn publish(mut self) -> Result<u64> {
        let apply = self.apply.take().unwrap();
        let result = self.engine.publish_commit(self.transaction, self.part, apply, self.effects.as_slice());
        if result.is_err() {
            self.engine.fence_unpublished_effects();
        } else {
            *self.operation.lock().unwrap() = TransactionOperation::Idle;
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
    /// Take ownership of a transaction-only WAL and recover it before admitting work.
    /// No other writer may append to this stream.
    pub fn recover(wal: Stream) -> Result<Self> {
        Recovery::recover_exclusive(wal, None, &[])
    }

    /// Restore a durable checkpoint and apply the transaction WAL suffix.
    /// No other writer may append to this stream.
    pub fn recover_from_checkpoint(wal: Stream, image: &[u8]) -> Result<Self> {
        Recovery::recover_exclusive(wal, Some(image), &[])
    }

    /// Reopen an exclusive WAL whose checkpoint relies on durable physical data.
    /// The caller supplies coverage from its installed tablet roots.
    pub fn recover_from_checkpoint_with_physical(
        wal: Stream,
        image: &[u8],
        installed: &[crate::TabletPublication],
    ) -> Result<Self> {
        Recovery::recover_exclusive(wal, Some(image), installed)
    }

    /// Capture an image of this engine and its exclusively owned WAL stream.
    /// The caller must durably publish the complete image before recycling the WAL prefix.
    pub fn checkpoint(&self) -> Result<Checkpoint> {
        const RECLAIM_VERSIONS_PER_CHECKPOINT: usize = 4_096;

        let image = self.freeze_checkpoint()?.into_checkpoint();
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

    /// Reclaim finalized outcomes and capture the checkpoint used by the standalone instance.
    ///
    /// Use this when snapshot readers hold transaction handles or row references,
    /// physical rows carry resolved commit versions, and change readers use WAL.
    /// Callers that promise outcome lookups after all references are dropped
    /// can use `checkpoint` and select their own eligible range with `reclaim_outcomes`.
    pub fn checkpoint_reclaiming_outcomes(&self) -> Result<Checkpoint> {
        const OUTCOMES_PER_CHECKPOINT: NonZeroUsize = NonZeroUsize::new(4096).unwrap();
        {
            let mut cursor = self.outcome_reclaim_cursor.lock().unwrap();
            let progress = self.reclaim_outcomes(*cursor..TxId(u64::MAX), OUTCOMES_PER_CHECKPOINT)?;
            *cursor = progress.next.unwrap_or(TxId(0));
        }
        self.checkpoint()
    }

    /// Capture an applied WAL cutoff for physical row export and checkpoint encoding.
    /// The frozen view is independent of subsequent writes and does not publish durable data.
    pub fn freeze_checkpoint(&self) -> Result<FrozenCheckpoint> {
        let state = self.state.read().unwrap();
        state.running()?;
        let position = self.wal.applied_tail().map_err(Error::Wal)?;
        let generation = self.checkpoint_generation.fetch_update(Ordering::Relaxed, Ordering::Relaxed,
            |generation| generation.checked_add(1)).map_err(|_| Error::Exhausted)? + 1;
        Ok(FrozenCheckpoint::capture(Arc::clone(&self.owner), generation, position, &state))
    }

    /// Record the image durably selected by the storage owner. Capture,
    /// durable selection, acknowledgment and tablet deletion must be serialized
    /// by that owner.
    pub fn acknowledge_checkpoint(&self, checkpoint: &Checkpoint) -> Result<()> {
        self.check_owner(&checkpoint.owner)?;
        let mut state = self.state.write().unwrap();
        state.running()?;
        if checkpoint.generation < state.selected_checkpoint_generation {
            return Err(Error::InvalidCheckpoint);
        }
        state.selected_checkpoint_generation = checkpoint.generation;
        state.selected_checkpoint_tablets.clone_from(&checkpoint.required_tablets);
        Ok(())
    }

    /// Decide whether physical GC can remove a tablet's row coverage after
    /// storage has checked that the tablet is deleted.
    pub fn can_release_tablet(&self, tablet: TabletId) -> Result<bool> {
        let state = self.state.read().unwrap();
        state.running()?;
        if state.selected_checkpoint_tablets.binary_search(&tablet).is_ok() {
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
        if self.wal.applied_tail().map_err(Error::Wal)?.prev_scn < minimum {
            return Err(Error::Wal(wal::Error::ApplyPending));
        }
        Ok(state.rows.tablets().filter(|tablet| {
            !state.tablet_retired_at(*tablet, state.latest_version)
        }).collect())
    }

    /// Estimate the resident bytes that a physical Tablet can publish, capped
    /// at the caller's remaining freeze budget. The storage owner supplies the
    /// installed cutoff. Live writers and older covered versions do not count.
    pub fn unpublished_committed_bytes(
        &self,
        tablet: TabletId,
        published_through: u64,
        limit: usize,
    ) -> usize {
        let state = self.state.read().unwrap();
        if limit == 0 || state.fenced || published_through >= state.latest_version
            || state.tablet_retired_at(tablet, state.latest_version)
        {
            return 0;
        }
        state.rows.unpublished_committed_bytes(tablet, published_through, limit, &state.transactions)
    }

    /// Reclaim superseded versions once the caller has durably installed the
    /// physical Tablet and reports its coverage for this export.
    ///
    /// The installed coverage can include the whole export or end at its start.
    /// The latter continues a bounded reclamation pass for an installed base.
    pub fn reclaim_published_tablet_history(
        &self,
        boundary: &crate::TabletFreezeBoundary,
        installed: crate::TabletPublication,
        budget: NonZeroUsize,
    ) -> Result<usize> {
        self.validate_tablet_publication(boundary, installed)?;
        self.reclaim_committed_versions(installed.tablet, installed.through, budget)
    }

    /// Remove all covered versions through the oldest live snapshot.
    /// This preserves the in-memory conflict checks of existing writers.
    /// The storage owner must preserve history through `oldest_readable_version`
    /// and supply a pinned physical base for subsequent reads. The result
    /// contains the number of removed versions and whether this pass has more
    /// keys to examine. Run another pass after a blocked reader releases.
    pub fn evict_published_tablet_rows(
        &self,
        boundary: &crate::TabletFreezeBoundary,
        installed: crate::TabletPublication,
        budget: NonZeroUsize,
    ) -> Result<(usize, bool)> {
        if installed.tablet.0 == 0 {
            return Err(Error::InvalidVersion);
        }
        self.validate_tablet_publication(boundary, installed)?;
        self.evict_installed_tablet_rows(installed, budget)
    }

    /// Resume eviction from the durable Tablet root, including after restart.
    /// The storage owner must supply coverage read directly from the installed
    /// root and preserve its history for physically backed reads.
    pub fn evict_installed_tablet_rows(
        &self,
        installed: crate::TabletPublication,
        budget: NonZeroUsize,
    ) -> Result<(usize, bool)> {
        let position = self.wal.applied_tail().map_err(Error::Wal)?;
        if installed.tablet.0 == 0
            || installed.from_exclusive >= installed.through
            || installed.replay_lsn == 0
            || installed.replay_lsn > position.curr_lsn
            || installed.through > position.prev_scn
            || (installed.replay_lsn == position.curr_lsn) != (installed.through == position.prev_scn)
        {
            return Err(Error::InvalidVersion);
        }
        let (reclaimed, more) = {
            let mut state = self.state.write().unwrap();
            state.running()?;
            if state.retired_tablets.contains_key(&installed.tablet) {
                return Ok((0, false));
            }
            let through = state.latest_version.min(installed.through)
                .min(self.snapshots.oldest().unwrap_or(u64::MAX));
            if through <= installed.from_exclusive
                || state.physical_read_pins.get(&installed.tablet).is_some_and(|pins| {
                    pins.keys().any(|proof| !proof.is_some_and(|proof| proof.covers(installed)))
                })
            {
                return Ok((0, false));
            }
            state.require_physical_coverage(installed.tablet, Some(installed))?;
            let State { rows, transactions, discarded_versions, physical_dependencies, .. } = &mut *state;
            let mut discarded = 0;
            let reclaimed = rows.reclaim_committed(
                installed.tablet, through, Some(installed.from_exclusive), budget, transactions, &mut discarded,
            );
            if !reclaimed.is_empty() {
                let prior = discarded_versions.entry(installed.tablet).or_default();
                *prior = (*prior).max(discarded);
                physical_dependencies.insert(installed.tablet, installed);
            }
            (reclaimed, rows.has_pending_committed_reclaim(installed.tablet))
        };
        Ok((reclaimed.len(), more))
    }

    fn validate_tablet_publication(
        &self,
        boundary: &crate::TabletFreezeBoundary,
        installed: crate::TabletPublication,
    ) -> Result<()> {
        self.check_owner(&boundary.owner)?;
        let position = boundary.position;
        let installs_export = installed.through == position.prev_scn
            && installed.replay_lsn == position.curr_lsn;
        let covers_base = installed.through == boundary.lower_exclusive
            && installed.replay_lsn <= position.curr_lsn;
        if installed.tablet != boundary.tablet
            || installed.from_exclusive > boundary.lower_exclusive
            || installed.from_exclusive >= installed.through
            || installed.replay_lsn == 0
            || !(installs_export || covers_base)
        {
            return Err(Error::InvalidVersion);
        }
        Ok(())
    }

    /// Reclaim superseded committed versions after durable physical publication.
    ///
    /// `persisted_through` certifies that the caller durably published all
    /// committed versions up to that cutoff. Before discarding anything, keep
    /// the last version readable by the oldest reserved snapshot for each key.
    /// The budget counts examined versions and rounds up to the end of a key.
    pub(crate) fn reclaim_committed_versions(
        &self,
        tablet: TabletId,
        persisted_through: u64,
        budget: NonZeroUsize,
    ) -> Result<usize> {
        let reclaimed = {
            let mut state = self.state.write().unwrap();
            state.running()?;
            let floor = state.read_floor(&self.snapshots).min(persisted_through);
            if floor == 0 {
                return Ok(0);
            }
            let State { rows, transactions, discarded_versions, .. } = &mut *state;
            let mut discarded = discarded_versions.get(&tablet).copied().unwrap_or(0);
            let reclaimed = rows.reclaim_committed(tablet, floor, None, budget, transactions, &mut discarded);
            if !reclaimed.is_empty() {
                discarded_versions.insert(tablet, discarded);
            }
            reclaimed
        };
        Ok(reclaimed.len())
    }

    /// Freeze the committed versions of one tablet in (lower_exclusive, latest_version].
    ///
    /// Fails if any selected deletion lacks a lossless storage rowkey. This
    /// export neither publishes storage data nor grants WAL retention authority.
    pub fn freeze_tablet(&self, tablet: TabletId, lower_exclusive: u64) -> Result<FrozenTablet> {
        let state = self.state.read().unwrap();
        state.running()?;
        let latest_version = state.latest_version;
        let position = self.wal.applied_tail().map_err(Error::Wal)?;
        if lower_exclusive > position.prev_scn {
            return Err(Error::InvalidVersion);
        }
        let rows = state.committed_tablet_rows(tablet, lower_exclusive, latest_version)?;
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

    pub(crate) fn start(wal: Stream, reader: Reader) -> Result<Self> {
        let engine = Self {
            reader,
            wal,
            append_lifetime: RwLock::new(()),
            redo_buffer_budget: AtomicUsize::new(MAX_REDO_BUFFER_BUDGET),
            reserve_ids: Mutex::new(()),
            outcome_reclaim_cursor: Mutex::new(TxId(0)),
            checkpoint_generation: AtomicU64::new(0),
            deadlines: Arc::default(),
            pending_commits: Mutex::new(VecDeque::new()),
            published: Condvar::new(),
            #[cfg(test)]
            before_publish: Mutex::new(None),
            #[cfg(test)]
            before_mark_applied: Mutex::new(None),
            #[cfg(test)]
            before_enqueue: Mutex::new(None),
        };
        if let Err(error) = engine.finish_replay() {
            engine.reader.fence();
            return Err(error);
        }
        Ok(engine)
    }

    pub fn begin(&self, isolation: Isolation) -> Result<Transaction> {
        self.begin_with_access(isolation, false, true, None, 0, true)
    }

    pub fn begin_read_only(&self, isolation: Isolation) -> Result<Transaction> {
        self.begin_with_access(isolation, true, true, None, 0, true)
    }

    /// Fix the repeatable-read version on the first read or data write.
    pub fn begin_at_first_access(&self, isolation: Isolation, read_only: bool) -> Result<Transaction> {
        self.begin_with_access(isolation, read_only, false, None, 0, true)
    }

    /// Admit a transaction with an absolute monotonic deadline and first-access
    /// snapshot selection. The engine rolls back idle transactions at expiry
    /// and does not accept a first commit decision after the deadline.
    pub fn begin_until(
        self: &Arc<Self>,
        isolation: Isolation,
        read_only: bool,
        deadline: Instant,
    ) -> Result<Transaction> {
        self.begin_for_client_until(isolation, read_only, deadline, 0, true)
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
        self.begin_with_access(isolation, read_only, false, Some(deadline), client_id, explicit)
    }

    fn begin_with_access(
        &self,
        isolation: Isolation,
        read_only: bool,
        pin_at_begin: bool,
        deadline: Option<Instant>,
        client_id: u32,
        explicit: bool,
    ) -> Result<Transaction> {
        loop {
            let mut state = self.state.write().unwrap();
            state.accepting()?;
            if state.last_id < state.reserved_until {
                self.wal.check_local_append_enabled().map_err(Error::Wal)?;
                state.last_id += 1;
                let id = TxId(state.last_id);
                if isolation == Isolation::RepeatableRead && pin_at_begin {
                    let reservation = self.snapshots.reserve(state.latest_version);
                    state.repeatable_reads.insert(id, reservation);
                }
                let tx = self.handle(id, isolation, read_only, deadline);
                state.transactions.insert(
                    id,
                    TxEntry {
                        client_id,
                        explicit,
                        read_only,
                        handle: Arc::downgrade(&tx.operation),
                        deadline,
                        ..TxEntry::default()
                    },
                );
                state.undecided += 1;
                if let Some(deadline) = deadline {
                    self.deadlines.insert(deadline, &tx);
                }
                return Ok(tx);
            }
            drop(state);
            self.reserve_ids()?;
        }
    }

    /// Stop new admission. Previously admitted transactions can finish.
    pub fn close_admission(&self) -> Result<()> {
        let mut state = self.state.write().unwrap();
        state.running()?;
        state.admission_closed = true;
        Ok(())
    }

    /// After closing admission, wait for both the transaction decisions and
    /// the application of their WAL records before fencing the shared stream.
    pub fn transactions_drained(&self) -> Result<bool> {
        let state = self.state.read().unwrap();
        state.running()?;
        if !state.admission_closed || state.undecided != 0 {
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
        let mut pending = self.pending_commits.lock().unwrap();
        let _enqueues = self.append_lifetime.write().unwrap();
        self.fence_pending(&mut pending);
    }

    fn reserve_ids(&self) -> Result<()> {
        const ID_BLOCK_SIZE: u64 = 1024;
        let _reserving = self.reserve_ids.lock().unwrap();
        let through = {
            let state = self.state.read().unwrap();
            state.accepting()?;
            if state.last_id < state.reserved_until {
                return Ok(());
            }
            let through = state.reserved_until.saturating_add(ID_BLOCK_SIZE);
            if through == state.reserved_until {
                return Err(Error::Exhausted);
            }
            through
        };
        let apply = self.append(log::encode(TxId(0), 0, Event::ReserveIds(through))?)?;
        let mut state = self.state.write().unwrap();
        state.running()?;
        state.reserved_until = through;
        drop(state);
        self.check_append(apply.mark_applied())
    }

    fn handle(
        &self,
        id: TxId,
        isolation: Isolation,
        read_only: bool,
        deadline: Option<Instant>,
    ) -> Transaction {
        Transaction {
            owner: Arc::clone(&self.owner),
            id,
            isolation,
            read_only,
            deadline,
            operation: Arc::new(Mutex::new(TransactionOperation::Idle)),
        }
    }

    pub fn admit_read(&self) -> Result<Snapshot> {
        let state = self.state.read().unwrap();
        state.accepting()?;
        self.wal.check_local_append_enabled().map_err(Error::Wal)?;
        self.snapshot_locked(&state, None)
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
            self.make_snapshot(ReadView { version, transaction: None })
        }))
    }

    /// Reopen a source from the progress row recovered with its destination
    /// effects. The caller retains this durable replay LSN while offline.
    pub fn resume_change_stream(
        &self,
        key: ChangeCheckpointKey<'_>,
        services: &[u16],
    ) -> Result<Option<(ChangeStream, ChangeCheckpoint)>> {
        let snapshot = self.snapshot(None)?;
        key.load(&snapshot)?.map(|checkpoint| {
            let stream = ChangeStream::open_with_services(
                self.wal.clone(), checkpoint, services.iter().copied(),
            )?;
            Ok((stream, checkpoint))
        }).transpose()
    }

    /// Start delivery for a consumer whose destination already has a seed.
    /// The seed must cover the source snapshot at the first cut. Consumers
    /// that copy rows at the cut use bootstrap_change_stream and initialize
    /// their progress row in the same transaction as the copy.
    pub fn open_seeded_change_stream(
        &self,
        key: ChangeCheckpointKey<'_>,
        services: &[u16],
    ) -> Result<(ChangeStream, ChangeCheckpoint)> {
        if let Some(resumed) = self.resume_change_stream(key, services)? {
            return Ok(resumed);
        }

        let seed = self.bootstrap_change_stream(services)?;
        let tx = self.begin(Isolation::ReadCommitted)?;
        let result = (|| {
            let statement = self.begin_statement(&tx)?;
            key.initialize(self, &tx, &statement, &seed)?;
            self.end_statement(&tx, &statement, false)?;
            self.commit(&tx)
        })();
        if let Err(error) = result {
            let _ = self.abort(&tx);
            return Err(error);
        }
        let checkpoint = seed.checkpoint();
        Ok((seed.into_stream(), checkpoint))
    }

    /// Persist scan-only progress after the consumer filters events. An open
    /// transaction can still pin its first redo. Write a new position only
    /// when it makes another WAL block eligible for recycling.
    pub fn checkpoint_change_scan(
        &self,
        key: ChangeCheckpointKey<'_>,
        stream: &mut ChangeStream,
        expected: ChangeCheckpoint,
    ) -> Result<ChangeCheckpoint> {
        let Some(next) = stream.recyclable_scan_checkpoint(expected)? else {
            return Ok(expected);
        };
        let tx = self.begin(Isolation::ReadCommitted)?;
        let result = (|| {
            let statement = self.begin_statement(&tx)?;
            key.stage_position(self, &tx, &statement, Some(expected), next)?;
            self.end_statement(&tx, &statement, false)?;
            self.commit(&tx)
        })();
        if let Err(error) = result {
            let _ = self.abort(&tx);
            return Err(error);
        }
        stream.confirm_checkpoint(next)?;
        Ok(next)
    }

    /// Remove the restart position of a drained consumer. This lets a later
    /// destination generation take a fresh seed after the old WAL is recycled.
    pub fn forget_change_stream(&self, key: ChangeCheckpointKey<'_>) -> Result<()> {
        if key.load(&self.snapshot(None)?)?.is_none() {
            return Ok(());
        }
        let tx = self.begin(Isolation::ReadCommitted)?;
        let result = (|| {
            let statement = self.begin_statement(&tx)?;
            self.write_statement_batch(&tx, &statement, key.tablet, &[Mutation::delete(key.key)])?;
            self.end_statement(&tx, &statement, false)?;
            self.commit(&tx)
        })();
        if let Err(error) = result {
            let _ = self.abort(&tx);
            return Err(error);
        }
        Ok(())
    }

    /// Capture a committed seed and the row stream that follows it. Existing
    /// uncommitted transactions can finish after the seed. Their WAL must still
    /// be retained. If an active prefix was recycled, retry once it is decided.
    /// An opaque service with pending work must establish its own seed.
    pub fn bootstrap_change_stream(
        &self,
        services: &[u16],
    ) -> Result<ChangeBootstrap> {
        let state = self.state.read().unwrap();
        state.accepting()?;
        let boundary = self.wal.applied_tail().map_err(Error::Wal)?;
        if state.latest_version > boundary.prev_scn {
            return Err(Error::ReplayIncomplete);
        }
        let replay_lsn = state.active_writers.values()
            .filter_map(|writer| writer.first_lsn)
            .min()
            .unwrap_or(boundary.curr_lsn);
        let checkpoint = ChangeCheckpoint {
            replay_lsn,
            delivered_through_lsn: boundary.curr_lsn,
            catalog_version: state.catalog_version,
        };
        let snapshot = self.snapshot_locked(&state, None)?;
        let stream = ChangeStream::open_with_services(self.wal.clone(), checkpoint, services.iter().copied())?;
        Ok(ChangeBootstrap::new(snapshot, stream, checkpoint))
    }

    /// Apply a new default isolation to a transaction that has only taken read snapshots.
    /// Statement and explicit savepoint admission fix the isolation for the rest of the transaction.
    pub fn update_idle_isolation(&self, tx: &mut Transaction, isolation: Isolation) -> Result<()> {
        self.check_owner(&tx.owner)?;
        if tx.isolation == isolation {
            return Ok(());
        }
        let operation = self.lock_active_operation(tx)?;
        let mut state = self.state.write().unwrap();
        state.running()?;
        let entry = &state.transactions[&tx.id];
        if entry.outcome != Outcome::Active {
            return Err(Error::Finished);
        }
        if entry.part == 0
            && entry.savepoints.is_none()
            && entry.effects.is_none()
            && !state.locks_by_transaction.contains_key(&tx.id)
            && !state.schema_locks.contains_key(&tx.id)
            && !state.transient_object_locks.contains_key(&tx.id)
            && !state.tablet_write_reservations.values().any(|reservation| reservation.owner == tx.id)
        {
            state.repeatable_reads.remove(&tx.id);
            drop(operation);
            tx.isolation = isolation;
        }
        Ok(())
    }

    pub fn snapshot(&self, transaction: Option<&Transaction>) -> Result<Snapshot> {
        let _operation = if let Some(tx) = transaction {
            self.check_owner(&tx.owner)?;
            Some(self.lock_active_operation(tx)?)
        } else {
            None
        };
        let state = self.state.read().unwrap();
        state.running()?;
        if let Some(tx) = transaction.filter(|tx| {
            tx.isolation == Isolation::RepeatableRead && !state.repeatable_reads.contains_key(&tx.id)
        }) {
            drop(state);
            let mut state = self.state.write().unwrap();
            state.running()?;
            self.pin_repeatable_read(&mut state, tx)?;
            self.snapshot_locked(&state, Some(tx))
        } else {
            self.snapshot_locked(&state, transaction)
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
        Ok(self.reader.make_snapshot(ReadView { version, transaction: None }))
    }

    fn pin_repeatable_read(&self, state: &mut State, tx: &Transaction) -> Result<()> {
        if tx.isolation == Isolation::RepeatableRead {
            if state.transactions[&tx.id].outcome != Outcome::Active {
                return Err(Error::Finished);
            }
            let version = state.latest_version;
            state.repeatable_reads.entry(tx.id).or_insert_with(|| self.snapshots.reserve(version));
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
        if let Some(tx) = transaction {
            let entry = &state.transactions[&tx.id];
            if entry.outcome != Outcome::Active {
                return Err(Error::Finished);
            }
            if tx.isolation == Isolation::RepeatableRead {
                view.version = state.repeatable_reads.get(&tx.id).ok_or(Error::InvalidSnapshot)?.version;
            }
            view.transaction = Some(OwnWrites {
                tx: tx.id,
                sequence: entry.sequence,
                view_clock: entry.view_clock(),
            });
        }
        Ok(self.reader.make_snapshot(view))
    }

    fn validate_statement(&self, state: &State, tx: TxId, statement: &Statement) -> Result<()> {
        self.check_owner(&statement.boundary.owner)?;
        if statement.boundary.tx != tx
            || !state.transactions[&tx]
                .savepoints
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
        self.check_owner(&tx.owner)?;
        if tx.read_only {
            return Err(Error::ReadOnly);
        }
        let _operation = self.lock_active_operation(tx)?;
        let mut state = self.state.write().unwrap();
        state.running()?;
        if state.transactions[&tx.id].outcome != Outcome::Active {
            return Err(Error::Finished);
        }
        self.wal.check_local_append_enabled().map_err(Error::Wal)?;
        if state.schema_locks.iter().any(|(&owner, locks)| {
            owner != tx.id
                && locks.get(&resource).is_some_and(|&held| {
                    mode == SchemaLockMode::Exclusive || held == SchemaLockMode::Exclusive
                })
        }) {
            return Err(Error::Conflict);
        }
        let held = state
            .schema_locks
            .entry(tx.id)
            .or_default()
            .entry(resource)
            .or_insert(mode);
        if mode == SchemaLockMode::Exclusive {
            *held = mode;
        }
        Ok(())
    }

    /// Register that a suspended transaction is waiting for a new autonomous child.
    /// The dependency ends with the child's decision. Only a transaction with an
    /// actual lock wait can become a deadlock victim through this relationship.
    pub fn register_suspended_parent(&self, child: &Transaction, parent: TxId) -> Result<()> {
        self.check_owner(&child.owner)?;
        let _operation = self.lock_active_operation(child)?;
        let mut state = self.state.write().unwrap();
        state.running()?;
        if parent >= child.id
            || state.transactions.get(&parent).is_none_or(|entry| entry.outcome != Outcome::Active)
            || state.transactions[&child.id].outcome != Outcome::Active
            || state.waiting_edge(parent).is_some()
            || state.waiting_edge(child.id).is_some()
            || state.suspended_child(child.id).is_some()
            || state.suspended_child(parent).is_some_and(|existing| existing != child.id)
        {
            return Err(Error::Conflict);
        }
        state.transactions.get_mut(&parent).unwrap().suspended_on = Some(child.id);
        Ok(())
    }

    /// Recheck a rejected batch and observe a live blocker, if one still exists.
    ///
    /// Callers start a fresh write attempt after a release. Rollback can release
    /// some of the holder's locks. A newer committed version still invalidates
    /// an earlier statement snapshot. Neither case grants the caller a lock.
    /// Keep the watch while waiting and drop it before trying another batch.
    /// One transaction may wait on one holder at a time. Closing a cycle
    /// durably aborts its youngest transaction, which observes `Error::Deadlock`.
    pub fn watch_write_blocker(
        &self,
        tx: &Transaction,
        tablet: TabletId,
        keys: &[&[u8]],
    ) -> Result<Option<LockRelease>> {
        self.watch_row_blocker(tx, |state| {
            state.running()?;
            if state.transactions[&tx.id].outcome != Outcome::Active {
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
            if state.transactions[&tx.id].outcome != Outcome::Active {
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
            if let Some(holder) = state.row_locks.get(&tablet).and_then(|locks| {
                locks.range::<[u8], _>((range.lower, range.upper))
                    .map(|(_, &holder)| holder)
                    .find(|&holder| holder != tx.id)
            }) {
                return Ok(Some(holder));
            }
            for (writer, outcome) in state.rows.writers_in_range(tablet, &range, &state.transactions) {
                if writer != tx.id {
                    match outcome {
                        Outcome::Committed { version } if version > statement.snapshot.version() => {
                            return Err(Error::StaleWrite);
                        }
                        pending if pending.is_undecided() => return Ok(Some(writer)),
                        _ => {}
                    }
                }
            }
            Ok(None)
        })
    }

    fn watch_row_blocker(
        &self,
        tx: &Transaction,
        find_blocker: impl Fn(&State) -> Result<Option<TxId>>,
    ) -> Result<Option<LockRelease>> {
        self.check_owner(&tx.owner)?;
        let _operation = self.lock_active_operation(tx)?;
        loop {
            let state = self.state.write().unwrap();
            if state.suspended_child(tx.id).is_some() {
                return Err(Error::Conflict);
            }
            let Some(holder) = find_blocker(&state)? else {
                return Ok(None);
            };
            if let Some(edge) = state.waiting_edge(tx.id) {
                return if edge.holder == holder {
                    Ok(Some(LockRelease(edge)))
                } else {
                    Err(Error::Conflict)
                };
            }
            match state.deadlock_victim(tx.id, holder) {
                None => return Ok(Some(Self::register_wait(state, tx, holder))),
                Some((victim, None)) => {
                    drop(state);
                    self.decide_locked(victim, Decision::Abort, WaitEnd::Cancelled)?;
                    return Err(Error::Deadlock);
                }
                Some((victim, Some(edge))) => {
                    // The waiting transaction ordinarily has no operation in flight.
                    // Do not wait for its operation lock while holding the state lock.
                    let mut operation = edge.waiter_operation.try_lock().map_err(|_| Error::Conflict)?;
                    if !matches!(*operation, TransactionOperation::Idle) {
                        return Err(Error::Conflict);
                    }
                    drop(state);
                    self.decide_locked(victim, Decision::Abort, WaitEnd::Cancelled)?;
                    *operation = TransactionOperation::DeadlockVictim;
                    // The abort might have changed the keys and the wait graph.
                }
            }
        }
    }

    fn register_wait(
        mut state: RwLockWriteGuard<'_, State>,
        tx: &Transaction,
        holder: TxId,
    ) -> LockRelease {
        let entry = state.release_watches.entry(holder).or_default();
        let signal = entry.upgrade().unwrap_or_else(|| {
            let signal = Arc::new(ReleaseSignal::default());
            *entry = Arc::downgrade(&signal);
            signal
        });
        let edge = Arc::new(WaitEdge {
            holder,
            waiter_operation: Arc::clone(&tx.operation),
            signal,
            end: AtomicU8::new(WaitEnd::Waiting as u8),
        });
        state.waits.insert(tx.id, Arc::downgrade(&edge));
        LockRelease(edge)
    }

    /// Exclusively reserve keys selected at the statement snapshot.
    ///
    /// Reads ignore these reservations, which create neither row versions nor
    /// redo. Successful reservations survive statement end and durable intent.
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
        if state.transactions[&tx.id].outcome != Outcome::Active {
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

        let State {
            row_locks,
            locks_by_transaction,
            ..
        } = &mut *state;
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

    pub fn write_batch(
        &self,
        tx: &Transaction,
        target: impl Into<WriteTarget>,
        mutations: &[Mutation<'_>],
    ) -> Result<()> {
        self.apply_batch(tx, target.into(), mutations, WriteMode::Upsert, None, None).map(|_| ())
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
        self.apply_batch(tx, target.into(), mutations, WriteMode::Statement(statement), None, None).map(|_| ())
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
            tx, target.into(), mutations, WriteMode::Statement(statement), None, Some(&mut affected_rows),
        )?;
        Ok(affected_rows)
    }

    /// Insert only if every key is absent in the latest state, including own writes.
    pub fn insert_batch(
        &self,
        tx: &Transaction,
        target: impl Into<WriteTarget>,
        mutations: &[Mutation<'_>],
    ) -> Result<()> {
        self.insert_batch_inner(tx, target.into(), mutations, None, None, None).map(|_| ())
    }

    /// Insert into a Tablet with a separately stored, committed base.
    ///
    /// The caller must pin the physical base and determine presence for every
    /// supplied key using that same base. The base and Rust engine must share
    /// a version domain, and transactional writes to the Tablet must go through
    /// this engine. For repeatable read the base must be no newer than the
    /// transaction's initial snapshot. A visible Rust deletion overrides the
    /// physical row only if it is this transaction's own write or newer than the
    /// base. An ambiguous overlap fails the entire batch.
    pub fn insert_batch_with_base(
        &self,
        tx: &Transaction,
        target: impl Into<WriteTarget>,
        mutations: &[Mutation<'_>],
        base: InsertBase<'_>,
    ) -> Result<()> {
        self.insert_batch_inner(tx, target.into(), mutations, Some(base), None, None).map(|_| ())
    }

    /// Insert under the same rollback boundary as the statement's other Tablet batches.
    ///
    /// Physical presence, when supplied, follows the contract of `insert_batch_with_base`.
    /// If any batch fails, roll the statement back before continuing the transaction.
    pub fn insert_statement_batch(
        &self,
        tx: &Transaction,
        statement: &Statement,
        target: impl Into<WriteTarget>,
        mutations: &[Mutation<'_>],
        base: Option<InsertBase<'_>>,
    ) -> Result<()> {
        self.insert_batch_inner(tx, target.into(), mutations, base, Some(statement), None).map(|_| ())
    }

    fn insert_batch_inner(
        &self,
        tx: &Transaction,
        target: WriteTarget,
        mutations: &[Mutation<'_>],
        base: Option<InsertBase<'_>>,
        statement: Option<&Statement>,
        parallel: Option<&Arc<ParallelScope>>,
    ) -> Result<log::UndoRange> {
        if base.is_some_and(|base| base.rows.len() != mutations.len())
            || mutations.iter().any(|row| row.data.value().is_none())
        {
            return Err(Error::InvalidBatch);
        }
        self.apply_batch(tx, target, mutations, WriteMode::Insert { base, statement }, parallel, None)
    }

    fn apply_batch(
        &self,
        tx: &Transaction,
        target: WriteTarget,
        mutations: &[Mutation<'_>],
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
        let (mut part, first, through, statement_version) = {
            let state = self.state.read().unwrap();
            state.running()?;
            let entry = &state.transactions[&tx.id];
            if entry.outcome != Outcome::Active {
                return Err(Error::Finished);
            }
            let statement_version = match mode {
                WriteMode::Statement(statement) => {
                    self.validate_statement(&state, tx.id, statement)?;
                    Some(statement.snapshot.version())
                }
                WriteMode::Insert {
                    statement: Some(statement),
                    ..
                } => {
                    self.validate_statement(&state, tx.id, statement)?;
                    None
                }
                _ => None,
            };
            let part = entry.part.checked_add(1).ok_or(Error::Exhausted)?;
            let first = entry.sequence.checked_add(1).ok_or(Error::Exhausted)?;
            let through = entry
                .sequence
                .checked_add(mutations.len() as u64)
                .ok_or(Error::Exhausted)?;
            (part, first, through, statement_version)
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
        let can_buffer = parallel.is_none()
            && payload.len() <= MAX_BUFFERED_REDO_BYTES
            && matches!(mode, WriteMode::Statement(_) | WriteMode::Insert { statement: Some(_), .. });
        let (has_buffer, extend_buffer) = {
            let state = self.state.read().unwrap();
            match state.active_writers.get(&tx.id).and_then(|writer| writer.buffered_redo.as_ref()) {
                Some(redo) => (true, can_buffer && redo.tablet == tablet
                    && log::can_extend_redo(&redo.payload, &payload, MAX_BUFFERED_REDO_BYTES)),
                None => (false, false),
            }
        };
        if has_buffer && !extend_buffer {
            part = part.checked_add(1).ok_or(Error::Exhausted)?;
            self.flush_buffered_redo(tx.id)?;
            log::set_redo_part(&mut payload, part);
        }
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
        let mut state = self.state.write().unwrap();
        state.running()?;
        self.pin_repeatable_read(&mut state, tx)?;
        state.check_write_keys(
            tx,
            target,
            mutations.iter().map(|mutation| mutation.key),
            statement_version,
        )?;
        if let Some(affected) = affected_rows {
            let entry = &state.transactions[&tx.id];
            let view = ReadView {
                version: state.latest_version,
                transaction: Some(OwnWrites {
                    tx: tx.id,
                    sequence: entry.sequence,
                    view_clock: entry.view_clock(),
                }),
            };
            let mut pending = BTreeMap::new();
            *affected = mutations
                .iter()
                .filter(|mutation| {
                    let exists = pending.get(mutation.key).copied().unwrap_or_else(|| {
                        !matches!(
                            state.rows.visible_version(tablet, view, mutation.key, &state.transactions),
                            Some((None, _))
                        )
                    });
                    pending.insert(mutation.key, mutation.data.value().is_some());
                    exists
                })
                .count();
        }

        if let WriteMode::Insert { base, .. } = mode {
            if let Some(required) = state.physical_dependencies.get(&tablet) {
                if !base.is_some_and(|base| base.physical_after <= required.from_exclusive
                    && base.physical_through >= required.through.min(state.discarded_versions[&tablet]))
                {
                    return Err(Error::PhysicalMergeRequired);
                }
            }
            let base_limit = state.repeatable_reads.get(&tx.id)
                .map_or(state.latest_version, |reservation| reservation.version);
            if base.is_some_and(|base| base.upper_version > base_limit
                || base.physical_through > base_limit || base.physical_after > base.physical_through)
            {
                return Err(Error::PhysicalMergeRequired);
            }
            let entry = &state.transactions[&tx.id];
            let view = ReadView {
                version: state.latest_version,
                transaction: Some(OwnWrites {
                    tx: tx.id,
                    sequence: entry.sequence,
                    view_clock: entry.view_clock(),
                }),
            };
            let mut keys = BTreeSet::new();
            for (index, row) in mutations.iter().enumerate() {
                let change = state
                    .rows
                    .visible_version(tablet, view, row.key, &state.transactions);
                let covered_by_storage = match change {
                    Some((_, VisibleVersion::Committed { version })) => {
                        let covered = base.is_some_and(|base| {
                            base.physical_after < version && version <= base.physical_through
                        });
                        if !covered && base.is_some_and(|base| version <= base.upper_version) {
                            return Err(Error::PhysicalMergeRequired);
                        }
                        covered
                    }
                    _ => false,
                };
                let exists = match change {
                    Some((value, _)) if !covered_by_storage => value.is_some(),
                    _ => base.is_some_and(|base| base.rows[index] == BaseRow::Present),
                };
                if exists || !keys.insert(row.key) {
                    return Err(Error::DuplicateKey { row: index });
                }
            }
        }

        let budget = self.redo_buffer_budget.load(Ordering::Relaxed);
        let available = budget.saturating_sub(state.buffered_redo_bytes);
        let new_buffer = !extend_buffer && can_buffer && available >= MAX_BUFFERED_REDO_BYTES
            && payload.try_reserve_exact(MAX_BUFFERED_REDO_BYTES - payload.len()).is_ok()
            && payload.capacity() <= available;
        if new_buffer {
            state.buffered_redo_bytes += payload.capacity();
        }
        let writer = state.active_writers.entry(tx.id).or_default();
        let write = writer.tablets.entry(tablet).or_insert(ActiveTabletWrite {
            oldest_schema: target.schema_version,
            first_version: None,
        });
        write.oldest_schema = write.oldest_schema.min(target.schema_version);
        // Versions reserve these keys while I/O is outstanding. Snapshot creation
        // for this transaction waits for the operation guard before observing them.
        state.rows.install(tablet, tx.id, first, mutations);
        if extend_buffer || new_buffer {
            let writer = state.active_writers.get_mut(&tx.id).unwrap();
            if let Some(redo) = writer.buffered_redo.as_mut() {
                log::extend_redo(&mut redo.payload, &payload);
            } else {
                writer.buffered_redo = Some(BufferedRedo { tablet, payload });
            }
            if dml_counts != DmlCounts::default() {
                writer.dml_stats.push(DmlDelta { tablet, first, counts: dml_counts });
            }
            let entry = state.transactions.get_mut(&tx.id).unwrap();
            entry.sequence = through;
            entry.buffered_rows += mutations.len() as u64;
            entry.row_count += mutations.len();
            return Ok(log::UndoRange { after: first - 1, through });
        }
        drop(state);
        let (apply, earlier) = match self.append_redo(tx.id, tablet, part, first, payload) {
            Err(error @ Error::Wal(wal::Error::LocalAppendDisabled)) => {
                let mut state = self.state.write().unwrap();
                state.rows.remove_staged(tablet, tx.id, first, mutations);
                state.notify_release(tx.id);
                return Err(error);
            }
            result => result?,
        };

        let mut state = self.state.write().unwrap();
        let writer = state.active_writers.get_mut(&tx.id).unwrap();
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
        entry.row_count += mutations.len();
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
        let payload = {
            let state = self.state.read().unwrap();
            state.running()?;
            let Some(redo) = state.active_writers.get(&id).and_then(|writer| writer.buffered_redo.as_ref()) else {
                return Ok(());
            };
            redo.payload.clone()
        };
        let apply = self.append(payload)?;
        self.state.write().unwrap().confirm_buffered_redo(id, apply.position());
        self.check_append(apply.mark_applied())
    }

    pub fn begin_statement(&self, tx: &Transaction) -> Result<Statement> {
        self.check_owner(&tx.owner)?;
        let _operation = self.lock_active_operation(tx)?;
        let mut state = self.state.write().unwrap();
        state.running()?;
        self.pin_repeatable_read(&mut state, tx)?;
        let mut snapshot = self.snapshot_locked(&state, Some(tx))?;
        let boundary = self.create_savepoint(&mut state, tx, None)?;
        snapshot.statement = Some(boundary.index);
        Ok(Statement { snapshot, boundary })
    }

    pub fn statement_snapshot(&self, statement: &Statement) -> Result<Snapshot> {
        let state = self.state.read().unwrap();
        self.validate_snapshot(&state, &statement.snapshot)?;
        Ok(statement.snapshot.clone())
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

    fn current_statement_snapshot(&self, tx: &Transaction, statement: &Statement) -> Result<Snapshot> {
        let state = self.state.read().unwrap();
        self.validate_statement(&state, tx.id, statement)?;
        let entry = &state.transactions[&tx.id];
        let mut snapshot = statement.snapshot.clone();
        snapshot.view.transaction = Some(OwnWrites {
            tx: tx.id,
            sequence: entry.sequence,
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
            let mut state = self.state.write().unwrap();
            state.running()?;
            let entry = state.transactions.get_mut(&tx.id).unwrap();
            if entry.outcome != Outcome::Active {
                return Err(Error::Finished);
            }
            if entry
                .savepoints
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
        let mut state = self.state.write().unwrap();
        state.running()?;
        let entry = &state.transactions[&tx.id];
        if entry.outcome != Outcome::Active {
            return Err(Error::Finished);
        }
        let live_rows = entry.sequence != 0 && entry.undo.get(&0) != Some(&entry.sequence);
        if live_rows
            || entry.effects.is_some()
            || entry.savepoints.as_ref().is_some_and(|points| !points.boundaries.is_empty())
            || state.locks_by_transaction.contains_key(&tx.id)
            || state.schema_locks.contains_key(&tx.id)
            || state.transient_object_locks.contains_key(&tx.id)
            || state.tablet_write_reservations.values().any(|reservation| reservation.owner == tx.id)
        {
            return Err(Error::InvalidStatement);
        }
        state.repeatable_reads.remove(&tx.id);
        Ok(())
    }

    pub fn savepoint(&self, tx: &Transaction) -> Result<Savepoint> {
        self.check_owner(&tx.owner)?;
        let _operation = self.lock_active_operation(tx)?;
        let mut state = self.state.write().unwrap();
        state.running()?;
        self.create_savepoint(&mut state, tx, None)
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
        let mut state = self.state.write().unwrap();
        state.running()?;
        let entry = state.transactions.get_mut(&tx.id).unwrap();
        if entry.outcome != Outcome::Active {
            return Err(Error::Finished);
        }
        entry
            .savepoints
            .as_deref_mut()
            .and_then(|points| points.boundaries.remove(&point.index))
            .ok_or(Error::InvalidSavepoint)?;
        Ok(())
    }

    /// Open a lexical scope for named savepoints within the same transaction.
    pub fn begin_savepoint_scope(&self, tx: &Transaction) -> Result<SavepointScope> {
        self.check_owner(&tx.owner)?;
        let _operation = self.lock_active_operation(tx)?;
        let mut state = self.state.write().unwrap();
        state.running()?;
        let entry = state.transactions.get_mut(&tx.id).unwrap();
        if entry.outcome != Outcome::Active {
            return Err(Error::Finished);
        }
        let points = entry.savepoints.get_or_insert_with(Default::default);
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
        let mut state = self.state.write().unwrap();
        state.running()?;
        let entry = state.transactions.get_mut(&tx.id).unwrap();
        if entry.outcome != Outcome::Active {
            return Err(Error::Finished);
        }
        let points = entry.savepoints.as_deref_mut().ok_or(Error::InvalidSavepoint)?;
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
        if entry.outcome != Outcome::Active {
            return Err(Error::Finished);
        }
        let (sequence, effect_count) = match since {
            Some(name) => {
                let points = entry.savepoints.as_deref().ok_or(Error::InvalidSavepoint)?;
                let index = points.named_point(name).ok_or(Error::InvalidSavepoint)?;
                let point = &points.boundaries[&index];
                (point.sequence, point.effect_count)
            }
            None => (0, 0),
        };
        let all_rows_undone = entry.undo.range(..entry.sequence).next_back()
            .is_some_and(|(&after, &through)| after <= sequence && through >= entry.sequence);
        Ok((sequence < entry.sequence && !all_rows_undone)
            || entry.effects.as_deref().is_some_and(|effects| effects.len() > effect_count))
    }

    fn set_named_savepoint(&self, tx: &Transaction, name: &[u8], replace: bool) -> Result<()> {
        validate_savepoint_name(name)?;
        self.check_owner(&tx.owner)?;
        let _operation = self.lock_active_operation(tx)?;
        let mut state = self.state.write().unwrap();
        state.running()?;
        if !replace
            && state.transactions[&tx.id].savepoints.as_deref()
                .is_some_and(|points| points.named_point(name).is_some())
        {
            return Ok(());
        }
        self.create_savepoint(&mut state, tx, Some(name)).map(|_| ())
    }

    pub fn rollback_to_named(&self, tx: &Transaction, name: &[u8]) -> Result<()> {
        self.check_owner(&tx.owner)?;
        let _operation = self.lock_active_operation(tx)?;
        let index = {
            let state = self.state.read().unwrap();
            state.running()?;
            let entry = &state.transactions[&tx.id];
            if entry.outcome != Outcome::Active {
                return Err(Error::Finished);
            }
            entry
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
        let mut state = self.state.write().unwrap();
        state.running()?;
        let entry = state.transactions.get_mut(&tx.id).unwrap();
        if entry.outcome != Outcome::Active {
            return Err(Error::Finished);
        }
        let points = entry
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
        state: &mut State,
        tx: &Transaction,
        name: Option<&[u8]>,
    ) -> Result<Savepoint> {
        let entry = state.transactions.get_mut(&tx.id).unwrap();
        if entry.outcome != Outcome::Active {
            return Err(Error::Finished);
        }
        let points = entry.savepoints.get_or_insert_with(Default::default);
        let index = points.view_clock.checked_add(1).ok_or(Error::Exhausted)?;
        if let Some(previous) = name.and_then(|name| points.named_point(name)) {
            points.boundaries.remove(&previous);
        }
        points.view_clock = index;
        points.boundaries.insert(
            index,
            SavepointEntry {
                sequence: entry.sequence,
                row_lock_count: state.locks_by_transaction.get(&tx.id).map_or(0, Vec::len),
                object_lock_count: state.transient_object_locks.get(&tx.id).map_or(0, Vec::len),
                effect_count: entry.effects.as_deref().map_or(0, log::EffectBatch::len),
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
            if entry.outcome != Outcome::Active {
                return Err(Error::Finished);
            }
            let point = entry
                .savepoints
                .as_deref()
                .and_then(|points| points.boundaries.get(&index))
                .ok_or(if release {
                    Error::InvalidStatement
                } else {
                    Error::InvalidSavepoint
                })?;
            let next_view_clock = entry.view_clock().checked_add(1).ok_or(Error::Exhausted)?;
            (
                entry.last_part(),
                point.sequence,
                entry.sequence,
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
        let discarded_effects = entry.effects.as_ref().is_some_and(|effects| effects.len() > effect_count);
        if effect_count == 0 {
            entry.effects = None;
        } else {
            Arc::get_mut(entry.effects.as_mut().unwrap()).unwrap().truncate(effect_count);
        }
        // Views issued after the target inherit at least its clock. Views
        // issued after this rollback use a new clock outside the invalid range.
        let points = entry.savepoints.as_deref_mut().unwrap();
        insert_range(&mut points.invalid_views, index - 1, points.view_clock);
        points.view_clock = next_view_clock;
        points.scopes.retain(|&scope| scope < index);
        points
            .boundaries
            .retain(|id, _| *id < index || (!release && *id == index));
        if discarded_effects {
            state.tablet_write_reservations.retain(|_, reservation| {
                reservation.owner != tx.id
                    || reservation.first_effect.is_none_or(|first| first < effect_count)
            });
        }
        let released_object_locks = if let Some(locks) = state.transient_object_locks.get_mut(&tx.id) {
            let released = locks.len() > object_lock_count;
            locks.truncate(object_lock_count);
            if locks.is_empty() {
                state.transient_object_locks.remove(&tx.id);
            }
            released
        } else {
            false
        };
        let released_locks = state.release_row_locks(tx.id, row_lock_count);
        if after < through || released_locks || released_object_locks || discarded_effects {
            state.notify_release(tx.id);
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
        Ok(std::mem::take(&mut state.committed_dml_stats).into_iter().collect())
    }

    /// Return a drained batch that the monitoring consumer could not accept.
    pub fn restore_dml_stats(&self, stats: impl IntoIterator<Item = (TabletId, DmlCounts)>) -> Result<()> {
        let mut state = self.state.write().unwrap();
        state.running()?;
        for (tablet, counts) in stats {
            state.committed_dml_stats.entry(tablet).or_default().add(counts);
        }
        Ok(())
    }

    pub fn prepare_commit(&self, tx: &Transaction) -> Result<()> {
        self.decide(tx, Decision::Intent).map(|_| ())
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
        if entry.outcome != Outcome::Active {
            return Err(Error::Finished);
        }
        if let Some((owner, true)) = effect.write_reservation() {
            if let Some(effects) = entry.effects.as_deref() {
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
        let effect_index = if let Some(effects) = &mut entry.effects {
            let effects = Arc::get_mut(effects).unwrap();
            let index = effects.len();
            effects.push(effect)?;
            index
        } else {
            let mut effects = log::EffectBatch::default();
            effects.push(effect)?;
            entry.effects = Some(Arc::new(effects));
            0
        };
        if let Some(tablets) = effect.reserved_tablets() {
            for tablet in tablets {
                state.tablet_write_reservations.entry(tablet).or_insert(TabletWriteReservation {
                    owner: id,
                    first_effect: Some(effect_index),
                });
            }
        }
        if object_lock_update.is_some() {
            state.object_lock_transactions.insert(id);
        }
        Ok(())
    }

    /// Apply a batch of object lock acquisitions or releases with the transaction decision.
    pub fn stage_object_locks(
        &self,
        tx: &Transaction,
        locks: &[ObjectLock],
        action: ObjectLockAction,
    ) -> Result<()> {
        let effect = ObjectLockUpdate::encode(locks, action)?;
        self.stage_storage_effect(tx, StorageEffect { kind: effect.kind, payload: &effect.payload })
    }

    /// Acquire transaction-scoped object locks atomically across the batch.
    /// An explicit owner can enter under its existing durable locks. Pending
    /// acquisitions and locks held by other transactions still conflict.
    pub fn try_lock_objects(
        &self,
        tx: &Transaction,
        locks: &[(LockObject, ObjectLockMode)],
        held_owner: Option<ObjectLockOwner>,
    ) -> Result<()> {
        self.check_owner(&tx.owner)?;
        if tx.read_only {
            return Err(Error::ReadOnly);
        }
        if locks.is_empty() {
            return Err(Error::InvalidBatch);
        }
        let _operation = self.lock_active_operation(tx)?;
        let mut state = self.state.write().unwrap();
        Self::acquire_transient_locks(&mut state, tx.id, locks, held_owner)
    }

    fn acquire_transient_locks(
        state: &mut State,
        id: TxId,
        locks: &[(LockObject, ObjectLockMode)],
        held_owner: Option<ObjectLockOwner>,
    ) -> Result<()> {
        state.running()?;
        if state.transactions[&id].outcome != Outcome::Active {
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
        let current = state.transient_object_locks.entry(id).or_default();
        for &lock in locks {
            if !current.contains(&lock) {
                current.push(lock);
            }
        }
        Ok(())
    }

    /// Wait for a batch until it can be granted atomically. Among overlapping
    /// incompatible batches, smaller priority values run first, then FIFO.
    pub fn wait_for_object_locks(
        &self,
        tx: &Transaction,
        locks: Vec<(LockObject, ObjectLockMode)>,
        owner: ObjectLockOwner,
        match_held_owner: bool,
        durable: Option<ObjectLockAction>,
        priority: u8,
        timeout: Duration,
    ) -> Result<()> {
        self.check_owner(&tx.owner)?;
        if tx.read_only {
            return Err(Error::ReadOnly);
        }
        if locks.is_empty() {
            return Err(Error::InvalidBatch);
        }
        let started = Instant::now();
        let effect = if let Some(action) = durable {
            let durable_locks: Vec<_> = locks.iter().map(|&(object, mode)| ObjectLock { object, owner, mode }).collect();
            Some(ObjectLockUpdate::encode(&durable_locks, action)?)
        } else {
            None
        };
        let mut ticket = None;
        let result = loop {
            let attempt = (|| {
                let _operation = self.lock_active_operation(tx)?;
                let mut state = self.state.write().unwrap();
                state.running()?;
                if ticket.is_some() && started.elapsed() >= timeout {
                    return Err(Error::Conflict);
                }
                let order = ticket.unwrap_or((priority, state.object_lock_ticket));
                let release = durable == Some(ObjectLockAction::Release);
                let blocked = !release && state.object_lock_waiters.range(..order).any(|(_, (other, waiting))| {
                    *other != tx.id && locks.iter().any(|&(object, mode)| {
                        let already_held = durable.is_none() && state.transient_object_locks.get(&tx.id).is_some_and(|held| {
                            held.iter().any(|&(target, granted)| target == object && granted.covers(mode))
                        });
                        !already_held && waiting.iter().any(|&(target, requested)| {
                            target == object && !mode.compatible(requested)
                        })
                    })
                });
                let result = if blocked {
                    Err(Error::Conflict)
                } else if let Some(effect) = &effect {
                    Self::stage_effect(&mut state, tx.id, StorageEffect { kind: effect.kind, payload: &effect.payload })
                } else {
                    Self::acquire_transient_locks(&mut state, tx.id, &locks, match_held_owner.then_some(owner))
                };
                if result != Err(Error::Conflict) || timeout.is_zero() {
                    return result.map(|()| None);
                }
                if ticket.is_none() {
                    state.object_lock_ticket = state.object_lock_ticket.checked_add(1).ok_or(Error::Exhausted)?;
                    let claims = if release { Vec::new() } else { locks.clone() };
                    state.object_lock_waiters.insert(order, (tx.id, claims));
                    ticket = Some(order);
                }
                Ok(Some(Arc::clone(&state.object_locks_changed)))
            })();
            match attempt {
                Ok(Some(signal)) => {
                    let notified = signal.released.lock().unwrap();
                    drop(signal.ready.wait_timeout_while(
                        notified, timeout.saturating_sub(started.elapsed()), |ready| !*ready,
                    ).unwrap());
                }
                Ok(None) => break Ok(()),
                Err(error) => break Err(error),
            }
        };
        if let Some(ticket) = ticket {
            let mut state = self.state.write().unwrap();
            state.object_lock_waiters.remove(&ticket);
            state.notify_object_lock_waiters();
        }
        result
    }

    pub fn held_object_locks(&self) -> Result<Vec<HeldObjectLock>> {
        let state = self.state.read().unwrap();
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
        if state.transactions[&tx.id].outcome != Outcome::Active {
            return Err(Error::Finished);
        }
        self.wal.check_local_append_enabled().map_err(Error::Wal)?;
        for &tablet in tablets {
            state.check_tablet_write_reservable(tx.id, tablet, false)?;
        }
        for &tablet in tablets {
            state.tablet_write_reservations.insert(tablet, TabletWriteReservation {
                owner: tx.id,
                first_effect: None,
            });
        }
        Ok(())
    }

    /// Stage the retirement of each Tablet at this transaction's commit version.
    /// The storage owner preserves data for snapshots older than that version.
    pub fn stage_tablet_removal(&self, tx: &Transaction, tablets: &[TabletId]) -> Result<()> {
        if tablets.len() > wal::MAX_LOG_BODY_SIZE / size_of::<u64>() {
            return Err(Error::InvalidBatch);
        }
        let payload: Vec<_> = tablets.iter().flat_map(|tablet| tablet.0.to_le_bytes()).collect();
        self.stage_storage_effect(tx, StorageEffect {
            kind: log::EffectKind::DropTablets,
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
        let mut operation = tx.lock_operation()?;
        operation.require_serial()?;
        self.check_deadline_locked(tx)?;
        let staged_commit = {
            let state = self.state.read().unwrap();
            state.running()?;
            let entry = &state.transactions[&tx.id];
            match &entry.effects {
                Some(effects) => {
                    let part = entry.last_part().checked_add(1).ok_or(Error::Exhausted)?;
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
        let (pending, state) = self.wait_for_commit(apply.position().lsn)?;
        let effects = Arc::clone(state.transactions[&tx.id].effects.as_ref().unwrap());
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
        Ok(state.active_writers.iter().find_map(|(&tx, writer)| {
            let write = writer.tablets.get(&tablet)?;
            let crosses = match barrier {
                TabletWriteBarrier::Schema(version) => write.oldest_schema < Some(version),
                TabletWriteBarrier::Version(version) => write.first_version.is_none_or(|first| first < version),
            };
            crosses.then_some(tx)
        }))
    }

    /// Read activity without holding the transaction state while the caller consumes it.
    pub fn active_transactions(&self) -> Result<Vec<TransactionActivity>> {
        let state = self.state.read().unwrap();
        state.running()?;
        if state.undecided == 0 {
            return Ok(Vec::new());
        }
        let mut activity = Vec::with_capacity(state.undecided);
        for (&id, entry) in &state.transactions {
            if entry.outcome.is_undecided() {
                activity.push(TransactionActivity {
                    id,
                    client_id: entry.client_id,
                    explicit: entry.explicit,
                    read_only: entry.read_only,
                    outcome: entry.outcome,
                    sequence: entry.sequence,
                    has_writes: entry.row_count > 0 || entry.effects.is_some(),
                    read_version: state.repeatable_reads.get(&id).map(|reservation| reservation.version),
                });
            }
        }
        Ok(activity)
    }

    pub fn outcome(&self, id: TxId) -> Result<Option<Outcome>> {
        let state = self.state.read().unwrap();
        state.running()?;
        Ok(state.transactions.get(&id).map(|entry| entry.outcome))
    }

    /// Read the outcome while a handle keeps it retained.
    pub fn transaction_outcome(&self, tx: &Transaction) -> Result<Outcome> {
        self.check_owner(&tx.owner)?;
        self.outcome(tx.id)?.ok_or(Error::InvalidHandle)
    }

    /// Retire finalized results in `range` that have no row or handle references.
    ///
    /// The caller must exclude IDs whose outcomes it still promises to expose,
    /// including records referenced by external storage readers. A later pass can
    /// revisit IDs that were still in use. Persist a subsequent checkpoint to
    /// make the reclamation durable across recovery.
    pub fn reclaim_outcomes(
        &self,
        range: Range<TxId>,
        budget: NonZeroUsize,
    ) -> Result<OutcomeReclamation> {
        let mut state = self.state.write().unwrap();
        state.running()?;
        if range.is_empty() {
            return Ok(OutcomeReclamation::default());
        }
        let mut candidates = state.transactions.range(range);
        let expired: Vec<_> = candidates
            .by_ref()
            .take(budget.get())
            .filter_map(|(&id, entry)| {
                (!entry.outcome.is_undecided()
                    && entry.row_count == 0
                    && entry.handle.strong_count() == 0)
                    .then_some(id)
            })
            .collect();
        let next = candidates.next().map(|(&id, _)| id);
        let entries: Vec<_> = expired
            .into_iter()
            .map(|id| state.transactions.remove(&id).unwrap())
            .collect();
        drop(state);
        Ok(OutcomeReclamation {
            removed: entries.len(),
            next,
        })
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

    // Called under the transaction operation lock. Once commit intent is
    // durable, expiry cannot replace it with a different decision.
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
        let deciding = decision != Decision::Abort;
        let mut operation = if deciding { tx.lock_operation()? } else { tx.lock_for_rollback()? };
        if deciding {
            operation.require_serial()?;
            self.check_deadline_locked(tx)?;
        } else if let TransactionOperation::Parallel(scope) = &*operation {
            scope.seal(true);
        }
        let outcome = self.decide_locked(tx.id, decision, WaitEnd::Cancelled);
        if !deciding {
            if outcome.is_ok() {
                *operation = TransactionOperation::Idle;
            } else if self.state.read().unwrap().transactions[&tx.id].outcome == Outcome::Active {
                // A failed abort must remain retryable without admitting a later commit.
                *operation = TransactionOperation::RollbackRequired;
            }
        }
        outcome
    }

    fn decide_locked(&self, id: TxId, decision: Decision, wait_end: WaitEnd) -> Result<Outcome> {
        let part = {
            let state = self.state.read().unwrap();
            state.running()?;
            let entry = &state.transactions[&id];
            if entry.effects.is_some() && decision != Decision::Abort {
                return Err(Error::EffectsPending);
            }
            match (decision, entry.outcome) {
                (Decision::Intent, Outcome::IntentDurable)
                | (Decision::Commit, Outcome::Committed { .. })
                | (Decision::Abort, Outcome::Aborted) => return Ok(entry.outcome),
                _ if decision.can_follow(entry.outcome) => entry.last_part(),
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
        if next_part == 1 && decision == Decision::Intent {
            state.active_writers.entry(id).or_default().first_lsn = Some(position.lsn);
        }
        let outcome = state.apply_decision::<&[u8]>(id, next_part, decision, position.scn, &[]);
        self.release_decision_resources(&mut state, id, outcome, wait_end);
        drop(state);
        self.check_append(apply.mark_applied())?;
        Ok(outcome)
    }

    fn commit_durable(&self, id: TxId, part: u64) -> Result<Outcome> {
        let payload = log::encode(id, part, Event::Decision(Decision::Commit))?;
        let apply = self.enqueue_commit(id, payload)?;
        self.publish_commit(id, part, apply, &[])
    }

    fn enqueue_commit(&self, id: TxId, payload: Vec<u8>) -> Result<DurableApply> {
        #[cfg(test)]
        self.pause_before_enqueue();
        let (redo, ticket) = {
            let mut pending = self.pending_commits.lock().unwrap();
            let buffered = self.state.read().unwrap().active_writers.get(&id)
                .and_then(|writer| writer.buffered_redo.as_ref())
                .map(|redo| redo.payload.clone());
            let on_error = |error| self.handle_wal_error(error, &mut pending);
            let (redo, ticket) = if let Some(buffered) = buffered {
                let [redo, commit] = self.submit_append(
                    |wal| wal.submit_owned_pair_for_apply(buffered, payload), on_error)?;
                (Some(redo), commit)
            } else {
                (None, self.enqueue(payload, 0, on_error)?)
            };
            pending.push_back(ticket.position().lsn);
            (redo, ticket)
        };
        let apply = self.check_append(ticket.wait()).map_err(|_| Error::CommitUnknown)?;
        if let Some(redo) = redo {
            let redo = self.check_append(redo.wait()).map_err(|_| Error::CommitUnknown)?;
            self.state.write().unwrap().confirm_buffered_redo(id, redo.position());
            self.check_append(redo.mark_applied()).map_err(|_| Error::CommitUnknown)?;
        }

        #[cfg(test)]
        {
            let callback = self.before_publish.lock().unwrap().clone();
            if let Some(callback) = callback {
                callback(id);
            }
            crate::tests::crash_after_durable_commit();
        }
        Ok(apply)
    }

    fn wait_for_commit(
        &self,
        lsn: u64,
    ) -> Result<(MutexGuard<'_, VecDeque<u64>>, RwLockWriteGuard<'_, State>)> {
        let mut pending = self.pending_commits.lock().unwrap();
        loop {
            let state = self.state.write().unwrap();
            state.running().map_err(|_| Error::CommitUnknown)?;
            if pending.front() == Some(&lsn) {
                return Ok((pending, state));
            }
            drop(state);
            pending = self.published.wait(pending).unwrap();
        }
    }

    fn publish_commit(
        &self,
        id: TxId,
        part: u64,
        apply: DurableApply,
        effects: &[StorageEffect<Box<[u8]>>],
    ) -> Result<Outcome> {
        let receipt = apply.position();
        let (mut pending, mut state) = self.wait_for_commit(receipt.lsn)?;
        let outcome = state.apply_decision(id, part, Decision::Commit, receipt.scn, effects);
        self.release_decision_resources(&mut state, id, outcome, WaitEnd::Cancelled);
        drop(state);
        #[cfg(test)]
        if let Some(callback) = self.before_mark_applied.lock().unwrap().clone() {
            callback(id);
        }
        if apply.mark_applied().is_err() {
            self.fence_pending(&mut pending);
            return Err(Error::CommitUnknown);
        }
        pending.pop_front();
        self.published.notify_all();
        Ok(outcome)
    }

    fn release_decision_resources(
        &self,
        state: &mut State,
        id: TxId,
        outcome: Outcome,
        wait_end: WaitEnd,
    ) {
        if !outcome.is_undecided() {
            state.undecided -= 1;
            state.release_row_locks(id, 0);
            if let Some(edge) = state.waits.remove(&id).and_then(|edge| edge.upgrade()) {
                edge.end(wait_end);
            }
            state.schema_locks.remove(&id);
            state.object_lock_transactions.remove(&id);
            state.transient_object_locks.remove(&id);
            if let Some(writer) = state.active_writers.remove(&id) {
                if matches!(outcome, Outcome::Committed { .. }) {
                    let entry = &state.transactions[&id];
                    for delta in writer.dml_stats {
                        if !entry.is_undone(delta.first) {
                            state.committed_dml_stats.entry(delta.tablet).or_default().add(delta.counts);
                        }
                    }
                }
            }
            state.tablet_write_reservations.retain(|_, reservation| reservation.owner != id);
            state.repeatable_reads.remove(&id);
        }
        let entry = state.transactions.get_mut(&id).unwrap();
        if let Some(deadline) = entry.deadline.take() {
            self.deadlines.remove(deadline, id);
        }
        entry.savepoints = None;
        entry.effects = None;
        if !outcome.is_undecided() {
            entry.suspended_on = None;
            state.notify_release(id);
        }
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
        let mut pending = self.pending_commits.lock().unwrap();
        self.handle_wal_error(error, &mut pending)
    }

    fn handle_wal_error(&self, error: wal::Error, pending: &mut VecDeque<u64>) -> Error {
        if error == wal::Error::LocalAppendDisabled {
            Error::Wal(error)
        } else {
            self.fence(error, pending)
        }
    }

    fn fence_unpublished_effects(&self) {
        let mut pending = self.pending_commits.lock().unwrap();
        self.fence_pending(&mut pending);
    }

    fn fence(&self, error: wal::Error, pending: &mut VecDeque<u64>) -> Error {
        self.fence_pending(pending);
        Error::Wal(error)
    }

    fn fence_pending(&self, pending: &mut VecDeque<u64>) {
        self.state.write().unwrap().fence();
        self.deadlines.stop();
        pending.clear();
        self.published.notify_all();
    }

    fn finish_replay(&self) -> Result<()> {
        let pending = {
            let mut state = self.state.write().unwrap();
            let pending: Vec<_> = state
                .transactions
                .iter()
                .filter_map(|(id, entry)| {
                    entry.outcome.is_undecided().then_some((*id, entry.outcome))
                })
                .collect();
            state.undecided = pending.len();
            pending
        };
        for (id, outcome) in pending {
            let tx = self.handle(id, Isolation::ReadCommitted, false, None);
            match outcome {
                Outcome::Active => self.abort(&tx)?,
                Outcome::IntentDurable => {
                    self.commit(&tx)?;
                }
                _ => unreachable!(),
            }
        }
        Ok(())
    }
}
