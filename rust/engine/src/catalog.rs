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
    StorageEngine, TabletError, TabletId, Transaction,
};
use catalog_storage::{Bootstrap, Edit, NewIndex, SchemaChange, View};
use std::collections::BTreeSet;
use std::num::NonZeroU64;
use std::ops::{Bound::Unbounded, Range};
use catalog_storage::{SequenceKey, SequencePosition};
use crate::DatabaseStore;
use storage_row::{Layout, RowRead, ScannedRow, StatementWrite};

impl View for Snapshot {
    fn sequence_position(&self, key: SequenceKey) -> error::Result<Option<SequencePosition>> {
        Ok(crate::database::snapshot_position(self, key)?)
    }

    fn sstable_bytes(&self, tablet: TabletId) -> error::Result<u64> {
        Ok(self.tablets.pin_read(tablet, &self.view)?.sstable_bytes())
    }

    fn lock_activity(&self) -> error::Result<catalog_storage::LockSnapshot> {
        let snapshot = self.view.lock_activity().map_err(crate::TransactionError::classify)?;
        let owners = snapshot.owners.into_iter().map(|owner| catalog_storage::LockOwner {
            id: owner.id.0,
            client_id: owner.client_id,
            waiting_for: owner.waiting_for.map(|(holder, since)| (holder.0, since)),
        }).collect();
        let objects = snapshot.objects.into_iter()
            .filter(|lock| lock.object.kind == transaction::ObjectLockKind::Table)
            .map(|lock| catalog_storage::RelationLock {
                id: lock.id.0,
                client_id: lock.client_id,
                relation: lock.object.id,
                mode: match lock.mode {
                    transaction::ObjectLockMode::AccessShare => ObjectLockMode::AccessShare,
                    transaction::ObjectLockMode::RowShare => ObjectLockMode::RowShare,
                    transaction::ObjectLockMode::RowExclusive => ObjectLockMode::RowExclusive,
                    transaction::ObjectLockMode::ShareUpdateExclusive => ObjectLockMode::ShareUpdateExclusive,
                    transaction::ObjectLockMode::Share => ObjectLockMode::Share,
                    transaction::ObjectLockMode::ShareRowExclusive => ObjectLockMode::ShareRowExclusive,
                    transaction::ObjectLockMode::Exclusive => ObjectLockMode::Exclusive,
                    transaction::ObjectLockMode::AccessExclusive => ObjectLockMode::AccessExclusive,
                },
                fast_path: lock.fast_path,
                waiting_since: lock.waiting_since,
            }).collect();
        let advisory = snapshot.advisory.into_iter().map(|lock| {
            let (class_id, object_id, sub_id) = match lock.key {
                transaction::AdvisoryKey::Single(key) => ((key >> 32) as u32, key as u32, 1),
                transaction::AdvisoryKey::Pair(a, b) => (a as u32, b as u32, 2),
            };
            catalog_storage::AdvisoryLock {
                database: lock.database, client_id: lock.client_id,
                class_id, object_id, sub_id, shared: lock.shared, waiting_since: lock.waiting_since,
            }
        }).collect();
        Ok(catalog_storage::LockSnapshot { owners, objects, advisory })
    }

    fn version(&self) -> u64 {
        self.version()
    }
    fn cache_generation(&self, slot: u16) -> Option<u64> {
        self.cache_generation(slot)
    }
    fn physical_layout(&self, tablet: TabletId) -> error::Result<Option<Layout>> {
        Ok(self
            .tablets
            .read_layout(crate::layout::metadata_for(tablet), tablet, &self.view)?)
    }
    fn inserted_here(&self, tablet: TabletId, key: &[u8]) -> error::Result<bool> {
        if !self.written_by_owner(tablet, key)? {
            return Ok(false);
        }
        let committed = self.view.committed_at(self.version())
            .map_err(crate::TransactionError::classify)?;
        let read = self.tablets.pin_read(tablet, &committed)?;
        Ok(read.get_many(&[key])?.pop().flatten().is_none())
    }

    fn get(&self, tablet: TabletId, key: &[u8]) -> error::Result<Option<Vec<u8>>> {
        let read = self.tablets.pin_read(tablet, &self.view)?;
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
        let read = self.tablets.pin_read(tablet, &self.view)?;
        Ok(Box::new(RowRead::scan(&read, range)?))
    }
}

impl Bootstrap for DatabaseStore {
    fn current_view(&self) -> error::Result<impl View> {
        Ok(self.snapshot(None)?)
    }
    fn validate_tablet(&self, tablet: TabletId) -> error::Result<()> {
        Ok(self.storage.validate_tablet(tablet)?)
    }
    fn live_tablets(&self) -> error::Result<BTreeSet<TabletId>> {
        Ok(self.storage.live_tablets()?)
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
    engine: &'a DatabaseStore,
    tx: &'a Transaction,
}

impl DatabaseStore {
    pub fn catalog_transaction<'a>(&'a self, tx: &'a Transaction) -> CatalogTransaction<'a> {
        CatalogTransaction { engine: self, tx }
    }
}

impl<'a> CatalogTransaction<'a> {
    pub fn transaction(&self) -> &'a Transaction {
        self.tx
    }

    fn run_statement<T>(
        &self,
        stage: impl FnOnce(&crate::Statement) -> error::Result<T>,
    ) -> error::Result<T> {
        let statement = self.engine.begin_statement(self.tx)?;
        let result = stage(&statement);
        let end = self
            .engine
            .end_statement(self.tx, &statement, result.is_err());
        let value = result?;
        end?;
        Ok(value)
    }

    fn reserve_row(&self, tablet: TabletId, key: &[u8]) -> error::Result<()> {
        let start = std::time::Instant::now();
        let (timeout, expired) = self.tx.wait_limit(start);
        let engine = &self.engine.engine;
        loop {
            let wait = self.run_statement(|stmt| {
                match engine.lock_statement_batch(&self.tx.0, &stmt.0, tablet, &[key]) {
                    Ok(()) => Ok(None),
                    Err(transaction::Error::Outcome(error::transaction::Failure::Conflict)) => {
                        // Register while the statement snapshot is still live.
                        let watch = engine.watch_statement_lock(
                            &self.tx.0, &stmt.0, tablet.into(), key, transaction::RowLockMode::Update,
                        )
                            .map_err(crate::TransactionError::classify)?;
                        Ok(Some(watch))
                    }
                    Err(err) => Err(crate::TransactionError::classify(err).into()),
                }
            })?;
            let Some(watch) = wait else { return Ok(()) };
            let remaining = timeout.saturating_sub(start.elapsed());
            let ready = match watch {
                Some(release) => self.tx.wait_interruptible(remaining, |d| release.wait(d))?,
                None => !remaining.is_zero(),
            };
            if !ready {
                return Err(expired.into());
            }
        }
    }

    pub(crate) fn change_record(&self, tablet: TabletId, change: Mutation<'_>) -> Result<(), TabletError> {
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

impl catalog_storage::SequenceRead for CatalogTransaction<'_> {
    fn sequence_position(&self, key: SequenceKey) -> error::Result<Option<SequencePosition>> {
        self.engine.visible_position(Some(self.tx), key)
    }
}

impl Edit for CatalogTransaction<'_> {
    fn allocation_position(&self, key: SequenceKey) -> error::Result<Option<SequencePosition>> {
        self.engine.position(self.tx, key)
    }
    fn writer_xid(&self) -> u32 {
        self.tx.0.writer_id().0 as u32
    }

    fn is_read_only(&self) -> bool {
        self.tx.is_read_only()
    }
    fn view(&self) -> error::Result<Box<dyn View>> {
        Ok(Box::new(self.engine.catalog_snapshot(self.tx)?))
    }
    fn wait_for_relation_holders(&self, relation: NonZeroU64, mode: ObjectLockMode) -> error::Result<()> {
        Ok(self.engine.engine.wait_for_relation_holders(&self.tx.0, relation, crate::access::transaction_lock_mode(mode))
            .map_err(crate::TransactionError::classify)?)
    }
    fn lock(&self, object: LockObject, mode: ObjectLockMode, nowait: bool) -> error::Result<()> {
        Ok(self.engine.lock_object(self.tx, object, mode, nowait)?)
    }
    fn lock_row(&self, tablet: TabletId, key: &[u8], observed: u64) -> error::Result<catalog_storage::RowLockResult> {
        use catalog_storage::RowLockResult;
        // A repeatable-read statement can reject a stale key before locking it.
        // Only refine that error if this key changed since the catalog scan.
        let result = match self.reserve_row(tablet, key) {
            Ok(()) => Ok(RowLockResult::Locked),
            Err(err) if err.chain().any(|cause| matches!(
                cause.downcast_ref::<error::transaction::Failure>(),
                Some(error::transaction::Failure::StaleWrite)
            )) => Err(err),
            Err(err) => return Err(err),
        };
        let snapshot = self.engine.catalog_snapshot(self.tx)?;
        let read = snapshot.tablets.pin_read(tablet, &snapshot.view)?;
        match read.get_many(&[key])?.pop().flatten().map(|row| row.version) {
            None => Ok(RowLockResult::Deleted),
            Some(transaction::VisibleVersion::Committed { version }) if version > observed =>
                Ok(RowLockResult::Updated),
            _ => result,
        }
    }
    fn change(&self, tablet: TabletId, mutation: Mutation<'_>) -> error::Result<()> {
        Ok(self.change_record(tablet, mutation)?)
    }
    fn update_sequence(&self, key: SequenceKey, next: SequencePosition, log: catalog_storage::SequenceLog) -> error::Result<bool> {
        self.engine.update_sequence(self.tx, key, next, log)
    }
    fn remove_sequence(&self, key: SequenceKey) -> error::Result<()> {
        self.engine.remove_sequence(self.tx, key)
    }
    fn reserve_oids(
        &self,
        database: u32,
        count: NonZeroU64,
        end: u64,
    ) -> error::Result<Option<Range<u64>>> {
        self.engine.reserve_oids(self.tx, database, count, end)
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
    fn is_duplicate_key(&self, error: &error::Error) -> bool {
        matches!(crate::transaction_failure(error), Some(error::transaction::Failure::DuplicateKey { .. }))
    }

    fn with_savepoint<T>(&self, stage: impl FnOnce() -> error::Result<T>) -> error::Result<T> {
        self.engine.with_savepoint(self.tx, stage)
    }

    fn with_statement<T>(
        &self,
        stage: impl FnOnce(&dyn StatementWrite) -> error::Result<T>,
    ) -> error::Result<T> {
        run_statement(self.engine, self.tx, |statement| stage(&self.engine.statement_writes(self.tx, statement)))
    }

    fn read(&self, tablet: TabletId) -> error::Result<impl RowRead> {
        let snapshot = self.engine.catalog_snapshot(self.tx)?;
        Ok(self.engine.read(tablet, &snapshot, None)?)
    }

    fn rebuild_primary(&self, source: TabletId, target: storage_row::WriteTarget) -> error::Result<()> {
        let snapshot = self.engine.catalog_snapshot(self.tx)?;
        let rows = self.engine.read(source, &snapshot, None)?.scan(all_rows())?;
        let fixed = fixed_index_rows(self.engine, self.tx, source, &snapshot)?;
        run_statement(self.engine, self.tx, |statement| {
            visit_index_rows(rows, fixed, |key, value| {
                self.engine.write_in_statement(self.tx, statement, target, Mutation::insert(key, value))?;
                crate::catalog_step("backfill");
                Ok(())
            })
        })
    }

    fn stage_index(&self, tablet: TabletId) -> error::Result<impl NewIndex + '_> {
        self.engine.reserve_index(self.tx, tablet)?;
        Ok(StagedTablet { storage: self.engine, tx: self.tx, id: tablet })
    }

    fn register_index(&self, tablet: TabletId) -> error::Result<()> {
        self.engine.register_index(self.tx, tablet)?;
        Ok(())
    }

    fn registered_index(&self, tablet: TabletId) -> error::Result<impl NewIndex + '_> {
        Ok(StagedTablet { storage: self.engine, tx: self.tx, id: tablet })
    }

    fn stage_index_revision(&self, tablet: TabletId, revision: NonZeroU64) -> error::Result<()> {
        self.engine.engine.reserve_index_publication(&self.tx.0, tablet, revision)
            .map_err(crate::TransactionError::classify)?;
        crate::catalog_step("revision");
        Ok(())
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

fn all_rows() -> ScanRange<'static> {
    ScanRange { lower: Unbounded, upper: Unbounded, reverse: false, limit: usize::MAX }
}

fn fixed_index_rows(
    storage: &StorageEngine, tx: &Transaction, tablet: TabletId, snapshot: &Snapshot,
) -> error::Result<Option<crate::TabletScan>> {
    if tx.isolation() == Isolation::ReadCommitted {
        return Ok(None);
    }
    let fixed = storage.snapshot(Some(tx))?;
    if fixed.version() == snapshot.version() {
        return Ok(None);
    }
    Ok(Some(storage.read(tablet, &fixed, None)?.scan(all_rows())?))
}

// A locked index must describe both the transaction's fixed view and
// the table being published. Compare ordered streams through the last
// row, including inserts and deletes at either end.
fn visit_index_rows(
    mut rows: crate::TabletScan,
    fixed: Option<crate::TabletScan>,
    mut visit: impl FnMut(&[u8], &[u8]) -> error::Result<()>,
) -> error::Result<()> {
    let Some(mut fixed) = fixed else {
        return rows.try_for_each_row(|primary, _, row| visit(primary, row));
    };
    loop {
        let row = rows.next().transpose()?;
        if fixed.next().transpose()? != row {
            return Err(error::transaction::Failure::StaleWrite.into());
        }
        let Some((primary, row)) = row else { return Ok(()) };
        visit(&primary, &row.value)?;
    }
}

impl NewIndex for StagedTablet<'_> {
    fn backfill(
        self,
        source: catalog_storage::IndexSource,
        unique: bool,
        mut project: impl FnMut(&[u8], &[u8]) -> error::Result<storage_row::IndexRows>,
        duplicate: impl Fn(TabletId, &[u8], &[u8], error::Error) -> error::Result<()>,
    ) -> error::Result<()> {
        let catalog_storage::IndexSource { tablet, revision, online } = source;
        let storage = self.storage;
        let tx = self.tx;
        if let Some(build) = &online {
            storage.engine.wait_for_index_writers(&tx.0, tablet, build.lock.id)
                .map_err(crate::TransactionError::classify)?;
        } else {
            storage.stage_tablet_write_revision(tx, tablet, revision)?;
        }

        // Retain history across the marker commit. A concurrent scan uses
        // exactly that SCN, even if a writer commits before we open the scan.
        // A locked build also includes the owner's earlier SQL commands.
        let pin = storage.catalog_snapshot(tx)?;
        let mut runs = crate::tablet::index::IndexRuns::start(storage, tx, self.id())?;
        let snapshot = if online.is_some() {
            let mut snapshot = storage.snapshot(None)?;
            snapshot.view = snapshot.view.committed_at(runs.version()).map_err(crate::TransactionError::classify)?;
            snapshot
        } else {
            pin.clone()
        };
        drop(pin);
        let initial = storage.read(tablet, &snapshot, None)?;
        let fixed = if online.is_none() {
            fixed_index_rows(storage, tx, tablet, &snapshot)?
        } else {
            None
        };
        visit_index_rows(initial.scan(all_rows())?, fixed, |primary, row| {
            for entry in project(primary, row)? {
                if let Err(error) = runs.append(&entry.key, entry.value_or(primary), unique) {
                    let error = error::Error::from(error);
                    if matches!(crate::transaction_failure(&error), Some(error::transaction::Failure::DuplicateKey { .. })) {
                        return duplicate(self.id(), primary, row, error);
                    }
                    return Err(error);
                }
                crate::catalog_step("backfill");
            }
            Ok(())
        })?;
        drop(initial);
        let Some(online) = online else { return runs.finish() };
        let finish = || {
            runs.finish()?;
            drop(snapshot);
            Ok(())
        };
        storage.validate_index(tx, tablet, self.id(), online, unique, finish, || {
            // Both sides must see the same decisions. A concurrent transaction
            // changes the base row and all its entries in a single commit.
            let view = storage.snapshot(None)?;
            let source = storage.read(tablet, &view, None)?;
            let index = storage.read(self.id(), &view, None)?;
            let mut expected = 0usize;
            for row in source.scan(all_rows())? {
                let (primary, row) = row?;
                for entry in project(&primary, &row.value)? {
                    let found = index.get_many(&[&entry.key])?.pop().flatten().ok_or(TabletError::InvalidExport)?;
                    if found.value.as_ref() != entry.value_or(&primary) {
                        if unique {
                            let conflict = crate::TransactionError::Outcome(error::transaction::Failure::DuplicateKey { row: 0 });
                            return duplicate(self.id(), &primary, &row.value, conflict.into());
                        }
                        return Err(TabletError::InvalidExport.into());
                    }
                    expected += 1;
                }
            }
            // Matching every locator proves inclusion. Equal cardinality
            // rules out orphaned entries, including stale predicate matches.
            let actual = index.scan_keys(all_rows())?.try_fold(0usize, |n, key| key.map(|_| n + 1))?;
            if actual != expected {
                return Err(TabletError::InvalidExport.into());
            }
            Ok(())
        })
    }
}

fn run_statement<T>(
    engine: &StorageEngine, tx: &Transaction,
    stage: impl FnOnce(&crate::Statement) -> error::Result<T>,
) -> error::Result<T> {
    let statement = engine.begin_statement(tx)?;
    let result = stage(&statement);
    let end = engine
        .end_statement(tx, &statement, result.is_err());
    let value = result?;
    end?;
    Ok(value)
}
