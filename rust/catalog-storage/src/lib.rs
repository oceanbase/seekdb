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

//! Operations on catalog records in an existing row storage transaction.

use std::collections::BTreeSet;
use std::num::NonZeroU64;
use std::ops::Range;
use storage_row::{Layout, Mutation, RowRead, ScanRange, ScannedRow, StatementWrite, TabletId};

/// Fixed root for application metadata, provisioned before WAL recovery.
pub use storage_row::METADATA_TABLET;

/// Local ID 1 is reserved for internal metadata in every database.
/// Database zero contains the fixed instance root and the shared catalogs.
pub fn database_metadata(database: u32) -> TabletId {
    TabletId((u64::from(database) << 32) | METADATA_TABLET.0)
}

/// Layout records are ordered by the big-endian local tablet ID after this prefix.
pub const LAYOUT_PREFIX: u8 = 3;

/// Exclusive frontiers, stored as one big-endian u64 each. A new namespace
/// explicitly stores 1 so that losing a row cannot silently restart allocation.
pub const OID_BOUND: &[u8] = &[5];
pub const ROW_ID_BOUND: &[u8] = &[6];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ObjectLockKind {
    Table,
    Namespace,
    Type,
    Procedure,
    OperatorClass,
    OperatorFamily,
    Publication,
    SchemaMember,
    Role,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct LockObject {
    pub kind: ObjectLockKind,
    pub id: NonZeroU64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ObjectLockMode {
    AccessShare,
    RowShare,
    RowExclusive,
    ShareUpdateExclusive,
    Share,
    ShareRowExclusive,
    Exclusive,
    AccessExclusive,
}

pub struct RelationLock {
    pub id: u64,
    pub client_id: u32,
    pub relation: NonZeroU64,
    pub mode: ObjectLockMode,
    pub fast_path: bool,
    pub waiting_since: Option<std::time::SystemTime>,
}

pub struct AdvisoryLock {
    pub database: u32,
    pub client_id: u32,
    pub class_id: u32,
    pub object_id: u32,
    pub sub_id: i16,
    pub shared: bool,
    pub waiting_since: Option<std::time::SystemTime>,
}

pub struct LockOwner {
    pub id: u64,
    pub client_id: u32,
    /// The blocking transaction and start of the current row conflict.
    pub waiting_for: Option<(u64, std::time::SystemTime)>,
}

pub struct LockSnapshot {
    pub advisory: Vec<AdvisoryLock>,
    pub owners: Vec<LockOwner>,
    pub objects: Vec<RelationLock>,
}

/// Key in the database metadata tablet. A new generation invalidates local leases.
pub const SEQUENCE_PREFIX: u8 = 7;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct SequenceKey {
    pub database: u32,
    pub oid: u32,
    pub generation: u64,
}

/// A sequence's last reserved value. The revision advances even on a backward
/// setval, so concurrent reservations can detect an intervening reset.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SequencePosition {
    pub revision: NonZeroU64,
    pub value: i64,
    pub called: bool,
    /// Number of additional steps covered by the durable WAL reservation.
    pub log_cnt: u8,
    /// Durable WAL frontier observed before the refill, zero before the first refill.
    pub page_lsn: u64,
}

impl SequencePosition {
    pub fn initial(value: i64, called: bool) -> Self {
        Self { revision: NonZeroU64::MIN, value, called, log_cnt: 0, page_lsn: 0 }
    }
}

/// A reset must log a new bound even when its value did not change.
#[derive(Clone, Copy, Debug)]
pub enum SequenceLog {
    ReserveThrough(i64),
    Covered,
}

/// The records, schema and cache epochs must all come from the same pinned view.
pub trait View: Sync {
    fn sequence_position(&self, key: SequenceKey) -> error::Result<Option<SequencePosition>>;
    fn lock_activity(&self) -> error::Result<LockSnapshot>;
    fn sstable_bytes(&self, tablet: TabletId) -> error::Result<u64>;
    fn version(&self) -> u64;
    /// None when the snapshot sees private catalog changes or predates the slot.
    fn cache_generation(&self, slot: u16) -> Option<u64>;
    fn physical_layout(&self, tablet: TabletId) -> error::Result<Option<Layout>>;
    /// Whether a visible catalog key was absent before the caller's writes.
    fn inserted_here(&self, tablet: TabletId, key: &[u8]) -> error::Result<bool>;
    fn get(&self, tablet: TabletId, key: &[u8]) -> error::Result<Option<Vec<u8>>>;
    fn scan(
        &self,
        tablet: TabletId,
        range: ScanRange<'_>,
    ) -> error::Result<Box<dyn Iterator<Item = error::Result<ScannedRow>>>>;
}

/// Only Locked permits the caller to modify the selected catalog row.
pub enum RowLockResult {
    Locked,
    Updated,
    Deleted,
}

/// SQL reports the live position by OID, even for a catalog snapshot that
/// still describes an earlier generation. A dropped sequence has no value.
pub trait SequenceRead {
    fn sequence_position(&self, key: SequenceKey) -> error::Result<Option<SequencePosition>>;
}

/// Catalog edits can refresh their view after locking, but cannot finish the transaction.
pub trait Edit: SequenceRead {
    fn writer_xid(&self) -> u32;
    fn is_read_only(&self) -> bool;
    fn view(&self) -> error::Result<Box<dyn View>>;
    fn wait_for_relation_holders(&self, relation: NonZeroU64, mode: ObjectLockMode) -> error::Result<()>;
    fn lock(&self, object: LockObject, mode: ObjectLockMode, nowait: bool) -> error::Result<()>;
    /// Reserve one primary key and check it against the catalog view that selected it.
    fn lock_row(&self, tablet: TabletId, key: &[u8], observed: u64) -> error::Result<RowLockResult>;
    fn change(&self, tablet: TabletId, mutation: Mutation<'_>) -> error::Result<()>;
    /// Allocation and DDL require the exact locked generation. Never apply
    /// options from an old descriptor to the counter that replaced it.
    fn allocation_position(&self, key: SequenceKey) -> error::Result<Option<SequencePosition>>;
    /// Install the next revision only if the preceding one is still current.
    fn update_sequence(&self, key: SequenceKey, next: SequencePosition, log: SequenceLog) -> error::Result<bool>;
    fn initialize_sequence(&self, key: SequenceKey, value: i64, called: bool) -> error::Result<bool> {
        self.update_sequence(key, SequencePosition::initial(value, called), SequenceLog::ReserveThrough(value))
    }
    fn remove_sequence(&self, key: SequenceKey) -> error::Result<()>;
    fn reserve_oids(
        &self,
        database: u32,
        count: NonZeroU64,
        end: u64,
    ) -> error::Result<Option<Range<u64>>>;
    fn invalidate(&self, slots: &[u16]) -> error::Result<()>;
    fn stage_roots(&self, ids: &[TabletId]) -> error::Result<()>;
    fn stage_layout(&self, tablet: TabletId, layout: Option<&Layout>) -> error::Result<()>;
}

/// Cluster initialization is the only catalog operation that owns a transaction.
pub trait Bootstrap {
    fn current_view(&self) -> error::Result<impl View>;
    fn validate_tablet(&self, tablet: TabletId) -> error::Result<()>;
    fn live_tablets(&self) -> error::Result<BTreeSet<TabletId>>;
    fn initialize<E: From<error::Error>>(
        &self,
        operation: impl FnOnce(&dyn Edit) -> Result<(), E>,
    ) -> Result<(), E>;
}

/// An existing write-only catalog index needs a source snapshot after
/// prior writers decide, and optional expression validation before use.
pub struct OnlineIndex {
    pub lock: LockObject,
    pub validate_expression: bool,
}

pub struct IndexSource {
    pub tablet: TabletId,
    pub revision: NonZeroU64,
    /// Concurrent builds have already committed their write targets.
    pub online: Option<OnlineIndex>,
}

/// Prepare entries from the initial snapshot. The storage engine retains
/// ownership of all writes and final concurrent-build validation.
pub trait IndexScan {
    fn scan(
        &self,
        rows: impl Iterator<Item = error::Result<ScannedRow>>,
        insert: impl FnMut(&[u8], &[u8], storage_row::IndexRows) -> error::Result<()>,
    ) -> error::Result<()>;
}

/// A newly allocated index with no prior baseline.
pub trait NewIndex {
    fn backfill(
        self,
        source: IndexSource,
        unique: bool,
        scan: Option<impl IndexScan>,
        project: impl FnMut(&[u8], &[u8]) -> error::Result<storage_row::IndexRows>,
        duplicate: impl Fn(TabletId, &[u8], &[u8], error::Error) -> error::Result<()>,
    ) -> error::Result<()>;
}

pub trait SchemaChange: Edit {
    /// Use the storage engine's transaction outcome. A duplicate from an
    /// internal transaction must not mask the caller's actual failure.
    fn is_duplicate_key(&self, error: &error::Error) -> bool;
    fn with_savepoint<T>(&self, stage: impl FnOnce() -> error::Result<T>) -> error::Result<T>;
    fn with_statement<T>(
        &self,
        stage: impl FnOnce(&dyn StatementWrite) -> error::Result<T>,
    ) -> error::Result<T>;
    fn read(&self, tablet: TabletId) -> error::Result<impl RowRead>;
    fn stage_index(&self, tablet: TabletId) -> error::Result<impl NewIndex + '_>;
    /// Create a write-only root in the registration transaction.
    fn register_index(&self, tablet: TabletId) -> error::Result<()>;
    /// Open that same root for the second transaction's baseline.
    fn registered_index(&self, tablet: TabletId) -> error::Result<impl NewIndex + '_>;
    fn stage_index_revision(&self, tablet: TabletId, revision: NonZeroU64) -> error::Result<()>;
    fn retire(&self, tablets: &[TabletId]) -> error::Result<()>;
    fn stage_revision(&self, tablet: TabletId, revision: NonZeroU64) -> error::Result<()>;
}
