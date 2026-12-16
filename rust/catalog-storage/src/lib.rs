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
pub const METADATA_TABLET: TabletId = TabletId(1);
/// Layout records are ordered by the big-endian tablet ID after this prefix.
pub const LAYOUT_PREFIX: u8 = 3;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ObjectLockKind {
    Table,
    Namespace,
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

/// The records, schema and cache epochs must all come from the same pinned view.
pub trait View: Sync {
    fn version(&self) -> u64;
    fn cache_generation(&self, slot: u16) -> Option<u64>;
    fn has_transaction_writes(&self) -> bool;
    fn physical_layout(&self, tablet: TabletId) -> error::Result<Option<Layout>>;
    fn get(&self, tablet: TabletId, key: &[u8]) -> error::Result<Option<Vec<u8>>>;
    fn scan(
        &self,
        tablet: TabletId,
        range: ScanRange<'_>,
    ) -> error::Result<Box<dyn Iterator<Item = error::Result<ScannedRow>>>>;
}

/// Catalog edits can refresh their view after locking, but cannot finish the transaction.
pub trait Edit {
    fn view(&self) -> error::Result<Box<dyn View>>;
    fn lock(&self, object: LockObject, mode: ObjectLockMode, nowait: bool) -> error::Result<()>;
    fn change(&self, tablet: TabletId, mutation: Mutation<'_>) -> error::Result<()>;
    fn reserve(
        &self,
        tablet: TabletId,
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

/// Only a newly staged index can be backfilled without reading existing rows.
pub trait NewIndex {
    fn backfill(
        self,
        table: TabletId,
        revision: NonZeroU64,
        unique: bool,
        project: impl FnMut(&[u8], &[u8]) -> error::Result<Option<Vec<u8>>>,
    ) -> error::Result<()>;
}

pub trait SchemaChange: Edit {
    fn with_savepoint<T>(&self, stage: impl FnOnce() -> error::Result<T>) -> error::Result<T>;
    fn with_statement<T>(
        &self,
        stage: impl FnOnce(&dyn StatementWrite) -> error::Result<T>,
    ) -> error::Result<T>;
    fn read(&self, tablet: TabletId) -> error::Result<impl RowRead>;
    fn stage_index(&self, tablet: TabletId) -> error::Result<impl NewIndex + '_>;
    fn retire(&self, tablets: &[TabletId]) -> error::Result<()>;
    fn stage_revision(&self, tablet: TabletId, revision: NonZeroU64) -> error::Result<()>;
}
