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

//! Stored tasks consumed by the vector index scheduler.

use std::collections::{BTreeMap, BTreeSet};

use crate::{
    catalog::timestamp_micros, read_for_update, read_transaction, tables::live_table_version,
    write_transaction, CatalogTable, Error, FieldValue, ProjectedRow, Result,
};

const FIELDS: [&str; 11] = [
    "table_id",
    "tablet_id",
    "task_id",
    "task_type",
    "trigger_type",
    "status",
    "target_scn",
    "ret_code",
    "trace_id",
    "gmt_create",
    "gmt_modified",
];
const TASK_FIELDS: &[&str] = FIELDS.split_at(9).0;
const FINISHED: i64 = 3;
const ARCHIVE_BATCH_SIZE: usize = 1024;
const EXPIRE_BATCH_SIZE: usize = 4096;
const RETENTION_MICROS: i64 = 7 * 24 * 60 * 60 * 1_000_000;

pub(crate) struct IndexBuildMemory {
    pub held_bytes: i64,
    pub estimated_bytes: i64,
    pub limit_bytes: i64,
}

/// The task is deferred only when a physical estimate exceeds the budget.
/// When an estimate is unavailable, the allocator still enforces its own limit.
pub(crate) fn allows_index_build(memory: Option<IndexBuildMemory>) -> bool {
    const ESTIMATE_FACTOR: f64 = 2.0;
    const HOLD_FACTOR: f64 = 1.2;
    memory.is_none_or(|memory| {
        let reserve = (memory.estimated_bytes as f64 * ESTIMATE_FACTOR * HOLD_FACTOR).ceil() as i128;
        i128::from(memory.held_bytes) + reserve <= i128::from(memory.limit_bytes)
    })
}

#[derive(Clone, Copy)]
pub enum Scope {
    Local,
    Global,
}

impl Scope {
    fn includes(self, tablet_id: i64) -> bool {
        matches!(self, Self::Global) == (tablet_id == -1)
    }
}

#[derive(Clone, Copy)]
pub enum Recovery {
    Startup,
    PollManual,
}

pub struct Task {
    pub table_id: i64,
    pub tablet_id: i64,
    pub task_id: i64,
    pub task_type: i64,
    pub trigger_type: i64,
    pub status: i64,
    pub target_scn: i64,
    pub ret_code: i64,
    pub trace: Vec<u8>,
}

fn integer(row: &ProjectedRow<'_>, field: usize) -> Result<i64> {
    row.integer(field)?.ok_or(Error::NullValue)
}

impl Task {
    fn read(row: &ProjectedRow<'_>) -> Result<Self> {
        Ok(Self {
            table_id: integer(row, 0)?,
            tablet_id: integer(row, 1)?,
            task_id: integer(row, 2)?,
            task_type: integer(row, 3)?,
            trigger_type: integer(row, 4)?,
            status: integer(row, 5)?,
            target_scn: integer(row, 6)?,
            ret_code: integer(row, 7)?,
            trace: row.bytes(8)?.ok_or(Error::NullValue)?.to_vec(),
        })
    }
}

/// Startup locks the complete selected set before the scheduler sees any row.
/// A scheduler error stops delivery, but cannot undo earlier in-memory effects.
pub fn resume(
    scope: Scope,
    mode: Recovery,
    mut deliver: impl FnMut(Task) -> Result<()>,
) -> Result<()> {
    let table = CatalogTable::VectorTasks;
    match mode {
        Recovery::PollManual => read_transaction(|reader| {
            reader.scan(table, TASK_FIELDS, |row| {
                if scope.includes(integer(&row, 1)?)
                    && row.integer(4)? == Some(1)
                    && row.integer(5)? == Some(0)
                {
                    deliver(Task::read(&row)?)?;
                }
                Ok(())
            })
        }),
        Recovery::Startup => read_for_update(
            |statement| {
                let mut keys = Vec::new();
                let mut rows = Vec::new();
                statement.reader().scan(table, TASK_FIELDS, |row| {
                    let tablet = integer(&row, 1)?;
                    if scope.includes(tablet) {
                        keys.push([integer(&row, 0)?, tablet, integer(&row, 2)?]);
                        rows.push(Task::read(&row));
                    }
                    Ok(())
                })?;
                statement.lock_integer_keys(table, &keys)?;
                Ok(rows)
            },
            |rows| rows.into_iter().try_for_each(|row| deliver(row?)),
        ),
    }
}

/// Visit the first local history entry for this ID in physical primary-key order.
/// Each call obtains its own committed snapshot, as the scheduler polls again.
pub fn history(task_id: i64, visit: impl FnOnce(Task) -> Result<()>) -> Result<bool> {
    read_transaction(|reader| {
        let first = reader.find_first(CatalogTable::VectorTaskHistory, None, TASK_FIELDS, |row| {
            if Scope::Local.includes(integer(&row, 1)?) && integer(&row, 2)? == task_id {
                Task::read(&row).map(Some)
            } else {
                Ok(None)
            }
        })?;
        let Some(task) = first else { return Ok(false) };
        let ret_code = task.ret_code;
        visit(task)?;
        crate::checked(ret_code as i32)?;
        Ok(true)
    })
}

struct StoredTask {
    key: [i64; 3],
    values: [Option<i64>; 5],
    trace: Option<Vec<u8>>,
    created: Option<i64>,
    modified: Option<i64>,
}

impl StoredTask {
    fn new(task: Task, now: i64) -> Self {
        Self {
            key: [task.table_id, task.tablet_id, task.task_id],
            values: [task.task_type, task.trigger_type, task.status, task.target_scn, task.ret_code]
                .map(Some),
            trace: Some(task.trace),
            created: Some(now),
            modified: Some(now),
        }
    }

    fn read(row: &ProjectedRow<'_>) -> Result<Self> {
        Ok(Self {
            key: [integer(row, 0)?, integer(row, 1)?, integer(row, 2)?],
            values: [
                row.integer(3)?,
                row.integer(4)?,
                row.integer(5)?,
                row.integer(6)?,
                row.integer(7)?,
            ],
            trace: row.bytes(8)?.map(<[u8]>::to_vec),
            created: row.timestamp_micros(9)?,
            modified: row.timestamp_micros(10)?,
        })
    }

    fn fields(&self) -> [(&'static str, FieldValue<'_>); FIELDS.len()] {
        use FieldValue::{Bytes, Integer, Null, TimestampMicros};
        let integer = |index: usize| self.values[index].map_or(Null, Integer);
        let values = [
            Integer(self.key[0]),
            Integer(self.key[1]),
            Integer(self.key[2]),
            integer(0),
            integer(1),
            integer(2),
            integer(3),
            integer(4),
            self.trace.as_deref().map_or(Null, Bytes),
            self.created.map_or(Null, TimestampMicros),
            self.modified.map_or(Null, TimestampMicros),
        ];
        std::array::from_fn(|index| (FIELDS[index], values[index]))
    }
}

/// Publish the scheduler's whole batch in one transaction.
pub fn insert_batch(tasks: Vec<Task>) -> Result<()> {
    if tasks.is_empty() {
        return Ok(());
    }
    let table = CatalogTable::VectorTasks;
    write_transaction(|statement| {
        let version = live_table_version(&statement.reader(), table)?;
        let now = timestamp_micros()?;
        for task in tasks {
            statement.insert_tuple(table, version, StoredTask::new(task, now).fields())?;
        }
        Ok(())
    })
}

/// Persist an executor's outcome. If the task has already been archived, the
/// update is a no-op and does not recreate it.
pub fn update_outcome(key: [i64; 3], status: i64, target_scn: i64, ret_code: i64) -> Result<()> {
    let table = CatalogTable::VectorTasks;
    write_transaction(|statement| {
        let reader = statement.reader();
        let row = reader.find_latest(table, key[0], &FIELDS, |row| {
            if integer(&row, 1)? == key[1] && integer(&row, 2)? == key[2] {
                StoredTask::read(&row).map(Some)
            } else {
                Ok(None)
            }
        })?;
        let Some(row) = row else { return Ok(()) };
        let version = live_table_version(&reader, table)?;
        let before = row.fields();
        let mut after = before;
        after[5].1 = FieldValue::Integer(status);
        after[6].1 = FieldValue::Integer(target_scn);
        after[7].1 = FieldValue::Integer(ret_code);
        if before == after {
            return Ok(());
        }
        after[10].1 = FieldValue::TimestampMicros(timestamp_micros()?);
        let columns = std::array::from_fn::<_, { FIELDS.len() }, _>(|index| {
            (FIELDS[index], before[index].1, after[index].1)
        });
        statement.update_tuple(table, version, columns)
    })
}

/// Archive one batch in creation order. Delete a current row only after its
/// own history row has been written in the same transaction.
pub fn archive_batch() -> Result<usize> {
    use CatalogTable::{VectorTaskHistory as History, VectorTasks as Current};

    write_transaction(|statement| {
        let reader = statement.reader();
        let mut batch = BTreeMap::new();
        reader.scan(Current, &FIELDS, |row| {
            if row.integer(5)? == Some(FINISHED) {
                let task = StoredTask::read(&row)?;
                batch.insert((task.created, task.key), task);
                if batch.len() > ARCHIVE_BATCH_SIZE {
                    let _ = batch.pop_last();
                }
            }
            Ok(())
        })?;
        if batch.is_empty() {
            return Ok(0);
        }

        let keys: BTreeSet<_> = batch.values().map(|task| task.key).collect();
        let mut previous = BTreeMap::new();
        reader.scan(History, &FIELDS, |row| {
            let key = [integer(&row, 0)?, integer(&row, 1)?, integer(&row, 2)?];
            if keys.contains(&key) {
                previous.insert(key, StoredTask::read(&row)?);
            }
            Ok(())
        })?;
        let current_version = live_table_version(&reader, Current)?;
        let history_version = live_table_version(&reader, History)?;
        let locked_keys: Vec<_> = keys.into_iter().collect();
        statement.lock_integer_keys(Current, &locked_keys)?;
        for task in batch.values() {
            let after = task.fields();
            if let Some(old) = previous.get(&task.key) {
                let before = old.fields();
                let columns = std::array::from_fn::<_, { FIELDS.len() }, _>(|index| {
                    (FIELDS[index], before[index].1, after[index].1)
                });
                statement.update_tuple(History, history_version, columns)?;
            } else {
                statement.insert_tuple(History, history_version, after)?;
            }
            statement.delete_tuple(Current, current_version, after)?;
        }
        Ok(batch.len())
    })
}

/// Expire at most one batch per maintenance pass. A NULL modification time
/// never qualifies for expiration.
pub fn expire_history(now_micros: i64) -> Result<()> {
    let table = CatalogTable::VectorTaskHistory;
    let cutoff = now_micros
        .checked_sub(RETENTION_MICROS)
        .ok_or(Error::InvalidArgument)?;
    write_transaction(|statement| {
        let reader = statement.reader();
        let mut expired = Vec::new();
        reader.scan(table, &FIELDS, |row| {
            if expired.len() < EXPIRE_BATCH_SIZE
                && row.timestamp_micros(10)?.is_some_and(|time| time < cutoff)
            {
                expired.push(StoredTask::read(&row)?);
            }
            Ok(())
        })?;
        if !expired.is_empty() {
            let version = live_table_version(&reader, table)?;
            for task in expired {
                statement.delete_tuple(table, version, task.fields())?;
            }
        }
        Ok(())
    })
}

#[cfg(test)]
mod tests {
    use super::{allows_index_build, IndexBuildMemory};

    #[test]
    fn vector_build_admission_uses_rounded_estimate_and_held_bytes() {
        let allows = |held_bytes, estimated_bytes, limit_bytes| {
            allows_index_build(Some(IndexBuildMemory {
                held_bytes,
                estimated_bytes,
                limit_bytes,
            }))
        };
        assert!(allows_index_build(None));
        assert!(allows(0, 0, 1_048_576));
        assert!(allows(9, 1, 12));
        assert!(!allows(9, 1, 11));
        assert!(!allows(0, 1_048_576, 1_048_576));
        assert!(!allows(13, 0, 12));
        assert!(!allows(i64::MAX, i64::MAX, i64::MAX));
    }
}
