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

//! A private index accepts transactional changes while its sorted snapshot
//! runs are built. Only the catalog owner's decision publishes the baseline.

use super::{BackfillAttempt, Error, Key, TabletStore, backfill_log, effects};
use crate::{StorageEngine, TabletId, Transaction, TransactionError};
use std::collections::BTreeMap;
use std::num::NonZeroU64;
use std::sync::Arc;
use transaction::{Engine, SnapshotId, StorageEffect};

pub(crate) struct PrivateIndex {
    engine: Arc<Engine>,
    tablets: Arc<TabletStore>,
    pub(crate) tablet: TabletId,
}

impl PrivateIndex {
    fn discard(&self) -> Result<(), Error> {
        let key = Key::BuildingIndex.for_tablet(self.tablet);
        if self.tablets.store.snapshot()?.get(&key)?.is_none() {
            return Ok(());
        }
        let tx = self
            .engine
            .begin(transaction::Isolation::ReadCommitted, false)
            .map_err(Error::transaction)?;
        if let Err(error) = self.engine.stage_tablet_removal(&tx, &[self.tablet]) {
            let _ = self.engine.abort(&tx);
            // Validation retires its candidate tablet in the DDL decision.
            if matches!(
                error,
                transaction::Error::Outcome(error::transaction::Failure::StaleWrite)
            ) {
                return Ok(());
            }
            return Err(Error::transaction(error));
        }
        if let transaction::CommitProgress::Install(commit) =
            self.engine.commit_with_storage(&tx).map_err(Error::transaction)?
        {
            commit
                .install(|_| Ok::<_, Error>(()))
                .map_err(|_| Error::Corrupt)?;
        }
        Ok(())
    }
}

impl Drop for PrivateIndex {
    fn drop(&mut self) {
        if let Err(error) = self.discard() {
            tracing::warn!(
                ?error,
                tablet = self.tablet.0,
                "index retirement deferred until recovery"
            );
        }
    }
}

impl StorageEngine {
    pub(crate) fn reserve_index(&self, owner: &Transaction, tablet: TabletId) -> Result<(), crate::Error> {
        let tx = self
            .begin(crate::Isolation::ReadCommitted, false)
            .map_err(crate::Error::Transaction)?;
        let reserve = || {
            self.stage_roots(&tx, &[tablet])?;
            self.engine
                .stage_storage_effect(
                    &tx.0,
                    StorageEffect {
                        kind: effects::RESERVE_INDEX,
                        payload: &tablet.0.to_be_bytes(),
                    },
                )
                .map_err(crate::Error::transaction)
        };
        if let Err(error) = reserve() {
            let _ = self.abort(&tx);
            return Err(error);
        }
        self.commit_storage(&tx, false)?;
        owner.1.keep_index(&Arc::new(PrivateIndex {
            engine: self.engine.clone(),
            tablets: self.tablets.clone(),
            tablet,
        }));
        Ok(())
    }

    pub(crate) fn discard_unfinished_indexes(&self) -> Result<(), crate::Error> {
        let snapshot = self.tablets.store.snapshot()?;
        let mut ids = Vec::new();
        for row in snapshot.scan_keys(Key::BuildingIndex.range())? {
            ids.push(
                Key::BuildingIndex
                    .tablet(&row?)
                    .ok_or(crate::Error::InvalidTabletEffect)?,
            );
        }
        drop(snapshot);
        if ids.is_empty() {
            return Ok(());
        }
        let live = self.engine.live_tablets().map_err(crate::Error::transaction)?;
        ids.retain(|id| live.contains(id));
        if !ids.is_empty() {
            let tx = self
                .begin(crate::Isolation::ReadCommitted, false)
                .map_err(crate::Error::Transaction)?;
            self.stage_retire_tablets(&tx, &ids)?;
            self.commit_storage(&tx, false)?;
        }
        Ok(())
    }
}

pub(crate) struct IndexRuns<'a> {
    storage: &'a StorageEngine,
    tx: &'a Transaction,
    attempt: BackfillAttempt,
    rows: BTreeMap<Vec<u8>, Vec<u8>>,
    bytes: usize,
    previous: Option<super::PhysicalTablet>,
}

impl<'a> IndexRuns<'a> {
    pub(crate) fn start(
        storage: &'a StorageEngine,
        tx: &'a Transaction,
        tablet: TabletId,
        version: u64,
    ) -> Result<Self, Error> {
        let attempt = BackfillAttempt {
            tablet,
            source: SnapshotId(NonZeroU64::new(tablet.0).ok_or(Error::InvalidTablet)?),
            base_version: NonZeroU64::new(version).ok_or(Error::InvalidExport)?,
            attempt: NonZeroU64::MIN,
        };
        let mut runs = Self {
            storage,
            tx,
            attempt,
            rows: BTreeMap::new(),
            bytes: 0,
            previous: None,
        };
        runs.flush()?;
        Ok(runs)
    }

    pub(crate) fn append(&mut self, key: &[u8], value: &[u8], unique: bool) -> Result<(), Error> {
        let len = 8 + key.len() + value.len();
        let limit = backfill_log::MAX_BYTES - self.attempt.encode().len();
        if key.is_empty() || !backfill_log::valid_lengths(key, value) || len > limit {
            return Err(Error::InvalidExport);
        }
        if self.bytes + len > limit {
            self.flush()?;
        }
        if unique
            && (self.rows.contains_key(key)
                || self
                    .previous
                    .as_ref()
                    .map(|view| view.read_version_at(key, self.attempt.base_version.get()))
                    .transpose()?
                    .flatten()
                    .is_some())
        {
            return Err(Error::transaction(
                error::transaction::Failure::DuplicateKey { row: 0 }.into(),
            ));
        }
        self.rows.insert(key.to_vec(), value.to_vec());
        self.bytes += len;
        Ok(())
    }

    fn flush(&mut self) -> Result<(), Error> {
        let mut payload = self.attempt.encode().to_vec();
        payload.reserve(self.bytes);
        for (key, value) in std::mem::take(&mut self.rows) {
            backfill_log::encode_row(&mut payload, &key, &value);
        }
        self.previous = None;
        self.storage.tablets.commit_storage_effect(
            &self.storage.engine,
            self.tx.statement_deadline(),
            StorageEffect {
                kind: effects::STAGE_BACKFILL,
                payload: &payload,
            },
        )?;
        if self.bytes != 0 {
            self.previous = Some(self.storage.tablets.pin(self.attempt.tablet)?);
        }
        self.bytes = 0;
        Ok(())
    }

    pub(crate) fn finish(mut self) -> error::Result<()> {
        if !self.rows.is_empty() {
            self.flush()?;
        }
        let position = self
            .storage
            .engine
            .applied_wal_position(self.attempt.base_version.get())
            .map_err(TransactionError::classify)?;
        let mut payload = self.attempt.encode().to_vec();
        payload.extend_from_slice(&position.prev_scn.to_be_bytes());
        payload.extend_from_slice(&position.curr_lsn.to_be_bytes());
        self.storage
            .engine
            .stage_storage_effect(
                &self.tx.0,
                StorageEffect {
                    kind: effects::FINISH_BACKFILL,
                    payload: &payload,
                },
            )
            .map_err(TransactionError::classify)?;
        Ok(())
    }
}
