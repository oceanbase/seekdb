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

use transaction::{
    CommitProgress, FrozenRows, EffectCommitError, EffectKind, Engine, ExternalEffectId,
    Isolation, StorageEffect, TabletId,
};

use super::{Error, TabletStore};

// Metadata key families owned by the storage installer.
pub(super) const STAGE_BACKFILL: EffectKind = EffectKind::External(ExternalEffectId::new(8).unwrap());
pub(super) const FINISH_BACKFILL: EffectKind = EffectKind::External(ExternalEffectId::new(9).unwrap());
pub(crate) const RESERVE_SEQUENCE: EffectKind = EffectKind::RowIdBound;

pub(crate) const HEAP_LINK: EffectKind = EffectKind::External(ExternalEffectId::new(12).unwrap());
pub(super) const SET_POSITION: EffectKind = EffectKind::External(ExternalEffectId::new(11).unwrap());

impl TabletStore {
    /// Install the same operation on a live durable commit or during WAL replay.
    pub(crate) fn install_tablet_effect<T: AsRef<[u8]>>(
        &self,
        effect: &StorageEffect<T>,
        version: u64,
        lsn: u64,
        source_rows: impl FnMut(TabletId, u64, u64) -> transaction::Result<FrozenRows>,
    ) -> Result<(), Error> {
        let payload = effect.payload.as_ref();
        match effect.kind {
            STAGE_BACKFILL => self.apply_backfill_record(payload, version),
            FINISH_BACKFILL => self.apply_backfill_finish(payload, version, lsn, source_rows),
            SET_POSITION => self.apply_position(payload, lsn),
            _ => Err(Error::InvalidExport),
        }
    }

    pub(super) fn commit_storage_effect(
        &self,
        engine: &Arc<Engine>,
        deadline: Option<std::time::Instant>,
        effect: StorageEffect<&[u8]>,
    ) -> Result<(), Error> {
        self.commit_effect_with(engine, deadline, effect, |commit| self.install_tablet_effect(
            &effect, commit.version(), commit.lsn(),
            |tablet, lower, through| commit.stream_source_rows(tablet, lower, through),
        ))
    }

    pub(super) fn commit_effect_with(
        &self,
        engine: &Arc<Engine>,
        deadline: Option<std::time::Instant>,
        effect: StorageEffect<&[u8]>,
        install: impl FnOnce(&transaction::EffectCommit) -> Result<(), Error>,
    ) -> Result<(), Error> {
        let tx = match deadline {
            Some(deadline) => engine.begin_for_client_until(Isolation::ReadCommitted, false, deadline, 0, false),
            None => engine.begin(Isolation::ReadCommitted, false),
        }
            .map_err(Error::transaction)?;
        if let Err(error) = engine.stage_storage_effect(&tx, effect) {
            let _ = engine.abort(&tx);
            return Err(Error::transaction(error));
        }
        let commit = match engine.commit_with_storage(&tx).map_err(Error::transaction)? {
            CommitProgress::Published(_) if matches!(effect.kind, RESERVE_SEQUENCE | EffectKind::InstanceRowIdBound) => return Ok(()),
            CommitProgress::Published(_) => return Err(Error::Corrupt),
            CommitProgress::Install(commit) => commit,
        };
        commit
            .install(install)
            .map(|_| ())
            .map_err(|error| {
                let cause = match error {
                    EffectCommitError::Install(error) => error,
                    EffectCommitError::Transaction(error) => Error::transaction(error),
                };
                Error::CommitUnknown(Box::new(cause))
            })
    }
}
