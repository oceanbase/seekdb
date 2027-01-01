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

//! Ordinary builds reserve private roots. Concurrent builds register their
//! roots in the catalog before writing any sorted snapshot runs.

use super::{Backfill, Error, Key, TabletStore, backfill_log, backfill_log::Baseline, effects};
use crate::{Mutation, StagedTablet, StorageEngine, TabletId, Transaction, TransactionError};
use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;
use transaction::{Engine, StorageEffect};

pub(crate) struct PrivateIndex {
    engine: Arc<Engine>,
    tablets: Arc<TabletStore>,
    tablet: TabletId,
}

impl PrivateIndex {
    fn discard(&self) -> Result<(), Error> {
        let key = Key::PrivateIndex.for_tablet(self.tablet);
        if self.tablets.store.snapshot()?.get(&key)?.is_none() {
            return Ok(());
        }
        let tx = self
            .engine
            .begin(transaction::Isolation::ReadCommitted, false)
            .map_err(Error::transaction)?;
        if let Err(error) = self.engine.stage_tablet_removal(&tx, &[self.tablet]) {
            let _ = self.engine.abort(&tx);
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
    pub(crate) fn register_index(&self, tx: &Transaction, tablet: TabletId) -> Result<(), crate::Error> {
        self.stage_roots(tx, &[tablet])?;
        self.engine.stage_storage_effect(&tx.0, StorageEffect {
            kind: effects::REGISTER_INDEX,
            payload: &tablet.0.to_be_bytes(),
        }).map_err(crate::Error::transaction)
    }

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
        owner.1.keep_index(PrivateIndex {
            engine: self.engine.clone(),
            tablets: self.tablets.clone(),
            tablet,
        });
        Ok(())
    }

    pub(crate) fn discard_private_indexes(&self) -> Result<(), crate::Error> {
        let snapshot = self.tablets.store.snapshot()?;
        let mut ids = Vec::new();
        for row in snapshot.scan_keys(Key::PrivateIndex.range())? {
            ids.push(
                Key::PrivateIndex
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
    base: Baseline,
    rows: BTreeMap<Vec<u8>, Vec<u8>>,
    bytes: usize,
    // Keys staged as ordinary writes because their row exceeds one record.
    wide: BTreeSet<Vec<u8>>,
    previous: Option<super::PhysicalTablet>,
}

impl<'a> IndexRuns<'a> {
    pub(crate) fn start(
        storage: &'a StorageEngine,
        tx: &'a Transaction,
        tablet: TabletId,
    ) -> Result<Self, Error> {
        storage.tablets.commit_storage_effect(
            &storage.engine,
            tx.statement_deadline(),
            StorageEffect {
                kind: effects::START_BACKFILL,
                payload: &tablet.0.to_be_bytes(),
            },
        )?;
        let Some(Backfill::Pending(version)) = storage.tablets.pin(tablet)?.backfill else {
            return Err(Error::StaleRoot);
        };
        Ok(Self {
            storage,
            tx,
            base: Baseline { tablet, version },
            rows: BTreeMap::new(),
            bytes: 0,
            wide: BTreeSet::new(),
            previous: None,
        })
    }

    pub(crate) fn version(&self) -> u64 {
        self.base.version.get()
    }

    /// Only a locked build owns every write to its root, so only it may
    /// stage a wide row in the transaction beside the baseline.
    pub(crate) fn append(&mut self, key: &[u8], value: &[u8], unique: bool, locked: bool) -> Result<(), Error> {
        let len = 8 + key.len() + value.len();
        let limit = backfill_log::MAX_BYTES - self.base.encode().len();
        let wide = len > limit;
        if key.is_empty() || !backfill_log::valid_lengths(key, value) || (wide && !locked) {
            return Err(Error::InvalidExport);
        }
        if !wide && self.bytes + len > limit {
            self.flush(false)?;
        }
        if unique
            && (self.rows.contains_key(key)
                || self.wide.contains(key)
                || self
                    .previous
                    .as_ref()
                    .map(|view| view.baseline_value(key, self.base.version))
                    .transpose()?
                    .flatten()
                    .is_some())
        {
            return Err(Error::transaction(
                error::transaction::Failure::DuplicateKey { row: 0 }.into(),
            ));
        }
        if wide {
            self.write_wide(key, value).map_err(Error::Transaction)?;
            self.wide.insert(key.to_vec());
            return Ok(());
        }
        self.rows.insert(key.to_vec(), value.to_vec());
        self.bytes += len;
        Ok(())
    }

    fn write_wide(&self, key: &[u8], value: &[u8]) -> Result<(), TransactionError> {
        let statement = self.storage.begin_statement(self.tx)?;
        let target = StagedTablet { storage: self.storage, tx: self.tx, id: self.base.tablet };
        let written = target.write(&statement, Mutation::put(key, value));
        let end = self.storage.end_statement(self.tx, &statement, written.is_err());
        written.and(end)
    }

    fn flush(&mut self, last: bool) -> Result<(), Error> {
        let mut payload = self.base.encode().to_vec();
        payload.reserve(self.bytes);
        for (key, value) in std::mem::take(&mut self.rows) {
            backfill_log::encode_row(&mut payload, &key, &value);
        }
        self.previous = None;
        self.storage.tablets.commit_storage_effect(
            &self.storage.engine,
            self.tx.statement_deadline(),
            StorageEffect {
                kind: if last { effects::COMPLETE_BACKFILL } else { effects::STAGE_BACKFILL },
                payload: &payload,
            },
        )?;
        if !last {
            self.previous = Some(self.storage.tablets.pin(self.base.tablet)?);
        }
        self.bytes = 0;
        Ok(())
    }

    pub(crate) fn finish(mut self) -> error::Result<()> {
        self.flush(true)?;
        let payload = self.base.encode();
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
