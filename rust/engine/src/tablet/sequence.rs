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
use std::ops::Range;
use std::sync::{Arc, MutexGuard};
use std::time::Instant;

use transaction::{Engine, StorageEffect, TabletId, Transaction};

use super::{Error, TabletStore, effects::RESERVE_SEQUENCE, metadata::Key};


fn sequence_payload(tablet: TabletId, end: u64) -> [u8; 16] {
    let mut payload = [0; 16];
    payload[..8].copy_from_slice(&tablet.0.to_be_bytes());
    payload[8..].copy_from_slice(&end.to_be_bytes());
    payload
}

impl crate::StorageEngine {
    pub fn reserve_row_ids(
        &self,
        tx: &Transaction,
        tablet: TabletId,
        count: NonZeroU64,
        deadline: Option<Instant>,
    ) -> Result<Range<u64>, Error> {
        let error = match self.tablets.reserve_sequence(&self.engine, tablet, count, deadline) {
            Err(error @ Error::UnregisteredTablet(_)) => error,
            result => return result,
        };
        // A pending root has no durable sequence. Publish its watermark after
        // the root in the same commit, including during WAL replay.
        self.engine
            .stage_pending_tablet_effect(tx, tablet, RESERVE_SEQUENCE, |payloads| {
                let id = tablet.0.to_be_bytes();
                let mut start = 1;
                for payload in payloads.filter(|bytes| bytes.starts_with(&id)) {
                    let end = payload[8..].try_into().map_err(|_| transaction::Error::InvalidBatch)?;
                    start = start.max(u64::from_be_bytes(end));
                }
                let end = start.checked_add(count.get()).ok_or(transaction::Error::InvalidBatch)?;
                Ok((sequence_payload(tablet, end), start..end))
            })
            .map_err(Error::Transaction)?
            .ok_or(error)
    }
}

pub(crate) fn next_sequence(snapshot: &crate::kv::Snapshot, tablet: TabletId) -> Result<u64, Error> {
    snapshot.get(&Key::Sequence.for_tablet(tablet))?
        .map_or(Ok(1), |bytes| decode_sequence(&bytes))
}

fn decode_sequence(bytes: &[u8]) -> Result<u64, Error> {
    let sequence = u64::from_be_bytes(bytes.try_into().map_err(|_| Error::Corrupt)?);
    NonZeroU64::new(sequence).map(NonZeroU64::get).ok_or(Error::Corrupt)
}

impl TabletStore {
    pub fn sequence_upper_bound(&self, tablet: TabletId) -> Result<u64, Error> {
        let snapshot = self.store.snapshot()?;
        if snapshot.get(&Key::Root.for_tablet(tablet))?.is_none() {
            return Err(Error::UnregisteredTablet(tablet));
        }
        next_sequence(&snapshot, tablet)
    }

    /// Reserve a range before any row that uses it can enter WAL.
    pub fn reserve_sequence(
        &self,
        engine: &Arc<Engine>,
        tablet: TabletId,
        count: NonZeroU64,
        deadline: impl Into<Option<Instant>>,
    ) -> Result<Range<u64>, Error> {
        let _reservation = self.lock_sequence(tablet)?;
        let start = self.sequence_upper_bound(tablet)?;
        let end = start.checked_add(count.get()).ok_or(Error::InvalidExport)?;
        self.commit_sequence_upper_bound(engine, tablet, end, deadline.into())?;
        Ok(start..end)
    }

    pub fn advance_sequence(
        &self,
        engine: &Arc<Engine>,
        tablet: TabletId,
        upper_bound: NonZeroU64,
        deadline: Instant,
    ) -> Result<(), Error> {
        let _reservation = self.lock_sequence(tablet)?;
        if upper_bound.get() > self.sequence_upper_bound(tablet)? {
            self.commit_sequence_upper_bound(engine, tablet, upper_bound.get(), Some(deadline))?;
        }
        Ok(())
    }

    fn lock_sequence(&self, tablet: TabletId) -> Result<MutexGuard<'_, ()>, Error> {
        let shard = tablet.0 as usize % self.sequence_reservations.len();
        self.sequence_reservations[shard].lock().map_err(|_| crate::kv::Error::Poisoned.into())
    }

    fn commit_sequence_upper_bound(
        &self, engine: &Arc<Engine>, tablet: TabletId, end: u64, deadline: Option<Instant>,
    ) -> Result<(), Error> {
        let payload = sequence_payload(tablet, end);
        self.commit_storage_effect(engine, deadline,
            StorageEffect { kind: RESERVE_SEQUENCE, payload: &payload })
    }

    pub(super) fn apply_sequence_reservation(&self, payload: &[u8]) -> Result<(), Error> {
        let payload: &[u8; 16] = payload.try_into().map_err(|_| Error::InvalidExport)?;
        let tablet = TabletId(u64::from_be_bytes(payload[..8].try_into().unwrap()));
        let reserved = decode_sequence(&payload[8..])?;
        if tablet.0 == 0 || reserved == 1 {
            return Err(Error::InvalidExport);
        }

        self.tables.update_metadata(|write| {
            if write.get(&Key::Root.for_tablet(tablet))?.is_some() {
                let key = Key::Sequence.for_tablet(tablet);
                let current = write.get(&key)?.map_or(Ok(1), |bytes| decode_sequence(&bytes))?;
                if reserved > current {
                    write.put(&key, &reserved.to_be_bytes())?;
                }
            }
            Ok(())
        })
    }
}
