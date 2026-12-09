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

use std::sync::Arc;

use crate::{FrozenTabletRow, StorageEffect, TabletId, log};

use super::{
    DurableCommit, Engine, Error, OperationHandle, Outcome, Result, Snapshot, Transaction,
    TransactionOperation, TxId,
};

#[cfg(feature = "cxx-bridge")]
use super::Reader;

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

impl EffectCommit {
    pub(super) fn new(
        engine: &Arc<Engine>,
        transaction: &Transaction,
        part: u64,
        apply: DurableCommit,
        effects: Arc<log::EffectBatch>,
    ) -> Self {
        Self {
            engine: Arc::clone(engine),
            transaction: transaction.id,
            part,
            operation: Arc::clone(&transaction.operation),
            apply: Some(apply),
            effects,
        }
    }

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
        self.engine.reader().state.read().unwrap().latest_version
    }

    /// A committed source view predating this effect's durable decision.
    pub fn source_snapshot(&self, version: u64) -> Result<Snapshot> {
        if version == 0 || version >= self.version() {
            return Err(Error::InvalidVersion);
        }
        self.engine.reader().snapshot_at(version)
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
        self.engine
            .reader()
            .effect_source_rows(self.version(), tablet, lower_exclusive, through)
    }

    pub fn stream_source_rows(
        &self,
        tablet: TabletId,
        lower: u64,
        through: u64,
    ) -> Result<crate::CommittedRows> {
        self.engine
            .reader()
            .stream_effect_source_rows(self.version(), tablet, lower, through)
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
        let result =
            self.engine
                .publish_commit(self.transaction, self.part, apply, self.effects.as_slice());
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
