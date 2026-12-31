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
use crate::{StorageEngine, TabletId, Transaction, TransactionError};
use std::collections::BTreeMap;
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

// Unique indexes need a lookup before each append. Posting keys already
// include a distinct row locator, so pay for ordering only at the run boundary.
enum Run {
    Unique(BTreeMap<Vec<u8>, Vec<u8>>),
    Ordinary(Vec<(Vec<u8>, Vec<u8>)>),
}

impl Run {
    fn encode(&mut self, payload: &mut Vec<u8>) {
        match self {
            Self::Unique(rows) => {
                for (key, value) in std::mem::take(rows) {
                    backfill_log::encode_row(payload, &key, &value);
                }
            }
            Self::Ordinary(rows) => {
                rows.sort_unstable_by(|a, b| a.0.cmp(&b.0));
                for (key, value) in rows.drain(..) {
                    backfill_log::encode_row(payload, &key, &value);
                }
            }
        }
    }
}

pub(crate) struct IndexRuns<'a> {
    storage: &'a StorageEngine,
    tx: &'a Transaction,
    base: Baseline,
    rows: Run,
    bytes: usize,
    previous: Option<super::PhysicalTablet>,
}

impl<'a> IndexRuns<'a> {
    pub(crate) fn start(
        storage: &'a StorageEngine,
        tx: &'a Transaction,
        tablet: TabletId,
        unique: bool,
    ) -> Result<Self, Error> {
        storage.tablets.commit_storage_effect(
            &storage.engine,
            tx.deadline(),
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
            rows: if unique { Run::Unique(BTreeMap::new()) } else { Run::Ordinary(Vec::new()) },
            bytes: 0,
            previous: None,
        })
    }

    pub(crate) fn version(&self) -> u64 {
        self.base.version.get()
    }

    // A run has its own durable commit. Giving that transaction the SQL
    // statement timeout turns a recoverable cancellation into a fatal session
    // timeout. Poll the owner outside the atomic publication instead.
    pub(crate) fn check_timeout(&self) -> Result<(), Error> {
        if let Some(end) = self.tx.statement_deadline() {
            if std::time::Instant::now() >= end {
                return Err(Error::transaction(error::transaction::Failure::StatementTimedOut.into()));
            }
        }
        Ok(())
    }

    pub(crate) fn append(&mut self, entry: storage_row::IndexRow, primary: &[u8]) -> Result<(), Error> {
        let storage_row::IndexRow { key, value } = entry;
        let value = value.unwrap_or_else(|| primary.to_vec());
        let len = 8 + key.len() + value.len();
        let limit = backfill_log::MAX_BYTES - self.base.encode().len();
        if key.is_empty() || !backfill_log::valid_lengths(&key, &value) || len > limit {
            return Err(Error::InvalidExport);
        }
        if self.bytes + len > limit {
            self.flush(false)?;
        }
        match &mut self.rows {
            Run::Unique(rows) => {
                if rows.contains_key(&key)
                    || self.previous.as_ref()
                        .map(|view| view.baseline_value(&key, self.base.version))
                        .transpose()?.flatten().is_some()
                {
                    return Err(Error::transaction(
                        error::transaction::Failure::DuplicateKey { row: 0 }.into(),
                    ));
                }
                rows.insert(key, value);
            }
            Run::Ordinary(rows) => rows.push((key, value)),
        }
        self.bytes += len;
        Ok(())
    }

    fn flush(&mut self, last: bool) -> Result<(), Error> {
        self.check_timeout()?;
        let mut payload = self.base.encode().to_vec();
        payload.reserve(self.bytes);
        self.rows.encode(&mut payload);
        // Publish the original bytes directly. Only replay has to inflate the run.
        let (header, rows) = payload.split_at(self.base.encode().len());
        let logged = storage::sstable::run::pack(header, rows);
        self.previous = None;
        // A single snapshot emits each primary key once. Non-unique entries
        // include that locator and inverted terms are deduplicated per row.
        // For unique keys append() checked all prior runs before staging.
        let tablets = &self.storage.tablets;
        tablets.commit_effect_with(
            &self.storage.engine,
            self.tx.deadline(),
            StorageEffect {
                kind: if last { effects::COMPLETE_BACKFILL } else { effects::STAGE_BACKFILL },
                payload: logged.as_deref().unwrap_or(&payload),
            },
            |commit| tablets.apply_backfill_record(
                &payload, commit.version(), last, super::publication::RunSource::Builder,
            ),
        )?;
        self.check_timeout()?;
        if !last && matches!(self.rows, Run::Unique(_)) {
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
