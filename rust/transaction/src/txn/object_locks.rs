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

use std::{collections::BTreeSet, num::NonZeroU64, time::SystemTime};

use crate::{log::EffectKind, Error, Result, StorageEffect, TxId};

#[repr(u8)]
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum ObjectLockKind {
    Table = 1,
    Tablet = 2,
    OnlineDdlTable = 3,
    OnlineDdlTablet = 4,
    VectorRefresh = 5,
    Named = 6,
    Dbms = 7,
    Namespace = 8,
    Type = 9,
    Procedure = 10,
    OperatorClass = 11,
    OperatorFamily = 12,
    Publication = 13,
    SchemaMember = 14,
    Role = 15,
}

impl ObjectLockKind {
    pub(crate) fn decode(value: u8) -> Option<Self> {
        match value {
            1 => Some(Self::Table),
            2 => Some(Self::Tablet),
            3 => Some(Self::OnlineDdlTable),
            4 => Some(Self::OnlineDdlTablet),
            5 => Some(Self::VectorRefresh),
            6 => Some(Self::Named),
            7 => Some(Self::Dbms),
            8 => Some(Self::Namespace),
            9 => Some(Self::Type),
            10 => Some(Self::Procedure),
            11 => Some(Self::OperatorClass),
            12 => Some(Self::OperatorFamily),
            13 => Some(Self::Publication),
            14 => Some(Self::SchemaMember),
            15 => Some(Self::Role),
            _ => None,
        }
    }
}

#[repr(u8)]
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum ObjectLockMode {
    RowShare = 1,
    RowExclusive = 2,
    Share = 3,
    ShareRowExclusive = 4,
    Exclusive = 5,
    AccessShare = 6,
    ShareUpdateExclusive = 7,
    AccessExclusive = 8,
}

impl ObjectLockMode {
    pub(crate) fn decode(value: u8) -> Option<Self> {
        match value {
            1 => Some(Self::RowShare),
            2 => Some(Self::RowExclusive),
            3 => Some(Self::Share),
            4 => Some(Self::ShareRowExclusive),
            5 => Some(Self::Exclusive),
            6 => Some(Self::AccessShare),
            7 => Some(Self::ShareUpdateExclusive),
            8 => Some(Self::AccessExclusive),
            _ => None,
        }
    }

    pub(super) fn compatible(self, other: Self) -> bool {
        use ObjectLockMode::*;
        match self {
            AccessShare => other != AccessExclusive,
            RowShare => !matches!(other, Exclusive | AccessExclusive),
            RowExclusive => matches!(
                other,
                AccessShare | RowShare | RowExclusive | ShareUpdateExclusive
            ),
            ShareUpdateExclusive => matches!(other, AccessShare | RowShare | RowExclusive),
            Share => matches!(other, AccessShare | RowShare | Share),
            ShareRowExclusive => matches!(other, AccessShare | RowShare),
            Exclusive => other == AccessShare,
            AccessExclusive => false,
        }
    }

    pub(super) fn covers(self, requested: Self) -> bool {
        use ObjectLockMode::*;
        self == requested
            || self == AccessExclusive
            || match requested {
                AccessShare => true,
                RowShare => self != AccessShare,
                RowExclusive if self == ShareUpdateExclusive => true,
                Share | RowExclusive | ShareUpdateExclusive => {
                    matches!(self, ShareRowExclusive | Exclusive)
                }
                ShareRowExclusive => self == Exclusive,
                Exclusive | AccessExclusive => false,
            }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct LockObject {
    pub kind: ObjectLockKind,
    pub id: NonZeroU64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct ObjectLockOwner {
    pub category: u8,
    pub id: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum ObjectLockAction {
    Acquire,
    Release,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct ObjectLock {
    pub object: LockObject,
    pub owner: ObjectLockOwner,
    pub mode: ObjectLockMode,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct HeldObjectLock {
    pub lock: ObjectLock,
    pub transaction: TxId,
    pub version: u64,
    pub timestamp_us: u64,
}

pub(crate) const OBJECT_LOCK_SIZE: usize = 19;

impl ObjectLock {
    pub(crate) fn encode(self, bytes: &mut Vec<u8>) {
        bytes.push(self.object.kind as u8);
        bytes.extend_from_slice(&self.object.id.get().to_le_bytes());
        bytes.push(self.owner.category);
        bytes.extend_from_slice(&self.owner.id.to_le_bytes());
        bytes.push(self.mode as u8);
    }

    pub(crate) fn decode(bytes: &[u8; OBJECT_LOCK_SIZE]) -> Option<Self> {
        Some(Self {
            object: LockObject {
                kind: ObjectLockKind::decode(bytes[0])?,
                id: NonZeroU64::new(u64::from_le_bytes(bytes[1..9].try_into().unwrap()))?,
            },
            owner: ObjectLockOwner {
                category: (bytes[9] != u8::MAX).then_some(bytes[9])?,
                id: u64::from_le_bytes(bytes[10..18].try_into().unwrap()),
            },
            mode: ObjectLockMode::decode(bytes[18])?,
        })
    }

    pub(super) fn conflicts(self, other: Self) -> bool {
        self.object == other.object
            && self.owner != other.owner
            && !self.mode.compatible(other.mode)
    }
}

pub(crate) struct ObjectLockUpdate<'a> {
    pub action: ObjectLockAction,
    pub timestamp_us: u64,
    locks: &'a [[u8; OBJECT_LOCK_SIZE]],
}

impl<'a> ObjectLockUpdate<'a> {
    const HEADER_SIZE: usize = 9;

    pub(crate) fn encode(
        locks: &[ObjectLock],
        action: ObjectLockAction,
    ) -> Result<StorageEffect<Vec<u8>>> {
        if locks.is_empty() || locks.len() > wal::MAX_LOG_BODY_SIZE / OBJECT_LOCK_SIZE {
            return Err(Error::InvalidBatch);
        }
        let mut payload = Vec::with_capacity(Self::HEADER_SIZE + locks.len() * OBJECT_LOCK_SIZE);
        payload.push(match action {
            ObjectLockAction::Acquire => 0,
            ObjectLockAction::Release => 1,
        });
        let timestamp = SystemTime::now()
            .duration_since(SystemTime::UNIX_EPOCH)
            .ok()
            .and_then(|time| u64::try_from(time.as_micros()).ok())
            .unwrap_or_default();
        payload.extend_from_slice(&timestamp.to_le_bytes());
        for lock in locks.iter().copied().collect::<BTreeSet<_>>() {
            lock.encode(&mut payload);
        }
        Ok(StorageEffect {
            kind: EffectKind::ObjectLocks,
            payload,
        })
    }

    pub(crate) fn decode(payload: &'a [u8]) -> Option<Self> {
        let (header, locks) = payload.split_at_checked(Self::HEADER_SIZE)?;
        let (locks, trailing) = locks.as_chunks();
        if locks.is_empty() || !trailing.is_empty() {
            return None;
        }
        let action = match header[0] {
            0 => ObjectLockAction::Acquire,
            1 => ObjectLockAction::Release,
            _ => return None,
        };
        Some(Self {
            action,
            timestamp_us: u64::from_le_bytes(header[1..].try_into().unwrap()),
            locks,
        })
    }

    pub(crate) fn is_canonical(&self) -> bool {
        let mut previous = None;
        for bytes in self.locks {
            let Some(lock) = ObjectLock::decode(bytes) else {
                return false;
            };
            if previous.is_some_and(|previous| previous >= lock) {
                return false;
            }
            previous = Some(lock);
        }
        true
    }

    pub(crate) fn locks(&self) -> impl Iterator<Item = ObjectLock> + '_ {
        self.locks
            .iter()
            .map(|bytes| ObjectLock::decode(bytes).unwrap())
    }

    pub(super) fn locks_for(&self, object: LockObject) -> impl Iterator<Item = ObjectLock> + '_ {
        let start = self
            .locks
            .partition_point(|bytes| ObjectLock::decode(bytes).unwrap().object < object);
        self.locks[start..]
            .iter()
            .map(|bytes| ObjectLock::decode(bytes).unwrap())
            .take_while(move |lock| lock.object == object)
    }
}

#[test]
fn role_lock_round_trip_and_conflict_scope() {
    use ObjectLockMode::{AccessExclusive, AccessShare};
    let lock = |kind, oid, owner, mode| ObjectLock {
        object: LockObject { kind, id: NonZeroU64::new(oid).unwrap() },
        owner: ObjectLockOwner { category: 0, id: owner },
        mode,
    };
    let pin = lock(ObjectLockKind::Role, 16384, 1, AccessShare);
    let drop_role = lock(ObjectLockKind::Role, 16384, 2, AccessExclusive);
    for request in [pin, drop_role] {
        let mut bytes = Vec::new();
        request.encode(&mut bytes);
        assert_eq!(ObjectLock::decode(&bytes.try_into().unwrap()), Some(request));
    }
    assert!(pin.conflicts(drop_role) && drop_role.conflicts(pin));
    assert!(!pin.conflicts(lock(ObjectLockKind::Role, 16384, 2, AccessShare)));
    assert!(!pin.conflicts(lock(ObjectLockKind::Role, 16385, 2, AccessExclusive)));
    assert!(!pin.conflicts(lock(ObjectLockKind::Table, 16384, 2, AccessExclusive)));
}

#[cfg(test)]
#[test]
fn relation_conflicts_and_upgrades() {
    use ObjectLockMode::*;
    let modes = [
        AccessShare,
        RowShare,
        RowExclusive,
        ShareUpdateExclusive,
        Share,
        ShareRowExclusive,
        Exclusive,
        AccessExclusive,
    ];
    let conflicts: [u8; 8] = [128, 192, 240, 248, 236, 252, 254, 255];
    for (i, held) in modes.into_iter().enumerate() {
        for (j, request) in modes.into_iter().enumerate() {
            assert_eq!(held.compatible(request), conflicts[i] & (1 << j) == 0);
            assert_eq!(
                held.covers(request),
                conflicts[i] & conflicts[j] == conflicts[j]
            );
        }
    }
}
