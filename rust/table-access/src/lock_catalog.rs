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

//! Catalog records used by object-lock maintenance.

use std::collections::{BTreeMap, BTreeSet};

use crate::{
    bridge::ffi, checked, read_transaction, tables::live_table_version, write_transaction,
    CatalogTable, Error, FieldValue, ProjectedRow, Result,
};

pub struct Owner {
    pub kind: i64,
    pub id: i64,
}

/// Read one representative per recorded owner from a single snapshot.
pub fn liveness_owners(detector_kind: i64) -> Result<Vec<Owner>> {
    read_transaction(|reader| {
        let mut owners = BTreeMap::new();
        reader.scan(
            CatalogTable::ObjectLockDetectors,
            &["detect_func_no", "owner_type", "owner_id"],
            |row| {
                if row.integer(0)? == Some(detector_kind) {
                    let kind = row.integer(1)?.ok_or(Error::NullValue)?;
                    let id = row.integer(2)?.ok_or(Error::NullValue)?;
                    owners.entry(id).or_insert(kind);
                }
                Ok(())
            },
        )?;
        Ok(owners.into_iter().map(|(id, kind)| Owner { kind, id }).collect())
    })
}

const DETECTOR_FIELDS: [&str; 11] = [
    "owner_type",
    "owner_id",
    "task_type",
    "obj_type",
    "obj_id",
    "lock_mode",
    "cnt",
    "detect_func_no",
    "detect_func_param",
    "gmt_create",
    "gmt_modified",
];

struct DetectorRecord {
    key: ffi::ObjectLockKey,
    count: i64,
    detector: i64,
    parameter: Option<Vec<u8>>,
    created: Option<i64>,
    modified: Option<i64>,
}

impl DetectorRecord {
    fn read(row: &ProjectedRow<'_>) -> Result<Self> {
        let integer = |index| row.integer(index)?.ok_or(Error::NullValue);
        Ok(Self {
            key: ffi::ObjectLockKey {
                task: integer(2)?,
                kind: integer(3)?,
                id: integer(4)?,
                mode: integer(5)?,
            },
            count: integer(6)?,
            detector: integer(7)?,
            parameter: row.bytes(8)?.map(<[u8]>::to_vec),
            created: row.timestamp_micros(9)?,
            modified: row.timestamp_micros(10)?,
        })
    }

    fn fields(&self, owner: &Owner) -> [(&'static str, FieldValue<'_>); DETECTOR_FIELDS.len()] {
        use FieldValue::{Bytes, Integer, Null, TimestampMicros};
        let values = [
            Integer(owner.kind),
            Integer(owner.id),
            Integer(self.key.task),
            Integer(self.key.kind),
            Integer(self.key.id),
            Integer(self.key.mode),
            Integer(self.count),
            Integer(self.detector),
            self.parameter.as_deref().map_or(Null, Bytes),
            self.created.map_or(Null, TimestampMicros),
            self.modified.map_or(Null, TimestampMicros),
        ];
        std::array::from_fn(|index| (DETECTOR_FIELDS[index], values[index]))
    }
}

/// The caller has checked that the persisted owner has no live session.
/// Lock each detector row by deleting it before unlocking the corresponding
/// object. Both changes roll back together if any unlock fails.
pub fn release_owner(owner: Owner) -> Result<()> {
    let table = CatalogTable::ObjectLockDetectors;
    write_transaction(|statement| {
        let reader = statement.reader();
        let mut records = Vec::new();
        reader.scan(table, &DETECTOR_FIELDS, |row| {
            if row.integer(0)? == Some(owner.kind) && row.integer(1)? == Some(owner.id) {
                records.push(DetectorRecord::read(&row)?);
            }
            Ok(())
        })?;
        if records.is_empty() {
            return Ok(());
        }
        let version = live_table_version(&reader, table)?;
        let physical_owner = ffi::ObjectLockOwner {
            kind: owner.kind,
            id: owner.id,
        };
        for record in records {
            statement.delete_tuple(table, version, record.fields(&owner))?;
            checked(
                statement
                    .engine
                    .as_mut()
                    .unlock_catalog_object(&physical_owner, &record.key),
            )?;
        }
        Ok(())
    })
}

const BATCH_SIZE: usize = 10;
const ALLOCATION_FIELDS: [&str; 6] = [
    "name",
    "lockid",
    "lockhandle",
    "expiration",
    "gmt_create",
    "gmt_modified",
];

struct Allocation {
    name: Vec<u8>,
    id: i64,
    handle: Option<Vec<u8>>,
    expires: i64,
    created: Option<i64>,
    modified: Option<i64>,
}

impl Allocation {
    fn read(row: &ProjectedRow<'_>, id: i64, expires: i64) -> Result<Self> {
        Ok(Self {
            name: row.bytes(0)?.ok_or(Error::NullValue)?.to_vec(),
            id,
            handle: row.bytes(2)?.map(<[u8]>::to_vec),
            expires,
            created: row.timestamp_micros(4)?,
            modified: row.timestamp_micros(5)?,
        })
    }

    fn fields(&self) -> [(&'static str, FieldValue<'_>); ALLOCATION_FIELDS.len()] {
        use FieldValue::{Bytes, Integer, Null, TimestampMicros};
        [
            ("name", Bytes(&self.name)),
            ("lockid", Integer(self.id)),
            ("lockhandle", self.handle.as_deref().map_or(Null, Bytes)),
            ("expiration", TimestampMicros(self.expires)),
            ("gmt_create", self.created.map_or(Null, TimestampMicros)),
            ("gmt_modified", self.modified.map_or(Null, TimestampMicros)),
        ]
    }
}

/// Expiration uses the lock records and allocation rows visible to the same
/// statement. Engine conflicts fail the batch so the next pass can rescan.
pub fn expire_allocations(now_micros: i64, protected_kinds: [i64; 2]) -> Result<()> {
    let table = CatalogTable::AllocatedObjectLocks;
    write_transaction(|statement| {
        let reader = statement.reader();
        let mut protected = BTreeSet::new();
        reader.scan(CatalogTable::ObjectLockDetectors, &["obj_type", "obj_id"], |row| {
            if row.integer(0)?.is_some_and(|kind| protected_kinds.contains(&kind)) {
                protected.insert(row.integer(1)?.ok_or(Error::NullValue)?);
            }
            Ok(())
        })?;

        let mut expired = Vec::with_capacity(BATCH_SIZE);
        reader.scan(table, &ALLOCATION_FIELDS, |row| {
            if expired.len() == BATCH_SIZE {
                return Ok(());
            }
            if let (Some(id), Some(expires)) = (row.integer(1)?, row.timestamp_micros(3)?) {
                if expires <= now_micros && !protected.contains(&id) {
                    expired.push(Allocation::read(&row, id, expires)?);
                }
            }
            Ok(())
        })?;
        if !expired.is_empty() {
            let version = live_table_version(&reader, table)?;
            for allocation in expired {
                statement.delete_tuple(table, version, allocation.fields())?;
            }
        }
        Ok(())
    })
}
