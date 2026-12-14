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

use std::{num::NonZeroU64, sync::MutexGuard};

use crate::tablet::TabletStore;
use transaction::{
    CommitProgress, EffectCommitError, EffectKind, StorageEffect, TabletId,
};

use crate::{Error, Mutation, Statement, StorageEngine, Transaction, TransactionError};

/// Fixed root for application metadata, provisioned before WAL recovery.
pub const METADATA_TABLET: TabletId = TabletId(1);

/// A new tablet is private to its creating transaction until commit.
/// Only creation can issue this handle, so a caller cannot assume an existing
/// tablet has an empty physical base.
pub struct StagedTablet<'a> {
    engine: &'a transaction::Engine,
    tx: &'a Transaction,
    id: TabletId,
}

impl StagedTablet<'_> {
    pub fn id(&self) -> TabletId {
        self.id
    }

    pub fn transaction(&self) -> &Transaction {
        self.tx
    }

    pub fn write(
        &self,
        statement: &Statement,
        mutation: Mutation<'_>,
    ) -> Result<(), TransactionError> {
        let result = if mutation.is_insert() {
            // Check for duplicates among earlier writes in this transaction.
            self.engine.insert_statement_batch(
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
            self.engine.write_statement_batch(&self.tx.0, &statement.0, self.id, &[mutation])
        };
        result.map_err(TransactionError::classify)
    }
}

impl StorageEngine {
    /// Serialize tablet topology changes with capture of a physical baseline.
    pub fn lock_tablet_lifecycle(&self) -> Result<MutexGuard<'_, ()>, Error> {
        self.tablet_lifecycle
            .lock()
            .map_err(|_| Error::Io(std::io::Error::other("tablet lifecycle lock poisoned")))
    }

    pub fn stage_create_tablet<'a>(&'a self, tx: &'a Transaction) -> Result<StagedTablet<'a>, Error> {
        let id = self.stage_create_tablets(tx, 0)?[0];
        Ok(StagedTablet { engine: &self.engine, tx, id })
    }

    pub fn stage_create_tablets(
        &self,
        tx: &Transaction,
        additional: usize,
    ) -> Result<Vec<TabletId>, Error> {
        let tablet_id = |id: u64| {
            id.checked_add(METADATA_TABLET.0)
                .map(TabletId)
                .ok_or(Error::InvalidTabletEffect)
        };
        let mut tablets = Vec::with_capacity(additional + 1);
        for _ in 0..=additional {
            let id = self
                .engine
                .allocate_object_id()
                .map_err(Error::transaction)?;
            tablets.push(tablet_id(id.get())?);
        }
        self.engine
            .stage_tablet_creation(&tx.0, &tablets)
            .map_err(Error::transaction)?;
        Ok(tablets)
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
            .map_err(Error::transaction)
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
            .map_err(Error::transaction)
    }

    /// Commit a transaction and install its durable storage effects before visibility.
    pub fn commit(&self, tx: &Transaction) -> Result<u64, Error> {
        match self.engine.commit_with_storage(&tx.0).map_err(Error::transaction)? {
            CommitProgress::Published(version) => Ok(version),
            CommitProgress::Install(commit) => commit
                .install(|commit| install_effects(
                    &self.tablets, commit.effects(), commit.version(), commit.lsn(),
                    |tablet, lower, through| commit.stream_source_rows(tablet, lower, through),
                ))
                .map_err(|error| {
                    let cause = match error {
                        EffectCommitError::Install(error) => error,
                        EffectCommitError::Transaction(error) => Error::transaction(error),
                    };
                    Error::CommitUnknown(Box::new(cause))
                }),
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
    for effect in effects {
        match effect.kind {
            EffectKind::CreateTablets => {
                let ids = effect
                    .created_tablets()
                    .ok_or(Error::InvalidTabletEffect)?
                    .collect::<Vec<_>>();
                if ids.iter().any(|id| id.0 <= METADATA_TABLET.0) {
                    return Err(Error::InvalidTabletEffect);
                }
                tablets.register_batch(&ids).map_err(Error::Tablet)?;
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
            EffectKind::WriteSchema | EffectKind::DdlSignal | EffectKind::SnapshotRetention
                | EffectKind::WriteReservation | EffectKind::ObjectLocks => {}
        }
    }
    Ok(())
}
