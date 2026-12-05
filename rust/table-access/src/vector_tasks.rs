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

use crate::{read_transaction, write_transaction, CatalogTable, Error, ProjectedRow, Result};

const FIELDS: &[&str] = &[
    "table_id",
    "tablet_id",
    "task_id",
    "task_type",
    "trigger_type",
    "status",
    "target_scn",
    "ret_code",
    "trace_id",
];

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
            reader.scan(table, FIELDS, |row| {
                if scope.includes(integer(&row, 1)?)
                    && row.integer(4)? == Some(1)
                    && row.integer(5)? == Some(0)
                {
                    deliver(Task::read(&row)?)?;
                }
                Ok(())
            })
        }),
        Recovery::Startup => {
            let mut delivery = Ok(());
            let finish = write_transaction(|statement| {
                let mut keys = Vec::new();
                let mut rows = Vec::new();
                statement.reader().scan(table, FIELDS, |row| {
                    let tablet = integer(&row, 1)?;
                    if scope.includes(tablet) {
                        keys.push([integer(&row, 0)?, tablet, integer(&row, 2)?]);
                        rows.push(Task::read(&row));
                    }
                    Ok(())
                })?;
                statement.lock_integer_keys(table, &keys)?;
                delivery = rows.into_iter().try_for_each(|row| deliver(row?));
                Ok(())
            });
            delivery.and(finish)
        }
    }
}

/// Visit the first local history entry for this ID in physical primary-key order.
/// Each call obtains its own committed snapshot, as the scheduler polls again.
pub fn history(task_id: i64, visit: impl FnOnce(Task) -> Result<()>) -> Result<bool> {
    read_transaction(|reader| {
        let first = reader.find_first(CatalogTable::VectorTaskHistory, FIELDS, |row| {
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
