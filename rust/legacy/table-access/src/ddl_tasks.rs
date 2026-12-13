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

//! Persisted tasks consumed by the DDL recovery scheduler.

use crate::{
    read_transaction, write_transaction, CatalogTable, Error, PrimaryKey, ProjectedRow, Result,
};

const TABLE: CatalogTable = CatalogTable::DdlTaskStatus;
const FIELDS: &[&str] = &[
    "gmt_create",
    "task_id",
    "parent_task_id",
    "object_id",
    "schema_version",
    "target_object_id",
    "ddl_type",
    "trace_id",
    "status",
    "snapshot_version",
    "task_version",
    "ret_code",
    "execution_id",
    "message",
    "ddl_stmt_str",
];

pub(crate) struct Task {
    pub created: i64,
    pub id: i64,
    pub parent: i64,
    pub object: u64,
    pub schema_version: u64,
    pub target: u64,
    pub kind: i64,
    pub trace: Vec<u8>,
    pub status: i64,
    pub snapshot: u64,
    pub version: i64,
    pub ret_code: i64,
    pub execution: i64,
    pub message: Vec<u8>,
    pub statement: Vec<u8>,
}

fn integer(row: &ProjectedRow<'_>, index: usize) -> Result<i64> {
    row.integer(index)?.ok_or(Error::NullValue)
}

fn decode_payload(encoded: Option<&[u8]>) -> Result<Vec<u8>> {
    let encoded = encoded.ok_or(Error::NullValue)?;
    let hex = |byte| match byte {
        b'0'..=b'9' => Ok(byte - b'0'),
        b'a'..=b'f' => Ok(byte - b'a' + 10),
        b'A'..=b'F' => Ok(byte - b'A' + 10),
        // SELECT UNHEX returns NULL for malformed hex, which recovery rejects.
        _ => Err(Error::NullValue),
    };
    let mut decoded = Vec::new();
    decoded
        .try_reserve_exact(encoded.len().div_ceil(2))
        .map_err(|_| Error::OutOfMemory)?;
    let (rest, pairs) = encoded.as_rchunks::<2>();
    if let [first] = rest {
        decoded.push(hex(*first)?);
    }
    for &[high, low] in pairs {
        decoded.push((hex(high)? << 4) | hex(low)?);
    }
    Ok(decoded)
}

/// Scan the persisted records in one committed snapshot.
pub(crate) fn visit(mut consume: impl FnMut(Task) -> Result<()>) -> Result<()> {
    read_transaction(|statement| {
        statement.scan(TABLE, FIELDS, |row| {
            let trace_bytes = row.bytes(7)?.ok_or(Error::NullValue)?;
            let mut trace = Vec::new();
            trace
                .try_reserve_exact(trace_bytes.len())
                .map_err(|_| Error::OutOfMemory)?;
            trace.extend_from_slice(trace_bytes);
            consume(Task {
                created: row.timestamp_micros(0)?.ok_or(Error::NullValue)?,
                id: integer(&row, 1)?,
                parent: integer(&row, 2)?,
                object: integer(&row, 3)? as u64,
                schema_version: integer(&row, 4)? as u64,
                target: integer(&row, 5)? as u64,
                kind: integer(&row, 6)?,
                trace,
                status: integer(&row, 8)?,
                snapshot: row.unsigned(9)?.ok_or(Error::NullValue)?,
                version: integer(&row, 10)?,
                ret_code: integer(&row, 11)?,
                execution: integer(&row, 12)?,
                message: decode_payload(row.bytes(13)?)?,
                statement: decode_payload(row.bytes(14)?)?,
            })
        })
    })
}

pub(crate) fn recover(
    mut validate: impl FnMut(&Task) -> Result<()>,
    write_enabled: impl Fn() -> bool,
    mut published_version: impl FnMut() -> Result<u64>,
    mut schedule: impl FnMut(&Task) -> Result<()>,
) -> Result<()> {
    if !write_enabled() {
        return Ok(());
    }
    let mut tasks = Vec::new();
    // Finish the snapshot and validate every row before any task is dispatched.
    // A malformed later row must prevent partial recovery of the batch.
    visit(|task| {
        validate(&task)?;
        tasks.try_reserve(1).map_err(|_| Error::OutOfMemory)?;
        tasks.push(task);
        Ok(())
    })?;
    if write_enabled() {
        for task in &tasks {
            let result = published_version().and_then(|version| {
                if task.schema_version > version {
                    return Ok(());
                }
                with_recovery_lock(task.id, || schedule(task))
            });
            if let Err(error) = result {
                eprintln!("seekdb: recover persisted DDL task {}: {}", task.id, error.code());
            }
        }
    }
    Ok(())
}

/// A recovered task must still exist and be locked when handed to the scheduler.
pub(crate) fn with_recovery_lock(id: i64, recover: impl FnOnce() -> Result<()>) -> Result<()> {
    const NOT_INIT: i32 = -4006;
    const ENTRY_NOT_EXIST: i32 = -4018;
    if id <= 0 {
        return Err(Error::Engine(NOT_INIT));
    }
    write_transaction(|statement| {
        let found =
            statement
                .reader()
                .get_key(TABLE, PrimaryKey::Integer(id), &["task_id"], |_| Ok(()))?;
        found.ok_or(Error::Engine(ENTRY_NOT_EXIST))?;
        statement.lock_integer_keys(TABLE, &[[id]])?;
        recover()
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn decodes_binary_task_payloads_without_a_text_conversion() {
        assert_eq!(decode_payload(None), Err(Error::NullValue));
        assert_eq!(decode_payload(Some(b"")).unwrap(), b"");
        assert_eq!(decode_payload(Some(b"6100ff")).unwrap(), b"a\x00\xff");
        assert_eq!(decode_payload(Some(b"F00")).unwrap(), b"\x0f\x00");
        assert_eq!(decode_payload(Some(b"6g")), Err(Error::NullValue));
    }
}
