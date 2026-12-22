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

use std::num::NonZeroU64;

use crate::tablet::TabletStore;
use transaction::{
    CommitProgress, EffectCommitError, EffectKind, StorageEffect, TabletId,
};

use crate::{Error, Mutation, Statement, StorageEngine, Transaction, TransactionError};

use catalog_storage::METADATA_TABLET;

/// A new tablet is private to its creating transaction until commit.
/// Only creation can issue this handle, so a caller cannot assume an existing
/// tablet has an empty physical base.
pub struct StagedTablet<'a> {
    pub(super) storage: &'a StorageEngine,
    pub(super) tx: &'a Transaction,
    id: TabletId,
}

impl StagedTablet<'_> {
    pub fn id(&self) -> TabletId {
        self.id
    }

    pub fn write(
        &self,
        statement: &Statement,
        mutation: Mutation<'_>,
    ) -> Result<(), TransactionError> {
        if mutation.is_insert() {
            // Check for duplicates among earlier writes in this transaction.
            self.storage.engine.insert_statement_batch(
                &self.tx.0,
                &statement.0,
                self.id,
                &[mutation],
                transaction::InsertBase {
                    upper_version: 0,
                    physical_after: 0,
                    physical_through: 0,
                    rows: &[transaction::BaseRow::Absent],
                },
            )
        } else {
            self.storage.engine.write_statement_batch(&self.tx.0, &statement.0, self.id, &[mutation])
        }.map_err(TransactionError::classify)
    }
}

impl StorageEngine {
    pub fn stage_create_tablet<'a>(&'a self, tx: &'a Transaction) -> Result<StagedTablet<'a>, Error> {
        let id = self.engine.allocate_object_id().map_err(Error::transaction)?;
        let tablet = id.get().checked_add(METADATA_TABLET.0).ok_or(Error::InvalidTabletEffect)?;
        self.stage_root(tx, TabletId(tablet))
    }

    /// Stage roots chosen by the storage owner. Reserved roots must never be
    /// allowed to reach the install phase of a durable commit.
    pub fn stage_roots(&self, tx: &Transaction, ids: &[TabletId]) -> Result<(), Error> {
        if ids.iter().any(|id| id.0 <= METADATA_TABLET.0) {
            return Err(Error::InvalidTabletEffect);
        }
        self.engine.stage_tablet_creation(&tx.0, ids).map_err(Error::transaction)?;
        crate::catalog_step("roots");
        Ok(())
    }

    pub fn stage_root<'a>(&'a self, tx: &'a Transaction, id: TabletId) -> Result<StagedTablet<'a>, Error> {
        self.stage_roots(tx, &[id])?;
        Ok(StagedTablet { storage: self, tx, id })
    }

    /// Reserve the tablets against writes and retire them at the commit version.
    pub fn stage_retire_tablets(
        &self,
        tx: &Transaction,
        tablets: &[TabletId],
    ) -> Result<(), Error> {
        if tablets.is_empty() {
            return Ok(());
        }
        self.engine
            .stage_tablet_removal(&tx.0, tablets)
            .map_err(Error::transaction)?;
        crate::catalog_step("retire");
        Ok(())
    }

    /// Reserve a tablet against writers and fence older write revisions at commit.
    pub fn stage_tablet_write_revision(
        &self,
        tx: &Transaction,
        tablet: TabletId,
        revision: NonZeroU64,
    ) -> Result<(), Error> {
        self.engine
            .stage_write_schema(&tx.0, &[tablet], revision)
            .map_err(Error::transaction)?;
        crate::catalog_step("revision");
        Ok(())
    }

    /// Allow the deferred worker to group row-only commits. This engine
    /// publishes a decision only after WAL flush, so even a caller permitting
    /// asynchronous durability must wait for publication before acknowledging.
    pub fn commit_grouped(&self, tx: &Transaction) -> Result<u64, Error> {
        let (send, recv) = std::sync::mpsc::sync_channel(1);
        let submitted = self.engine.submit_row_commit(&tx.0, move |outcome| {
            let _ = send.send(outcome);
        }).map_err(Error::transaction)?;
        if !submitted {
            // No ownership transfer for DDL, read-only transactions, large
            // batches or a full queue. Use normal admission exactly once.
            return self.commit(tx);
        }
        match recv.recv() {
            Ok(Ok(transaction::Outcome::Committed { version })) => Ok(version),
            Ok(Err(error)) => Err(Error::transaction(error)),
            _ => Err(Error::transaction(transaction::Error::Outcome(
                error::transaction::Failure::CommitUnknown,
            ))),
        }
    }

    /// Commit a transaction and install its durable storage effects before visibility.
    pub fn commit(&self, tx: &Transaction) -> Result<u64, Error> {
        match self.engine.commit_with_storage(&tx.0).map_err(Error::transaction)? {
            CommitProgress::Published(version) => Ok(version),
            CommitProgress::Install(commit) => commit
                .install(|commit| {
                    crate::catalog_step("durable");
                    install_effects(
                        &self.tablets, commit.effects(), commit.version(), commit.lsn(),
                        |tablet, lower, through| commit.stream_source_rows(tablet, lower, through),
                    )
                })
                .map_err(|error| {
                    let cause = match error {
                        EffectCommitError::Install(error) => error,
                        EffectCommitError::Transaction(error) => Error::transaction(error),
                    };
                    Error::CommitUnknown(Box::new(cause))
                }).inspect(|_| crate::catalog_step("published")),
        }
    }
}

pub(crate) fn install_effects<T: AsRef<[u8]>>(
    tablets: &TabletStore,
    effects: &[StorageEffect<T>],
    version: u64,
    lsn: u64,
    mut source_rows: impl FnMut(TabletId, u64, u64) -> transaction::Result<transaction::FrozenRows>,
) -> Result<(), Error> {
    // Install adjacent heap redirects in one metadata commit while preserving
    // their order relative to tablet creation and other storage effects.
    let mut pending = effects;
    while let Some((effect, rest)) = pending.split_first() {
        if effect.kind == crate::tablet::effects::HEAP_LINK {
            let count = 1 + rest.iter().take_while(|next| next.kind == effect.kind).count();
            tablets.apply_heap_links(&pending[..count], version).map_err(Error::Tablet)?;
            pending = &pending[count..];
            continue;
        }
        pending = rest;
        match effect.kind {
            EffectKind::CreateTablets => {
                let ids = effect
                    .created_tablets()
                    .ok_or(Error::InvalidTabletEffect)?
                    .collect::<Vec<_>>();
                if ids.iter().any(|id| id.0 <= METADATA_TABLET.0) {
                    return Err(Error::InvalidTabletEffect);
                }
                tablets.register_logical(&ids).map_err(Error::Tablet)?;
            }
            // The transaction engine publishes retirement at the commit version.
            EffectKind::DropTablets => {
                let ids = effect.removed_tablets().ok_or(Error::InvalidTabletEffect)?;
                if ids.into_iter().any(|id| id.0 <= METADATA_TABLET.0) {
                    return Err(Error::InvalidTabletEffect);
                }
            }
            EffectKind::External(_) => tablets
                .install_tablet_effect(effect, version, lsn, &mut source_rows)
                .map_err(Error::Tablet)?,
            EffectKind::InstanceRowIdBound | EffectKind::RowIdBound | EffectKind::WriteSchema | EffectKind::DdlSignal | EffectKind::SnapshotRetention
                | EffectKind::WriteReservation | EffectKind::ObjectLocks => {}
        }
    }
    Ok(())
}
