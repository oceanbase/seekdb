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

use std::collections::btree_map::Entry;
use std::num::NonZeroU64;
use std::ops::Range;
use std::sync::{Arc, MutexGuard};
use std::time::Instant;

use catalog_storage::{SequenceLog, SequencePosition};
use transaction::{Engine, StorageEffect, TabletId, Transaction};
use super::effects::SET_POSITION;

use super::{Error, TabletStore, effects::RESERVE_SEQUENCE, metadata::Key};

const OID_PREFETCH: u64 = 8192;

// Only installed catalog roots have cached IDs. The full tablet ID includes
// the database OID (zero for shared objects). Reopening a store starts empty.
pub(super) type OidRanges = std::collections::BTreeMap<TabletId, Range<u64>>;

/// Table row IDs and SQL sequences use distinct encodings. Only an SQL
/// sequence can move its value backwards or be marked uncalled.
pub(super) enum Counter {
    RowIds(u64),
    Position(SequencePosition),
}

impl Counter {
    pub(super) fn read(snapshot: &crate::kv::Snapshot, tablet: TabletId) -> Result<Self, Error> {
        match snapshot.get(&Key::Sequence.for_tablet(tablet))? {
            None => Ok(Self::RowIds(1)),
            Some(bytes) if bytes.len() == 8 => Ok(Self::RowIds(decode_sequence(&bytes)?)),
            Some(bytes) => Ok(Self::Position(decode_position(&bytes)?)),
        }
    }
}

pub(super) const POSITION_LEN: usize = 26;

pub(super) fn encode_position(position: SequencePosition) -> [u8; POSITION_LEN] {
    let mut bytes = [0; POSITION_LEN];
    bytes[..8].copy_from_slice(&position.revision.get().to_be_bytes());
    bytes[8..16].copy_from_slice(&position.value.to_be_bytes());
    bytes[16] = u8::from(position.called);
    bytes[17] = position.log_cnt;
    bytes[18..].copy_from_slice(&position.page_lsn.to_be_bytes());
    bytes
}

pub(super) fn decode_position(bytes: &[u8]) -> Result<SequencePosition, Error> {
    if bytes.len() != POSITION_LEN || bytes[16] > 1 || (bytes[16] == 0 && bytes[17] != 0) {
        return Err(Error::Corrupt);
    }
    Ok(SequencePosition {
        revision: NonZeroU64::new(u64::from_be_bytes(bytes[..8].try_into().unwrap())).ok_or(Error::Corrupt)?,
        value: i64::from_be_bytes(bytes[8..16].try_into().unwrap()),
        called: bytes[16] != 0,
        log_cnt: bytes[17],
        page_lsn: u64::from_be_bytes(bytes[18..].try_into().unwrap()),
    })
}

fn next_sequence(snapshot: &crate::kv::Snapshot, tablet: TabletId) -> Result<u64, Error> {
    snapshot.get(&Key::Sequence.for_tablet(tablet))?
        .map_or(Ok(1), |bytes| decode_sequence(&bytes))
}

fn decode_sequence(bytes: &[u8]) -> Result<u64, Error> {
    let sequence = u64::from_be_bytes(bytes.try_into().map_err(|_| Error::Corrupt)?);
    NonZeroU64::new(sequence).map(NonZeroU64::get).ok_or(Error::Corrupt)
}

impl TabletStore {
    pub(crate) fn sequence_position(&self, tablet: TabletId) -> Result<Option<SequencePosition>, Error> {
        let snapshot = self.tables.registered_snapshot(tablet)?;
        snapshot.get(&Key::Sequence.for_tablet(tablet))?.map(|bytes| decode_position(&bytes)).transpose()
    }

    fn private_position(
        engine: &Engine, tx: &Transaction, tablet: TabletId,
    ) -> Result<Option<SequencePosition>, Error> {
        engine.pending_tablet_effect(tx, tablet, SET_POSITION).map_err(Error::transaction)?
            .ok_or(Error::UnregisteredTablet(tablet))?
            .map(|bytes| decode_position(&bytes)).transpose()
    }

    pub(crate) fn transaction_position(
        &self, engine: &Engine, tx: &Transaction, tablet: TabletId,
    ) -> Result<Option<SequencePosition>, Error> {
        match self.sequence_position(tablet) {
            Err(Error::UnregisteredTablet(_)) => Self::private_position(engine, tx, tablet),
            result => result,
        }
    }

    pub(crate) fn update_sequence(
        &self, engine: &Arc<Engine>, tx: &Transaction, tablet: TabletId,
        mut next: SequencePosition, log: SequenceLog, deadline: Option<Instant>,
    ) -> Result<bool, Error> {
        let _reservation = self.lock_sequence(tablet)?;
        let (current, private) = match self.sequence_position(tablet) {
            Err(Error::UnregisteredTablet(_)) => (Self::private_position(engine, tx, tablet)?, true),
            result => (result?, false),
        };
        if current.map_or(0, |p| p.revision.get()) != next.revision.get() - 1 {
            return Ok(false);
        }
        // A private root cannot issue independent commits. Stage its exact
        // position with the DDL, and start prelogging after publication.
        let through = if private {
            next.log_cnt = 0;
            next.value
        } else {
            match log {
                SequenceLog::ReserveThrough(value) => value,
                SequenceLog::Covered => {
                    let old = current.ok_or(Error::Corrupt)?;
                    if !old.called || !next.called || old.log_cnt <= next.log_cnt {
                        return Err(Error::Corrupt);
                    }
                    engine.check_reservation_write(tx, tablet).map_err(Error::transaction)?;
                    next.page_lsn = old.page_lsn;
                    self.install_position(tablet, next)?;
                    return Ok(true);
                }
            }
        };

        // Replay without a matching metadata page must skip the entire
        // reservation. The live durable page records only values handed out.
        let redo = SequencePosition { value: through, log_cnt: 0, page_lsn: 0, ..next };
        let mut payload = [0; 8 + POSITION_LEN];
        payload[..8].copy_from_slice(&tablet.0.to_be_bytes());
        payload[8..].copy_from_slice(&encode_position(redo));
        let effect = StorageEffect { kind: SET_POSITION, payload: &payload[..] };
        if private {
            engine.stage_storage_effect(tx, effect).map_err(Error::transaction)?;
        } else {
            self.commit_effect_with(engine, deadline, effect, |commit| {
                next.page_lsn = commit.lsn();
                self.install_position(tablet, next)
            })?;
        }
        Ok(true)
    }

    pub(super) fn apply_position(&self, payload: &[u8], lsn: u64) -> Result<(), Error> {
        let payload: &[u8; 8 + POSITION_LEN] = payload.try_into().map_err(|_| Error::InvalidExport)?;
        let tablet = TabletId(decode_sequence(&payload[..8])?);
        let mut next = decode_position(&payload[8..])?;
        next.page_lsn = lsn;
        self.install_position(tablet, next)
    }

    fn install_position(&self, tablet: TabletId, next: SequencePosition) -> Result<(), Error> {
        self.tables.update_metadata(|write| {
            if self.tables.logical_only(tablet)? || write.get(&Key::Root.for_tablet(tablet))?.is_some() {
                let key = Key::Sequence.for_tablet(tablet);
                let current = write.get(&key)?.map(|bytes| decode_position(&bytes)).transpose()?;
                if current.is_none_or(|p| next.revision > p.revision) {
                    write.put(&key, &encode_position(next))?;
                }
            }
            Ok(())
        })
    }

    // The local image may supply an initial bound on import or fork. New
    // reservations belong to the bootstrap tablet in an independent commit.
    // Always use a fresh committed snapshot, never the allocating SQL view.
    pub fn sequence_upper_bound(&self, engine: &Engine, tablet: TabletId) -> Result<u64, Error> {
        let latest = engine.snapshot(None).map_err(Error::transaction)?;
        self.sequence_upper_bound_at(&latest, tablet)
    }

    pub(crate) fn sequence_upper_bound_at(
        &self, snapshot: &transaction::Snapshot, tablet: TabletId,
    ) -> Result<u64, Error> {
        let base = next_sequence(&self.tables.registered_snapshot(tablet)?, tablet)?;
        self.row_id_bound(snapshot, tablet, base)
    }

    pub(super) fn row_id_bound(
        &self, snapshot: &transaction::Snapshot, tablet: TabletId, base: u64,
    ) -> Result<u64, Error> {
        let live = transaction::MetadataKey::Tablet(tablet).encode();
        let bound = transaction::MetadataKey::RowIdBound(tablet).encode();
        let view = self.pin_read(crate::METADATA_TABLET, snapshot)?;
        let rows = view.get_many(&[&live, &bound])?;
        if rows[0].is_none() {
            return Err(Error::UnregisteredTablet(tablet));
        }
        match &rows[1] {
            Some(row) => Ok(base.max(decode_sequence(&row.value)?)),
            None => Ok(base),
        }
    }

    /// Return consecutive catalog IDs, extending the durable reservation
    /// before handing out any part of a request that crosses its boundary.
    pub(crate) fn reserve_catalog_ids(
        &self,
        engine: &Arc<Engine>,
        tx: &Transaction,
        tablet: TabletId,
        count: NonZeroU64,
        exclusive_end: u64,
    ) -> Result<Option<Range<u64>>, Error> {
        let mut ranges = self.lock_sequence(tablet)?;
        engine.check_reservation_write(tx, tablet).map_err(Error::transaction)?;
        let range = match ranges.entry(tablet) {
            Entry::Occupied(entry) => entry.into_mut(),
            Entry::Vacant(entry) => {
                let next = self.sequence_upper_bound(engine, tablet)?;
                entry.insert(next..next)
            }
        };
        let start = range.start;
        let Some(end) = start.checked_add(count.get()).filter(|&end| end <= exclusive_end) else {
            return Ok(None);
        };
        if end > range.end {
            let through = range.end.saturating_add(OID_PREFETCH).min(exclusive_end).max(end);
            self.commit_sequence_upper_bound(engine, tablet, through, tx.deadline())?;
            range.end = through;
        }
        range.start = end;
        Ok(Some(start..end))
    }

    /// Reserve a range before any row that uses it can enter WAL.
    pub fn reserve_sequence(
        &self,
        engine: &Arc<Engine>,
        tablet: TabletId,
        count: NonZeroU64,
        deadline: impl Into<Option<Instant>>,
    ) -> Result<Range<u64>, Error> {
        self.reserve_bounded_sequence(engine, tablet, count, u64::MAX, deadline.into())?
            .ok_or(Error::InvalidExport)
    }

    pub(crate) fn reserve_bounded_sequence(
        &self,
        engine: &Arc<Engine>,
        tablet: TabletId,
        count: NonZeroU64,
        exclusive_end:u64,
        deadline: Option<Instant>,
    ) -> Result<Option<Range<u64>>, Error> {
        let mut ranges = self.lock_sequence(tablet)?;
        let start = self.sequence_upper_bound(engine, tablet)?;
        let Some(end) = start.checked_add(count.get()).filter(|end|*end<=exclusive_end) else {
            return Ok(None);
        };
        self.commit_sequence_upper_bound(engine, tablet, end, deadline)?;
        // An exact reservation on this root breaks contiguity with a cached tail.
        ranges.remove(&tablet);
        Ok(Some(start..end))
    }

    pub fn advance_sequence(
        &self,
        engine: &Arc<Engine>,
        tablet: TabletId,
        upper_bound: NonZeroU64,
        deadline: Instant,
    ) -> Result<(), Error> {
        let mut ranges = self.lock_sequence(tablet)?;
        if upper_bound.get() > self.sequence_upper_bound(engine, tablet)? {
            self.commit_sequence_upper_bound(engine, tablet, upper_bound.get(), Some(deadline))?;
            ranges.remove(&tablet);
        }
        Ok(())
    }

    pub(super) fn lock_sequence(&self, tablet: TabletId) -> Result<MutexGuard<'_, OidRanges>, Error> {
        // Local catalog roots have identical low bits across databases.
        let shard = (tablet.0 ^ (tablet.0 >> 32)) as usize % self.sequence_reservations.len();
        self.sequence_reservations[shard].lock().map_err(|_| crate::kv::Error::Poisoned.into())
    }

    fn commit_sequence_upper_bound(
        &self, engine: &Arc<Engine>, tablet: TabletId, end: u64, deadline: Option<Instant>,
    ) -> Result<(), Error> {
        let mut payload = [0; 16];
        payload[..8].copy_from_slice(&tablet.0.to_be_bytes());
        payload[8..].copy_from_slice(&end.to_be_bytes());
        self.commit_storage_effect(engine, deadline,
            StorageEffect { kind: RESERVE_SEQUENCE, payload: &payload })
    }
}

const ROW_ID_PREFETCH: u64 = 65_536;
const ROW_ID_END: u64 = i64::MAX as u64 + 1;

impl TabletStore {
    // Read the latest durable bound on each lease, never a caller's transaction
    // snapshot. Reopening after recovery starts with all in-memory leases empty.
    fn hidden_id_bound(&self, engine: &Engine) -> Result<u64, Error> {
        let snapshot = engine.snapshot(None).map_err(Error::transaction)?;
        let key = transaction::MetadataKey::InstanceRowIdBound.encode();
        let view = self.pin_read(crate::METADATA_TABLET, &snapshot)?;
        match view.get_many(&[&key])?.pop().flatten() {
            None => Ok(1),
            Some(row) => {
                let bound = decode_sequence(&row.value)?;
                (2..=ROW_ID_END).contains(&bound).then_some(bound).ok_or(Error::Corrupt)
            }
        }
    }

    fn persist_hidden_id_bound(
        &self, engine: &Arc<Engine>, bound: u64, deadline: Option<Instant>,
    ) -> Result<(), Error> {
        self.commit_storage_effect(engine, deadline, StorageEffect {
            kind: transaction::EffectKind::InstanceRowIdBound, payload: &bound.to_be_bytes(),
        })
    }

    pub(crate) fn advance_hidden_ids(
        &self, engine: &Arc<Engine>, imported_max: u64, deadline: Option<Instant>,
    ) -> Result<(), Error> {
        let floor = imported_max.checked_add(1).filter(|&v| v <= ROW_ID_END)
            .ok_or(Error::RowIdExhausted)?;
        self.hidden_ids.advance(floor, || {
            if floor > self.hidden_id_bound(engine)? {
                self.persist_hidden_id_bound(engine, floor, deadline)?;
            }
            Ok(())
        })
    }

    pub(crate) fn reserve_hidden_ids(
        &self, engine: &Arc<Engine>, count: NonZeroU64, deadline: Option<Instant>,
    ) -> Result<Range<u64>, Error> {
        self.hidden_ids.reserve(count, |minimum| {
            let start = self.hidden_id_bound(engine)?;
            if minimum > ROW_ID_END - start {
                return Err(Error::RowIdExhausted);
            }
            let end = start + minimum.max(ROW_ID_PREFETCH).min(ROW_ID_END - start);
            self.persist_hidden_id_bound(engine, end, deadline)?;
            Ok(start..end)
        })
    }
}
