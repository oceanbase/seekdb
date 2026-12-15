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

//! Bind catalog operations to a pinned snapshot or a caller-owned transaction.

use crate::{
    Isolation, LockObject, Mutation, ObjectLockMode, ScanRange, Snapshot, StagedTablet,
    StorageEngine, TabletError, TabletId, Transaction, METADATA_TABLET,
};
use catalog_storage::{Bootstrap, Edit, NewIndex, SchemaChange, View};
use std::collections::BTreeSet;
use std::num::NonZeroU64;
use std::ops::{Bound::Unbounded, Range};
use storage_row::{Layout, RowRead, ScannedRow, StatementWrite};

impl View for Snapshot {
    fn version(&self) -> u64 {
        self.version()
    }
    fn cache_generation(&self, slot: u16) -> Option<u64> {
        self.cache_generation(slot)
    }
    fn has_transaction_writes(&self) -> bool {
        self.has_transaction_writes()
    }
    fn physical_layout(&self, tablet: TabletId) -> error::Result<Option<Layout>> {
        Ok(self.1.read_layout(METADATA_TABLET, tablet, &self.0)?)
    }
    fn get(&self, tablet: TabletId, key: &[u8]) -> error::Result<Option<Vec<u8>>> {
        let read = self.1.pin_read(tablet, &self.0)?;
        Ok(read
            .get_many(&[key])?
            .pop()
            .flatten()
            .map(|r| r.value.to_vec()))
    }
    fn scan(
        &self,
        tablet: TabletId,
        range: ScanRange<'_>,
    ) -> error::Result<Box<dyn Iterator<Item = error::Result<ScannedRow>>>> {
        let read = self.1.pin_read(tablet, &self.0)?;
        Ok(Box::new(RowRead::scan(&read, range)?))
    }
}

impl Bootstrap for StorageEngine {
    fn current_view(&self) -> error::Result<impl View> {
        Ok(self.snapshot(None)?)
    }
    fn validate_tablet(&self, tablet: TabletId) -> error::Result<()> {
        Ok(self.validate_tablet(tablet)?)
    }
    fn live_tablets(&self) -> error::Result<BTreeSet<TabletId>> {
        Ok(self.live_tablets()?)
    }
    fn initialize<E: From<error::Error>>(
        &self,
        operation: impl FnOnce(&dyn Edit) -> Result<(), E>,
    ) -> Result<(), E> {
        let tx = self
            .begin(Isolation::ReadCommitted, false)
            .map_err(error::Error::from)?;
        if let Err(error) = operation(&self.catalog_transaction(&tx)) {
            self.abort(&tx).map_err(error::Error::from)?;
            return Err(error);
        }
        self.commit(&tx).map_err(error::Error::from)?;
        Ok(())
    }
}

pub struct CatalogTransaction<'a> {
    engine: &'a StorageEngine,
    tx: &'a Transaction,
}

impl StorageEngine {
    pub fn catalog_transaction<'a>(&'a self, tx: &'a Transaction) -> CatalogTransaction<'a> {
        CatalogTransaction { engine: self, tx }
    }
}

impl CatalogTransaction<'_> {
    fn change_record(&self, tablet: TabletId, change: Mutation<'_>) -> Result<(), TabletError> {
        let tx = self.tx;
        let start = std::time::Instant::now();
        let (timeout, expired) = tx.wait_limit(start);
        loop {
            let stmt = self
                .engine
                .begin_statement(tx)
                .map_err(TabletError::Transaction)?;
            let write = self.engine.write_or_watch(tx, &stmt, tablet.into(), change);
            let end = self.engine.end_statement(tx, &stmt, write.is_err());
            match write {
                Ok(()) => {
                    end.map_err(TabletError::Transaction)?;
                    crate::catalog_step("record");
                    return Ok(());
                }
                Err(crate::WriteError::Tablet(err)) => return Err(err),
                Err(crate::WriteError::Conflict(release)) => {
                    end.map_err(TabletError::Transaction)?;
                    let remaining = timeout.saturating_sub(start.elapsed());
                    let ready = match release {
                        Some(release) => tx
                            .wait_interruptible(remaining, |d| release.wait(d))
                            .map_err(TabletError::Transaction)?,
                        None => !remaining.is_zero(),
                    };
                    if !ready {
                        return Err(TabletError::Transaction(expired));
                    }
                    if change.is_insert() {
                        let current = self
                            .engine
                            .catalog_snapshot(tx)
                            .map_err(TabletError::Transaction)?;
                        if self
                            .engine
                            .read(tablet, &current, None)?
                            .get_many(&[change.key()])?
                            .pop()
                            .flatten()
                            .is_some()
                        {
                            return Err(TabletError::Transaction(
                                crate::TransactionError::Outcome(
                                    error::transaction::Failure::DuplicateKey { row: 0 },
                                ),
                            ));
                        }
                    }
                }
            }
        }
    }
}

impl Edit for CatalogTransaction<'_> {
    fn view(&self) -> error::Result<Box<dyn View>> {
        Ok(Box::new(self.engine.catalog_snapshot(self.tx)?))
    }
    fn lock(&self, object: LockObject, mode: ObjectLockMode, nowait: bool) -> error::Result<()> {
        Ok(self.engine.lock_object(self.tx, object, mode, nowait)?)
    }
    fn change(&self, tablet: TabletId, mutation: Mutation<'_>) -> error::Result<()> {
        Ok(self.change_record(tablet, mutation)?)
    }
    fn reserve(
        &self,
        tablet: TabletId,
        count: NonZeroU64,
        end: u64,
    ) -> error::Result<Option<Range<u64>>> {
        Ok(self
            .engine
            .reserve_bounded_ids(tablet, count, end, self.tx.deadline())?)
    }
    fn invalidate(&self, slots: &[u16]) -> error::Result<()> {
        Ok(self.engine.invalidate_on_commit(self.tx, slots)?)
    }
    fn stage_roots(&self, ids: &[TabletId]) -> error::Result<()> {
        Ok(self.engine.stage_roots(self.tx, ids)?)
    }
    fn stage_layout(&self, tablet: TabletId, layout: Option<&Layout>) -> error::Result<()> {
        Ok(self.engine.stage_layout(self.tx, tablet, layout)?)
    }
}

impl SchemaChange for CatalogTransaction<'_> {
    fn with_savepoint<T>(&self, stage: impl FnOnce() -> error::Result<T>) -> error::Result<T> {
        self.engine.with_savepoint(self.tx, stage)
    }

    fn with_statement<T>(
        &self,
        stage: impl FnOnce(&dyn StatementWrite) -> error::Result<T>,
    ) -> error::Result<T> {
        let statement = self.engine.begin_statement(self.tx)?;
        let result = stage(&self.engine.statement_writes(self.tx, &statement));
        let end = self
            .engine
            .end_statement(self.tx, &statement, result.is_err());
        let value = result?;
        end?;
        Ok(value)
    }

    fn read(&self, tablet: TabletId) -> error::Result<impl RowRead> {
        let snapshot = self.engine.catalog_snapshot(self.tx)?;
        Ok(self.engine.read(tablet, &snapshot, None)?)
    }

    fn stage_index(&self, tablet: TabletId) -> error::Result<impl NewIndex + '_> {
        Ok(StagedIndex {
            storage: self.engine,
            target: self.engine.stage_root(self.tx, tablet)?,
        })
    }

    fn retire(&self, tablets: &[TabletId]) -> error::Result<()> {
        Ok(self.engine.stage_retire_tablets(self.tx, tablets)?)
    }

    fn stage_revision(&self, tablet: TabletId, revision: NonZeroU64) -> error::Result<()> {
        Ok(self
            .engine
            .stage_tablet_write_revision(self.tx, tablet, revision)?)
    }
}

pub struct StagedIndex<'a> {
    storage: &'a StorageEngine,
    target: StagedTablet<'a>,
}

impl NewIndex for StagedIndex<'_> {
    fn backfill(
        self,
        table: TabletId,
        revision: NonZeroU64,
        unique: bool,
        mut project: impl FnMut(&[u8], &[u8]) -> error::Result<Option<Vec<u8>>>,
    ) -> error::Result<()> {
        let tx = self.target.transaction();
        // Fence stale writers before scanning the caller's latest private changes.
        self.storage
            .stage_tablet_write_revision(tx, table, revision)?;
        let snapshot = self.storage.catalog_snapshot(tx)?;
        let source = self.storage.read(table, &snapshot, None)?;
        let rows = source.scan(ScanRange {
            lower: Unbounded,
            upper: Unbounded,
            reverse: false,
            limit: usize::MAX,
        })?;
        let statement = self.storage.begin_statement(tx)?;
        let result = (|| -> error::Result<()> {
            for row in rows {
                let (primary, row) = row?;
                if let Some(key) = project(&primary, &row.value)? {
                    let mutation = if unique {
                        Mutation::insert(&key, &primary)
                    } else {
                        Mutation::put(&key, &primary)
                    };
                    self.target.write(&statement, mutation)?;
                    crate::catalog_step("backfill");
                }
            }
            Ok(())
        })();
        let end = self.storage.end_statement(tx, &statement, result.is_err());
        result?;
        Ok(end?)
    }
}
