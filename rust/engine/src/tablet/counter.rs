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

use super::{effects::RESERVE_TABLET_IDS, metadata::Key, Error, TabletStore};
use transaction::{Engine, StorageEffect, TabletId};

pub(super) fn initial_bound(
    snapshot: &crate::kv::Snapshot,
    tablet: TabletId,
) -> Result<u64, Error> {
    snapshot
        .get(&Key::InitialBound.for_tablet(tablet))?
        .map_or(Ok(1), |bytes| decode_bound(&bytes))
}

fn decode_bound(bytes: &[u8]) -> Result<u64, Error> {
    let sequence = u64::from_be_bytes(bytes.try_into().map_err(|_| Error::Corrupt)?);
    NonZeroU64::new(sequence)
        .map(NonZeroU64::get)
        .ok_or(Error::Corrupt)
}

impl TabletStore {
    // The local image may supply an initial bound on import or fork. New
    // reservations belong to the bootstrap tablet in an independent commit.
    // Always use a fresh committed snapshot, never the allocating SQL view.
    pub fn tablet_id_bound(&self, engine: &Engine, tablet: TabletId) -> Result<u64, Error> {
        let latest = engine.snapshot(None).map_err(Error::transaction)?;
        self.tablet_id_bound_at(&latest, tablet)
    }

    pub(crate) fn tablet_id_bound_at(
        &self,
        snapshot: &transaction::Snapshot,
        tablet: TabletId,
    ) -> Result<u64, Error> {
        let base = initial_bound(&self.tables.registered_snapshot(tablet)?, tablet)?;
        self.row_id_bound(snapshot, tablet, base)
    }

    pub(super) fn row_id_bound(
        &self,
        snapshot: &transaction::Snapshot,
        tablet: TabletId,
        base: u64,
    ) -> Result<u64, Error> {
        let live = transaction::MetadataKey::Tablet(tablet).encode();
        let bound = transaction::MetadataKey::RowIdBound(tablet).encode();
        let view = self.pin_read(crate::METADATA_TABLET, snapshot)?;
        let rows = view.get_many(&[&live, &bound])?;
        if rows[0].is_none() {
            return Err(Error::UnregisteredTablet(tablet));
        }
        match &rows[1] {
            Some(row) => Ok(base.max(decode_bound(&row.value)?)),
            None => Ok(base),
        }
    }

    /// Reserve a range before any row that uses it can enter WAL.
    pub fn reserve_tablet_ids(
        &self,
        engine: &Arc<Engine>,
        tablet: TabletId,
        count: NonZeroU64,
        deadline: Option<Instant>,
    ) -> Result<Range<u64>, Error> {
        let _guard = self.lock_counter(tablet)?;
        let start = self.tablet_id_bound(engine, tablet)?;
        let end = start.checked_add(count.get()).ok_or(Error::InvalidExport)?;
        self.commit_tablet_id_bound(engine, tablet, end, deadline)?;
        Ok(start..end)
    }

    fn lock_counter(&self, tablet: TabletId) -> Result<MutexGuard<'_, ()>, Error> {
        // Local catalog roots have identical low bits across databases.
        let shard = (tablet.0 ^ (tablet.0 >> 32)) as usize % self.id_reservations.len();
        self.id_reservations[shard]
            .lock()
            .map_err(|_| crate::kv::Error::Poisoned.into())
    }

    fn commit_tablet_id_bound(
        &self,
        engine: &Arc<Engine>,
        tablet: TabletId,
        end: u64,
        deadline: Option<Instant>,
    ) -> Result<(), Error> {
        let mut payload = [0; 16];
        payload[..8].copy_from_slice(&tablet.0.to_be_bytes());
        payload[8..].copy_from_slice(&end.to_be_bytes());
        self.commit_storage_effect(
            engine,
            deadline,
            StorageEffect {
                kind: RESERVE_TABLET_IDS,
                payload: &payload,
            },
        )
    }
}
