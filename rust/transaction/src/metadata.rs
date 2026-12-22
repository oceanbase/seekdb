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

//! Transaction metadata is a reserved key range on the bootstrap tablet.
//! Project the surviving workspace at commit, after rollback and branch undo.
//! Only the ordinary row versions are durable. Checkpoint topology and the
//! install callbacks are indexes and local actions derived from those rows.

use crate::{
    log::{EffectBatch, EffectKind, ExternalEffectId},
    Error, Mutation, Result, RowData, StorageEffect, TabletId,
};
use storage_row::METADATA_TABLET;

const PREFIX: &[u8] = b"\x04tx";
const TABLET: u8 = 1;
const SCHEMA: u8 = 2;
const CATALOG: u8 = 3;
const SNAPSHOT: u8 = 4;
const RESERVATION: u8 = 5;
const LOCK: u8 = 6;
const BOUND: u8 = 7;
// 8..=127 are reserved for external installers.
const INSTANCE_BOUND: u8 = 128;

#[derive(Clone, Copy, Debug)]
pub enum MetadataKey {
    Tablet(TabletId),
    RowIdBound(TabletId),
    InstanceRowIdBound,
    WriteSchema(TabletId),
    CatalogVersion,
    Snapshot(u64),
    Reservation(u64),
    ObjectLock(crate::ObjectLock),
    External(ExternalEffectId, u64),
}

impl MetadataKey {
    pub fn encode(self) -> Vec<u8> {
        let mut key = Vec::with_capacity(PREFIX.len() + 9);
        key.extend_from_slice(PREFIX);
        let (kind, id) = match self {
            Self::Tablet(id) => (TABLET, id.0),
            Self::RowIdBound(id) => (BOUND, id.0),
            Self::InstanceRowIdBound => (INSTANCE_BOUND, 0),
            Self::WriteSchema(id) => (SCHEMA, id.0),
            Self::CatalogVersion => (CATALOG, 0),
            Self::Snapshot(id) => (SNAPSHOT, id),
            Self::Reservation(id) => (RESERVATION, id),
            Self::ObjectLock(lock) => {
                key.push(LOCK);
                lock.encode(&mut key);
                return key;
            }
            Self::External(tag, id) => (tag.get(), id),
        };
        key.push(kind);
        key.extend_from_slice(&id.to_be_bytes());
        key
    }
}

pub(crate) fn reserved(tablet: TabletId, key: &[u8]) -> bool {
    tablet == METADATA_TABLET && key.starts_with(PREFIX)
}

pub(crate) struct MetadataRow {
    key: Vec<u8>,
    value: Option<Vec<u8>>,
}

impl MetadataRow {
    pub fn mutation(&self) -> Mutation<'_> {
        match &self.value {
            Some(value) => Mutation::put(&self.key, value),
            None => Mutation::delete_storage_key(&self.key),
        }
    }
}

// External installers namespace their state by operation and leading
// big-endian object id. The full value stays opaque to the transaction layer.
fn external_id(bytes: &[u8]) -> u64 {
    bytes
        .first_chunk()
        .copied()
        .map(u64::from_be_bytes)
        .unwrap_or(0)
}

pub(crate) fn project(batch: &EffectBatch) -> Vec<MetadataRow> {
    use MetadataKey::*;
    let mut rows = Vec::with_capacity(batch.len());
    let mut write = |key: MetadataKey, value: Option<&[u8]>| {
        rows.push(MetadataRow {
            key: key.encode(),
            value: value.map(<[u8]>::to_vec),
        });
    };
    for effect in batch.iter() {
        let bytes = effect.payload.as_ref();
        match effect.kind {
            EffectKind::CreateTablets => {
                for id in effect.created_tablets().unwrap() {
                    write(Tablet(id), Some(&[1]));
                }
            }
            EffectKind::DropTablets => {
                for id in effect.removed_tablets().unwrap() {
                    write(Tablet(id), None);
                    write(WriteSchema(id), None);
                    write(RowIdBound(id), None);
                }
            }
            EffectKind::WriteSchema => {
                for id in effect.reserved_tablets().unwrap() {
                    write(WriteSchema(id), Some(&bytes[..8]));
                }
            }
            EffectKind::InstanceRowIdBound => write(InstanceRowIdBound, Some(bytes)),
            EffectKind::RowIdBound => {
                let id = TabletId(u64::from_be_bytes(bytes[..8].try_into().unwrap()));
                write(RowIdBound(id), Some(&bytes[8..]));
            }
            EffectKind::DdlSignal => write(CatalogVersion, Some(bytes)),
            EffectKind::SnapshotRetention => {
                let id = u64::from_le_bytes(bytes[..8].try_into().unwrap());
                write(Snapshot(id), (bytes[8..] != [1]).then_some(&bytes[8..]));
            }
            EffectKind::WriteReservation => {
                let (owner, hold) = effect.write_reservation().unwrap();
                write(Reservation(owner.0.get()), hold.then_some(&bytes[8..]));
            }
            EffectKind::ObjectLocks => {
                let update = effect.object_lock_update().unwrap();
                for lock in update.locks() {
                    write(ObjectLock(lock), (bytes[0] == 0).then_some(&bytes[1..9]));
                }
            }
            EffectKind::External(tag) => write(External(tag, external_id(bytes)), Some(bytes)),
        }
    }
    rows
}

pub(crate) type Install = StorageEffect<Vec<u8>>;

/// Called only for the final metadata redo, including when a newer physical
/// publication already covers these row images but the decision needs replay.
pub(crate) fn decode(row: &Mutation<'_>) -> Result<Option<Install>> {
    let (&kind, key) = row
        .key()
        .strip_prefix(PREFIX)
        .and_then(|k| k.split_first())
        .ok_or(Error::InvalidLog)?;
    if row.dml().is_some() {
        return Err(Error::InvalidLog);
    }
    let value = match row.data() {
        RowData::Value(value) => Some(value),
        RowData::Delete(Some(key)) if key == row.key() => None,
        _ => return Err(Error::InvalidLog),
    };
    let id = if kind == LOCK {
        if key.len() != crate::txn::OBJECT_LOCK_SIZE {
            return Err(Error::InvalidLog);
        }
        0
    } else {
        u64::from_be_bytes(key.try_into().map_err(|_| Error::InvalidLog)?)
    };
    let le = id.to_le_bytes();
    let (kind, payload) = match (kind, value) {
        (TABLET, Some([1])) => (EffectKind::CreateTablets, le.to_vec()),
        (TABLET, None) => (EffectKind::DropTablets, le.to_vec()),
        (SCHEMA, Some(bytes)) if bytes.len() == 8 => {
            (EffectKind::WriteSchema, [bytes, &le].concat())
        }
        // DROP clears the write fence and allocation bound together.
        (SCHEMA | BOUND, None) if id != 0 => return Ok(None),
        (INSTANCE_BOUND, Some(bytes)) if id == 0 => (EffectKind::InstanceRowIdBound, bytes.to_vec()),
        (BOUND, Some(bytes)) => (EffectKind::RowIdBound, [key, bytes].concat()),
        (CATALOG, Some(bytes)) if id == 0 => (EffectKind::DdlSignal, bytes.to_vec()),
        (SNAPSHOT, bytes) => (
            EffectKind::SnapshotRetention,
            [le.as_slice(), bytes.unwrap_or(&[1])].concat(),
        ),
        (RESERVATION, bytes) => (
            EffectKind::WriteReservation,
            [le.as_slice(), bytes.unwrap_or_default()].concat(),
        ),
        (LOCK, bytes) => {
            let mut payload = vec![u8::from(bytes.is_none())];
            payload.extend_from_slice(bytes.unwrap_or(&[0; 8]));
            payload.extend_from_slice(key);
            (EffectKind::ObjectLocks, payload)
        }
        (tag, Some(bytes)) if external_id(bytes) == id => (
            EffectKind::External(ExternalEffectId::new(tag).ok_or(Error::InvalidLog)?),
            bytes.to_vec(),
        ),
        _ => return Err(Error::InvalidLog),
    };
    if !kind.accepts(&payload) {
        return Err(Error::InvalidLog);
    }
    Ok(Some(StorageEffect { kind, payload }))
}

pub(crate) fn catalog_version(row: &Mutation<'_>) -> Result<Option<std::num::NonZeroU64>> {
    if !row
        .key()
        .strip_prefix(PREFIX)
        .is_some_and(|key| key.first() == Some(&CATALOG))
    {
        return Ok(None);
    }
    decode(row)?
        .and_then(|effect| effect.schema_version())
        .map(Some)
        .ok_or(Error::InvalidLog)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn instance_bound_is_separate_from_tablet_bounds_and_never_wraps() {
        let key = MetadataKey::InstanceRowIdBound.encode();
        assert_ne!(key, MetadataKey::RowIdBound(METADATA_TABLET).encode());
        assert_ne!(key, MetadataKey::RowIdBound(TabletId(0)).encode());
        let max = i64::MAX as u64 + 1;
        for n in [2, max] {
            let bytes = n.to_be_bytes();
            let effect = decode(&Mutation::put(&key, &bytes)).unwrap().unwrap();
            assert_eq!(effect.kind, EffectKind::InstanceRowIdBound);
            assert_eq!(effect.payload, bytes);
        }
        for n in [0, 1, max + 1] {
            assert!(decode(&Mutation::put(&key, &n.to_be_bytes())).is_err());
        }
        assert!(decode(&Mutation::delete_storage_key(&key)).is_err());
    }
}
